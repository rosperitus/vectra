//! Hosted PyPI repositories: uploads through the legacy upload API that
//! `twine upload` speaks (`POST` multipart form with `:action=file_upload`)
//! and a simple index generated from what was uploaded.
//!
//! Files are immutable: a file name can be uploaded once per repository.

use axum::{
    body::Body,
    extract::{FromRequest, Multipart, Request},
    http::{HeaderMap, Method, Response, StatusCode},
    response::IntoResponse,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use tokio_util::io::StreamReader;

use crate::{
    data_plane::{blob_response, response},
    pypi::{normalize, project_response, valid_filename, valid_project, Route},
    state::AppState,
};

/// PyPI's default per-file limit.
pub(crate) const MAX_UPLOAD_BYTES: usize = 100 * 1024 * 1024;
pub(crate) const MAX_UPLOAD_BYTES_CEILING: usize = 512 * 1024 * 1024;

/// Total size of the non-file form fields of one upload (metadata and README).
const MAX_TEXT_FIELD_BYTES: usize = 4 * 1024 * 1024;

pub(crate) fn max_upload_bytes(config: &str) -> usize {
    serde_json::from_str::<serde_json::Value>(config)
        .ok()
        .and_then(|v| v.get("max_upload_bytes").and_then(serde_json::Value::as_u64))
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| *n > 0 && *n <= MAX_UPLOAD_BYTES_CEILING)
        .unwrap_or(MAX_UPLOAD_BYTES)
}

pub(crate) async fn handle(
    state: &AppState, repository_id: &str, repository_config: &str, route: Route, files_url: &str, headers: &HeaderMap, method: &Method,
    request: Request,
) -> Response<Body> {
    match route {
        Route::Project(project) => project_page(state, repository_id, &project, files_url, headers, method).await,
        Route::File(project, filename) => download(state, repository_id, &project, &filename, method).await,
        Route::Upload => upload(state, repository_id, repository_config, request).await,
        Route::Admin { .. } => response(StatusCode::METHOD_NOT_ALLOWED, "admin action routed incorrectly"),
    }
}

pub(crate) async fn handle_admin_action(
    state: &AppState, repository_id: &str, project: &str, filename: &str, action: crate::pypi::AdminAction, request: Request,
) -> Response<Body> {
    match action {
        crate::pypi::AdminAction::Yank => {
            // PEP 592 reason: the request body as plain text, optional.
            let reason = match axum::body::to_bytes(request.into_body(), 1024).await.map(|b| String::from_utf8(b.to_vec())) {
                Ok(Ok(text)) => Some(text.trim().to_owned()).filter(|text| !text.is_empty()),
                Ok(Err(_)) => return response(StatusCode::BAD_REQUEST, "yank reason must be UTF-8 text"),
                Err(_) => return response(StatusCode::PAYLOAD_TOO_LARGE, "yank reason is longer than 1024 bytes"),
            };
            yank(state, repository_id, project, filename, true, reason).await
        }
        crate::pypi::AdminAction::Unyank => yank(state, repository_id, project, filename, false, None).await,
        crate::pypi::AdminAction::Delete => delete_file(state, repository_id, project, filename).await,
    }
}

async fn yank(state: &AppState, repository_id: &str, project: &str, filename: &str, yanked: bool, reason: Option<String>) -> Response<Body> {
    let result = sqlx::query(
        "UPDATE pypi_hosted_files SET yanked = $1, yanked_reason = $2 WHERE repository_id = $3 AND project = $4 AND filename = $5",
    )
    .bind(if yanked { 1i64 } else { 0i64 })
    .bind(reason)
    .bind(repository_id)
    .bind(project)
    .bind(filename)
    .execute(&state.db)
    .await;
    match result {
        Ok(r) if r.rows_affected() == 0 => response(StatusCode::NOT_FOUND, "file not found"),
        Ok(_) => response(StatusCode::OK, if yanked { "yanked" } else { "unyanked" }),
        Err(error) => database_failure(error),
    }
}

