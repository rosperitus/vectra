//! Hosted Go repositories: module versions uploaded as zips and served
//! through the module proxy protocol.
//!
//! `PUT <module>/@v/<version>.zip` takes a module zip as the go command builds
//! it: every file below `<module>@<version>/`. Its `go.mod` becomes the
//! version's `.mod` (`module <path>` when there is none), `.info` carries the
//! upload time. Versions are immutable. `@latest` and branch queries answer
//! `404`: the go command then resolves from `@v/list`.

use std::{
    collections::HashSet,
    io::{Cursor, Read},
};

use axum::{
    body::{Body, Bytes},
    http::{HeaderMap, Method, Response, StatusCode},
};
use serde_json::json;

use crate::{
    data_plane::{blob_response, document_response, response, RepositoryRecord},
    go::{unescape, Ext, Route, JSON, TEXT, ZIP},
    state::AppState,
};

/// Limits of the go command's own module zips (`golang.org/x/mod/zip`).
const MAX_ZIP_CONTENT: u64 = 500 << 20;
const MAX_GO_MOD: u64 = 16 << 20;

pub(crate) async fn handle(
    state: &AppState, repository: &RepositoryRecord, route: Route, headers: &HeaderMap, method: &Method, body: Body,
) -> Response<Body> {
    match route {
        Route::Upload(module, version) => upload(state, repository, &module, &version, body).await,
        Route::List(module) => {
            let versions = sqlx::query_scalar::<_, String>(
                "SELECT version FROM go_hosted_versions WHERE repository_id = $1 AND module = $2 ORDER BY published_at, version",
            )
            .bind(&repository.id)
            .bind(&module)
            .fetch_all(&state.db)
            .await;
            match versions {
                Ok(versions) if versions.is_empty() => response(StatusCode::NOT_FOUND, "module not found"),
                Ok(versions) => {
                    let list = versions.into_iter().map(|v| v + "\n").collect::<String>();
                    document_response(headers, method, TEXT, list.into_bytes(), 0)
                }
                Err(error) => database_failure(error),
            }
        }
        Route::File(module, version, ext) => {
            let Some(version) = unescape(&version) else { return response(StatusCode::NOT_FOUND, "not found") };
            let row = sqlx::query_as::<_, (String, String, String)>(
                "SELECT go_mod, digest, published_at FROM go_hosted_versions \
                 WHERE repository_id = $1 AND module = $2 AND version = $3",
            )
            .bind(&repository.id)
            .bind(&module)
            .bind(&version)
            .fetch_optional(&state.db)
            .await;
            let (go_mod, digest, published_at) = match row {
                Ok(Some(row)) => row,
                Ok(None) => return response(StatusCode::NOT_FOUND, "module version not found"),
                Err(error) => return database_failure(error),
            };
            match ext {
                Ext::Info => {
                    let info = json!({ "Version": version, "Time": published_at }).to_string();
                    document_response(headers, method, JSON, info.into_bytes(), 0)
                }
                Ext::Mod => document_response(headers, method, TEXT, go_mod.into_bytes(), 0),
                Ext::Zip => match state.storage.open(&digest).await {
                    Ok((metadata, file)) => blob_response(file, metadata.size, Some(ZIP), method),
                    Err(error) => {
                        tracing::error!(%error, digest, "uploaded Go module zip could not be opened");
                        response(StatusCode::INTERNAL_SERVER_ERROR, "stored module zip could not be opened")
                    }
                },
            }
        }
        Route::Latest(_) | Route::Query(..) | Route::Sumdb(..) => response(StatusCode::NOT_FOUND, "not found"),
    }
}

/// Whether the repository has any version of `module` (escaped); a group uses
/// this to let hosted members shadow proxy members for a module.
pub(crate) async fn has_module(state: &AppState, repository_id: &str, module: &str) -> Result<bool, sqlx::Error> {
    let found = sqlx::query_scalar::<_, i64>(
        "SELECT CASE WHEN EXISTS (SELECT 1 FROM go_hosted_versions WHERE repository_id = $1 AND module = $2) THEN 1 ELSE 0 END",
    )
    .bind(repository_id)
    .bind(module)
    .fetch_one(&state.db)
    .await?;
    Ok(found != 0)
}

