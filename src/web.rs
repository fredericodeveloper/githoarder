//! HTTP layer: routes, handlers, form parsing and Tera rendering.

use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Form, Path, Query, State};
use axum::http::header::{CONTENT_TYPE, LOCATION, SET_COOKIE};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use tera::Context;
use tokio::sync::broadcast;

use crate::auth::{self, CurrentUser};
use crate::db::{self, Repo, User};
use crate::git;
use crate::progress::Progress;
use crate::scanner;
use crate::AppState;

/// Compiled Tailwind bundle and vendored Alpine.js, embedded into the binary.
const APP_CSS: &str = include_str!("../static/app.css");
const ALPINE_JS: &str = include_str!("../static/alpine.js");
/// App favicon, embedded into the binary.
const FAVICON_SVG: &str = include_str!("../templates/icons/safe-icon.svg");

// ------------------------------------------------------------------ view models

#[derive(Serialize)]
struct PageUser {
    username: String,
    initial: String,
    is_admin: bool,
    authenticated: bool,
}

#[derive(Serialize)]
struct RepoView {
    id: i64,
    name: String,
    initial: String,
    url: String,
    branch: String,
    branch_scope: String,
    branch_name: String,
    /// What the Branch column shows: "All branches", the picked branch, or
    /// the repo's default branch.
    branch_display: String,
    status: String,
    status_label: String,
    status_class: String,
    interval_display: String,
    last_sync_display: String,
    last_error: String,
    backup_count: i64,
    has_backup: bool,
    /// Live clone/sync progress sample, present while a sync is running.
    progress: Option<Progress>,
}

#[derive(Serialize)]
struct BackupRowView {
    id: i64,
    filename: String,
    size_display: String,
    created_display: String,
    exists: bool,
}

#[derive(Serialize)]
struct UserRow {
    id: i64,
    username: String,
    initial: String,
    is_admin: bool,
    is_self: bool,
    created_display: String,
}

// ---------------------------------------------------------------- form payloads

#[derive(Deserialize)]
struct LoginForm {
    username: String,
    password: String,
}

#[derive(Deserialize)]
struct RegisterForm {
    username: String,
    password: String,
    password_confirm: String,
}

#[derive(Deserialize)]
struct AddRepoForm {
    url: String,
    /// The number paired with `interval_unit` (12 hours, 30 minutes, ...).
    interval_value: String,
    interval_unit: String,
    credential_id: String,
    /// "all" mirrors every branch; anything else means the default branch only.
    branch_scope: String,
}

#[derive(Deserialize)]
struct ScopeForm {
    branch_scope: String,
    /// Branch tracked when `branch_scope` is "specific".
    #[serde(default)]
    branch_name: String,
}

#[derive(Deserialize)]
struct CreateUserForm {
    username: String,
    password: String,
    #[serde(default)]
    is_admin: Option<String>,
}

#[derive(Deserialize)]
struct ChangePasswordForm {
    current_password: String,
    new_password: String,
    new_password_confirm: String,
}

#[derive(Deserialize)]
struct CredentialsForm {
    /// Empty or absent means "create a new credential".
    id: Option<String>,
    name: String,
    username: String,
    /// An empty password on update means "keep the stored secret".
    password: String,
}

#[derive(Deserialize)]
struct DeleteCredForm {
    credential_id: String,
}

#[derive(Serialize)]
struct CredItem {
    id: i64,
    name: String,
    username: String,
    updated: String,
}

#[derive(Serialize)]
struct CredOption {
    id: i64,
    name: String,
}

// --------------------------------------------------------------------- helpers

/// Uppercased first letter of a name, used for avatar chips in the UI.
fn initial_of(name: &str) -> String {
    name.chars()
        .next()
        .map(|c| c.to_string().to_uppercase())
        .unwrap_or_else(|| "?".to_string())
}

fn page_user(user: Option<&User>) -> PageUser {
    match user {
        Some(u) => PageUser {
            username: u.username.clone(),
            initial: initial_of(&u.username),
            is_admin: u.is_admin,
            authenticated: true,
        },
        None => PageUser {
            username: String::new(),
            initial: String::new(),
            is_admin: false,
            authenticated: false,
        },
    }
}

fn status_info(status: &str) -> (&'static str, &'static str) {
    match status {
        "pending" => ("Pending", "bg-neutral-100 text-neutral-700 dark:bg-neutral-800 dark:text-neutral-300"),
        "cloned" => ("Cloned", "bg-blue-100 text-blue-800 dark:bg-blue-900 dark:text-blue-200"),
        "ok" => ("Synced", "bg-emerald-100 text-emerald-800 dark:bg-emerald-900 dark:text-emerald-200"),
        "force_push" => (
            "Force-push backed up",
            "bg-amber-100 text-amber-800 dark:bg-amber-900 dark:text-amber-200",
        ),
        "error" => ("Error", "bg-red-100 text-red-800 dark:bg-red-900 dark:text-red-200"),
        _ => ("Unknown", "bg-neutral-100 text-neutral-700 dark:bg-neutral-800 dark:text-neutral-300"),
    }
}