async fn delete_file(state: &AppState, repository_id: &str, project: &str, filename: &str) -> Response<Body> {
    // Rows like this one keep a blob alive; once none points at it, the collector reclaims it.
    let result = sqlx::query(
        "DELETE FROM pypi_hosted_files WHERE repository_id = $1 AND project = $2 AND filename = $3",
    )
    .bind(repository_id)
    .bind(project)
    .bind(filename)
    .execute(&state.db)
    .await;
    match result {
        Ok(r) if r.rows_affected() == 0 => return response(StatusCode::NOT_FOUND, "file not found"),
        Ok(_) => {}
        Err(error) => return database_failure(error),
    }
    response(StatusCode::NO_CONTENT, "")
}

async fn project_page(
    state: &AppState, repository_id: &str, project: &str, files_url: &str, headers: &HeaderMap, method: &Method,
) -> Response<Body> {
    let files = match project_files(state, repository_id, project).await {
        Ok(files) if files.is_empty() => return response(StatusCode::NOT_FOUND, "project not found"),
        Ok(files) => files,
        Err(error) => return database_failure(error),
    };
    let document = json!({ "meta": { "api-version": "1.1" }, "name": project, "files": files });
    project_response(document, project, files_url, headers, method, 0)
}

/// Files of `project` as stored, in upload order; empty when the project is
/// unknown. Group repositories merge these with proxy project pages.
pub(crate) async fn project_files(
    state: &AppState, repository_id: &str, project: &str,
) -> Result<Vec<Value>, sqlx::Error> {
    let rows = sqlx::query_as::<_, (String, String, Option<String>, i64, Option<String>)>(
        "SELECT filename, digest, requires_python, yanked, yanked_reason FROM pypi_hosted_files WHERE repository_id = $1 AND project = $2 ORDER BY uploaded_at, rowid",
    )
    .bind(repository_id)
    .bind(project)
    .fetch_all(&state.db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(filename, digest, requires_python, yanked, yanked_reason)| {
            let mut file = json!({ "filename": filename, "url": "", "hashes": { "sha256": digest } });
            if let Some(requires_python) = requires_python {
                file["requires-python"] = json!(requires_python);
            }
            if yanked != 0 {
                file["yanked"] = match yanked_reason {
                    Some(reason) if !reason.is_empty() => json!(reason),
                    _ => json!(true),
                };
            }
            file
        })
        .collect())
}

/// Digest of an uploaded file, or `None` when this repository does not have it.
pub(crate) async fn file_digest(
    state: &AppState, repository_id: &str, project: &str, filename: &str,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar::<_, String>(
        "SELECT digest FROM pypi_hosted_files WHERE repository_id = $1 AND project = $2 AND filename = $3",
    )
    .bind(repository_id)
    .bind(project)
    .bind(filename)
    .fetch_optional(&state.db)
    .await
}

/// Whether the repository has any file for `project`; a group uses this to
/// decide that hosted members shadow proxy members for a project name.
pub(crate) async fn project_exists(
    state: &AppState, repository_id: &str, project: &str,
) -> Result<bool, sqlx::Error> {
    let found = sqlx::query_scalar::<_, i64>(
        "SELECT CASE WHEN EXISTS (SELECT 1 FROM pypi_hosted_files WHERE repository_id = $1 AND project = $2) THEN 1 ELSE 0 END",
    )
    .bind(repository_id)
    .bind(project)
    .fetch_one(&state.db)
    .await?;
    Ok(found != 0)
}

async fn download(
    state: &AppState, repository_id: &str, project: &str, filename: &str, method: &Method,
) -> Response<Body> {
    let digest = match file_digest(state, repository_id, project, filename).await {
        Ok(Some(digest)) => digest,
        Ok(None) => return response(StatusCode::NOT_FOUND, "file not found"),
        Err(error) => return database_failure(error),
    };
    match state.storage.open(&digest).await {
        Ok((metadata, file)) => blob_response(file, metadata.size, None, method),
        Err(error) => {
            tracing::error!(%error, digest, "uploaded PyPI file could not be opened");
            response(StatusCode::INTERNAL_SERVER_ERROR, "stored file could not be opened")
        }
    }
}

