//! 設定（data_dir/config.json）。初期設定画面と設定画面から書き換える。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::util;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub version: u32,
    /// 管理画面のログインパスワード（argon2 のハッシュ）
    pub password_hash: String,
    /// production なら本番表示、それ以外は検証表示
    pub env: String,
    pub pal_host: String,
    /// Palworld REST API のポート
    pub pal_port: u16,
    /// Palworld の AdminPassword（REST API の Basic 認証に使う）
    pub admin_password: String,
    pub timezone: String,
    pub discord_webhook_url: String,
    pub discord_lifecycle_webhook_url: String,
    pub service_name: String,
    pub server_dir: String,
    pub steamcmd_dir: String,
    /// ゲームの通信ポート（UDP）
    pub game_port: u16,
    /// PalServer.sh に渡す追加引数
    pub server_args: String,
    /// 初回導入時に PalWorldSettings.ini へ書くサーバー名
    pub server_name: String,
    /// 導入ジョブの状態: none / running / done / failed
    pub install_state: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: 1,
            password_hash: String::new(),
            env: "staging".into(),
            pal_host: "127.0.0.1".into(),
            pal_port: 8212,
            admin_password: String::new(),
            timezone: "Asia/Tokyo".into(),
            discord_webhook_url: String::new(),
            discord_lifecycle_webhook_url: String::new(),
            service_name: "palworld".into(),
            server_dir: "/opt/palworld/server".into(),
            steamcmd_dir: "/opt/palworld/steamcmd".into(),
            game_port: 8211,
            server_args: "-publiclobby".into(),
            server_name: "Palworld Server".into(),
            install_state: "none".into(),
        }
    }
}

impl Config {
    pub fn setup_completed(&self) -> bool {
        !self.password_hash.is_empty()
    }
    pub fn is_production(&self) -> bool {
        self.env == "production"
    }
    pub fn env_label(&self) -> &'static str {
        if self.is_production() { "[本番環境]" } else { "[検証環境]" }
    }
    pub fn env_color(&self) -> &'static str {
        if self.is_production() { "#c0392b" } else { "#e67e22" }
    }
    pub fn tz(&self) -> chrono_tz::Tz {
        util::parse_tz(&self.timezone)
    }
    pub fn pal_base_url(&self) -> String {
        format!("http://{}:{}/v1/api", self.pal_host, self.pal_port)
    }
    pub fn settings_ini(&self) -> PathBuf {
        Path::new(&self.server_dir).join("Pal/Saved/Config/LinuxServer/PalWorldSettings.ini")
    }
    pub fn default_settings_ini(&self) -> PathBuf {
        Path::new(&self.server_dir).join("DefaultPalWorldSettings.ini")
    }
    pub fn discord_enabled(&self) -> bool {
        !self.discord_webhook_url.trim().is_empty()
    }

    pub fn load(path: &Path) -> Config {
        match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_else(|e| {
                tracing::error!("config.json を読めません（既定値で起動します）: {e}");
                Config::default()
            }),
            Err(_) => Config::default(),
        }
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let v = serde_json::to_value(self).unwrap_or_default();
        util::write_json_atomic(path, &v, Some(0o600))
    }
}
