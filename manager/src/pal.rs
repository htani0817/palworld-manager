//! Palworld REST API クライアント（http://host:port/v1/api、Basic 認証 admin:AdminPassword）。

use std::time::Duration;

use serde_json::{json, Value};

use crate::state::App;
use crate::util::ApiError;

#[derive(Debug)]
pub enum PalError {
    /// HTTP エラー応答（ステータス, 本文）
    Status(u16, String),
    Timeout,
    /// 200 だが JSON として読めない
    Invalid(String),
    /// 接続できない（停止中など）
    Connect(String),
}

impl std::fmt::Display for PalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PalError::Status(c, t) => write!(f, "HTTP {c} {t}"),
            PalError::Timeout => write!(f, "タイムアウトしました"),
            PalError::Invalid(e) => write!(f, "Palworld API が解釈できないレスポンスを返しました: {e}"),
            PalError::Connect(e) => write!(f, "接続できません: {e}"),
        }
    }
}

impl PalError {
    /// 画面向けの HTTP エラーへ変換する（routers/server.py の _pal_error と同じ文言）。
    pub fn to_api(&self) -> ApiError {
        match self {
            PalError::Status(c, t) => ApiError::new(502, format!("Palworld API エラー: {c} {t}")),
            PalError::Timeout => ApiError::new(504, "Palworld API がタイムアウトしました"),
            PalError::Invalid(e) => {
                ApiError::new(502, format!("Palworld API が解釈できないレスポンスを返しました: {e}"))
            }
            PalError::Connect(_) => {
                ApiError::new(502, "Palworld API に接続できません（サーバが停止している可能性があります）")
            }
        }
    }
}

fn map_err(e: reqwest::Error) -> PalError {
    if e.is_timeout() {
        PalError::Timeout
    } else {
        PalError::Connect(e.to_string())
    }
}

impl App {
    async fn pal_request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
        timeout: Duration,
    ) -> Result<String, PalError> {
        let (base, password) = {
            let c = self.config();
            (c.pal_base_url(), c.admin_password.clone())
        };
        let is_post = method == reqwest::Method::POST;
        let mut req = self
            .http
            .request(method, format!("{base}{path}"))
            .basic_auth("admin", Some(password))
            .timeout(timeout);
        if let Some(b) = body {
            req = req.json(&b);
        } else if is_post {
            // Palworld は Content-Length の無い POST を 411 で断る（/save、/stop）
            req = req.header(reqwest::header::CONTENT_LENGTH, 0);
        }
        let res = req.send().await.map_err(map_err)?;
        let status = res.status();
        let text = res.text().await.map_err(map_err)?;
        if !status.is_success() {
            let reason = status.canonical_reason().unwrap_or("");
            let detail = if text.is_empty() { reason.to_string() } else { text };
            return Err(PalError::Status(status.as_u16(), detail));
        }
        Ok(text)
    }

    async fn pal_get(&self, path: &str, timeout: Duration) -> Result<Value, PalError> {
        let text = self.pal_request(reqwest::Method::GET, path, None, timeout).await?;
        serde_json::from_str(&text).map_err(|e| PalError::Invalid(e.to_string()))
    }

    async fn pal_post(&self, path: &str, body: Option<Value>, timeout: Duration) -> Result<(), PalError> {
        self.pal_request(reqwest::Method::POST, path, body, timeout).await.map(|_| ())
    }

    pub async fn pal_info(&self) -> Result<Value, PalError> {
        self.pal_get("/info", Duration::from_secs(15)).await
    }
    pub async fn pal_players(&self) -> Result<Value, PalError> {
        self.pal_get("/players", Duration::from_secs(15)).await
    }
    pub async fn pal_settings(&self) -> Result<Value, PalError> {
        self.pal_get("/settings", Duration::from_secs(15)).await
    }
    pub async fn pal_metrics(&self) -> Result<Value, PalError> {
        self.pal_get("/metrics", Duration::from_secs(15)).await
    }
    pub async fn pal_game_data(&self) -> Result<Value, PalError> {
        self.pal_get("/game-data", Duration::from_secs(30)).await
    }
    pub async fn pal_announce(&self, message: &str) -> Result<(), PalError> {
        self.pal_post("/announce", Some(json!({ "message": message })), Duration::from_secs(15)).await
    }
    pub async fn pal_kick(&self, user_id: &str, message: &str) -> Result<(), PalError> {
        self.pal_post("/kick", Some(json!({ "userid": user_id, "message": message })), Duration::from_secs(15))
            .await
    }
    pub async fn pal_ban(&self, user_id: &str, message: &str) -> Result<(), PalError> {
        self.pal_post("/ban", Some(json!({ "userid": user_id, "message": message })), Duration::from_secs(15))
            .await
    }
    pub async fn pal_unban(&self, user_id: &str) -> Result<(), PalError> {
        self.pal_post("/unban", Some(json!({ "userid": user_id })), Duration::from_secs(15)).await
    }
    pub async fn pal_save(&self) -> Result<(), PalError> {
        self.pal_post("/save", None, Duration::from_secs(30)).await
    }
    pub async fn pal_shutdown(&self, wait_time: i64, message: &str) -> Result<(), PalError> {
        self.pal_post(
            "/shutdown",
            Some(json!({ "waittime": wait_time, "message": message })),
            Duration::from_secs(15),
        )
        .await
    }
    pub async fn pal_stop(&self) -> Result<(), PalError> {
        self.pal_post("/stop", None, Duration::from_secs(15)).await
    }
}