fn repo_view(repo: &Repo, backup_count: i64, progress: Option<Progress>) -> RepoView {
    let (status_label, status_class) = status_info(&repo.last_status);
    RepoView {
        id: repo.id,
        name: repo.name.clone(),
        initial: initial_of(&repo.name),
        url: repo.url.clone(),
        branch: repo.branch.clone(),
        branch_scope: repo.branch_scope.clone(),
        branch_name: repo.branch_name.clone(),
        branch_display: match repo.branch_scope.as_str() {
            "all" => "All branches".to_string(),
            "specific" if !repo.branch_name.is_empty() => repo.branch_name.clone(),
            _ => repo.branch.clone(),
        },
        status: repo.last_status.clone(),
        status_label: status_label.to_string(),
        status_class: status_class.to_string(),
        interval_display: humanize_interval(repo.interval_secs),
        last_sync_display: humanize_time(repo.last_sync_at),
        last_error: repo.last_error.clone(),
        backup_count,
        has_backup: backup_count > 0,
        progress,
    }
}

/// Branches offered by the scope switch: the remote's branches, plus the
/// currently picked one so a stale pick stays visible and editable.
fn branch_options(repo: &Repo) -> Vec<String> {
    let mut branches = git::remote_branch_names(std::path::Path::new(&repo.path));
    if !repo.branch_name.is_empty() && !branches.contains(&repo.branch_name) {
        branches.push(repo.branch_name.clone());
    }
    branches.sort();
    branches
}

fn backup_row_view(b: &db::BackupRow) -> BackupRowView {
    BackupRowView {
        id: b.id,
        filename: b.filename.clone(),
        size_display: humanize_size(b.size),
        created_display: humanize_time(Some(b.created_at)),
        exists: b.exists,
    }
}

fn humanize_size(bytes: i64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * KIB;
    const GIB: f64 = 1024.0 * MIB;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.1} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn user_row(user: &User, current_id: i64) -> UserRow {
    UserRow {
        id: user.id,
        username: user.username.clone(),
        initial: initial_of(&user.username),
        is_admin: user.is_admin,
        is_self: user.id == current_id,
        created_display: humanize_time(Some(user.created_at)),
    }
}

fn humanize_interval(secs: i64) -> String {
    let (n, unit) = if secs >= 86_400 && secs % 86_400 == 0 {
        (secs / 86_400, "day")
    } else if secs >= 3_600 && secs % 3_600 == 0 {
        (secs / 3_600, "hour")
    } else if secs >= 60 && secs % 60 == 0 {
        (secs / 60, "minute")
    } else {
        (secs, "second")
    };
    if n == 1 {
        format!("{n} {unit}")
    } else {
        format!("{n} {unit}s")
    }
}

fn humanize_time(ts: Option<i64>) -> String {
    match ts {
        None => "never".to_string(),
        Some(t) => {
            let diff = db::now_secs().saturating_sub(t);
            if diff < 60 {
                "just now".to_string()
            } else if diff < 3_600 {
                format!("{} min ago", diff / 60)
            } else if diff < 86_400 {
                format!("{} h ago", diff / 3_600)
            } else {
                format!("{} d ago", diff / 86_400)
            }
        }
    }
}

/// Format a Unix timestamp as a calendar date, e.g. "Jan 5, 2025".
/// Uses Howard Hinnant's civil-from-days algorithm to avoid a date crate.
fn format_date(ts: i64) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let days = ts.div_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{} {d}, {y}", MONTHS[(m - 1) as usize])
}

