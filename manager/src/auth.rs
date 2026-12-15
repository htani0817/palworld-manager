//! ログイン（パスワード + セッション cookie）と、同一オリジン確認。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;

use crate::state::App;
use crate::util::{self, ApiError, ApiResult, JsonBody};

pub const COOKIE_NAME: &str = "pm_session";
const SESSION_TTL: Duration = Duration::from_secs(7 * 24 * 3600);
const MAX_FAILURES: u32 = 5;
const LOCKOUT: Duration = Duration::from_secs(60);
pub const MIN_PASSWORD_LEN: usize = 8;

#[derive(Default)]
pub struct AuthState {
    sessions: Mutex<HashMap<String, Instant>>,
    failures: Mutex<HashMap<String, (u32, Instant)>>,
    pub setup_token: Mutex<Option<String>>,
}

impl AuthState {
    pub fn create_session(&self) -> String {
        let token = util::random_hex(32);
        let mut s = self.sessions.lock().unwrap();
        let now = Instant::now();
        s.retain(|_, exp| *exp > now);
        s.insert(token.clone(), now + SESSION_TTL);
        token
    }
    pub fn valid(&self, token: &str) -> bool {
        let s = self.sessions.lock().unwrap();
        s.get(token).map(|exp| *exp > Instant::now()).unwrap_or(false)
    }
    pub fn remove(&self, token: &str) {
        self.sessions.lock().unwrap().remove(token);
    }
    /// パスワード変更時など、すべてのセッションを無効にする（except は残す）。
    pub fn clear_except(&self, except: Option<&str>) {
        let mut s = self.sessions.lock().unwrap();
        s.retain(|k, _| Some(k.as_str()) == except);
    }
}

pub fn hash_password(pw: &str) -> Result<String, String> {
    let mut salt_bytes = [0u8; 16];
    getrandom::fill(&mut salt_bytes).map_err(|e| e.to_string())?;
    let salt = SaltString::encode_b64(&salt_bytes).map_err(|e| e.to_string())?;
    Argon2::default()
        .hash_password(pw.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| e.to_string())
}

pub fn verify_password(pw: &str, hash: &str) -> bool {
    match PasswordHash::new(hash) {
        Ok(h) => Argon2::default().verify_password(pw.as_bytes(), &h).is_ok(),
        Err(_) => false,
    }
}

/// パスワードの最低条件。満たさないときはエラー文を返す。
pub fn check_password_policy(pw: &str, label: &str) -> Result<(), ApiError> {
    if pw.chars().count() < MIN_PASSWORD_LEN {
        return Err(ApiError::new(400, format!("{label}は{MIN_PASSWORD_LEN}文字以上にしてください")));
    }
    Ok(())
}

pub fn session_token(headers: &HeaderMap) -> Option<String> {
    for v in headers.get_all(header::COOKIE) {
        let Ok(s) = v.to_str() else { continue };
        for part in s.split(';') {
            let part = part.trim();
            if let Some(val) = part.strip_prefix(&format!("{COOKIE_NAME}=")) {
                return Some(val.to_string());
            }
        }
    }
    None
}

pub fn session_cookie(token: &str) -> HeaderValue {
    HeaderValue::from_str(&format!(
        "{COOKIE_NAME}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}",
        SESSION_TTL.as_secs()
    ))
    .unwrap()
}

fn clear_cookie() -> HeaderValue {
    HeaderValue::from_str(&format!("{COOKIE_NAME}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0")).unwrap()
}

fn client_ip(headers: &HeaderMap) -> String {
    headers
        .get("x-real-ip")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "local".into())
}

pub fn is_authenticated(app: &App, headers: &HeaderMap) -> bool {
    session_token(headers).map(|t| app.auth.valid(&t)).unwrap_or(false)
}

// ── ミドルウェア ─────────────────────────────────────────────────

/// 書き込み系のリクエストは、管理画面と同じ接続先から来たものだけ通す（CSRF 対策）。
pub async fn origin_guard(req: Request, next: Next) -> Response {
    if !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS) {
        let h = req.headers();
        if h.get("sec-fetch-site").and_then(|v| v.to_str().ok()) == Some("cross-site") {
            return ApiError::new(403, "管理画面と同じ接続先から操作してください").into_response();
        }
        if let Some(origin) = h.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
            let origin_host = origin.split("://").nth(1).unwrap_or("");
            let host = h.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
            if origin == "null" || !origin_host.eq_ignore_ascii_case(host) {
                return ApiError::new(403, "管理画面と同じ接続先から操作してください").into_response();
            }
        }
    }
    next.run(req).await
}

