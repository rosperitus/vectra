//! Server-rendered admin UI: repositories, tokens and maintenance.
//!
//! Pages are plain HTML forms; no JavaScript build step is required. When
//! authentication is enabled, an admin token is exchanged for an HttpOnly,
//! SameSite=Strict cookie scoped to `/admin`. Bearer headers still work for
//! scripts. Mutating forms are protected from CSRF by the SameSite cookie and,
//! also in open mode, by rejecting browser requests that are not same-origin.

use axum::{
    extract::{Form, Path, Query, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::Next,
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Router,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;

use crate::{api, auth, state::AppState};

pub(crate) const ADMIN_COOKIE: &str = "vectra_admin";
const SESSION_SECONDS: u64 = 12 * 60 * 60;
const PAGE_SIZE: u32 = 50;

pub fn router(state: &AppState) -> Router<AppState> {
    let protected = Router::new()
        .route("/admin", get(dashboard_page))
        .route(
            "/admin/repositories",
            get(repositories_page).post(create_repository_form),
        )
        .route("/admin/repositories/{id}", get(repository_page))
        .route("/admin/repositories/{id}/delete", post(delete_repository_form))
        .route("/admin/repositories/{id}/members", post(update_group_members_form))
        .route("/admin/repositories/{id}/config", post(update_config_form))
        .route("/admin/tokens", get(tokens_page).post(create_token_form))
        .route("/admin/tokens/{id}/delete", post(delete_token_form))
        .route("/admin/tokens/{id}/rotate", post(rotate_token_form))
        .route("/admin/maintenance", get(maintenance_page))
        .route("/admin/maintenance/{action}", post(maintenance_action))
        .route("/admin/logout", post(logout))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_admin_ui,
        ));
    Router::new()
        .route("/admin/login", get(login_page).post(login))
        .merge(protected)
        .layer(axum::middleware::from_fn(reject_cross_site))
}

/// Browsers label requests with `Sec-Fetch-Site`. Refusing unsafe methods that
/// come from another site, or another port or subdomain of this one, closes
/// form CSRF, including open mode where there is no SameSite cookie. Clients
/// that do not send the header (curl, scripts) are not browsers and pass.
async fn reject_cross_site(request: Request, next: Next) -> Response {
    let foreign = !request.method().is_safe()
        && request
            .headers()
            .get("sec-fetch-site")
            .is_some_and(|value| !matches!(value.as_bytes(), b"same-origin" | b"none"));
    if foreign {
        return (StatusCode::FORBIDDEN, "cross-site request rejected").into_response();
    }
    next.run(request).await
}

pub async fn dashboard(State(state): State<AppState>) -> Html<String> {
    Html(layout(
        &state,
        "Vectra",
        r#"<p class="muted">UNIVERSAL ARTIFACT INFRASTRUCTURE</p>
<h1>Vectra</h1><p>Fast. Reliable. Everywhere.</p>
<p class="muted">Service scaffold is running.</p>
<ul><li><a href="/admin">Admin UI</a></li><li><a href="/health">Health</a></li>
<li><a href="/ready">Readiness</a></li><li><a href="/metrics">Metrics</a></li>
<li>Management API: <code>/api/v1</code></li></ul>"#
            .to_owned(),
    ))
}

async fn require_admin_ui(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    let token = auth::token_from_headers(headers).or_else(|| cookie_token(headers));
    match auth::authorize_token(&state, token.as_deref(), None).await {
        Ok(auth::Principal::Admin) => next.run(request).await,
        Ok(auth::Principal::Repository { .. } | auth::Principal::Publisher { .. })
        | Err(auth::AuthError::Forbidden) => message_page(
            &state,
            "Forbidden",
            StatusCode::FORBIDDEN,
            REPOSITORY_TOKEN_REJECTED,
        ),
        // A rejected credential answers 401, so the failed-auth limiter sees it.
        Err(auth::AuthError::Unauthorized) if token.is_some() => html_response(
            StatusCode::UNAUTHORIZED,
            layout(&state, "Sign in", login_form(Some("Session expired or token revoked. Sign in again."))),
            &[clear_session_cookie()],
        ),
        Err(auth::AuthError::Unauthorized) => redirect("/admin/login", &[]),
        Err(auth::AuthError::Internal) => auth_failure_page(&state),
    }
}

const REPOSITORY_TOKEN_REJECTED: &str = "Repository-scoped tokens cannot open the admin UI.";

fn auth_failure_page(state: &AppState) -> Response {
    message_page(
        state,
        "Error",
        StatusCode::INTERNAL_SERVER_ERROR,
        "Authentication lookup failed.",
    )
}

async fn login_page(State(state): State<AppState>) -> Response {
    if !auth::enabled(&state) {
        return redirect("/admin", &[]);
    }
    html_response(
        StatusCode::OK,
        layout(&state, "Sign in", login_form(None)),
        &[],
    )
}

#[derive(Deserialize)]
struct LoginForm {
    token: String,
}

async fn login(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<LoginForm>,
) -> Response {
    if !auth::enabled(&state) {
        return redirect("/admin", &[]);
    }
    let token = form.token.trim();
    let (status, message) = match auth::authorize_token(&state, Some(token), None).await {
        Ok(auth::Principal::Admin) => {
            return redirect(
                "/admin",
                &[session_cookie(token, request_is_secure(&state, &headers))],
            );
        }
        // A repository token is rejected as Forbidden when no repository is named.
        Ok(auth::Principal::Repository { .. } | auth::Principal::Publisher { .. })
        | Err(auth::AuthError::Forbidden) => {
            (StatusCode::FORBIDDEN, REPOSITORY_TOKEN_REJECTED)
        }
        Err(auth::AuthError::Unauthorized) => (StatusCode::UNAUTHORIZED, "Invalid admin token."),
        Err(auth::AuthError::Internal) => return auth_failure_page(&state),
    };
    html_response(status, layout(&state, "Sign in", login_form(Some(message))), &[])
}

async fn logout() -> Response {
    redirect("/admin/login", &[clear_session_cookie()])
}

fn clear_session_cookie() -> String {
    format!("{ADMIN_COOKIE}=; HttpOnly; SameSite=Strict; Path=/admin; Max-Age=0")
}

async fn dashboard_page(State(state): State<AppState>) -> Response {
    let counts = sqlx::query_as::<_, (i64, i64, i64, i64, i64)>(
        "SELECT (SELECT count(*) FROM repositories), (SELECT count(*) FROM auth_tokens), \
         (SELECT count(*) FROM blobs), (SELECT count(*) FROM npm_tarball_cache), \
         (SELECT count(*) FROM npm_package_cache)",
    )
    .fetch_one(&state.db)
    .await;
    let (repositories, tokens, blobs, tarballs, metadata) = match counts {
        Ok(counts) => counts,
        Err(error) => return database_page(&state, "Dashboard", error),
    };
    let auth_state = if auth::enabled(&state) {
        "enabled"
    } else {
        "disabled (open mode)"
    };
    let body = format!(
        r#"<div class="cards">
<div class="card"><strong>{repositories}</strong><span>repositories</span></div>
<div class="card"><strong>{tokens}</strong><span>API tokens</span></div>
<div class="card"><strong>{blobs}</strong><span>blobs</span></div>
<div class="card"><strong>{tarballs}</strong><span>cached tarballs</span></div>
<div class="card"><strong>{metadata}</strong><span>metadata variants</span></div>
</div>
<p class="muted">Authentication is {auth_state}. Storage: <code>{}</code></p>
<ul><li><a href="/admin/repositories">Manage repositories</a></li>
<li><a href="/admin/tokens">Manage API tokens</a></li>
<li><a href="/admin/maintenance">Maintenance and integrity</a></li></ul>"#,
        escape(&state.config.storage_path)
    );
    html_response(StatusCode::OK, layout(&state, "Dashboard", body), &[])
}

async fn repositories_page(
    State(state): State<AppState>,
    Query(query): Query<api::ListQuery>,
) -> Response {
    render_repositories(&state, StatusCode::OK, None, &query.q, query.offset).await
}

#[derive(Deserialize)]
struct RepositoryForm {
    name: String,
    format: String,
    kind: String,
    #[serde(default)]
    upstream: String,
    #[serde(default)]
    members: String,
}