fn valid_username(name: &str) -> bool {
    let len = name.chars().count();
    len >= 3
        && len <= 32
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

fn flash_message(code: Option<&String>) -> String {
    match code.map(String::as_str) {
        Some("added") => "Repository added; it will be cloned on the next sync.".to_string(),
        Some("synced") => "Sync triggered.".to_string(),
        Some("deleted") => "Repository removed. Existing backups were kept.".to_string(),
        Some("scope_updated") => "Branch scope updated.".to_string(),
        Some("user_created") => "User created.".to_string(),
        Some("password_updated") => "Password updated.".to_string(),
        Some("account_deleted") => "Account deleted.".to_string(),
        Some("credentials_saved") => "Git credentials saved.".to_string(),
        Some("credentials_removed") => "Git credentials removed.".to_string(),
        _ => String::new(),
    }
}

fn flash_error(code: Option<&String>) -> String {
    match code.map(String::as_str) {
        Some("invalid_url") => "That doesn't look like a valid repository URL.".to_string(),
        Some("invalid_interval") => "Interval must be between 5 minutes and 30 days.".to_string(),
        Some("duplicate") => "You already track that repository.".to_string(),
        Some("missing_fields") => "Please fill in all fields.".to_string(),
        Some("invalid_credentials") => "Invalid username or password.".to_string(),
        Some("registration_disabled") => "Registration is closed.".to_string(),
        Some("password_mismatch") => "Passwords do not match.".to_string(),
        Some("password_short") => "Password must be at least 8 characters.".to_string(),
        Some("username_taken") => "That username is already taken.".to_string(),
        Some("username_invalid") => {
            "Username must be 3–32 characters: lowercase letters, digits, underscores or hyphens."
                .to_string()
        }
        Some("wrong_password") => "Your current password is incorrect.".to_string(),
        Some("last_admin") => "You cannot delete the last administrator account.".to_string(),
        Some("cred_name_missing") => "A name is required.".to_string(),
        Some("cred_name_taken") => "A credential with that name already exists.".to_string(),
        Some("cred_username_missing") => "A username is required.".to_string(),
        Some("cred_password_required") => "A password or token is required.".to_string(),
        Some("invalid_credential") => "That credential does not exist.".to_string(),
        Some("not_found") => "Not found.".to_string(),
        Some("server_error") => "Something went wrong. Please try again.".to_string(),
        _ => String::new(),
    }
}

/// Build a redirect carrying optional flash codes as query params. The codes are
/// simple ASCII slugs, so no percent-encoding is required.
fn redirect_flash(base: &str, msg: Option<&str>, err: Option<&str>) -> Response {
    let mut parts: Vec<String> = Vec::new();
    if let Some(m) = msg {
        parts.push(format!("msg={m}"));
    }
    if let Some(e) = err {
        parts.push(format!("error={e}"));
    }
    let location = if parts.is_empty() {
        base.to_string()
    } else {
        format!("{base}?{}", parts.join("&"))
    };
    redirect(&location)
}

fn redirect(location: &str) -> Response {
    Response::builder()
        .status(StatusCode::SEE_OTHER)
        .header(LOCATION, location)
        .body(Body::empty())
        .expect("valid redirect response")
}

fn redirect_cookie(location: &str, cookie: String) -> Response {
    Response::builder()
        .status(StatusCode::SEE_OTHER)
        .header(LOCATION, location)
        .header(SET_COOKIE, cookie)
        .body(Body::empty())
        .expect("valid redirect response")
}

fn base_context(user: Option<&User>) -> Context {
    let mut ctx = Context::new();
    ctx.insert("user", &page_user(user));
    ctx.insert("flash", &String::new());
    ctx.insert("flash_error", &String::new());
    ctx.insert("active", &"");
    ctx.insert("settings_active", &"");
    ctx
}

fn html(state: &AppState, template: &str, ctx: Context) -> Response {
    match state.tera.render(template, &ctx) {
        Ok(body) => Html(body).into_response(),
        Err(e) => {
            eprintln!("template error rendering {template}: {e}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Template error: {e}"),
            )
                .into_response()
        }
    }
}

fn db_conn(state: &AppState) -> std::sync::MutexGuard<'_, rusqlite::Connection> {
    state.db.lock().expect("database lock poisoned")
}

// -------------------------------------------------------------------- handlers

/// `GET /`: the user dashboard.
async fn dashboard(
    State(state): State<AppState>,
    user: CurrentUser,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let repos = {
        let conn = db_conn(&state);
        db::list_repos_for_user(&conn, user.0.id)
    };
    let counts = {
        let conn = db_conn(&state);
        db::backup_counts_by_repo(&conn)
    };
    let repo_count = repos.len();
    let creds = {
        let conn = db_conn(&state);
        db::list_credentials(&conn, user.0.id)
    };
    let mut ctx = base_context(Some(&user.0));
    ctx.insert(
        "repos",
        &repos
            .iter()
            .map(|r| repo_view(r, *counts.get(&r.id).unwrap_or(&0), state.progress.get(r.id)))
            .collect::<Vec<_>>(),
    );
    ctx.insert("repo_count", &repo_count);
    ctx.insert(
        "creds",
        &creds
            .iter()
            .map(|c| CredOption {
                id: c.id,
                name: c.name.clone(),
            })
            .collect::<Vec<_>>(),
    );
    ctx.insert("flash", &flash_message(query.get("msg")));
    ctx.insert("flash_error", &flash_error(query.get("error")));
    html(&state, "dashboard.html", ctx)
}

/// `GET /login`
async fn login_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if auth::session_user(&state, &headers).is_some() {
        return redirect("/");
    }
    let registration_open = {
        let conn = db_conn(&state);
        db::user_count(&conn) == 0
    };
    let mut ctx = base_context(None);
    ctx.insert("registration_open", &registration_open);
    ctx.insert("flash", &flash_message(query.get("msg")));
    ctx.insert("flash_error", &flash_error(query.get("error")));
    html(&state, "login.html", ctx)
}

/// `POST /login`
async fn login_submit(State(state): State<AppState>, Form(form): Form<LoginForm>) -> Response {
    let username = form.username.trim();
    let user = {
        let conn = db_conn(&state);
        db::get_user_by_username(&conn, username)
    };
    match user {
        Some(u) if auth::verify_password(&form.password, &u.password_hash) => {
            let token = {
                let conn = db_conn(&state);
                db::create_session(&conn, u.id, auth::SESSION_TTL_SECS)
            };
            match token {
                Ok(token) => {
                    redirect_cookie("/", auth::session_cookie(&token, auth::SESSION_TTL_SECS))
                }
                Err(_) => redirect_flash("/login", None, Some("server_error")),
            }
        }
        _ => redirect_flash("/login", None, Some("invalid_credentials")),
    }
}

