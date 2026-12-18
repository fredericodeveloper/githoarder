//! Authentication: Argon2id password hashing, session cookies and the
//! `CurrentUser` request extractor.

use argon2::{
    password_hash::{phc::PasswordHash, PasswordHasher, PasswordVerifier},
    Algorithm, Argon2, Params, Version,
};
use axum::body::Body;
use axum::extract::FromRequestParts;
use axum::http::header::{COOKIE, LOCATION};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};

use crate::db::{self, User};
use crate::AppState;

pub const SESSION_COOKIE: &str = "githoarder_session";
/// Sessions last seven days.
pub const SESSION_TTL_SECS: i64 = 7 * 24 * 60 * 60;

/// Argon2id (v19) with the library's recommended parameters.
fn argon2id() -> Argon2<'static> {
    Argon2::new(Algorithm::Argon2id, Version::V0x13, Params::default())
}

/// Hash a password into a PHC string (`$argon2id$v=19$...`).
pub fn hash_password(password: &str) -> Result<String, String> {
    argon2id()
        .hash_password(password.as_bytes())
        .map(|h| h.to_string())
        .map_err(|e| format!("password hashing failed: {e}"))
}

/// Verify a plaintext password against a stored PHC hash.
pub fn verify_password(password: &str, hash: &str) -> bool {
    match PasswordHash::new(hash) {
        Ok(parsed) => argon2id()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok(),
        Err(_) => false,
    }
}

pub fn session_cookie(token: &str, max_age: i64) -> String {
    format!(
        "{SESSION_COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={max_age}"
    )
}

pub fn cleared_session_cookie() -> String {
    format!("{SESSION_COOKIE}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0")
}

/// Pull the session token out of the request's `Cookie` header.
fn read_session_token(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(COOKIE)?.to_str().ok()?;
    for pair in raw.split(';') {
        let mut kv = pair.splitn(2, '=');
        let key = kv.next()?.trim();
        let value = kv.next()?.trim();
        if key == SESSION_COOKIE {
            return Some(value.to_string());
        }
    }
    None
}

/// Request extractor that yields the authenticated user. Unauthenticated
/// requests are rejected with a redirect to the login page.
pub struct CurrentUser(pub User);

/// Rejection type for [`CurrentUser`]: sends the browser to `/login`.
pub struct AuthRejection;

impl IntoResponse for AuthRejection {
    fn into_response(self) -> Response {
        Response::builder()
            .status(StatusCode::SEE_OTHER)
            .header(LOCATION, "/login")
            .body(Body::empty())
            .expect("valid redirect response")
    }
}

impl FromRequestParts<AppState> for CurrentUser {
    type Rejection = AuthRejection;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        let token = read_session_token(&parts.headers).ok_or(AuthRejection)?;
        // The guard lives in this synchronous helper so the future stays Send.
        match current_user(state, &token) {
            Some(user) => Ok(CurrentUser(user)),
            None => Err(AuthRejection),
        }
    }
}

fn current_user(state: &AppState, token: &str) -> Option<User> {
    let conn = state.db.lock().expect("database lock poisoned");
    db::user_for_session(&conn, token)
}

/// Convenience for optional-auth pages: resolve the session cookie (if any)
/// straight to a user.
pub fn session_user(state: &AppState, headers: &HeaderMap) -> Option<User> {
    let token = read_session_token(headers)?;
    current_user(state, &token)
}

/// Expose the raw session token from request headers (used by logout).
pub fn token_from_headers(headers: &HeaderMap) -> Option<String> {
    read_session_token(headers)
}