async fn create_repository_form(
    State(state): State<AppState>,
    Form(form): Form<RepositoryForm>,
) -> Response {
    let upstream = form.upstream.trim();
    let config = if form.kind == "group" {
        match resolve_members(&state, &form.format, &form.members, None).await {
            Ok(members) => json!({ "members": members }),
            Err(message) => {
                return render_repositories(&state, StatusCode::UNPROCESSABLE_ENTITY, Some(("error", message)), "", 0)
                    .await;
            }
        }
    } else if upstream.is_empty() {
        json!({})
    } else {
        json!({"upstream": {"url": upstream}})
    };
    let input = api::CreateRepository {
        name: form.name,
        format: form.format,
        kind: form.kind,
        config,
    };
    match api::insert_repository(&state, input).await {
        Ok(_) => redirect("/admin/repositories", &[]),
        Err(error) => {
            render_repositories(&state, error.status, Some(("error", error.message)), "", 0).await
        }
    }
}

#[derive(Deserialize)]
struct MembersForm {
    #[serde(default)]
    members: String,
}

async fn update_group_members_form(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<MembersForm>,
) -> Response {
    let repository = sqlx::query_as::<_, (String, String, String)>(
        "SELECT format, kind, config FROM repositories WHERE id = $1",
    )
    .bind(&id)
    .fetch_optional(&state.db)
    .await;
    let (format, kind, config) = match repository {
        Ok(Some(row)) => row,
        Ok(None) => {
            return render_repositories(&state, StatusCode::NOT_FOUND, Some(("error", "repository not found".to_owned())), "", 0)
                .await;
        }
        Err(error) => {
            tracing::error!(%error, "failed to load repository");
            return render_repositories(
                &state,
                StatusCode::INTERNAL_SERVER_ERROR,
                Some(("error", "database operation failed".to_owned())),
                "",
                0,
            )
            .await;
        }
    };
    if kind != "group" {
        return render_repositories(
            &state,
            StatusCode::UNPROCESSABLE_ENTITY,
            Some(("error", "only groups have a member list".to_owned())),
            "",
            0,
        )
        .await;
    }
    let members = match resolve_members(&state, &format, &form.members, Some(&id)).await {
        Ok(members) => members,
        Err(message) => {
            return render_repositories(&state, StatusCode::UNPROCESSABLE_ENTITY, Some(("error", message)), "", 0)
                .await;
        }
    };
    // Only the member list changes; the rest of the group's config is kept.
    let mut config: serde_json::Value = serde_json::from_str(&config)
        .ok()
        .filter(serde_json::Value::is_object)
        .unwrap_or_else(|| json!({}));
    config["members"] = json!(members);
    match api::set_config(&state, &id, config).await {
        Ok(()) => redirect("/admin/repositories", &[]),
        Err(error) => {
            render_repositories(&state, error.status, Some(("error", error.message)), "", 0).await
        }
    }
}