/// `GET /register`: only meaningful while no user exists.
async fn register_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if auth::session_user(&state, &headers).is_some() {
        return redirect("/");
    }
    let registration_open = {
        let conn = db_conn(&state);
        db::user_count(&conn) == 0
    };
    let mut ctx = base_context(None);
    ctx.insert("registration_open", &registration_open);
    ctx.insert("flash_error", &flash_error(query.get("error")));
    html(&state, "register.html", ctx)
}

/// `POST /register`: creates the first (admin) user; closed afterwards.
async fn register_submit(State(state): State<AppState>, Form(form): Form<RegisterForm>) -> Response {
    let existing = {
        let conn = db_conn(&state);
        db::user_count(&conn)
    };
    if existing > 0 {
        return redirect_flash("/register", None, Some("registration_disabled"));
    }

    let username = form.username.trim();
    if !valid_username(username) {
        return redirect_flash("/register", None, Some("username_invalid"));
    }
    if form.password.len() < 8 {
        return redirect_flash("/register", None, Some("password_short"));
    }
    if form.password != form.password_confirm {
        return redirect_flash("/register", None, Some("password_mismatch"));
    }
    let hash = match auth::hash_password(&form.password) {
        Ok(h) => h,
        Err(_) => return redirect_flash("/register", None, Some("server_error")),
    };

    let outcome = {
        let conn = db_conn(&state);
        if db::get_user_by_username(&conn, username).is_some() {
            Err("username_taken".to_string())
        } else {
            match db::create_user(&conn, username, &hash, true) {
                Ok(user) => match db::create_session(&conn, user.id, auth::SESSION_TTL_SECS) {
                    Ok(token) => Ok(token),
                    Err(_) => Err("server_error".to_string()),
                },
                Err(_) => Err("server_error".to_string()),
            }
        }
    };
    match outcome {
        Ok(token) => redirect_cookie("/", auth::session_cookie(&token, auth::SESSION_TTL_SECS)),
        Err(code) => redirect_flash("/register", None, Some(&code)),
    }
}

/// `POST /logout`
async fn logout(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(token) = auth::token_from_headers(&headers) {
        let conn = db_conn(&state);
        db::delete_session(&conn, &token);
    }
    redirect_cookie("/login", auth::cleared_session_cookie())
}

/// `POST /repos`: add a repository to track.
async fn add_repo(
    State(state): State<AppState>,
    user: CurrentUser,
    Form(form): Form<AddRepoForm>,
) -> Response {
    if git::validate_repo_url(&form.url).is_err() {
        return redirect_flash("/", None, Some("invalid_url"));
    }
    let value: i64 = match form.interval_value.trim().parse() {
        Ok(v) => v,
        Err(_) => return redirect_flash("/", None, Some("invalid_interval")),
    };
    if value < 1 {
        return redirect_flash("/", None, Some("invalid_interval"));
    }
    let factor = match form.interval_unit.trim() {
        "minutes" => 1,
        "hours" => 60,
        "days" => 1_440,
        _ => return redirect_flash("/", None, Some("invalid_interval")),
    };
    let interval_secs = value * 60 * factor;
    if !(300..=2_592_000).contains(&interval_secs) {
        return redirect_flash("/", None, Some("invalid_interval"));
    }
    let credential_id = match form.credential_id.trim() {
        "" => None,
        raw => match raw.parse::<i64>() {
            Ok(id) => {
                let conn = db_conn(&state);
                if db::get_credential_for_user(&conn, id, user.0.id).is_some() {
                    Some(id)
                } else {
                    return redirect_flash("/", None, Some("invalid_credential"));
                }
            }
            Err(_) => return redirect_flash("/", None, Some("invalid_credential")),
        },
    };

    let url = form.url.trim().to_string();
    let name = git::repo_name_from_url(&url);

    let added = {
        let conn = db_conn(&state);
        if db::find_repo_by_url(&conn, user.0.id, &url).is_some() {
            Err(false)
        } else {
            let scope = if form.branch_scope.trim() == "all" { "all" } else { "default" };
            db::add_repo(
                &conn,
                user.0.id,
                &url,
                &name,
                &state.config.repos_dir,
                interval_secs,
                credential_id,
                scope,
            )
            .map(|_| true)
            .map_err(|_| false)
        }
    };

    match added {
        Ok(true) => {
            // The lock guard must be dropped before trigger_sync: same mutex.
            let repo = {
                let conn = db_conn(&state);
                db::find_repo_by_url(&conn, user.0.id, &url)
            };
            if let Some(repo) = repo {
                scanner::trigger_sync(state.clone(), repo);
            }
            redirect_flash("/", Some("added"), None)
        }
        _ => redirect_flash("/", None, Some("duplicate")),
    }
}