/// 構成図の画像。内部の IP やホスト名が写るので、ログインしている人にだけ配る。
/// 本番は nginx が /api/auth/check で確かめ、開発用に manager が画面を配るときはここで止める。
pub fn is_private_asset(path: &str) -> bool {
    matches!(path, "/assets/diagram.png" | "/assets/diagram.webp")
}

/// /api と /ws はログインが必要。ログイン前に使えるのは認証と初期設定だけ。
pub async fn require_auth(State(app): State<App>, req: Request, next: Next) -> Response {
    let path = req.uri().path();
    let public = path.starts_with("/api/auth/")
        || ((path == "/api/setup" || path == "/api/setup/status") && !app.config().setup_completed());
    let protected = path.starts_with("/api/") || path.starts_with("/ws/") || is_private_asset(path);
    if protected && !public && !is_authenticated(&app, req.headers()) {
        return ApiError::new(401, "ログインしてください").into_response();
    }
    next.run(req).await
}

// ── ハンドラー ───────────────────────────────────────────────────

pub async fn auth_state(State(app): State<App>, headers: HeaderMap) -> Response {
    let body = json!({
        "setup_completed": app.config().setup_completed(),
        "authenticated": is_authenticated(&app, &headers),
    });
    util::json_no_store(StatusCode::OK, body)
}

/// nginx の auth_request から呼ぶ。ログイン済みなら 204、そうでなければ 401（本文なし）。
pub async fn auth_check(State(app): State<App>, headers: HeaderMap) -> Response {
    let status = if is_authenticated(&app, &headers) { StatusCode::NO_CONTENT } else { StatusCode::UNAUTHORIZED };
    let mut res = status.into_response();
    res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

#[derive(Deserialize)]
pub struct LoginReq {
    password: String,
}

pub async fn login(State(app): State<App>, headers: HeaderMap, JsonBody(req): JsonBody<LoginReq>) -> ApiResult<Response> {
    let ip = client_ip(&headers);
    {
        let mut f = app.auth.failures.lock().unwrap();
        f.retain(|_, (_, at)| at.elapsed() < LOCKOUT);
        if let Some((n, _)) = f.get(&ip) {
            if *n >= MAX_FAILURES {
                return Err(ApiError::new(429, "ログインの失敗が続いたため、1分ほど待ってからやり直してください"));
            }
        }
    }
    let hash = app.config().password_hash.clone();
    if hash.is_empty() {
        return Err(ApiError::new(409, "初期設定が終わっていません"));
    }
    let pw = req.password;
    let ok = tokio::task::spawn_blocking(move || verify_password(&pw, &hash)).await.unwrap_or(false);
    if !ok {
        let mut f = app.auth.failures.lock().unwrap();
        let e = f.entry(ip).or_insert((0, Instant::now()));
        e.0 += 1;
        e.1 = Instant::now();
        return Err(ApiError::new(401, "パスワードが違います"));
    }
    app.auth.failures.lock().unwrap().remove(&ip);
    let token = app.auth.create_session();
    let mut res = util::json_no_store(StatusCode::OK, json!({ "result": "ok" }));
    res.headers_mut().insert(header::SET_COOKIE, session_cookie(&token));
    Ok(res)
}

pub async fn logout(State(app): State<App>, headers: HeaderMap) -> Response {
    if let Some(t) = session_token(&headers) {
        app.auth.remove(&t);
    }
    let mut res = util::json_no_store(StatusCode::OK, json!({ "result": "ok" }));
    res.headers_mut().insert(header::SET_COOKIE, clear_cookie());
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_assets_are_only_the_diagram() {
        assert!(is_private_asset("/assets/diagram.png"));
        assert!(is_private_asset("/assets/diagram.webp"));
        assert!(!is_private_asset("/assets/worldmap.png"));
        assert!(!is_private_asset("/assets/diagram.png.bak"));
    }

    #[test]
    fn hash_and_verify() {
        let h = hash_password("correct horse").unwrap();
        assert!(verify_password("correct horse", &h));
        assert!(!verify_password("wrong", &h));
    }
}