/// Resolves comma- or space-separated repository names or ids of `format` to
/// ids, keeping the requested order and dropping duplicates. `exclude` keeps a
/// group out of its own member list.
async fn resolve_members(
    state: &AppState,
    format: &str,
    input: &str,
    exclude: Option<&str>,
) -> Result<Vec<String>, String> {
    let mut ids = Vec::new();
    for token in input.split(|c: char| c == ',' || c.is_whitespace()).filter(|token| !token.is_empty()) {
        let resolved = sqlx::query_scalar::<_, String>(
            "SELECT id FROM repositories WHERE (id = $1 OR name = $2) AND format = $3",
        )
        .bind(token)
        .bind(token)
        .bind(format)
        .fetch_optional(&state.db)
        .await
        .map_err(|error| {
            tracing::error!(%error, "failed to resolve group member");
            "database operation failed".to_owned()
        })?;
        let Some(id) = resolved else {
            return Err(format!("no {format} repository named '{token}'"));
        };
        if Some(id.as_str()) == exclude {
            return Err("a group cannot contain itself".to_owned());
        }
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    if ids.is_empty() {
        return Err("list at least one member repository".to_owned());
    }
    Ok(ids)
}

async fn delete_repository_form(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    match api::remove_repository(&state, &id).await {
        Ok(()) => redirect("/admin/repositories", &[]),
        Err(error) => {
            render_repositories(&state, error.status, Some(("error", error.message)), "", 0).await
        }
    }
}

async fn render_repositories(
    state: &AppState,
    status: StatusCode,
    notice: Option<(&'static str, String)>,
    q: &str,
    offset: u32,
) -> Response {
    let repositories = match api::load_repositories(state, &page_query(q, offset)).await {
        Ok(repositories) => repositories,
        Err(error) => return message_page(state, "Repositories", error.status, &error.message),
    };
    let controls = list_controls("/admin/repositories", q, offset, &repositories);
    // Member ids are shown as repository names; one query covers the page.
    let names: HashMap<String, String> = sqlx::query_as::<_, (String, String)>("SELECT id, name FROM repositories")
        .fetch_all(&state.db)
        .await
        .unwrap_or_default()
        .into_iter()
        .collect();
    let mut rows = String::new();
    for repository in &repositories.items {
        let id = escape(&repository.id);
        let members = if repository.kind == "group" {
            let listed = repository.config["members"]
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.as_str())
                        .map(|member| names.get(member).map_or(member, String::as_str))
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            format!(
                r#"<form method="post" action="/admin/repositories/{id}/members" class="inline">
<input name="members" value="{}" size="36" required><button>Save</button></form>"#,
                escape(&listed)
            )
        } else {
            let config = &repository.config;
            let mut flags = Vec::new();
            if config["exclude"].as_array().is_some_and(|items| !items.is_empty()) {
                flags.push("exclude".to_owned());
            }
            if config["upstream"]["auth"].is_object() {
                flags.push("auth".to_owned());
            }
            if let Some(days) = config["min_release_age_days"].as_u64() {
                flags.push(format!("min age {days}d"));
            }
            let flags = flags
                .iter()
                .map(|flag| format!(r#" <span class="tag">{}</span>"#, escape(flag)))
                .collect::<String>();
            format!("{}{flags}", upstream_of(repository).map(|url| escape(&url)).unwrap_or_default())
        };
        rows.push_str(&format!(
            r#"<tr><td><strong><a href="/admin/repositories/{id}">{}</a></strong></td><td>{}</td><td>{}</td><td>{}</td><td class="muted">{}</td>
<td><form method="post" action="/admin/repositories/{id}/delete" class="inline"
onsubmit="return confirm('Delete repository {}?')"><button class="danger">Delete</button></form></td></tr>"#,
            escape(&repository.name),
            escape(&repository.format),
            escape(&repository.kind),
            members,
            escape(&repository.created_at),
            escape(&repository.name),
        ));
    }
    if rows.is_empty() {
        rows.push_str("<tr><td colspan=\"6\" class=\"muted\">No repositories found.</td></tr>");
    }
    let body = format!(
        r#"{}{controls}<table><thead><tr><th>Name</th><th>Format</th><th>Kind</th><th>Members / upstream</th><th>Created</th><th></th></tr></thead>
<tbody>{rows}</tbody></table>
<h2>Create repository</h2>
<form method="post" action="/admin/repositories" class="grid">
<input name="name" placeholder="name" maxlength="128" required>
<select name="format"><option>npm</option><option>pypi</option><option>go</option><option>cargo</option></select>
<select name="kind"><option>proxy</option><option>hosted</option><option>group</option></select>
<input name="upstream" placeholder="https://registry.npmjs.org (optional)">
<input name="members" placeholder="member names or ids, in order (group only)">
<button>Create</button></form>"#,
        notice_html(notice)
    );
    html_response(status, layout(state, "Repositories", body), &[])
}

async fn repository_page(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Query(query): Query<api::ListQuery>,
) -> Response {
    render_repository(&state, &headers, &id, &query, StatusCode::OK, None, None).await
}

#[derive(Deserialize)]
struct ConfigForm {
    config: String,
}

async fn update_config_form(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Form(form): Form<ConfigForm>,
) -> Response {
    let query = api::ListQuery::default();
    let error = match serde_json::from_str::<serde_json::Value>(&form.config) {
        Ok(config) => match api::set_config(&state, &id, config).await {
            Ok(()) => {
                return with_cookies(
                    (StatusCode::SEE_OTHER, [(header::LOCATION, format!("/admin/repositories/{id}"))])
                        .into_response(),
                    &[],
                );
            }
            Err(error) => (error.status, error.message),
        },
        Err(error) => (StatusCode::UNPROCESSABLE_ENTITY, format!("config is not valid JSON: {error}")),
    };
    // The rejected text stays in the editor so a typo costs one fix, not a retype.
    render_repository(&state, &headers, &id, &query, error.0, Some(("error", error.1)), Some(&form.config)).await
}

async fn render_repository(
    state: &AppState,
    headers: &HeaderMap,
    id: &str,
    query: &api::ListQuery,
    status: StatusCode,
    notice: Option<(&'static str, String)>,
    draft: Option<&str>,
) -> Response {
    let repository = match api::load_repository(state, id).await {
        Ok(Some(repository)) => repository,
        Ok(None) => return message_page(state, "Repository", StatusCode::NOT_FOUND, "repository not found"),
        Err(error) => return message_page(state, "Repository", error.status, &error.message),
    };

    let page = page_query(&query.q, query.offset);
    let content = match repository_content(state, &repository, &page).await {
        Ok(content) => content,
        Err(error) => return database_page(state, &repository.name, error),
    };

    let mut body = notice_html(notice);
    body.push_str(&format!(
        r#"<p class="muted"><a href="/admin/repositories">← Back to repositories</a></p>
<div class="cards">
<div class="card"><strong>{}</strong><span>format</span></div>
<div class="card"><strong>{}</strong><span>kind</span></div>
<div class="card"><strong>{}</strong><span>items</span></div>
</div>
<p class="muted">ID: <code>{}</code> · created {}{}</p>"#,
        escape(&repository.format),
        escape(&repository.kind),
        content.total,
        escape(&repository.id),
        escape(&repository.created_at),
        upstream_of(&repository)
            .map(|url| format!(" · upstream <code>{}</code>", escape(&url)))
            .unwrap_or_default(),
    ));

    let base = crate::data_plane::request_base(state, headers);
    body.push_str(&format!(
        r#"<h2>Client setup</h2><pre>{}</pre>"#,
        escape(&client_setup(&repository, &base, auth::enabled(state)))
    ));

    if repository.kind == "group" {
        let names = name_map(state).await;
        let listed = repository
            .config
            .get("members")
            .and_then(|v| v.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str())
                    .map(|member| names.get(member).map_or(member, String::as_str))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        body.push_str(&format!(
            r#"<form method="post" action="/admin/repositories/{}/members" class="search">
<input name="members" value="{}" placeholder="member names or ids, in order" aria-label="members" required>
<button>Save members</button></form>"#,
            escape(&repository.id),
            escape(&listed)
        ));
    }

    body.push_str(&format!("<h2>{}</h2>", escape(content.title)));
    body.push_str(&list_controls(
        &format!("/admin/repositories/{}", repository.id),
        &query.q,
        query.offset,
        &content.page,
    ));
    body.push_str(&content.table);

    let config = draft.map(str::to_owned).unwrap_or_else(|| {
        serde_json::to_string_pretty(&repository.config).unwrap_or_default()
    });
    body.push_str(&format!(
        r#"<h2>Configuration</h2>
<form method="post" action="/admin/repositories/{}/config">
<textarea name="config" rows="{}" spellcheck="false" aria-label="configuration JSON">{}</textarea>
<p><button>Save configuration</button></p></form>
<p class="muted">The JSON body of <code>config</code> in the API, checked the same way. The README lists every key:
<code>upstream</code>, <code>exclude</code>, <code>upstream.auth</code>, <code>min_release_age_days</code>, <code>cache</code> and the rest.</p>"#,
        escape(&repository.id),
        config.lines().count().clamp(4, 30),
        escape(&config),
    ));

    html_response(status, layout(state, &repository.name, body), &[])
}

/// The upstream a proxy actually fetches from, its default included.
fn upstream_of(repository: &api::RepositoryResponse) -> Option<String> {
    if repository.kind != "proxy" {
        return None;
    }
    let configured = repository.config["upstream"]["url"]
        .as_str()
        .or_else(|| repository.config["upstream_url"].as_str());
    let default = match repository.format.as_str() {
        "npm" => "https://registry.npmjs.org",
        "pypi" => "https://pypi.org/simple/",
        "go" => "https://proxy.golang.org/",
        "cargo" => "https://index.crates.io/",
        _ => return configured.map(str::to_owned),
    };
    Some(configured.unwrap_or(default).to_owned())
}

/// Ready-to-paste client configuration for one repository, as in the README.
fn client_setup(repository: &api::RepositoryResponse, base: &str, auth: bool) -> String {
    let name = &repository.name;
    let host = base.split_once("://").map_or(base, |(_, host)| host);
    let scheme = base.split_once("://").map_or("http", |(scheme, _)| scheme);
    let hosted = repository.kind == "hosted";
    match repository.format.as_str() {
        "npm" => {
            let mut out = format!("# .npmrc\nregistry={base}/npm/{name}/\n");
            if auth {
                out.push_str(&format!("//{host}/npm/{name}/:_authToken=vct_...\n"));
            }
            if hosted {
                out.push_str("\n# publish (needs a publish or admin token)\nnpm publish\n");
            }
            out
        }
        "pypi" => {
            let index = if auth {
                format!("{scheme}://__token__:vct_...@{host}/pypi/{name}/simple/")
            } else {
                format!("{base}/pypi/{name}/simple/")
            };
            let mut out = format!("pip install --index-url {index} <package>\nuv pip install --index-url {index} <package>\n");
            if hosted {
                out.push_str(&format!(
                    "\n# publish\ntwine upload --repository-url {base}/pypi/{name}/ -u __token__ -p vct_... dist/*\n"
                ));
            }
            out
        }
        "go" => {
            let proxy = if auth {
                format!("{scheme}://x:vct_...@{host}/go/{name}/")
            } else {
                format!("{base}/go/{name}/")
            };
            let mut out = format!("GOPROXY={proxy} go build ./...\n");
            if auth && scheme == "http" {
                out.push_str("# go refuses credentials over http: serve Vectra over https (VECTRA_PUBLIC_URL)\n");
            }
            out
        }
        "cargo" => {
            let index = format!("sparse+{base}/cargo/{name}/index/");
            let mut out = String::from("# ~/.cargo/config.toml\n");
            if auth {
                out.push_str("[registry]\nglobal-credential-providers = [\"cargo:token\"]\n\n");
            }
            if hosted || auth {
                // A token needs a [registries] entry; crates.io can be replaced by one.
                if !hosted {
                    out.push_str(&format!("[source.crates-io]\nreplace-with = \"{name}\"\n\n"));
                }
                out.push_str(&format!("[registries.{name}]\nindex = \"{index}\"\n"));
            } else {
                out.push_str(&format!(
                    "[source.crates-io]\nreplace-with = \"{name}\"\n\n[source.{name}]\nregistry = \"{index}\"\n"
                ));
            }
            let variable = name.to_uppercase().replace('-', "_");
            if auth {
                out.push_str(&format!("\nCARGO_REGISTRIES_{variable}_TOKEN=\"Bearer vct_...\" cargo fetch\n"));
            }
            if hosted {
                out.push_str(&format!("\ncargo publish --registry {name}\n"));
            }
            out
        }
        _ => String::new(),
    }
}

#[derive(Serialize)]
struct ContentRow {
    cols: Vec<String>,
}

struct RepoContent {
    title: &'static str,
    total: i64,
    page: api::Page<ContentRow>,
    table: String,
}

async fn repository_content(
    state: &AppState,
    repository: &api::RepositoryResponse,
    page: &api::ListQuery,
) -> Result<RepoContent, sqlx::Error> {
    let pattern = page.pattern();
    let (title, headers, total, items): (&str, &[&str], i64, Vec<ContentRow>) =
        match (repository.format.as_str(), repository.kind.as_str()) {
            ("pypi", "hosted") => {
                let total: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pypi_hosted_files WHERE repository_id = $1 AND (lower(project) LIKE lower($2) ESCAPE '\\' OR lower(filename) LIKE lower($3) ESCAPE '\\' OR lower(version) LIKE lower($4) ESCAPE '\\')",
                )
                .bind(&repository.id)
                .bind(&pattern)
                .bind(&pattern)
                .bind(&pattern)
                .fetch_one(&state.db)
                .await?;
                let rows = sqlx::query_as::<_, (String, String, String, String, String)>(
                    "SELECT project, version, filename, substr(digest, 1, 16), uploaded_at FROM pypi_hosted_files \
                     WHERE repository_id = $1 AND (lower(project) LIKE lower($2) ESCAPE '\\' OR lower(filename) LIKE lower($3) ESCAPE '\\' OR lower(version) LIKE lower($4) ESCAPE '\\') \
                     ORDER BY uploaded_at DESC, filename LIMIT $5 OFFSET $6",
                )
                .bind(&repository.id)
                .bind(&pattern)
                .bind(&pattern)
                .bind(&pattern)
                .bind(page.sql_limit())
                .bind(i64::from(page.offset))
                .fetch_all(&state.db)
                .await?;
                (
                    "Hosted files",
                    &["Project", "Version", "Filename", "Digest", "Uploaded"][..],
                    total,
                    rows.into_iter()
                        .map(|(p, v, f, d, t)| ContentRow { cols: vec![p, v, f, d, t] })
                        .collect(),
                )
            }
            ("cargo", "hosted") => {
                let total: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM cargo_hosted_versions WHERE repository_id = $1 AND (lower(name) LIKE lower($2) ESCAPE '\\' OR lower(version) LIKE lower($3) ESCAPE '\\')",
                )
                .bind(&repository.id)
                .bind(&pattern)
                .bind(&pattern)
                .fetch_one(&state.db)
                .await?;
                let rows = sqlx::query_as::<_, (String, String, i64, String, String)>(
                    "SELECT name, version, yanked, substr(digest, 1, 16), published_at FROM cargo_hosted_versions \
                     WHERE repository_id = $1 AND (lower(name) LIKE lower($2) ESCAPE '\\' OR lower(version) LIKE lower($3) ESCAPE '\\') \
                     ORDER BY published_at DESC, name, version LIMIT $4 OFFSET $5",
                )
                .bind(&repository.id)
                .bind(&pattern)
                .bind(&pattern)
                .bind(page.sql_limit())
                .bind(i64::from(page.offset))
                .fetch_all(&state.db)
                .await?;
                (
                    "Published versions",
                    &["Crate", "Version", "Yanked", "Digest", "Published"][..],
                    total,
                    rows.into_iter()
                        .map(|(n, v, y, d, t)| ContentRow {
                            cols: vec![n, v, if y != 0 { "yes".into() } else { "no".into() }, d, t],
                        })
                        .collect(),
                )
            }
            ("npm", "hosted") => {
                let total: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM npm_hosted_versions WHERE repository_id = $1 AND (lower(package_name) LIKE lower($2) ESCAPE '\\' OR lower(version) LIKE lower($3) ESCAPE '\\')",
                )
                .bind(&repository.id)
                .bind(&pattern)
                .bind(&pattern)
                .fetch_one(&state.db)
                .await?;
                let rows = sqlx::query_as::<_, (String, String, String, String)>(
                    "SELECT package_name, version, substr(digest, 1, 16), published_at FROM npm_hosted_versions \
                     WHERE repository_id = $1 AND (lower(package_name) LIKE lower($2) ESCAPE '\\' OR lower(version) LIKE lower($3) ESCAPE '\\') \
                     ORDER BY published_at DESC, package_name, version LIMIT $4 OFFSET $5",
                )
                .bind(&repository.id)
                .bind(&pattern)
                .bind(&pattern)
                .bind(page.sql_limit())
                .bind(i64::from(page.offset))
                .fetch_all(&state.db)
                .await?;
                (
                    "Published versions",
                    &["Package", "Version", "Digest", "Published"][..],
                    total,
                    rows.into_iter().map(|(p, v, d, t)| ContentRow { cols: vec![p, v, d, t] }).collect(),
                )
            }
            ("pypi", "proxy") => {
                let total: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pypi_file_cache WHERE repository_id = $1 AND (lower(project) LIKE lower($2) ESCAPE '\\' OR lower(filename) LIKE lower($3) ESCAPE '\\')",
                )
                .bind(&repository.id)
                .bind(&pattern)
                .bind(&pattern)
                .fetch_one(&state.db)
                .await?;
                let rows = sqlx::query_as::<_, (String, String, String)>(
                    "SELECT project, filename, substr(digest, 1, 16) FROM pypi_file_cache \
                     WHERE repository_id = $1 AND (lower(project) LIKE lower($2) ESCAPE '\\' OR lower(filename) LIKE lower($3) ESCAPE '\\') \
                     ORDER BY project, filename LIMIT $4 OFFSET $5",
                )
                .bind(&repository.id)
                .bind(&pattern)
                .bind(&pattern)
                .bind(page.sql_limit())
                .bind(i64::from(page.offset))
                .fetch_all(&state.db)
                .await?;
                (
                    "Cached files",
                    &["Project", "Filename", "Digest"][..],
                    total,
                    rows.into_iter().map(|(p, f, d)| ContentRow { cols: vec![p, f, d] }).collect(),
                )
            }
            ("cargo", "proxy") => {
                let total: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM cargo_crate_cache WHERE repository_id = $1 AND (lower(name) LIKE lower($2) ESCAPE '\\' OR lower(version) LIKE lower($3) ESCAPE '\\')",
                )
                .bind(&repository.id)
                .bind(&pattern)
                .bind(&pattern)
                .fetch_one(&state.db)
                .await?;
                let rows = sqlx::query_as::<_, (String, String, String)>(
                    "SELECT name, version, substr(digest, 1, 16) FROM cargo_crate_cache \
                     WHERE repository_id = $1 AND (lower(name) LIKE lower($2) ESCAPE '\\' OR lower(version) LIKE lower($3) ESCAPE '\\') \
                     ORDER BY name, version LIMIT $4 OFFSET $5",
                )
                .bind(&repository.id)
                .bind(&pattern)
                .bind(&pattern)
                .bind(page.sql_limit())
                .bind(i64::from(page.offset))
                .fetch_all(&state.db)
                .await?;
                (
                    "Cached crates",
                    &["Crate", "Version", "Digest"][..],
                    total,
                    rows.into_iter().map(|(n, v, d)| ContentRow { cols: vec![n, v, d] }).collect(),
                )
            }
            ("npm", "proxy") => {
                let total: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM npm_tarball_cache WHERE repository_id = $1 AND (lower(package_name) LIKE lower($2) ESCAPE '\\' OR lower(filename) LIKE lower($3) ESCAPE '\\')",
                )
                .bind(&repository.id)
                .bind(&pattern)
                .bind(&pattern)
                .fetch_one(&state.db)
                .await?;
                let rows = sqlx::query_as::<_, (String, String, String)>(
                    "SELECT package_name, filename, substr(digest, 1, 16) FROM npm_tarball_cache \
                     WHERE repository_id = $1 AND (lower(package_name) LIKE lower($2) ESCAPE '\\' OR lower(filename) LIKE lower($3) ESCAPE '\\') \
                     ORDER BY package_name, filename LIMIT $4 OFFSET $5",
                )
                .bind(&repository.id)
                .bind(&pattern)
                .bind(&pattern)
                .bind(page.sql_limit())
                .bind(i64::from(page.offset))
                .fetch_all(&state.db)
                .await?;
                (
                    "Cached tarballs",
                    &["Package", "Filename", "Digest"][..],
                    total,
                    rows.into_iter().map(|(p, f, d)| ContentRow { cols: vec![p, f, d] }).collect(),
                )
            }
            ("go", "hosted") => {
                let filter = "repository_id = $1 AND (lower(module) LIKE lower($2) ESCAPE '\\' OR lower(version) LIKE lower($3) ESCAPE '\\')";
                let total: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM go_hosted_versions WHERE {filter}"))
                    .bind(&repository.id)
                    .bind(&pattern)
                    .bind(&pattern)
                    .fetch_one(&state.db)
                    .await?;
                let rows = sqlx::query_as::<_, (String, String, String, String)>(&format!(
                    "SELECT module, version, substr(digest, 1, 16), published_at FROM go_hosted_versions \
                     WHERE {filter} ORDER BY published_at DESC, module, version LIMIT $4 OFFSET $5"
                ))
                .bind(&repository.id)
                .bind(&pattern)
                .bind(&pattern)
                .bind(page.sql_limit())
                .bind(i64::from(page.offset))
                .fetch_all(&state.db)
                .await?;
                (
                    "Uploaded versions",
                    &["Module", "Version", "Digest", "Uploaded"][..],
                    total,
                    rows.into_iter().map(|(m, v, d, t)| ContentRow { cols: vec![m, v, d, t] }).collect(),
                )
            }
            ("go", "proxy") => {
                let total: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM go_file_cache WHERE repository_id = $1 AND lower(path) LIKE lower($2) ESCAPE '\\'",
                )
                .bind(&repository.id)
                .bind(&pattern)
                .fetch_one(&state.db)
                .await?;
                let rows = sqlx::query_as::<_, (String, String)>(
                    "SELECT path, substr(digest, 1, 16) FROM go_file_cache \
                     WHERE repository_id = $1 AND lower(path) LIKE lower($2) ESCAPE '\\' ORDER BY path LIMIT $3 OFFSET $4",
                )
                .bind(&repository.id)
                .bind(&pattern)
                .bind(page.sql_limit())
                .bind(i64::from(page.offset))
                .fetch_all(&state.db)
                .await?;
                (
                    "Cached module files",
                    &["Path", "Digest"][..],
                    total,
                    rows.into_iter().map(|(p, d)| ContentRow { cols: vec![p, d] }).collect(),
                )
            }
            (_, "group") => (
                "Members",
                &["Note"][..],
                1,
                vec![ContentRow {
                    cols: vec![
                        "A group has no stored packages of its own; open its members to see their contents."
                            .into(),
                    ],
                }],
            ),
            _ => (
                "Contents",
                &["Note"][..],
                1,
                vec![ContentRow {
                    cols: vec!["This repository kind does not list packages yet.".into()],
                }],
            ),
        };

    let mut table = String::from("<table><thead><tr>");
    for header in headers {
        table.push_str(&format!("<th>{}</th>", escape(header)));
    }
    table.push_str("</tr></thead><tbody>");
    if items.is_empty() {
        table.push_str(&format!(
            r#"<tr><td colspan="{}" class="muted">Nothing here yet.</td></tr>"#,
            headers.len()
        ));
    } else {
        for row in &items {
            table.push_str("<tr>");
            for col in &row.cols {
                table.push_str(&format!("<td>{}</td>", escape(col)));
            }
            table.push_str("</tr>");
        }
    }
    table.push_str("</tbody></table>");

    let content_page = api::Page { items, total };
    Ok(RepoContent { title, total, page: content_page, table })
}