/// `POST /repos/{id}/sync`: force an out-of-band sync. With `?from=repo`
/// (sent by the repo detail page) the flash redirect stays on that page.
async fn sync_now(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<i64>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let repo = {
        let conn = db_conn(&state);
        db::get_repo_for_user(&conn, id, user.0.id)
    };
    match repo {
        Some(repo) => {
            scanner::trigger_sync(state.clone(), repo);
            let stay = query.get("from").map(String::as_str) == Some("repo");
            if stay {
                redirect_flash(&format!("/repos/{id}"), Some("synced"), None)
            } else {
                redirect_flash("/", Some("synced"), None)
            }
        }
        None => redirect_flash("/", None, Some("not_found")),
    }
}

/// `POST /repos/{id}/delete`: remove a repo (backups are preserved).
async fn delete_repo(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<i64>,
) -> Response {
    let repo = {
        let conn = db_conn(&state);
        db::get_repo_for_user(&conn, id, user.0.id)
    };
    match repo {
        Some(repo) => {
            // Remove the backup bundles first so we don't orphan files on disk.
            let paths = {
                let conn = db_conn(&state);
                db::backup_paths_for_repo(&conn, repo.id)
            };
            for path in paths {
                let _ = std::fs::remove_file(path);
            }
            {
                let conn = db_conn(&state);
                let _ = db::delete_repo(&conn, id);
            }
            let _ = std::fs::remove_dir_all(std::path::Path::new(&repo.path));
            redirect_flash("/", Some("deleted"), None)
        }
        None => redirect_flash("/", None, Some("not_found")),
    }
}

/// `GET /settings/users`
async fn admin_users_page(
    State(state): State<AppState>,
    user: CurrentUser,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !user.0.is_admin {
        return redirect("/");
    }
    let users = {
        let conn = db_conn(&state);
        db::list_users(&conn)
    };
    let mut ctx = base_context(Some(&user.0));
    ctx.insert(
        "users",
        &users.iter().map(|u| user_row(u, user.0.id)).collect::<Vec<_>>(),
    );
    ctx.insert("active", &"settings");
    ctx.insert("settings_active", &"users");
    ctx.insert("flash", &flash_message(query.get("msg")));
    ctx.insert("flash_error", &flash_error(query.get("error")));
    html(&state, "admin_users.html", ctx)
}

/// `POST /admin/users`: admins create additional accounts.
async fn admin_create_user(
    State(state): State<AppState>,
    user: CurrentUser,
    Form(form): Form<CreateUserForm>,
) -> Response {
    if !user.0.is_admin {
        return redirect("/");
    }
    let username = form.username.trim();
    if !valid_username(username) {
        return redirect_flash("/settings/users", None, Some("username_invalid"));
    }
    if form.password.len() < 8 {
        return redirect_flash("/settings/users", None, Some("password_short"));
    }
    let is_admin = form.is_admin.is_some();
    let hash = match auth::hash_password(&form.password) {
        Ok(h) => h,
        Err(_) => return redirect_flash("/settings/users", None, Some("server_error")),
    };

    let outcome = {
        let conn = db_conn(&state);
        if db::get_user_by_username(&conn, username).is_some() {
            Err("username_taken".to_string())
        } else {
            db::create_user(&conn, username, &hash, is_admin)
                .map(|_| ())
                .map_err(|_| "server_error".to_string())
        }
    };
    match outcome {
        Ok(()) => redirect_flash("/settings/users", Some("user_created"), None),
        Err(code) => redirect_flash("/settings/users", None, Some(&code)),
    }
}

/// `GET /backups`: list every backup the current user may download.
/// `GET /repos/{id}`: a single repository with its info and force-push backups.
async fn repo_detail(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<i64>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let repo = {
        let conn = db_conn(&state);
        db::get_repo_for_user(&conn, id, user.0.id)
    };
    let Some(repo) = repo else {
        return redirect_flash("/", None, Some("not_found"));
    };
    let (repo_row, backups) = {
        let conn = db_conn(&state);
        let count = db::backup_counts_by_repo(&conn)
            .get(&repo.id)
            .copied()
            .unwrap_or(0);
        let backups = db::list_backups_for_repo(&conn, repo.id)
            .iter()
            .map(backup_row_view)
            .collect::<Vec<_>>();
        (repo_view(&repo, count, state.progress.get(repo.id)), backups)
    };
    let branches = branch_options(&repo);
    let mut ctx = base_context(Some(&user.0));
    ctx.insert("repo", &repo_row);
    ctx.insert("backups", &backups);
    ctx.insert("branches", &branches);
    ctx.insert("flash", &flash_message(query.get("msg")));
    ctx.insert("flash_error", &flash_error(query.get("error")));
    html(&state, "repo.html", ctx)
}