async fn upload(state: &AppState, repository_id: &str, repository_config: &str, request: Request) -> Response<Body> {
    let max_bytes = max_upload_bytes(repository_config);
    let mut multipart = match Multipart::from_request(request, &()).await {
        Ok(multipart) => multipart,
        Err(rejection) => return rejection.into_response(),
    };
    let mut fields = HashMap::new();
    let mut filename: Option<String> = None;
    let mut blob: Option<crate::storage::BlobMetadata> = None;
    let mut text_bytes = 0usize;

    loop {
        let field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(error) => return error.into_response(),
        };
        let name = field.name().unwrap_or_default().to_owned();
        if name == "content" {
            filename = Some(field.file_name().unwrap_or_default().to_owned());
            let max = max_bytes as u64;
            let stream = futures_util::stream::try_unfold((field, 0u64, max), |(mut f, seen, max)| async move {
                match f.chunk().await {
                    Ok(Some(bytes)) => {
                        let next = seen + bytes.len() as u64;
                        if next > max + 1 {
                            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "upload exceeds configured size limit"));
                        }
                        Ok(Some((bytes, (f, next, max))))
                    }
                    Ok(None) => Ok(None),
                    Err(e) => Err(std::io::Error::other(e.to_string())),
                }
            });
            let mut reader = StreamReader::new(Box::pin(stream));
            let stored = match state.storage.put(&mut reader, None).await {
                Ok(stored) => stored,
                Err(crate::storage::StorageError::Io(error)) if error.kind() == std::io::ErrorKind::InvalidData => {
                    return response(StatusCode::PAYLOAD_TOO_LARGE, format!("upload is larger than {} bytes", max_bytes));
                }
                Err(error) => {
                    tracing::error!(%error, "failed to store uploaded PyPI file");
                    return response(StatusCode::INTERNAL_SERVER_ERROR, "file storage failed");
                }
            };
            if stored.size as u64 > max {
                // Unreferenced blob is reclaimed by GC.
                return response(StatusCode::PAYLOAD_TOO_LARGE, format!("upload is larger than {} bytes", max_bytes));
            }
            blob = Some(stored);
        } else {
            let text = match field.text().await {
                Ok(text) => text,
                Err(error) => return error.into_response(),
            };
            // twine and uv send the whole README as `description`; cap all text fields together.
            text_bytes += text.len();
            if text_bytes > MAX_TEXT_FIELD_BYTES {
                return response(StatusCode::PAYLOAD_TOO_LARGE, "form fields are too large");
            }
            fields.insert(name, text);
        }
    }

    let field = |name: &str| fields.get(name).map(String::as_str).filter(|value| !value.is_empty());
    if field(":action") != Some("file_upload") {
        return response(StatusCode::BAD_REQUEST, "only :action=file_upload is supported");
    }
    let (Some(name), Some(version), Some(filename), Some(blob)) = (field("name"), field("version"), filename, blob) else {
        return response(StatusCode::BAD_REQUEST, "name, version and content are required");
    };
    if let Err(problem) = validate(name, version, &filename) {
        return response(StatusCode::BAD_REQUEST, problem);
    }
    // A mismatched blob is left unowned for the collector to reclaim.
    if field("sha256_digest").is_some_and(|expected| !expected.eq_ignore_ascii_case(&blob.digest)) {
        return response(StatusCode::BAD_REQUEST, "sha256_digest does not match the uploaded file");
    }
    let inserted = sqlx::query(
        "INSERT INTO pypi_hosted_files (repository_id, project, filename, version, digest, requires_python) \
         VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT (repository_id, filename) DO NOTHING",
    )
    .bind(repository_id)
    .bind(normalize(name))
    .bind(&filename)
    .bind(version)
    .bind(&blob.digest)
    .bind(field("requires_python"))
    .execute(&state.db)
    .await;
    match inserted {
        // 409 is what clients that skip existing files (older twine, pypiserver users) expect.
        Ok(result) if result.rows_affected() == 0 => {
            response(StatusCode::CONFLICT, format!("file {filename} already exists"))
        }
        Ok(_) => {
            tracing::info!(repository_id, project = name, version, filename, "PyPI file uploaded");
            response(StatusCode::OK, "OK")
        }
        Err(error) => database_failure(error),
    }
}