async fn name_map(state: &AppState) -> HashMap<String, String> {
    sqlx::query_as::<_, (String, String)>("SELECT id, name FROM repositories")
        .fetch_all(&state.db)
        .await
        .unwrap_or_default()
        .into_iter()
        .collect()
}


async fn tokens_page(
    State(state): State<AppState>,
    Query(query): Query<api::ListQuery>,
) -> Response {
    render_tokens(&state, StatusCode::OK, None, None, &[], &query.q, query.offset).await
}

#[derive(Deserialize)]
struct TokenForm {
    name: String,
    scope: String,
    #[serde(default)]
    repository_id: String,
    #[serde(default)]
    expires_at: String,
}

async fn create_token_form(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<TokenForm>,
) -> Response {
    let was_open = !auth::enabled(&state);
    let repository_id = Some(form.repository_id.trim().to_owned())
        .filter(|value| !value.is_empty());
    let input = api::CreateToken {
        name: form.name,
        scope: form.scope,
        repository_id,
        expires_at: Some(form.expires_at).filter(|v| !v.trim().is_empty()),
    };
    match api::insert_token(&state, input).await {
        Ok(created) => {
            let mut cookies = Vec::new();
            if created.details.scope == "admin" {
                cookies.push(session_cookie(
                    &created.token,
                    request_is_secure(&state, &headers),
                ));
            }
            let notice = if was_open && created.details.scope != "admin" {
                Some((
                    "warn",
                    "Authentication is now enabled. Sign in with an admin token to continue."
                        .to_owned(),
                ))
            } else {
                None
            };
            render_tokens(
                &state,
                StatusCode::OK,
                notice,
                Some((&created.details.name, &created.token)),
                &cookies,
                "",
                0,
            )
            .await
        }
        Err(error) => {
            render_tokens(&state, error.status, Some(("error", error.message)), None, &[], "", 0).await
        }
    }
}