/// Render the HTML fragment a connected websocket client watches. `None` means
/// the underlying repo no longer exists; the client keeps its current DOM
/// until the next render or a page reload.
fn live_fragment(
    state: &AppState,
    view: &str,
    repo_id: Option<i64>,
    user_id: i64,
) -> Option<String> {
    let conn = db_conn(state);
    if view == "repo" {
        let id = repo_id?;
        let repo = db::get_repo_for_user(&conn, id, user_id)?;
        let count = db::backup_counts_by_repo(&conn)
            .get(&repo.id)
            .copied()
            .unwrap_or(0);
        let mut ctx = Context::new();
        ctx.insert("repo", &repo_view(&repo, count, state.progress.get(repo.id)));
        // Without `branches` the fragment fails to render and the page never updates.
        ctx.insert("branches", &branch_options(&repo));
        ctx.insert(
            "backups",
            &db::list_backups_for_repo(&conn, repo.id)
                .iter()
                .map(backup_row_view)
                .collect::<Vec<_>>(),
        );
        state.tera.render("partials/repo_live.html", &ctx).ok()
    } else {
        let repos = db::list_repos_for_user(&conn, user_id);
        let counts = db::backup_counts_by_repo(&conn);
        let mut ctx = Context::new();
        ctx.insert(
            "repos",
            &repos
                .iter()
                .map(|r| repo_view(r, *counts.get(&r.id).unwrap_or(&0), state.progress.get(r.id)))
                .collect::<Vec<_>>(),
        );
        ctx.insert("repo_count", &repos.len());
        state.tera.render("partials/dashboard_live.html", &ctx).ok()
    }
}

/// `GET /ws`: live status updates. Upgrades to a websocket and pushes a
/// freshly rendered HTML fragment (the dashboard list or a repo's detail
/// section) whenever repo state changes, so pages stay current without a
/// reload. The client says which fragment it watches via `?view=` (and `?id=`
/// for the repo view).
async fn ws_status(
    ws: WebSocketUpgrade,
    user: CurrentUser,
    Query(query): Query<HashMap<String, String>>,
    State(state): State<AppState>,
) -> Response {
    let view = query.get("view").cloned().unwrap_or_default();
    let repo_id = query.get("id").and_then(|v| v.parse::<i64>().ok());
    let user_id = user.0.id;
    ws.on_upgrade(move |socket| ws_socket(socket, state, user_id, view, repo_id))
}

async fn ws_socket(
    socket: WebSocket,
    state: AppState,
    user_id: i64,
    view: String,
    repo_id: Option<i64>,
) {
    let (mut sink, mut stream) = socket.split();
    let mut events = state.events.subscribe();

    if let Some(html) = live_fragment(&state, &view, repo_id, user_id) {
        if sink.send(Message::Text(html.into())).await.is_err() {
            return;
        }
    }

    loop {
        tokio::select! {
            event = events.recv() => match event {
                Ok(()) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return,
            },
            msg = stream.next() => match msg {
                Some(Ok(Message::Close(_))) | None => return,
                Some(Ok(_)) => {}
                Some(Err(_)) => return,
            },
        }
        if let Some(html) = live_fragment(&state, &view, repo_id, user_id) {
            if sink.send(Message::Text(html.into())).await.is_err() {
                return;
            }
        }
    }
}

/// `POST /repos/{id}/scope`: pick which branches a repo mirrors: all of
/// them, one specific branch, or just its default branch. Applied on re-sync.
async fn update_repo_scope(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<i64>,
    Form(form): Form<ScopeForm>,
) -> Response {
    let scope = match form.branch_scope.trim() {
        "all" => "all",
        "specific" => "specific",
        _ => "default",
    };
    // "specific" needs a branch; without one, fall back to the default scope.
    let branch_name = if scope == "specific" {
        form.branch_name.trim()
    } else {
        ""
    };
    let scope = if scope == "specific" && branch_name.is_empty() {
        "default"
    } else {
        scope
    };
    let updated = {
        let conn = db_conn(&state);
        db::get_repo_for_user(&conn, id, user.0.id).is_some()
            && db::update_repo_scope(&conn, id, scope, branch_name).is_ok()
    };
    if !updated {
        return redirect_flash("/", None, Some("not_found"));
    }
    // Re-sync immediately so the repo page reflects the new scope.
    let repo = {
        let conn = db_conn(&state);
        db::get_repo_for_user(&conn, id, user.0.id)
    };
    if let Some(repo) = repo {
        scanner::trigger_sync(state.clone(), repo);
    }
    redirect_flash(&format!("/repos/{id}"), Some("scope_updated"), None)
}

/// `GET /repos/{id}/archive`: download the current mirror state as a zip,
/// like GitHub's "Download ZIP". Generated on demand from the last synced HEAD.
async fn download_archive(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<i64>,
) -> Response {
    let repo = {
        let conn = db_conn(&state);
        db::get_repo_for_user(&conn, id, user.0.id)
    };
    let Some(repo) = repo else {
        return not_found();
    };
    // An uncloned mirror can't be archived; flash back instead of a bare 500.
    let bytes = match git::archive_zip(std::path::Path::new(&repo.path)) {
        Ok(bytes) => bytes,
        Err(_) => {
            return redirect_flash(&format!("/repos/{id}"), None, Some("server_error"))
        }
    };
    let stem = if repo.branch.is_empty() {
        repo.name.clone()
    } else {
        format!("{}-{}", repo.name, repo.branch)
    };
    let filename = format!("{}.zip", git::sanitize(&stem));
    Response::builder()
        .header(CONTENT_TYPE, "application/zip")
        .header(
            "Content-Disposition",
            format!("attachment; filename=\"{filename}\""),
        )
        .body(Body::from(bytes))
        .expect("valid download response")
        .into_response()
}

