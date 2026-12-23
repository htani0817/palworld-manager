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
    /// ログインの照合を始める前に 1 回分を数え、その接続元の回数を返す。上限に達していたら None。
    /// 照合のあとに数えると、同時に送られた分が全部通ってしまう。
    fn begin_attempt(&self, ip: &str) -> Option<u32> {
        let mut f = self.failures.lock().unwrap();
        f.retain(|_, (_, at)| at.elapsed() < LOCKOUT);
        let e = f.entry(ip.to_string()).or_insert((0, Instant::now()));
        if e.0 >= MAX_FAILURES {
            return None;
        }
        *e = (e.0 + 1, Instant::now());
        Some(e.0)
    }
    /// ログインできた接続元の回数を消す。
    fn clear_attempts(&self, ip: &str) {
        self.failures.lock().unwrap().remove(ip);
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

/// 利用者が https で開いているか。nginx が渡す X-Forwarded-Proto で見る。
/// 偽の値を送られても、送った本人の cookie に Secure が付くだけで、ほかの人には影響しない。
pub fn is_https(headers: &HeaderMap) -> bool {
    headers.get("x-forwarded-proto").and_then(|v| v.to_str().ok()).is_some_and(|s| s.trim().eq_ignore_ascii_case("https"))
}

fn cookie(value: &str, max_age: u64, https: bool) -> HeaderValue {
    // LAN から http で開くときに Secure を付けると、ブラウザーが cookie を捨ててログインできない
    let secure = if https { "; Secure" } else { "" };
    HeaderValue::from_str(&format!("{COOKIE_NAME}={value}; Path=/; HttpOnly; SameSite=Strict; Max-Age={max_age}{secure}")).unwrap()
}

pub fn session_cookie(token: &str, https: bool) -> HeaderValue {
    cookie(token, SESSION_TTL.as_secs(), https)
}

fn clear_cookie(https: bool) -> HeaderValue {
    cookie("", 0, https)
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

/// 管理画面と同じ接続先から来たリクエストか。Origin の無いもの（curl など）は通す。
fn is_same_origin(h: &HeaderMap) -> bool {
    if h.get("sec-fetch-site").and_then(|v| v.to_str().ok()) == Some("cross-site") {
        return false;
    }
    let Some(origin) = h.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else { return true };
    let origin_host = origin.split("://").nth(1).unwrap_or("");
    let host = h.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
    !origin_host.is_empty() && origin_host.eq_ignore_ascii_case(host)
}

/// 書き込み系のリクエストと WebSocket は、管理画面と同じ接続先から来たものだけ通す。
/// WebSocket は GET で始まり、ブラウザーの同一オリジン制限も効かないので、ここで確かめる。
pub async fn origin_guard(req: Request, next: Next) -> Response {
    let read_only = matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS);
    let checked = !read_only || req.uri().path().starts_with("/ws/");
    if checked && !is_same_origin(req.headers()) {
        return ApiError::new(403, "管理画面と同じ接続先から操作してください").into_response();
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
    let hash = app.config().password_hash.clone();
    if hash.is_empty() {
        return Err(ApiError::new(409, "初期設定が終わっていません"));
    }
    let ip = client_ip(&headers);
    let Some(count) = app.auth.begin_attempt(&ip) else {
        return Err(ApiError::new(429, "ログインの失敗が続いたため、1分ほど待ってからやり直してください"));
    };
    let pw = req.password;
    let ok = tokio::task::spawn_blocking(move || verify_password(&pw, &hash)).await.unwrap_or(false);
    if !ok {
        tracing::warn!("ログインに失敗しました（接続元 {ip}、{count} 回目）");
        if count >= MAX_FAILURES {
            tracing::warn!("失敗が続いたため、接続元 {ip} のログインを {} 秒止めます", LOCKOUT.as_secs());
        }
        return Err(ApiError::new(401, "パスワードが違います"));
    }
    app.auth.clear_attempts(&ip);
    let token = app.auth.create_session();
    let mut res = util::json_no_store(StatusCode::OK, json!({ "result": "ok" }));
    res.headers_mut().insert(header::SET_COOKIE, session_cookie(&token, is_https(&headers)));
    Ok(res)
}

pub async fn logout(State(app): State<App>, headers: HeaderMap) -> Response {
    if let Some(t) = session_token(&headers) {
        app.auth.remove(&t);
    }
    let mut res = util::json_no_store(StatusCode::OK, json!({ "result": "ok" }));
    res.headers_mut().insert(header::SET_COOKIE, clear_cookie(is_https(&headers)));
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

    fn headers(items: &[(&'static str, &str)]) -> HeaderMap {
        items.iter().map(|(k, v)| (header::HeaderName::from_static(k), HeaderValue::from_str(v).unwrap())).collect()
    }

    #[test]
    fn cookie_is_secure_only_over_https() {
        assert!(is_https(&headers(&[("x-forwarded-proto", "https")])));
        assert!(!is_https(&headers(&[("x-forwarded-proto", "http")])));
        assert!(!is_https(&HeaderMap::new()));
        for (https, value) in [(true, session_cookie("t", true)), (true, clear_cookie(true)), (false, session_cookie("t", false)), (false, clear_cookie(false))] {
            assert_eq!(value.to_str().unwrap().contains("; Secure"), https);
        }
    }

    #[test]
    fn origin_must_match_host() {
        let host = ("host", "pal.example.com");
        assert!(is_same_origin(&headers(&[host])));
        assert!(is_same_origin(&headers(&[host, ("origin", "https://pal.example.com")])));
        assert!(!is_same_origin(&headers(&[host, ("origin", "https://other.example.com")])));
        assert!(!is_same_origin(&headers(&[host, ("origin", "null")])));
        assert!(!is_same_origin(&headers(&[host, ("sec-fetch-site", "cross-site")])));
        // ポートが違えば別の接続先
        assert!(!is_same_origin(&headers(&[("host", "192.0.2.1:8080"), ("origin", "http://192.0.2.1:3000")])));
    }

    #[test]
    fn attempts_are_counted_before_the_password_check() {
        let auth = AuthState::default();
        // 照合の結果を待たずに続けて送っても、上限までしか始められない
        let started = (0..20).filter(|_| auth.begin_attempt("192.0.2.1").is_some()).count();
        assert_eq!(started, MAX_FAILURES as usize);
        assert_eq!(auth.begin_attempt("192.0.2.2"), Some(1));
        auth.clear_attempts("192.0.2.1");
        assert_eq!(auth.begin_attempt("192.0.2.1"), Some(1));
    }

    #[test]
    fn hash_and_verify() {
        let h = hash_password("correct horse").unwrap();
        assert!(verify_password("correct horse", &h));
        assert!(!verify_password("wrong", &h));
    }
}