async fn delete_token_form(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match api::remove_token(&state, &id).await {
        Ok(()) => redirect("/admin/tokens", &[]),
        Err(error) => {
            render_tokens(&state, error.status, Some(("error", error.message)), None, &[], "", 0).await
        }
    }
}

async fn rotate_token_form(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match api::rotate_token_inner(&state, &id).await {
        Ok(rotated) => {
            render_tokens(
                &state,
                StatusCode::OK,
                Some(("ok", "Token rotated. Copy the new value now.".to_owned())),
                Some((&rotated.details.name, &rotated.token)),
                &[],
                "",
                0,
            )
            .await
        }
        Err(error) => {
            render_tokens(&state, error.status, Some(("error", error.message)), None, &[], "", 0).await
        }
    }
}

async fn render_tokens(
    state: &AppState,
    status: StatusCode,
    notice: Option<(&'static str, String)>,
    created: Option<(&str, &str)>,
    cookies: &[String],
    q: &str,
    offset: u32,
) -> Response {
    // Every repository is loaded: the names column and the scope picker need them.
    let all = api::ListQuery::default();
    let page = page_query(q, offset);
    let (tokens, repositories) = match tokio::try_join!(
        api::load_tokens(state, &page),
        api::load_repositories(state, &all)
    ) {
        Ok(loaded) => loaded,
        Err(error) => return message_page(state, "API tokens", error.status, &error.message),
    };
    let repositories = repositories.items;
    let controls = list_controls("/admin/tokens", q, offset, &tokens);
    let names: HashMap<&str, &str> = repositories
        .iter()
        .map(|repository| (repository.id.as_str(), repository.name.as_str()))
        .collect();

    let mut rows = String::new();
    for token in &tokens.items {
        let id = escape(&token.id);
        let expires = token.expires_at.as_deref().unwrap_or("—");
        let last_used = token.last_used_at.as_deref().unwrap_or("—");
        rows.push_str(&format!(
            r#"<tr><td><strong>{}</strong></td><td>{}</td><td>{}</td><td class="muted">{}</td><td class="muted">{}</td><td class="muted">{}</td>
<td><form method="post" action="/admin/tokens/{id}/rotate" class="inline"
onsubmit="return confirm('Rotate token {}? The old value will stop working.')"><button>Rotate</button></form>
<form method="post" action="/admin/tokens/{id}/delete" class="inline"
onsubmit="return confirm('Delete token {}?')"><button class="danger">Delete</button></form></td></tr>"#,
            escape(&token.name),
            escape(&token.scope),
            escape(
                token
                    .repository_id
                    .as_deref()
                    .and_then(|id| names.get(id).copied())
                    .unwrap_or("—")
            ),
            escape(&token.created_at),
            escape(expires),
            escape(last_used),
            escape(&token.name),
            escape(&token.name),
        ));
    }
    if rows.is_empty() {
        rows.push_str("<tr><td colspan=\"7\" class=\"muted\">No tokens found.</td></tr>");
    }

    let mut options = String::new();
    for repository in &repositories {
        options.push_str(&format!(
            r#"<option value="{}">{}</option>"#,
            escape(&repository.id),
            escape(&repository.name)
        ));
    }

    let created_html = created
        .map(|(name, token)| {
            format!(
                r#"<div class="note ok"><strong>Token “{}” created.</strong> Copy it now; it will not be shown again.
<pre class="token">{}</pre></div>"#,
                escape(name),
                escape(token)
            )
        })
        .unwrap_or_default();

    let body = format!(
        r#"{}{created_html}{controls}<table><thead><tr><th>Name</th><th>Scope</th><th>Repository</th><th>Created</th><th>Expires</th><th>Last used</th><th></th></tr></thead>
<tbody>{rows}</tbody></table>
<h2>Create token</h2>
<form method="post" action="/admin/tokens" class="grid">
<input name="name" placeholder="name" maxlength="128" required>
<select name="scope" aria-label="scope"><option>repository</option><option>publish</option><option>admin</option></select>
<select name="repository_id" aria-label="repository"><option value="">repository (not for admin)</option>{options}</select>
<input name="expires_at" placeholder="expires (YYYY-MM-DD or RFC3339 UTC, optional)">
<button>Create</button></form>
<p class="muted">Admin tokens manage the control plane and the admin UI. Repository tokens only read
the data plane of their repository; publish tokens also publish to it. Expired tokens are rejected. Last-used is batched and may lag.
With no <code>VECTRA_ADMIN_TOKEN</code> set, deleting every token locks the control plane until a token is stored again.</p>"#,
        notice_html(notice)
    );
    html_response(status, layout(state, "API tokens", body), cookies)
}

async fn maintenance_page(State(state): State<AppState>) -> Response {
    let counts = sqlx::query_as::<_, (i64, i64)>(
        "SELECT (SELECT count(*) FROM blobs), (SELECT count(*) FROM blob_references)",
    )
    .fetch_one(&state.db)
    .await;
    let (blobs, references) = match counts {
        Ok(counts) => counts,
        Err(error) => return database_page(&state, "Maintenance", error),
    };
    let hold = state
        .backup
        .remaining()
        .map(|left| {
            notice_html(Some((
                "warn",
                format!(
                    "Garbage collection is paused by a backup snapshot for another {} seconds. Copy the blob directory, then resume collection.",
                    left.as_secs()
                ),
            )))
        })
        .unwrap_or_default();
    let body = format!(
        r#"<p class="muted">{blobs} catalogued blobs, {references} logical references.</p>
{hold}
<div class="actions">
<form method="post" action="/admin/maintenance/backup"><button>Back up database</button></form>
<form method="post" action="/admin/maintenance/backup-release"><button class="ghost">Resume collection</button></form>
<form method="post" action="/admin/maintenance/evict"><button>Evict proxy cache</button></form>
<form method="post" action="/admin/maintenance/gc"><button>Run garbage collection</button></form>
<form method="post" action="/admin/maintenance/audit"><button>Run audit</button></form>
<form method="post" action="/admin/maintenance/repair"><button class="danger">Run repair</button></form>
</div>
<p class="muted">A backup writes a consistent SQLite copy into <code>{backup_path}</code> and pauses
collection for {hold_seconds} seconds so the blob directory can be copied without losing objects.
Resume collection as soon as the copy is done. <code>vectra backup &lt;directory&gt;</code> takes the
same snapshot from a shell. Eviction applies <code>VECTRA_CACHE_MAX_BYTES</code> and
<code>VECTRA_CACHE_MAX_IDLE_DAYS</code> to proxy caches (hosted packages are never evicted), then
collects garbage. Garbage collection removes unreferenced blobs after the grace period. Audit hashes
every catalogued object without changing anything. Repair fixes what is safe: repoints storage keys,
prunes unreferenced broken blobs and sweeps aged orphans. Results are shown as JSON and published to
<code>/metrics</code>.</p>"#,
        backup_path = escape(&state.config.backup_path),
        hold_seconds = state.config.backup_hold_seconds,
    );
    html_response(StatusCode::OK, layout(&state, "Maintenance", body), &[])
}

async fn maintenance_action(
    State(state): State<AppState>,
    Path(action): Path<String>,
) -> Response {
    fn pretty(report: &impl Serialize) -> String {
        serde_json::to_string_pretty(report).unwrap_or_else(|_| "{}".to_owned())
    }
    let result: Result<String, String> = match action.as_str() {
        "backup" => crate::backup::snapshot(&state, None, None)
            .await
            .map(|r| pretty(&r))
            .map_err(|error| error.to_string()),
        "backup-release" => {
            state.backup.release();
            crate::observability::record_collection_paused(false);
            Ok(pretty(&serde_json::json!({"collection_paused": false})))
        }
        "evict" => crate::maintenance::evict_and_collect(&state)
            .await
            .map(|r| pretty(&r))
            .map_err(|error| error.to_string()),
        "gc" => crate::maintenance::run_once(&state)
            .await
            .map(|r| pretty(&r))
            .map_err(|error| error.to_string()),
        "audit" => crate::maintenance::audit_once(&state)
            .await
            .map(|r| pretty(&r))
            .map_err(|error| error.to_string()),
        "repair" => crate::maintenance::repair_once(&state)
            .await
            .map(|r| pretty(&r))
            .map_err(|error| error.to_string()),
        _ => {
            return message_page(
                &state,
                "Maintenance",
                StatusCode::NOT_FOUND,
                "Unknown maintenance action.",
            );
        }
    };
    match result {
        Ok(pretty) => {
            let body = format!(
                r#"<p class="muted">Completed.</p><pre>{}</pre><p><a href="/admin/maintenance">Back to maintenance</a></p>"#,
                escape(&pretty)
            );
            html_response(
                StatusCode::OK,
                layout(&state, &format!("Maintenance: {action}"), body),
                &[],
            )
        }
        Err(error) => message_page(
            &state,
            "Maintenance",
            StatusCode::INTERNAL_SERVER_ERROR,
            &error,
        ),
    }
}

fn page_query(q: &str, offset: u32) -> api::ListQuery {
    api::ListQuery {
        q: q.to_owned(),
        limit: Some(PAGE_SIZE),
        offset,
    }
}

/// Search box, "1–50 of 120" and previous/next links for a paged list.
fn list_controls<T>(path: &str, q: &str, offset: u32, page: &api::Page<T>) -> String {
    let link = |offset: u32, label: &str| {
        format!(
            r#"<a href="{path}?q={}&amp;offset={offset}">{label}</a>"#,
            encode_uri_component(q)
        )
    };
    let shown = page.items.len() as i64;
    let range = if shown == 0 {
        String::new()
    } else {
        format!("{}–{} of {}", i64::from(offset) + 1, i64::from(offset) + shown, page.total)
    };
    let previous = if offset > 0 {
        link(offset.saturating_sub(PAGE_SIZE), "← Previous")
    } else {
        String::new()
    };
    let next = if i64::from(offset) + shown < page.total {
        link(offset.saturating_add(PAGE_SIZE), "Next →")
    } else {
        String::new()
    };
    format!(
        r#"<form method="get" action="{path}" class="search"><input type="search" name="q" value="{}" placeholder="Search by name" aria-label="Search by name"><button>Search</button></form>
<p class="pager muted">{range}{previous}{next}</p>"#,
        escape(q)
    )
}

fn login_form(error: Option<&str>) -> String {
    let notice = error
        .map(|message| notice_html(Some(("error", message.to_owned()))))
        .unwrap_or_default();
    format!(
        r#"{notice}<p class="muted">Sign in with an admin token (<code>VECTRA_ADMIN_TOKEN</code> or a stored admin-scope token).</p>
<form method="post" action="/admin/login" class="grid">
<input type="password" name="token" placeholder="admin token" autocomplete="current-password" required>
<button>Sign in</button></form>"#
    )
}

fn notice_html(notice: Option<(&'static str, String)>) -> String {
    notice
        .map(|(kind, message)| {
            format!(
                r#"<p class="note {kind}">{}</p>"#,
                escape(&message)
            )
        })
        .unwrap_or_default()
}

fn message_page(state: &AppState, title: &str, status: StatusCode, message: &str) -> Response {
    html_response(
        status,
        layout(
            state,
            title,
            format!(
                r#"<p class="note error">{}</p><p><a href="/admin">Back to dashboard</a></p>"#,
                escape(message)
            ),
        ),
        &[],
    )
}

fn database_page(state: &AppState, title: &str, error: sqlx::Error) -> Response {
    tracing::error!(%error, title, "admin UI database operation failed");
    message_page(
        state,
        title,
        StatusCode::INTERNAL_SERVER_ERROR,
        "Database operation failed.",
    )
}

fn layout(state: &AppState, title: &str, body: String) -> String {
    let logout = if auth::enabled(state) {
        r#"<form method="post" action="/admin/logout" class="inline"><button class="ghost">Sign out</button></form>"#
    } else {
        ""
    };
    format!(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>{title} · Vectra</title><style>{STYLE}</style></head><body>
<header><strong>Vectra</strong><nav><a href="/admin">Dashboard</a><a href="/admin/repositories">Repositories</a>
<a href="/admin/tokens">Tokens</a><a href="/admin/maintenance">Maintenance</a></nav>{logout}</header>
<main><h1>{title}</h1>{body}</main>
<footer class="muted">Storage: <code>{storage}</code> · <a href="/metrics">Metrics</a> · <a href="/api/v1/repositories">API</a></footer>
</body></html>"#,
        title = escape(title),
        storage = escape(&state.config.storage_path),
    )
}

const STYLE: &str = r#"
:root{color-scheme:dark;font:16px system-ui;background:#10151d;color:#e8edf5}
body{max-width:1000px;margin:0 auto;padding:24px}
header{display:flex;gap:24px;align-items:center;padding:12px 0;border-bottom:1px solid #2b3a4d;flex-wrap:wrap}
header nav{display:flex;gap:16px;flex:1}
a{color:#8ac7ff}
main{background:#192331;border:1px solid #2b3a4d;border-radius:12px;padding:24px;margin-top:24px}
footer{margin:16px 0;font-size:14px}
.muted{color:#9eafc4}
code,pre{color:#9bd5c2}
.grid{display:grid;grid-template-columns:repeat(auto-fit,minmax(180px,1fr));gap:12px;align-items:center;margin-bottom:16px}
input,select,button{font:inherit;padding:10px;border-radius:8px;border:1px solid #2b3a4d;background:#10151d;color:inherit}
button{cursor:pointer;background:#24405e;border-color:#356089}
button.danger{background:#4a2328;border-color:#7c3941}
button.ghost{background:transparent}
.inline{display:inline}
table{width:100%;border-collapse:collapse;margin:16px 0}
th,td{text-align:left;padding:10px 8px;border-bottom:1px solid #2b3a4d}
.cards{display:grid;grid-template-columns:repeat(auto-fit,minmax(140px,1fr));gap:12px;margin:16px 0}
.card{display:flex;flex-direction:column;gap:4px;background:#10151d;border:1px solid #2b3a4d;border-radius:10px;padding:16px}
.card strong{font-size:28px}
.card span{color:#9eafc4;font-size:14px}
.note{padding:12px;border-radius:8px;margin:12px 0;border:1px solid #2b3a4d;background:#10151d}
.note.ok{border-color:#2f6b4f}
.note.error{border-color:#7c3941}
.note.warn{border-color:#7a652c}
pre{background:#10151d;border:1px solid #2b3a4d;border-radius:8px;padding:16px;overflow:auto}
pre.token{font-size:15px;word-break:break-all}
.actions{display:flex;gap:12px;flex-wrap:wrap;margin:16px 0}
.search{display:flex;gap:12px;margin:8px 0}
.search input{flex:1}
.pager a{margin-left:16px}
.tag{font-size:13px;padding:1px 6px;border:1px solid #356089;border-radius:6px;color:#9eafc4}
textarea{width:100%;box-sizing:border-box;font:14px ui-monospace,monospace;padding:10px;border-radius:8px;border:1px solid #2b3a4d;background:#10151d;color:inherit}
"#;

fn html_response(status: StatusCode, body: String, cookies: &[String]) -> Response {
    with_cookies((status, Html(body)).into_response(), cookies)
}

fn redirect(location: &'static str, cookies: &[String]) -> Response {
    with_cookies(
        (StatusCode::SEE_OTHER, [(header::LOCATION, location)]).into_response(),
        cookies,
    )
}

fn with_cookies(mut response: Response, cookies: &[String]) -> Response {
    for cookie in cookies {
        if let Ok(value) = HeaderValue::from_str(cookie) {
            response.headers_mut().append(header::SET_COOKIE, value);
        }
    }
    response
}

fn cookie_token(headers: &HeaderMap) -> Option<String> {
    let cookie = headers.get(header::COOKIE)?.to_str().ok()?;
    cookie.split(';').find_map(|pair| {
        let (name, value) = pair.trim().split_once('=')?;
        (name == ADMIN_COOKIE).then(|| decode_uri_component(value.trim()))
    })
}

fn session_cookie(token: &str, secure: bool) -> String {
    format!(
        "{ADMIN_COOKIE}={}; HttpOnly; SameSite=Strict; Path=/admin; Max-Age={SESSION_SECONDS}{}",
        encode_uri_component(token),
        if secure { "; Secure" } else { "" }
    )
}

/// Whether the browser reached Vectra over HTTPS, so the session cookie can be
/// marked `Secure`.
fn request_is_secure(state: &AppState, headers: &HeaderMap) -> bool {
    crate::data_plane::request_base(state, headers).starts_with("https://")
}

fn encode_uri_component(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

pub(crate) fn decode_uri_component(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) = (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
        {
            decoded.push(high * 16 + low);
            index += 3;
            continue;
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

pub(crate) fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use axum::body::Body;
    use http_body_util::BodyExt;
    use tempfile::TempDir;
    use tower::ServiceExt;

    async fn test_app(admin_token: Option<&str>) -> (TempDir, AppState, Router) {
        let dir = tempfile::tempdir().expect("temp dir");
        let config = Config {
            host: "127.0.0.1".to_owned(),
            port: 0,
            log_level: "info".to_owned(),
            storage_path: dir.path().join("blobs").to_string_lossy().into_owned(),
            s3: None,
            database_path: dir.path().join("vectra.db").to_string_lossy().into_owned(),
            allow_private_upstreams: false,
            admin_token: admin_token.map(str::to_owned),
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
        let app = crate::api::router(&state)
            .merge(router(&state))
            .with_state(state.clone());
        (dir, state, app)
    }

    fn get(uri: &str, cookie: Option<&str>) -> Request<Body> {
        let mut builder = Request::builder().uri(uri);
        if let Some(cookie) = cookie {
            builder = builder.header(header::COOKIE, cookie);
        }
        builder.body(Body::empty()).expect("request")
    }

    fn post_form(uri: &str, form: &str, cookie: Option<&str>) -> Request<Body> {
        let mut builder = Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        if let Some(cookie) = cookie {
            builder = builder.header(header::COOKIE, cookie);
        }
        builder.body(Body::from(form.to_owned())).expect("request")
    }

    async fn send(app: &Router, request: Request<Body>) -> Response {
        app.clone().oneshot(request).await.expect("response")
    }

    async fn body(response: Response) -> String {
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        String::from_utf8(bytes.to_vec()).expect("utf-8 body")
    }

    fn session_from(response: &Response) -> Option<String> {
        response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .find_map(|value| {
                let value = value.to_str().ok()?;
                value
                    .starts_with("vectra_admin=")
                    .then(|| value.split(';').next().unwrap_or_default().to_owned())
            })
    }

    #[tokio::test]
    async fn login_guards_pages_and_repository_forms_work() {
        let (_dir, state, app) = test_app(Some("admin-secret")).await;

        let response = send(&app, get("/admin", None)).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], "/admin/login");

        let response = send(&app, post_form("/admin/login", "token=wrong", None)).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let response = send(&app, get("/admin", Some("vectra_admin=revoked"))).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(response.headers()[header::SET_COOKIE].to_str().unwrap().contains("Max-Age=0"));

        let response = send(
            &app,
            post_form("/admin/login", "token=admin-secret", None),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], "/admin");
        let cookie = session_from(&response).expect("session cookie");

        let response = send(&app, get("/admin", Some(&cookie))).await;
        assert_eq!(response.status(), StatusCode::OK);

        let form = "name=npmjs&format=npm&kind=proxy&upstream=https%3A%2F%2Fregistry.npmjs.org";
        let response = send(
            &app,
            post_form("/admin/repositories", form, Some(&cookie)),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);

        let response = send(&app, get("/admin/repositories", Some(&cookie))).await;
        let html = body(response).await;
        assert!(html.contains("npmjs"), "{html}");

        let response = send(
            &app,
            post_form("/admin/repositories", form, Some(&cookie)),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert!(body(response).await.contains("already exists"));

        let id: String = sqlx::query_scalar("SELECT id FROM repositories WHERE name = 'npmjs'")
            .fetch_one(&state.db)
            .await
            .expect("repository id");
        let response = send(
            &app,
            post_form(
                &format!("/admin/repositories/{id}/delete"),
                "",
                Some(&cookie),
            ),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM repositories")
            .fetch_one(&state.db)
            .await
            .expect("count");
        assert_eq!(remaining, 0);
    }

    #[tokio::test]
    async fn repository_list_is_paged_and_searchable() {
        let (_dir, state, app) = test_app(None).await;
        for index in 0..51 {
            sqlx::query("INSERT INTO repositories (id, name, format, kind) VALUES ($1, $2, 'npm', 'hosted')")
                .bind(format!("id-{index}"))
                .bind(format!("repo-{index:02}"))
                .execute(&state.db)
                .await
                .expect("repository");
        }

        let html = body(send(&app, get("/admin/repositories", None)).await).await;
        assert!(html.contains("1–50 of 51"), "{html}");
        assert!(html.contains("offset=50\">Next"), "{html}");
        assert!(html.contains("repo-49") && !html.contains("repo-50"));

        let html = body(send(&app, get("/admin/repositories?offset=50", None)).await).await;
        assert!(html.contains("51–51 of 51") && html.contains("repo-50"), "{html}");
        assert!(html.contains("offset=0\">← Previous") && !html.contains("Next"));

        let html = body(send(&app, get("/admin/repositories?q=repo-0", None)).await).await;
        assert!(html.contains("1–10 of 10"), "{html}");
        assert!(html.contains(r#"value="repo-0""#));
    }

    #[tokio::test]
    async fn token_creation_shows_plaintext_once_and_starts_a_session() {
        let (_dir, state, app) = test_app(None).await;

        let response = send(&app, get("/admin", None)).await;
        assert_eq!(response.status(), StatusCode::OK);

        let response = send(
            &app,
            post_form("/admin/tokens", "name=ci&scope=admin&repository_id=", None),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = session_from(&response).expect("session cookie");
        let html = body(response).await;
        assert!(html.contains("vct_"), "plaintext token must be shown once");

        let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM auth_tokens")
            .fetch_one(&state.db)
            .await
            .expect("count tokens");
        assert_eq!(stored, 1);

        let response = send(&app, get("/admin/tokens", None)).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);

        let response = send(&app, get("/admin/tokens", Some(&cookie))).await;
        assert_eq!(response.status(), StatusCode::OK);
        let html = body(response).await;
        assert!(!html.contains("vct_"), "plaintext must not be listed again");
        assert!(html.contains("ci"));
    }

    #[tokio::test]
    async fn repository_tokens_cannot_open_the_admin_ui() {
        let (_dir, state, app) = test_app(Some("admin-secret")).await;
        let repository_id = "repo-1";
        sqlx::query(
            "INSERT INTO repositories (id, name, format, kind) VALUES ($1, 'npm', 'npm', 'proxy')",
        )
        .bind(repository_id)
        .execute(&state.db)
        .await
        .expect("repository");
        let secret = "vct_repository_scoped";
        sqlx::query(
            "INSERT INTO auth_tokens (id, name, token_hash, scope, repository_id) VALUES ('t1', 'repo', $1, 'repository', $2)",
        )
        .bind(crate::auth::token_hash(secret))
        .bind(repository_id)
        .execute(&state.db)
        .await
        .expect("token");

        let cookie = format!("vectra_admin={secret}");
        let response = send(&app, get("/admin", Some(&cookie))).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        let response = send(&app, post_form("/admin/login", &format!("token={secret}"), None)).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(session_from(&response).is_none());
    }

    #[tokio::test]
    async fn repository_detail_shows_hosted_contents() {
        let (_dir, state, app) = test_app(None).await;
        let repo_id = "pypi-1";
        sqlx::query("INSERT INTO repositories (id, name, format, kind) VALUES ($1, 'local-pypi', 'pypi', 'hosted')")
            .bind(repo_id).execute(&state.db).await.expect("insert repo");
        let blob = state.storage.put(&b"pkg-data"[..], None).await.expect("blob");
        sqlx::query("INSERT INTO pypi_hosted_files (repository_id, project, filename, version, digest, requires_python, uploaded_at) VALUES ($1, 'demo-pkg', 'demo_pkg-1.0.0-py3-none-any.whl', '1.0.0', $2, NULL, '2026-01-01T00:00:00Z')")
            .bind(repo_id).bind(&blob.digest).execute(&state.db).await.expect("insert file");

        let response = send(&app, get(&format!("/admin/repositories/{repo_id}"), None)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let html = body(response).await;
        assert!(html.contains("local-pypi"), "{html}");
        assert!(html.contains("demo_pkg-1.0.0-py3-none-any.whl"), "{html}");
        assert!(html.contains("demo-pkg"), "{html}");
        assert!(html.contains("1.0.0"), "{html}");

        let response = send(&app, get(&format!("/admin/repositories/{repo_id}?q=missing"), None)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let html = body(response).await;
        assert!(html.contains("Nothing here yet"), "{html}");
    }

    #[tokio::test]
    async fn cross_site_form_posts_are_rejected_in_open_mode() {
        let (_dir, state, app) = test_app(None).await;
        let form = "name=evil&scope=admin&repository_id=";
        for site in ["cross-site", "same-site"] {
            let mut request = post_form("/admin/tokens", form, None);
            request.headers_mut().insert("sec-fetch-site", HeaderValue::from_static(site));
            assert_eq!(send(&app, request).await.status(), StatusCode::FORBIDDEN, "{site}");
        }
        let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM auth_tokens")
            .fetch_one(&state.db)
            .await
            .expect("count tokens");
        assert_eq!(stored, 0, "a foreign site must not enable authentication");

        let mut request = post_form("/admin/tokens", form, None);
        request.headers_mut().insert("sec-fetch-site", HeaderValue::from_static("same-origin"));
        assert_eq!(send(&app, request).await.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn maintenance_forms_run_and_report() {
        let (_dir, state, app) = test_app(None).await;
        let blob = state
            .storage
            .put(&b"garbage object"[..], None)
            .await
            .expect("blob");

        let response = send(&app, post_form("/admin/maintenance/gc", "", None)).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(body(response).await.contains("deleted_blobs"));
        assert!(!state.storage.exists(&blob.digest).await.expect("exists"));
    }

    #[test]
    fn session_cookie_values_round_trip() {
        let value = "vct_test;/ weird token=1";
        let encoded = encode_uri_component(value);
        assert!(!encoded.contains(';'));
        assert!(!encoded.contains(' '));
        assert_eq!(decode_uri_component(&encoded), value);
    }

    #[tokio::test]
    async fn repository_config_is_edited_as_json_and_the_page_shows_client_setup() {
        let (_dir, state, app) = test_app(None).await;
        let response = send(&app, post_form("/admin/repositories", "name=npmjs&format=npm&kind=proxy&upstream=", None)).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let id: String = sqlx::query_scalar("SELECT id FROM repositories WHERE name = 'npmjs'")
            .fetch_one(&state.db).await.expect("id");
        let page = format!("/admin/repositories/{id}");

        let html = body(send(&app, get(&page, None)).await).await;
        assert!(html.contains("registry=http://localhost:0/npm/npmjs/"), "{html}");
        assert!(html.contains("https://registry.npmjs.org"), "the default upstream is shown: {html}");

        let config = r#"{"exclude":["@corp/*"],"min_release_age_days":7}"#;
        let form = format!("config={}", encode_uri_component(config));
        let response = send(&app, post_form(&format!("{page}/config"), &form, None)).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let stored: String = sqlx::query_scalar("SELECT config FROM repositories WHERE id = $1")
            .bind(&id).fetch_one(&state.db).await.expect("config");
        assert_eq!(serde_json::from_str::<serde_json::Value>(&stored).unwrap(), serde_json::from_str::<serde_json::Value>(config).unwrap());
        let list = body(send(&app, get("/admin/repositories", None)).await).await;
        assert!(list.contains(">exclude<") && list.contains(">min age 7d<"), "{list}");

        for (bad, message) in [("{\"min_release_age_days\":0}", "min_release_age_days"), ("{oops", "not valid JSON")] {
            let form = format!("config={}", encode_uri_component(bad));
            let response = send(&app, post_form(&format!("{page}/config"), &form, None)).await;
            assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
            let html = body(response).await;
            assert!(html.contains(message), "{html}");
            assert!(html.contains(&escape(bad)), "the rejected text stays in the editor: {html}");
        }
        let unchanged: String = sqlx::query_scalar("SELECT config FROM repositories WHERE id = $1")
            .bind(&id).fetch_one(&state.db).await.expect("config");
        assert_eq!(unchanged, stored);
    }

    #[tokio::test]
    async fn group_repositories_are_created_and_edited_by_member_name() {
        let (_dir, state, app) = test_app(None).await;
        for (name, kind) in [("npmjs", "proxy"), ("mirror", "proxy")] {
            let form = format!("name={name}&format=npm&kind={kind}&upstream=https%3A%2F%2Fregistry.npmjs.org");
            let response = send(&app, post_form("/admin/repositories", &form, None)).await;
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
        }

        let response = send(
            &app,
            post_form("/admin/repositories", "name=all&format=npm&kind=group&members=mirror%2C+npmjs", None),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER, "a group is created from member names");
        let html = body(send(&app, get("/admin/repositories", None)).await).await;
        assert!(html.contains("mirror, npmjs"), "{html}");

        let id: String = sqlx::query_scalar("SELECT id FROM repositories WHERE name = 'all'")
            .fetch_one(&state.db)
            .await
            .expect("group id");
        let response = send(
            &app,
            post_form(&format!("/admin/repositories/{id}/members"), "members=npmjs", None),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER, "members are editable");
        let html = body(send(&app, get(&format!("/admin/repositories/{id}"), None)).await).await;
        assert!(html.contains("value=\"npmjs\""), "{html}");

        let response = send(
            &app,
            post_form(&format!("/admin/repositories/{id}/members"), "members=missing", None),
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert!(body(response).await.contains("no npm repository named"));

        let proxy: String = sqlx::query_scalar("SELECT id FROM repositories WHERE name = 'npmjs'")
            .fetch_one(&state.db)
            .await
            .expect("proxy id");
        let response = send(
            &app,
            post_form(&format!("/admin/repositories/{proxy}/members"), "members=mirror", None),
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY, "only groups have members");
    }
}