/// `GET /backups/{id}`: serve a backup bundle as a download.
async fn download_backup(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<i64>,
) -> Response {
    let backup = {
        let conn = db_conn(&state);
        db::get_backup_with_owner(&conn, id)
    };
    match backup {
        Some((backup, owner_id)) if owner_id == user.0.id || user.0.is_admin => {
            match std::fs::read(&backup.path) {
                Ok(bytes) => Response::builder()
                    .header(CONTENT_TYPE, "application/octet-stream")
                    .header(
                        "Content-Disposition",
                        format!("attachment; filename=\"{}\"", backup.filename),
                    )
                    .body(Body::from(bytes))
                    .expect("valid download response")
                    .into_response(),
                Err(_) => not_found(),
            }
        }
        _ => not_found(),
    }
}

/// `GET /settings/account`: profile, password change and account deletion.
async fn account_page(
    State(state): State<AppState>,
    user: CurrentUser,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let mut ctx = base_context(Some(&user.0));
    ctx.insert("user_created", &format_date(user.0.created_at));
    ctx.insert("active", &"settings");
    ctx.insert("settings_active", &"account");
    ctx.insert("flash", &flash_message(query.get("msg")));
    ctx.insert("flash_error", &flash_error(query.get("error")));
    html(&state, "account.html", ctx)
}

/// `POST /settings/account/password`: change the signed-in user's password.
async fn change_password(
    State(state): State<AppState>,
    user: CurrentUser,
    Form(form): Form<ChangePasswordForm>,
) -> Response {
    if !auth::verify_password(&form.current_password, &user.0.password_hash) {
        return redirect_flash("/settings/account", None, Some("wrong_password"));
    }
    if form.new_password.len() < 8 {
        return redirect_flash("/settings/account", None, Some("password_short"));
    }
    if form.new_password != form.new_password_confirm {
        return redirect_flash("/settings/account", None, Some("password_mismatch"));
    }
    let hash = match auth::hash_password(&form.new_password) {
        Ok(h) => h,
        Err(_) => return redirect_flash("/settings/account", None, Some("server_error")),
    };
    let outcome = {
        let conn = db_conn(&state);
        db::update_user_password(&conn, user.0.id, &hash)
    };
    match outcome {
        Ok(()) => redirect_flash("/settings/account", Some("password_updated"), None),
        Err(_) => redirect_flash("/settings/account", None, Some("server_error")),
    }
}

/// `POST /settings/account/delete`: delete the signed-in user and all their data.
async fn delete_account(State(state): State<AppState>, user: CurrentUser) -> Response {
    // The last admin must not be able to delete their own account.
    if user.0.is_admin {
        let admins = {
            let conn = db_conn(&state);
            db::admin_count(&conn)
        };
        if admins <= 1 {
            return redirect_flash("/settings/account", None, Some("last_admin"));
        }
    }
    // Remove each repo's bundles and clone; the rest cascades with the user row.
    let repos = {
        let conn = db_conn(&state);
        db::list_repos_for_user(&conn, user.0.id)
    };
    for repo in &repos {
        let paths = {
            let conn = db_conn(&state);
            db::backup_paths_for_repo(&conn, repo.id)
        };
        for path in paths {
            let _ = std::fs::remove_file(path);
        }
        let _ = std::fs::remove_dir_all(std::path::Path::new(&repo.path));
        {
            let conn = db_conn(&state);
            let _ = db::delete_repo(&conn, repo.id);
        }
    }
    let outcome = {
        let conn = db_conn(&state);
        db::delete_user(&conn, user.0.id)
    };
    match outcome {
        Ok(()) => redirect_cookie("/login?msg=account_deleted", auth::cleared_session_cookie()),
        Err(_) => redirect_flash("/settings/account", None, Some("server_error")),
    }
}

/// `GET /settings`: entry point into the settings area.
async fn settings_root() -> Response {
    redirect("/settings/account")
}

/// Legacy URL from before the settings restructure.
async fn legacy_account() -> Response {
    redirect("/settings/account")
}

/// Legacy URL from before the settings restructure.
async fn legacy_users() -> Response {
    redirect("/settings/users")
}

/// `GET /settings/credentials`: the user's stored git credentials.
async fn credentials_page(
    State(state): State<AppState>,
    user: CurrentUser,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let creds = {
        let conn = db_conn(&state);
        db::list_credentials(&conn, user.0.id)
    };
    let mut ctx = base_context(Some(&user.0));
    ctx.insert("active", &"settings");
    ctx.insert("settings_active", &"credentials");
    ctx.insert("has_credentials", &!creds.is_empty());
    ctx.insert(
        "creds",
        &creds
            .iter()
            .map(|c| CredItem {
                id: c.id,
                name: c.name.clone(),
                username: c.username.clone(),
                updated: humanize_time(Some(c.updated_at)),
            })
            .collect::<Vec<_>>(),
    );
    ctx.insert("flash", &flash_message(query.get("msg")));
    ctx.insert("flash_error", &flash_error(query.get("error")));
    html(&state, "credentials.html", ctx)
}