async fn upload(
    state: &AppState, repository: &RepositoryRecord, module: &str, version: &str, body: Body,
) -> Response<Body> {
    let (Some(module_path), Some(version_name)) = (unescape(module), unescape(version)) else {
        return response(StatusCode::BAD_REQUEST, "malformed module path or version");
    };
    let limit = crate::cargo_hosted::max_publish_bytes(&repository.config);
    let Ok(bytes) = axum::body::to_bytes(body, limit).await else {
        return response(StatusCode::PAYLOAD_TOO_LARGE, format!("module zip is larger than {limit} bytes"));
    };
    let checked = {
        let (bytes, module_path, version_name) = (bytes.clone(), module_path.clone(), version_name.clone());
        tokio::task::spawn_blocking(move || check_zip(bytes, &module_path, &version_name)).await
    };
    let go_mod = match checked {
        Ok(Ok(go_mod)) => go_mod.unwrap_or_else(|| format!("module {module_path}\n")),
        Ok(Err(problem)) => return response(StatusCode::BAD_REQUEST, &problem),
        Err(error) => {
            tracing::error!(%error, "Go module zip check panicked");
            return response(StatusCode::INTERNAL_SERVER_ERROR, "module zip check failed");
        }
    };

    let blob = match state.storage.put(&bytes[..], Some(ZIP)).await {
        Ok(blob) => blob,
        Err(error) => {
            tracing::error!(%error, "failed to store uploaded Go module zip");
            return response(StatusCode::INTERNAL_SERVER_ERROR, "module zip storage failed");
        }
    };
    let inserted = sqlx::query(
        "INSERT INTO go_hosted_versions (repository_id, module, version, go_mod, digest) VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(&repository.id)
    .bind(module)
    .bind(&version_name)
    .bind(&go_mod)
    .bind(&blob.digest)
    .execute(&state.db)
    .await;
    match inserted {
        Ok(_) => {
            tracing::info!(repository_id = %repository.id, module = %module_path, version = %version_name, "Go module uploaded");
            response(StatusCode::CREATED, "module version uploaded")
        }
        Err(sqlx::Error::Database(error)) if error.is_unique_violation() => {
            response(StatusCode::CONFLICT, format!("{module_path}@{version_name} already exists; versions are immutable"))
        }
        Err(error) => database_failure(error),
    }
}

/// Checks a module zip the way the go command will before it trusts one, and
/// returns its `go.mod`. Directory entries are allowed (as `git archive`
/// writes them) but must also sit below the prefix.
fn check_zip(bytes: Bytes, module: &str, version: &str) -> Result<Option<String>, String> {
    let prefix = format!("{module}@{version}/");
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|error| format!("not a zip file: {error}"))?;
    let mut seen = HashSet::new();
    let mut total = 0u64;
    let mut go_mod = None;
    for index in 0..archive.len() {
        let mut file = archive.by_index(index).map_err(|error| format!("unreadable zip entry: {error}"))?;
        let name = file.name().map_err(|error| format!("unreadable zip entry name: {error}"))?.into_owned();
        let Some(relative) = name.strip_prefix(&prefix) else {
            return Err(format!("zip entry `{name}` is not below `{prefix}`"));
        };
        let relative = relative.strip_suffix('/').unwrap_or(relative);
        if relative.is_empty() && file.is_dir() {
            continue;
        }
        if relative.contains('\\') || relative.split('/').any(|segment| matches!(segment, "" | "." | "..")) {
            return Err(format!("zip entry `{name}` has an invalid path"));
        }
        if !seen.insert(name.to_lowercase()) {
            return Err(format!("zip entry `{name}` appears twice (ignoring case)"));
        }
        if file.is_dir() {
            continue;
        }
        total = total.saturating_add(file.size());
        if total > MAX_ZIP_CONTENT {
            return Err(format!("module content is larger than {MAX_ZIP_CONTENT} bytes"));
        }
        if relative == "go.mod" {
            if file.size() > MAX_GO_MOD {
                return Err(format!("go.mod is larger than {MAX_GO_MOD} bytes"));
            }
            let mut text = String::new();
            file.by_ref().take(MAX_GO_MOD).read_to_string(&mut text).map_err(|_| "go.mod is not UTF-8 text".to_owned())?;
            match module_directive(&text) {
                Some(declared) if declared == module => {}
                Some(declared) => return Err(format!("go.mod declares module `{declared}`, not `{module}`")),
                None => return Err("go.mod has no module directive".to_owned()),
            }
            go_mod = Some(text);
        }
    }
    Ok(go_mod)
}

/// The path of the `module` directive: `module example.com/m`, optionally
/// quoted and followed by a comment.
fn module_directive(go_mod: &str) -> Option<String> {
    go_mod.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("module")?;
        if !rest.starts_with([' ', '\t', '"']) {
            return None;
        }
        let rest = rest.split("//").next()?.trim();
        let path = rest.strip_prefix('"').and_then(|r| r.strip_suffix('"')).unwrap_or(rest);
        (!path.is_empty()).then(|| path.to_owned())
    })
}

fn database_failure(error: sqlx::Error) -> Response<Body> {
    tracing::error!(%error, "hosted Go database operation failed");
    response(StatusCode::INTERNAL_SERVER_ERROR, "database operation failed")
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    fn zip_of(entries: &[(&str, &str)]) -> Bytes {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, content) in entries {
            if name.ends_with('/') {
                writer.add_directory(*name, zip::write::SimpleFileOptions::default()).unwrap();
            } else {
                writer.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
                writer.write_all(content.as_bytes()).unwrap();
            }
        }
        Bytes::from(writer.finish().unwrap().into_inner())
    }

    #[test]
    fn module_zips_are_checked() {
        let m = "example.com/Hello";
        let ok = zip_of(&[
            ("example.com/Hello@v1.0.0/", ""),
            ("example.com/Hello@v1.0.0/go.mod", "// c\nmodule \"example.com/Hello\" // x\n\ngo 1.22\n"),
            ("example.com/Hello@v1.0.0/hello.go", "package hello\n"),
        ]);
        assert!(check_zip(ok, m, "v1.0.0").unwrap().unwrap().contains("go 1.22"));
        assert_eq!(check_zip(zip_of(&[("example.com/Hello@v1.0.0/a.go", "")]), m, "v1.0.0"), Ok(None));
        for (entries, problem) in [
            (vec![("example.com/Hello@v1.0.1/a.go", "")], "not below"),
            (vec![("example.com/Hello@v1.0.0/../a.go", "")], "invalid path"),
            (vec![("example.com/Hello@v1.0.0/a.go", ""), ("example.com/Hello@v1.0.0/A.go", "")], "twice"),
            (vec![("example.com/Hello@v1.0.0/go.mod", "module example.com/other\n")], "declares module"),
            (vec![("example.com/Hello@v1.0.0/go.mod", "go 1.22\n")], "no module directive"),
        ] {
            let error = check_zip(zip_of(&entries), m, "v1.0.0").unwrap_err();
            assert!(error.contains(problem), "{error}");
        }
        assert!(check_zip(Bytes::from_static(b"not a zip"), m, "v1.0.0").unwrap_err().contains("not a zip"));
    }
}