/// Checks the upload fields and that the file name belongs to the project:
/// wheels (`name-ver-...whl`) and sdists (`name-ver.tar.gz`) start with the
/// project name, then a version, which starts with a digit.
fn validate(name: &str, version: &str, filename: &str) -> Result<(), String> {
    if !valid_project(name) {
        return Err(format!("invalid project name `{name}`"));
    }
    if version.len() > 128 || !version.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(format!("invalid version `{version}`"));
    }
    let stem = [".whl", ".tar.gz", ".zip"].iter().find_map(|extension| filename.strip_suffix(extension));
    let Some(stem) = stem.filter(|_| valid_filename(filename)) else {
        return Err(format!("`{filename}` is not a wheel or source distribution file name"));
    };
    let belongs = normalize(stem)
        .strip_prefix(&format!("{}-", normalize(name)))
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()));
    if !belongs {
        return Err(format!("`{filename}` is not a file of project `{name}`"));
    }
    Ok(())
}

fn database_failure(error: sqlx::Error) -> Response<Body> {
    tracing::error!(%error, "hosted PyPI database operation failed");
    response(StatusCode::INTERNAL_SERVER_ERROR, "database operation failed")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use axum::{body::Body, http::Request, Router};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    #[test]
    fn file_names_must_belong_to_the_project() {
        assert!(validate("Demo_Lib", "1.0", "demo_lib-1.0-py3-none-any.whl").is_ok());
        assert!(validate("demo.lib", "1.0", "demo-lib-1.0.tar.gz").is_ok());
        assert!(validate("demo", "1!2.0", "demo-1!2.0.tar.gz").is_ok());
        for (name, filename) in [
            ("demo", "demo-extra-1.0.tar.gz"),
            ("demo", "other-1.0-py3-none-any.whl"),
            ("demo", "demo-1.0.exe"),
            ("demo", "demo-1.0/x.whl"),
        ] {
            assert!(validate(name, "1.0", filename).is_err(), "{filename}");
        }
        assert!(validate("-demo", "1.0", "demo-1.0.tar.gz").is_err());
        assert!(validate("demo", "1 0", "demo-1.0.tar.gz").is_err());
    }

    async fn test_app() -> (tempfile::TempDir, Router) {
        let dir = tempfile::tempdir().expect("temp dir");
        let config = Config {
            host: "127.0.0.1".to_owned(),
            port: 0,
            log_level: "error".to_owned(),
            storage_path: dir.path().join("blobs").to_string_lossy().into_owned(),
            s3: None,
            database_path: dir.path().join("vectra.db").to_string_lossy().into_owned(),
            allow_private_upstreams: false,
            admin_token: Some("admin-secret".to_owned()),
            gc_enabled: false,
            gc_grace_seconds: 0,
            gc_interval_seconds: 3600,
            upstream_concurrency: 8,
            upstream_retries: 0,
            upstream_retry_base_ms: 1,
            upstream_circuit_threshold: 5,
            upstream_circuit_cooldown_seconds: 30,
            auth_failure_limit: 10,
            cache_max_bytes: 0,
            cache_max_idle_days: 0,
            cache_defaults: crate::cache::CachePolicy::default(),
            prepared_cache_bytes: 256 * 1024 * 1024,
            trusted_proxies: Vec::new(),
            public_url: None,
            backup_path: dir.path().join("backups").to_string_lossy().into_owned(),
            backup_hold_seconds: 60,
            shutdown_timeout_seconds: 5,
        };
        let state = AppState::new(config).await.expect("state");
        sqlx::query("INSERT INTO repositories (id, name, format, kind) VALUES ('r1', 'internal', 'pypi', 'hosted')")
            .execute(&state.db)
            .await
            .unwrap();
        for (id, scope, secret) in [("t1", "publish", "vct_publish"), ("t2", "repository", "vct_read")] {
            sqlx::query("INSERT INTO auth_tokens (id, name, token_hash, scope, repository_id) VALUES ($1, $2, $3, $4, 'r1')")
                .bind(id).bind(id).bind(crate::auth::token_hash(secret)).bind(scope)
                .execute(&state.db).await.unwrap();
        }
        (dir, crate::data_plane::router().with_state(state))
    }

    fn upload_body(fields: &[(&str, &str)], filename: &str, content: &[u8]) -> Vec<u8> {
        let mut body = Vec::new();
        for (name, value) in fields {
            body.extend(format!("--X\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").bytes());
        }
        body.extend(
            format!("--X\r\nContent-Disposition: form-data; name=\"content\"; filename=\"{filename}\"\r\n\r\n").bytes(),
        );
        body.extend(content);
        body.extend(b"\r\n--X--\r\n");
        body
    }

    async fn call(app: &Router, method: &str, uri: &str, token: &str, body: Vec<u8>) -> (StatusCode, String) {
        // twine sends the token as the Basic password of `__token__`.
        let basic = match token {
            "vct_publish" => "Basic X190b2tlbl9fOnZjdF9wdWJsaXNo",
            _ => "Basic X190b2tlbl9fOnZjdF9yZWFk",
        };
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", basic)
            .header("content-type", "multipart/form-data; boundary=X")
            .header("accept", "application/vnd.pypi.simple.v1+json")
            .body(Body::from(body))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    #[tokio::test]
    async fn upload_accepts_a_long_description_and_caps_text_fields() {
        let (_dir, app) = test_app().await;
        let readme = "x".repeat(100 * 1024);
        let fields = [(":action", "file_upload"), ("name", "demo"), ("version", "1.0"), ("description", readme.as_str())];
        let (status, text) = call(&app, "POST", "/pypi/internal/", "vct_publish", upload_body(&fields, "demo-1.0-py3-none-any.whl", b"w")).await;
        assert_eq!(status, StatusCode::OK, "{text}");

        let huge = "x".repeat(MAX_TEXT_FIELD_BYTES + 1);
        let fields = [(":action", "file_upload"), ("name", "demo"), ("version", "2.0"), ("description", huge.as_str())];
        let (status, _) = call(&app, "POST", "/pypi/internal/", "vct_publish", upload_body(&fields, "demo-2.0-py3-none-any.whl", b"w")).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn upload_and_install_from_a_hosted_repository() {
        let (_dir, app) = test_app().await;
        let wheel = "demo_lib-1.0-py3-none-any.whl";
        let digest = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(b"wheel"));
        let fields = [
            (":action", "file_upload"), ("name", "Demo.Lib"), ("version", "1.0"),
            ("requires_python", ">=3.9"), ("sha256_digest", digest.as_str()),
        ];
        let body = || upload_body(&fields, wheel, b"wheel");

        assert_eq!(call(&app, "POST", "/pypi/internal/", "vct_read", body()).await.0, StatusCode::FORBIDDEN);
        let (status, text) = call(&app, "POST", "/pypi/internal/", "vct_publish", body()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(call(&app, "POST", "/pypi/internal/", "vct_publish", body()).await.0, StatusCode::CONFLICT);
        let wrong = upload_body(&[(":action", "file_upload"), ("name", "demo-lib"), ("version", "2.0"),
            ("sha256_digest", "00")], "demo_lib-2.0.tar.gz", b"sdist");
        assert_eq!(call(&app, "POST", "/pypi/internal", "vct_publish", wrong).await.0, StatusCode::BAD_REQUEST);

        let (status, page) = call(&app, "GET", "/pypi/internal/simple/demo-lib/", "vct_read", Vec::new()).await;
        assert_eq!(status, StatusCode::OK);
        let page: Value = serde_json::from_str(&page).unwrap();
        let files = page["files"].as_array().unwrap();
        assert_eq!(files.len(), 1, "the rejected sdist is not listed");
        assert!(files[0]["url"].as_str().unwrap().ends_with("/pypi/internal/files/demo-lib/demo_lib-1.0-py3-none-any.whl"));
        assert_eq!(files[0]["hashes"]["sha256"], digest);
        assert_eq!(files[0]["requires-python"], ">=3.9");

        let (status, bytes) = call(&app, "GET", &format!("/pypi/internal/files/demo-lib/{wheel}"), "vct_read", Vec::new()).await;
        assert_eq!((status, bytes.as_str()), (StatusCode::OK, "wheel"));
        assert_eq!(call(&app, "GET", "/pypi/internal/simple/other/", "vct_read", Vec::new()).await.0, StatusCode::NOT_FOUND);
    }

    async fn call_admin(app: &Router, method: &str, uri: &str) -> (StatusCode, String) {
        call_admin_with(app, method, uri, "").await
    }

    async fn call_admin_with(app: &Router, method: &str, uri: &str, body: &str) -> (StatusCode, String) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", "Bearer admin-secret")
            .body(Body::from(body.to_owned()))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    #[tokio::test]
    async fn yank_and_delete_file() {
        let (_dir, app) = test_app().await;
        let wheel = b"PK\x03\x04demo";
        let body = upload_body(
            &[(":action", "file_upload"), ("name", "Demo_Lib"), ("version", "1.0.0")],
            "demo_lib-1.0.0-py3-none-any.whl",
            wheel,
        );
        let (status, text) = call(&app, "POST", "/pypi/internal/", "vct_publish", body).await;
        assert_eq!(status, StatusCode::OK, "{text}");

        let (status, _) = call_admin(&app, "POST", "/pypi/internal/admin/demo-lib/demo_lib-1.0.0-py3-none-any.whl/yank").await;
        assert_eq!(status, StatusCode::OK);

        let (status, body) = call(&app, "GET", "/pypi/internal/simple/demo-lib/", "vct_read", Vec::new()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["files"][0]["yanked"], true);

        let (status, _) =
            call_admin_with(&app, "POST", "/pypi/internal/admin/demo-lib/demo_lib-1.0.0-py3-none-any.whl/yank", " broken build\n").await;
        assert_eq!(status, StatusCode::OK);
        let (_, body) = call(&app, "GET", "/pypi/internal/simple/demo-lib/", "vct_read", Vec::new()).await;
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["files"][0]["yanked"], "broken build");

        let (status, _) = call_admin(&app, "POST", "/pypi/internal/admin/demo-lib/demo_lib-1.0.0-py3-none-any.whl/unyank").await;
        assert_eq!(status, StatusCode::OK);
        let (status, body) = call(&app, "GET", "/pypi/internal/simple/demo-lib/", "vct_read", Vec::new()).await;
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(json["files"][0].get("yanked").is_none());
        assert_eq!(status, StatusCode::OK);

        let (status, _) = call_admin(&app, "DELETE", "/pypi/internal/admin/demo-lib/demo_lib-1.0.0-py3-none-any.whl").await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) = call(&app, "GET", "/pypi/internal/files/demo-lib/demo_lib-1.0.0-py3-none-any.whl", "vct_read", Vec::new()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = call(&app, "GET", "/pypi/internal/simple/demo-lib/", "vct_read", Vec::new()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}