/// `POST /settings/credentials`: store or update the user's git credentials.
async fn save_credentials(
    State(state): State<AppState>,
    user: CurrentUser,
    Form(form): Form<CredentialsForm>,
) -> Response {
    let username = form.username.trim();
    let name = form.name.trim();
    if name.is_empty() || name.len() > 256 {
        return redirect_flash("/settings/credentials", None, Some("cred_name_missing"));
    }
    if username.is_empty() || username.len() > 256 {
        return redirect_flash("/settings/credentials", None, Some("cred_username_missing"));
    }
    let existing_id = match form.id.as_deref().unwrap_or("").trim() {
        "" => None,
        raw => match raw.parse::<i64>() {
            Ok(id) => Some(id),
            Err(_) => {
                return redirect_flash("/settings/credentials", None, Some("server_error"))
            }
        },
    };
    let existing = existing_id
        .map(|id| db::get_credential_for_user(&db_conn(&state), id, user.0.id))
        .flatten();
    if existing_id.is_some() && existing.is_none() {
        return redirect_flash("/settings/credentials", None, Some("server_error"));
    }
    if db::credential_name_exists(&db_conn(&state), user.0.id, name, existing_id) {
        return redirect_flash("/settings/credentials", None, Some("cred_name_taken"));
    }
    // An empty password on an existing record means "keep the current secret".
    let secret = if form.password.is_empty() {
        match &existing {
            Some(c) => c.secret.clone(),
            None => {
                return redirect_flash("/settings/credentials", None, Some("cred_password_required"))
            }
        }
    } else {
        form.password.clone()
    };
    let outcome = db::upsert_credential(
        &db_conn(&state),
        user.0.id,
        existing_id,
        name,
        username,
        &secret,
    );
    match outcome {
        Ok(()) => redirect_flash("/settings/credentials", Some("credentials_saved"), None),
        Err(_) => redirect_flash("/settings/credentials", None, Some("server_error")),
    }
}

/// `POST /settings/credentials/delete`: remove one stored git credential.
async fn delete_credentials(
    State(state): State<AppState>,
    user: CurrentUser,
    Form(form): Form<DeleteCredForm>,
) -> Response {
    let id = match form.credential_id.trim().parse::<i64>() {
        Ok(id) => id,
        Err(_) => {
            return redirect_flash("/settings/credentials", None, Some("server_error"))
        }
    };
    let outcome = {
        let conn = db_conn(&state);
        db::delete_credentials(&conn, user.0.id, id)
    };
    match outcome {
        Ok(()) => redirect_flash("/settings/credentials", Some("credentials_removed"), None),
        Err(_) => redirect_flash("/settings/credentials", None, Some("server_error")),
    }
}

fn not_found() -> Response {
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .body(Body::from("Not found"))
        .expect("valid 404 response")
}

// ------------------------------------------------------------- static + health

async fn serve_css() -> Response {
    Response::builder()
        .header(CONTENT_TYPE, "text/css; charset=utf-8")
        .body(Body::from(APP_CSS))
        .expect("valid css response")
}

async fn serve_js() -> Response {
    Response::builder()
        .header(CONTENT_TYPE, "application/javascript; charset=utf-8")
        .body(Body::from(ALPINE_JS))
        .expect("valid js response")
}

async fn serve_favicon() -> Response {
    Response::builder()
        .header(CONTENT_TYPE, "image/svg+xml")
        .body(Body::from(FAVICON_SVG))
        .expect("valid favicon response")
}

async fn healthz() -> &'static str {
    "ok"
}

// --------------------------------------------------------------------- routing

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(dashboard))
        .route("/login", get(login_page).post(login_submit))
        .route("/register", get(register_page).post(register_submit))
        .route("/logout", post(logout))
        .route("/settings", get(settings_root))
        .route("/settings/account", get(account_page))
        .route("/settings/account/password", post(change_password))
        .route("/settings/account/delete", post(delete_account))
        .route("/settings/credentials", get(credentials_page).post(save_credentials))
        .route("/settings/credentials/delete", post(delete_credentials))
        .route("/repos", post(add_repo))
        .route("/repos/{id}", get(repo_detail))
        .route("/repos/{id}/scope", post(update_repo_scope))
        .route("/repos/{id}/archive", get(download_archive))
        .route("/repos/{id}/sync", post(sync_now))
        .route("/repos/{id}/delete", post(delete_repo))
        .route("/settings/users", get(admin_users_page).post(admin_create_user))
        .route("/account", get(legacy_account))
        .route("/admin/users", get(legacy_users))
        .route("/ws", get(ws_status))
        .route("/backups/{id}", get(download_backup))
        .route("/static/app.css", get(serve_css))
        .route("/static/alpine.js", get(serve_js))
        .route("/static/favicon.svg", get(serve_favicon))
        .route("/healthz", get(healthz))
        .with_state(state)
}
