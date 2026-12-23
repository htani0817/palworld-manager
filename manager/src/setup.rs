//! 初期設定（/api/setup）・アプリ設定（/api/settings）と、Palworld 本体の導入（steamcmd）。
//!
//! 初期設定の流れ:
//! 1. 起動時、初期設定が終わっていなければ data_dir/setup-token にトークンを書く
//! 2. 画面からトークン・パスワードなどを受け取り、config.json に保存してログイン状態にする
//! 3. 裏で導入ジョブを動かす（steamcmd → 本体ダウンロード → PalWorldSettings.ini → 起動 → 応答確認）

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Mutex;
use std::time::Duration;

use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth;
use crate::ini;
use crate::ops::systemd_available;
use crate::state::App;
use crate::util::{self, ApiError, JsonBody};

const PALWORLD_APP_ID: &str = "2394010";
const STEAMCMD_URL: &str = "https://steamcdn-a.akamaihd.net/client/installer/steamcmd_linux.tar.gz";
const STEAM_TIMEOUT: Duration = Duration::from_secs(1800);
const STEAM_RETRIES: u32 = 3;
const LOG_LINES: usize = 200;
/// manager と nginx が使うポート（ゲーム側に割り当てさせない）
const RESERVED_PORTS: [u16; 2] = [8080, 18080];

/// 進み具合を書き出す先（導入ジョブでは画面のログ、更新ジョブではジャーナル）。
pub type LogFn<'a> = &'a (dyn Fn(&str) + Send + Sync);

// ── 導入ジョブの状態 ─────────────────────────────────────────────

struct InstallInner {
    /// idle / running / done / failed
    state: String,
    /// download / config / start / verify
    step: String,
    log: VecDeque<String>,
    error: Option<String>,
    started_at: Option<String>,
    finished_at: Option<String>,
}

impl Default for InstallInner {
    fn default() -> Self {
        Self { state: "idle".into(), step: String::new(), log: VecDeque::new(), error: None, started_at: None, finished_at: None }
    }
}

#[derive(Default)]
pub struct InstallState {
    inner: Mutex<InstallInner>,
    /// 初期設定の受け付けを 1 件ずつにする
    setup_lock: tokio::sync::Mutex<()>,
}

impl InstallState {
    fn log(&self, line: &str) {
        tracing::info!("[導入] {line}");
        let stamp = chrono::Local::now().format("%H:%M:%S");
        let mut g = self.inner.lock().unwrap();
        g.log.push_back(format!("{stamp} {line}"));
        while g.log.len() > LOG_LINES {
            g.log.pop_front();
        }
    }
    fn set_step(&self, step: &str) {
        self.inner.lock().unwrap().step = step.into();
    }
    pub fn is_running(&self) -> bool {
        self.inner.lock().unwrap().state == "running"
    }
    fn snapshot(&self) -> Value {
        let g = self.inner.lock().unwrap();
        json!({
            "state": g.state,
            "step": g.step,
            "log": g.log.iter().collect::<Vec<_>>(),
            "error": g.error,
            "started_at": g.started_at,
            "finished_at": g.finished_at,
        })
    }
}

// ── 入力チェック ─────────────────────────────────────────────────

fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn check_env(env: &str) -> Result<(), ApiError> {
    if env != "production" && env != "staging" {
        return Err(ApiError::new(400, "env は production または staging で指定してください"));
    }
    Ok(())
}

fn check_tz(tz: &str) -> Result<(), ApiError> {
    tz.parse::<chrono_tz::Tz>()
        .map(|_| ())
        .map_err(|_| ApiError::new(400, format!("タイムゾーンが不正です: {tz}（例: Asia/Tokyo）")))
}

fn check_webhook(url: &str, label: &str) -> Result<(), ApiError> {
    let u = url.trim();
    if u.is_empty() {
        return Ok(());
    }
    let ok = ["https://discord.com/api/webhooks/", "https://discordapp.com/api/webhooks/", "https://ptb.discord.com/api/webhooks/", "https://canary.discord.com/api/webhooks/"]
        .iter()
        .any(|p| u.starts_with(p))
        && !u.chars().any(|c| c.is_whitespace() || c.is_control());
    if !ok {
        return Err(ApiError::new(400, format!("{label}は https://discord.com/api/webhooks/ で始まる URL を指定してください")));
    }
    Ok(())
}

fn check_ports(game: u16, rest: u16) -> Result<(), ApiError> {
    for (p, label) in [(game, "ゲームのポート"), (rest, "REST API のポート")] {
        if p < 1024 {
            return Err(ApiError::new(400, format!("{label}は 1024〜65535 で指定してください")));
        }
        if RESERVED_PORTS.contains(&p) {
            return Err(ApiError::new(400, format!("{label}に {p} は使えません（管理画面が使っています）")));
        }
    }
    if game == rest {
        return Err(ApiError::new(400, "ゲームのポートと REST API のポートは別の番号にしてください"));
    }
    Ok(())
}

/// PalServer.sh の追加引数。systemd の環境ファイルに書くため、使える文字を絞る。
fn check_server_args(s: &str) -> Result<(), ApiError> {
    if s.chars().count() > 300 {
        return Err(ApiError::new(400, "起動オプションは300文字以内で指定してください"));
    }
    if !s.chars().all(|c| c.is_ascii_alphanumeric() || " -_=.:,/".contains(c)) {
        return Err(ApiError::new(400, "起動オプションに使えるのは英数字と空白、- _ = . : , / だけです"));
    }
    if s.split_whitespace().any(|t| t == "-port" || t.starts_with("-port=")) {
        return Err(ApiError::new(400, "-port はゲームのポートの欄で指定してください"));
    }
    Ok(())
}

/// ini にクォートして書く値。Palworld 側の読み込みに合わせ、" と \ と改行は受け付けない。
fn check_ini_text(s: &str, label: &str, max: usize) -> Result<(), ApiError> {
    if s.chars().any(|c| c == '"' || c == '\\' || c.is_control()) {
        return Err(ApiError::new(400, format!("{label}に \" と \\ と改行は使えません")));
    }
    if s.chars().count() > max {
        return Err(ApiError::new(400, format!("{label}は{max}文字以内で指定してください")));
    }
    Ok(())
}

// ── steamcmd ────────────────────────────────────────────────────

impl App {
    fn steam_home(&self) -> PathBuf {
        // systemd は User= の HOME を設定する（palworld ユーザーは /opt/palworld）
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| PathBuf::from("/opt/palworld"))
    }

    /// steamcmd が無ければダウンロードして展開する。
    async fn ensure_steamcmd(&self, log: LogFn<'_>) -> Result<PathBuf, String> {
        let dir = PathBuf::from(self.config().steamcmd_dir);
        let sh = dir.join("steamcmd.sh");
        // 展開が途中で止まると steamcmd.sh だけ残ることがあるので、本体（linux32/steamcmd）もそろって初めて使う
        let bin = dir.join("linux32/steamcmd");
        if sh.is_file() && bin.is_file() {
            return Ok(sh);
        }
        log("steamcmd をダウンロードしています");
        tokio::fs::create_dir_all(&dir).await.map_err(|e| format!("{} を作れません: {e}", dir.display()))?;
        let tgz = dir.join("steamcmd_linux.tar.gz");
        let tgz_s = tgz.to_string_lossy().into_owned();
        let dir_s = dir.to_string_lossy().into_owned();
        let out = util::run_cmd(
            "curl",
            &["-fsSL", "--retry", "3", "--proto", "=https", "-o", &tgz_s, STEAMCMD_URL],
            None,
            Duration::from_secs(300),
        )
        .await;
        if out.code != 0 {
            return Err(format!("steamcmd をダウンロードできません: {}", out.stderr));
        }
        let out = util::run_cmd("tar", &["-xzf", &tgz_s, "-C", &dir_s], None, Duration::from_secs(120)).await;
        let _ = tokio::fs::remove_file(&tgz).await;
        if out.code != 0 {
            return Err(format!("steamcmd を展開できません: {}", out.stderr));
        }
        for p in [&sh, &bin] {
            if !p.is_file() {
                return Err(format!("{} が見つかりません", p.display()));
            }
        }
        log("steamcmd を用意しました");
        Ok(sh)
    }

    /// Palworld 本体を導入・更新する（失敗したら数回やり直す）。
    async fn steam_app_update(&self, sh: &Path, log: LogFn<'_>) -> Result<(), String> {
        let server_dir = self.config().server_dir;
        let sh_s = sh.to_string_lossy().into_owned();
        let success = format!("Success! App '{PALWORLD_APP_ID}'");
        let mut last = String::new();
        for attempt in 1..=STEAM_RETRIES {
            log(&format!("Palworld 本体をダウンロード・確認しています（{attempt}/{STEAM_RETRIES} 回目。数分〜数十分かかります）"));
            let out = util::run_cmd(
                &sh_s,
                &["+force_install_dir", &server_dir, "+login", "anonymous", "+app_update", PALWORLD_APP_ID, "validate", "+quit"],
                None,
                STEAM_TIMEOUT,
            )
            .await;
            let ok = out.stdout.contains(&success) || (out.code == 0 && Path::new(&server_dir).join("PalServer.sh").is_file());
            if ok {
                log("Palworld 本体の導入・更新が終わりました");
                return Ok(());
            }
            let tail: Vec<&str> = out.stdout.lines().filter(|l| !l.trim().is_empty()).rev().take(3).collect();
            let tail = tail.into_iter().rev().collect::<Vec<_>>().join(" / ");
            last = format!("終了コード {}: {}", out.code, if out.stderr.is_empty() { tail } else { out.stderr });
            log(&format!("steamcmd が失敗しました（{last}）"));
            if self.stopping.is_set() {
                break;
            }
            if attempt < STEAM_RETRIES && self.stopping.wait_timeout(Duration::from_secs(10)).await {
                break;
            }
        }
        Err(format!("steamcmd で導入できませんでした（{last}）"))
    }

    /// Steam の SDK ライブラリを置く（無いと起動時にエラーが出る）。
    fn install_steamclient(&self, log: LogFn<'_>) -> Result<(), String> {
        let src = Path::new(&self.config().steamcmd_dir).join("linux64/steamclient.so");
        if !src.is_file() {
            log("steamclient.so が見つからないため配置を省略しました");
            return Ok(());
        }
        let dst_dir = self.steam_home().join(".steam/sdk64");
        std::fs::create_dir_all(&dst_dir).map_err(|e| format!("{} を作れません: {e}", dst_dir.display()))?;
        std::fs::copy(&src, dst_dir.join("steamclient.so")).map_err(|e| format!("steamclient.so をコピーできません: {e}"))?;
        Ok(())
    }

    /// 導入・更新の共通部分（steamcmd の用意 → 本体 → steamclient.so）。
    pub async fn steam_install_or_update(&self, log: LogFn<'_>) -> Result<(), String> {
        if !systemd_available() {
            log("Linux 以外のため steamcmd の実行を省略しました");
            return Ok(());
        }
        let sh = self.ensure_steamcmd(log).await?;
        self.steam_app_update(&sh, log).await?;
        self.install_steamclient(log)
    }

    /// PalWorldSettings.ini に、manager が使う REST API と管理者パスワードを書く。
    fn write_initial_settings(&self, log: LogFn<'_>) -> Result<(), String> {
        let c = self.config();
        let ini_path = c.settings_ini();
        let mut created = false;
        if !ini_path.is_file() {
            let def = c.default_settings_ini();
            if !def.is_file() {
                if !systemd_available() {
                    log("DefaultPalWorldSettings.ini が無いため設定の書き込みを省略しました");
                    return Ok(());
                }
                return Err(format!("{} が見つかりません", def.display()));
            }
            if let Some(parent) = ini_path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| format!("{} を作れません: {e}", parent.display()))?;
            }
            std::fs::copy(&def, &ini_path).map_err(|e| format!("PalWorldSettings.ini を作れません: {e}"))?;
            created = true;
        }
        let mut v = BTreeMap::new();
        v.insert("AdminPassword".to_string(), c.admin_password.clone());
        v.insert("RESTAPIEnabled".to_string(), "True".to_string());
        v.insert("RESTAPIPort".to_string(), c.pal_port.to_string());
        v.insert("PublicPort".to_string(), c.game_port.to_string());
        if created {
            v.insert("ServerName".to_string(), c.server_name.clone());
        }
        ini::write_ini(&ini_path, &v, true).map_err(|e| format!("PalWorldSettings.ini を書き換えられません: {e}"))?;
        log("PalWorldSettings.ini に REST API と管理者パスワードを設定しました");
        Ok(())
    }

    /// palworld.service が読む起動引数のファイル。
    pub fn write_server_env(&self) -> std::io::Result<()> {
        let c = self.config();
        let text = format!(
            "# palworld-manager が書き出したファイルです。変更は管理画面の設定から行ってください。\nPALSERVER_ARGS=\"-port={} {}\"\n",
            c.game_port,
            c.server_args.trim()
        );
        util::atomic_write(&self.data_dir.join("palserver.env"), text.as_bytes(), Some(0o644))
    }

    /// 導入ジョブを始める。
    pub fn start_install(&self) -> Result<(), ApiError> {
        {
            let mut g = self.install.inner.lock().unwrap();
            if g.state == "running" {
                return Err(ApiError::new(409, "導入処理はすでに実行中です"));
            }
            if self.ops.lock_held() || self.ops.manual_pending() {
                return Err(ApiError::new(409, "メンテナンス操作が実行中です"));
            }
            if self.ops.updating.swap(true, Ordering::SeqCst) {
                return Err(ApiError::new(409, "サーバーの導入・更新が実行中です"));
            }
            *g = InstallInner { state: "running".into(), started_at: Some(util::now_utc_iso()), ..Default::default() };
        }
        let _ = self.update_config(|c| c.install_state = "running".into());
        let app = self.clone();
        tokio::spawn(async move {
            let r = app.run_install().await;
            app.ops.updating.store(false, Ordering::SeqCst);
            let st = &app.install;
            let state = match r {
                Ok(()) => {
                    st.log("導入が終わりました");
                    "done"
                }
                Err(e) => {
                    st.log(&format!("導入に失敗しました: {e}"));
                    st.inner.lock().unwrap().error = Some(e);
                    "failed"
                }
            };
            {
                let mut g = st.inner.lock().unwrap();
                g.state = state.into();
                g.finished_at = Some(util::now_utc_iso());
            }
            let _ = app.update_config(|c| c.install_state = state.into());
        });
        Ok(())
    }

    async fn run_install(&self) -> Result<(), String> {
        let st = &self.install;
        let log = |line: &str| st.log(line);
        st.set_step("download");
        self.steam_install_or_update(&log).await?;
        st.set_step("config");
        self.write_initial_settings(&log)?;
        self.write_server_env().map_err(|e| format!("palserver.env を書けません: {e}"))?;
        if !systemd_available() {
            log("Linux 以外のため起動を省略しました");
            return Ok(());
        }
        st.set_step("start");
        let active = self.service_active_state().await.stdout == "active";
        log(if active { "Palworld サーバーを再起動しています" } else { "Palworld サーバーを起動しています" });
        let out = self.systemctl(if active { "restart" } else { "start" }, Duration::from_secs(120)).await;
        if out.code != 0 {
            return Err(format!("サーバーを起動できません: {}", out.stderr));
        }
        st.set_step("verify");
        log("REST API の応答を待っています（最大 180 秒）");
        self.verify_restored().await?;
        self.ops.mark_restart_completed();
        log("サーバーが起動しました");
        Ok(())
    }

    /// 起動時: 初期設定トークンの用意と、中断された導入ジョブの後始末。
    pub fn prepare_setup(&self) {
        let c = self.config();
        if c.install_state == "running" {
            let _ = self.update_config(|c| c.install_state = "failed".into());
        }
        {
            let mut g = self.install.inner.lock().unwrap();
            match c.install_state.as_str() {
                "running" => {
                    g.state = "failed".into();
                    g.error = Some("Manager 再起動により中断されました。やり直してください".into());
                }
                "failed" => {
                    g.state = "failed".into();
                    g.error = Some("前回の導入は失敗しました。やり直してください".into());
                }
                "done" => g.state = "done".into(),
                _ => {}
            }
        }
        let path = self.data_dir.join("setup-token");
        if c.setup_completed() {
            let _ = std::fs::remove_file(&path);
            return;
        }
        // 再起動のたびに変わらないよう、既存のトークンを使い回す
        let token = std::fs::read_to_string(&path)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| s.len() == 32 && s.chars().all(|c| c.is_ascii_hexdigit()))
            .unwrap_or_else(|| util::random_hex(16));
        if let Err(e) = util::atomic_write(&path, format!("{token}\n").as_bytes(), Some(0o600)) {
            tracing::error!("初期設定トークンを書けません: {e}");
        }
        *self.auth.setup_token.lock().unwrap() = Some(token);
        tracing::warn!("初期設定が終わっていません。初期設定トークンは {} にあります", path.display());
    }
}

// ── ルーター ─────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetupReq {
    setup_token: String,
    manager_password: String,
    admin_password: String,
    #[serde(default)]
    server_name: Option<String>,
    #[serde(default)]
    env: Option<String>,
    #[serde(default)]
    timezone: Option<String>,
    #[serde(default)]
    discord_webhook_url: Option<String>,
    #[serde(default)]
    discord_lifecycle_webhook_url: Option<String>,
    #[serde(default)]
    game_port: Option<u16>,
    #[serde(default)]
    rest_port: Option<u16>,
    #[serde(default)]
    server_args: Option<String>,
}

pub async fn setup(State(app): State<App>, headers: HeaderMap, JsonBody(req): JsonBody<SetupReq>) -> Result<Response, ApiError> {
    let no_store = |e: ApiError| e.no_store();
    let _g = app.install.setup_lock.lock().await;
    if app.config().setup_completed() {
        return Err(no_store(ApiError::new(409, "初期設定はすでに完了しています")));
    }
    let expected = app.auth.setup_token.lock().unwrap().clone();
    if !expected.map(|t| ct_eq(&t, req.setup_token.trim())).unwrap_or(false) {
        return Err(no_store(ApiError::new(
            403,
            "初期設定トークンが違います。サーバーで sudo cat /var/lib/palworld-manager/setup-token を実行して確かめてください",
        )));
    }
    let defaults = crate::config::Config::default();
    let server_name = req.server_name.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or(defaults.server_name);
    let env = req.env.unwrap_or(defaults.env);
    let timezone = req.timezone.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or(defaults.timezone);
    let webhook = req.discord_webhook_url.unwrap_or_default().trim().to_string();
    let lifecycle = req.discord_lifecycle_webhook_url.unwrap_or_default().trim().to_string();
    let game_port = req.game_port.unwrap_or(defaults.game_port);
    let rest_port = req.rest_port.unwrap_or(defaults.pal_port);
    let server_args = req.server_args.map(|s| s.trim().to_string()).unwrap_or(defaults.server_args);
    let checks = || -> Result<(), ApiError> {
        auth::check_password_policy(&req.manager_password, "管理画面のパスワード")?;
        auth::check_password_policy(&req.admin_password, "AdminPassword")?;
        check_ini_text(&req.admin_password, "AdminPassword", 64)?;
        check_ini_text(&server_name, "サーバー名", 64)?;
        check_env(&env)?;
        check_tz(&timezone)?;
        check_webhook(&webhook, "Discord 通知の Webhook URL ")?;
        check_webhook(&lifecycle, "起動・停止通知の Webhook URL ")?;
        check_ports(game_port, rest_port)?;
        check_server_args(&server_args)
    };
    checks().map_err(no_store)?;
    let pw = req.manager_password.clone();
    let hash = tokio::task::spawn_blocking(move || auth::hash_password(&pw))
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r)
        .map_err(|e| no_store(ApiError::new(500, format!("パスワードを保存できません: {e}"))))?;
    let admin_password = req.admin_password;
    app.update_config(|c| {
        c.password_hash = hash;
        c.admin_password = admin_password;
        c.server_name = server_name;
        c.env = env;
        c.timezone = timezone;
        c.discord_webhook_url = webhook;
        c.discord_lifecycle_webhook_url = lifecycle;
        c.game_port = game_port;
        c.pal_port = rest_port;
        c.server_args = server_args;
        c.install_state = "none".into();
    })
    .map_err(|e| no_store(ApiError::new(500, format!("設定を保存できません: {e}"))))?;
    let _ = std::fs::remove_file(app.data_dir.join("setup-token"));
    *app.auth.setup_token.lock().unwrap() = None;
    app.reschedule_all();
    let install_error = app.start_install().err().map(|e| e.detail);
    let token = app.auth.create_session();
    let mut res = util::json_no_store(
        StatusCode::OK,
        json!({ "result": "ok", "install": app.install.snapshot(), "install_error": install_error }),
    );
    res.headers_mut().insert(header::SET_COOKIE, auth::session_cookie(&token, auth::is_https(&headers)));
    Ok(res)
}

pub async fn status(State(app): State<App>) -> Response {
    let c = app.config();
    util::json_no_store(
        StatusCode::OK,
        json!({
            "setup_completed": c.setup_completed(),
            "install_state": c.install_state,
            "install": app.install.snapshot(),
        }),
    )
}

pub async fn install(State(app): State<App>) -> Result<Response, ApiError> {
    if !app.config().setup_completed() {
        return Err(ApiError::new(409, "先に初期設定を済ませてください").no_store());
    }
    app.start_install().map_err(|e| e.no_store())?;
    Ok(util::json_no_store(StatusCode::ACCEPTED, app.install.snapshot()))
}

fn settings_json(app: &App) -> Value {
    let c = app.config();
    json!({
        "env": c.env,
        "timezone": c.timezone,
        "discord_webhook_set": !c.discord_webhook_url.trim().is_empty(),
        "discord_lifecycle_webhook_set": !c.discord_lifecycle_webhook_url.trim().is_empty(),
        "game_port": c.game_port,
        "rest_port": c.pal_port,
        "server_args": c.server_args,
        "server_dir": c.server_dir,
        "service_name": c.service_name,
        "install_state": c.install_state,
        "version": env!("CARGO_PKG_VERSION"),
    })
}

pub async fn get_app_settings(State(app): State<App>) -> Response {
    util::json_no_store(StatusCode::OK, settings_json(&app))
}

/// 省略した項目は変えない。Webhook URL は空文字で解除。
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct SettingsReq {
    #[serde(default)]
    env: Option<String>,
    #[serde(default)]
    timezone: Option<String>,
    #[serde(default)]
    discord_webhook_url: Option<String>,
    #[serde(default)]
    discord_lifecycle_webhook_url: Option<String>,
    #[serde(default)]
    game_port: Option<u16>,
    #[serde(default)]
    rest_port: Option<u16>,
    #[serde(default)]
    server_args: Option<String>,
    #[serde(default)]
    admin_password: Option<String>,
    #[serde(default)]
    current_password: Option<String>,
    #[serde(default)]
    new_password: Option<String>,
}

pub async fn put_app_settings(
    State(app): State<App>,
    headers: HeaderMap,
    JsonBody(req): JsonBody<SettingsReq>,
) -> Result<Response, ApiError> {
    let ns = |e: ApiError| e.no_store();
    let c = app.config();
    if let Some(v) = &req.env {
        check_env(v).map_err(ns)?;
    }
    let timezone = req.timezone.as_ref().map(|s| s.trim().to_string());
    if let Some(v) = &timezone {
        check_tz(v).map_err(ns)?;
    }
    let webhook = req.discord_webhook_url.as_ref().map(|s| s.trim().to_string());
    if let Some(v) = &webhook {
        check_webhook(v, "Discord 通知の Webhook URL ").map_err(ns)?;
    }
    let lifecycle = req.discord_lifecycle_webhook_url.as_ref().map(|s| s.trim().to_string());
    if let Some(v) = &lifecycle {
        check_webhook(v, "起動・停止通知の Webhook URL ").map_err(ns)?;
    }
    let server_args = req.server_args.as_ref().map(|s| s.trim().to_string());
    if let Some(v) = &server_args {
        check_server_args(v).map_err(ns)?;
    }
    let game_port = req.game_port.unwrap_or(c.game_port);
    let rest_port = req.rest_port.unwrap_or(c.pal_port);
    let ports_changed = game_port != c.game_port || rest_port != c.pal_port;
    if ports_changed {
        check_ports(game_port, rest_port).map_err(ns)?;
    }
    let admin_password = req.admin_password.filter(|s| !s.is_empty() && *s != c.admin_password);
    if let Some(v) = &admin_password {
        auth::check_password_policy(v, "AdminPassword").map_err(ns)?;
        check_ini_text(v, "AdminPassword", 64).map_err(ns)?;
    }
    let new_hash = match req.new_password.as_deref().filter(|s| !s.is_empty()) {
        None => None,
        Some(new_pw) => {
            let cur = req.current_password.clone().unwrap_or_default();
            let hash = c.password_hash.clone();
            let ok = tokio::task::spawn_blocking(move || auth::verify_password(&cur, &hash)).await.unwrap_or(false);
            if !ok {
                return Err(ns(ApiError::new(403, "現在のパスワードが違います")));
            }
            auth::check_password_policy(new_pw, "管理画面のパスワード").map_err(ns)?;
            let pw = new_pw.to_string();
            let h = tokio::task::spawn_blocking(move || auth::hash_password(&pw))
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r)
                .map_err(|e| ns(ApiError::new(500, format!("パスワードを保存できません: {e}"))))?;
            Some(h)
        }
    };
    let args_changed = server_args.as_ref().map(|a| *a != c.server_args).unwrap_or(false);
    let game_side = ports_changed || admin_password.is_some();

    // ゲーム側の設定（ポート・AdminPassword）は、サーバーを止めてから変える。
    // 動いたまま変えると、manager から REST API に届かなくなるため。
    let _guard = if game_side || args_changed {
        if app.install.is_running() {
            return Err(ns(ApiError::new(409, "サーバーの導入・更新が実行中です")));
        }
        let guard = app.ops.exclusive().await.map_err(ns)?;
        if game_side && app.service_active_state().await.stdout == "active" {
            return Err(ns(ApiError::new(409, "ポートと AdminPassword は、サーバーを停止してから変更してください")));
        }
        Some(guard)
    } else {
        None
    };
    if game_side {
        let ini_path = c.settings_ini();
        if ini_path.is_file() {
            let mut v = BTreeMap::new();
            if let Some(p) = &admin_password {
                v.insert("AdminPassword".to_string(), p.clone());
            }
            if ports_changed {
                v.insert("RESTAPIPort".to_string(), rest_port.to_string());
                v.insert("PublicPort".to_string(), game_port.to_string());
            }
            ini::write_ini(&ini_path, &v, true)
                .map_err(|e| ns(ApiError::new(500, format!("PalWorldSettings.ini を書き換えられません: {e}"))))?;
        }
    }
    let tz_changed = timezone.as_ref().map(|t| *t != c.timezone).unwrap_or(false);
    let password_changed = new_hash.is_some();
    app.update_config(|c| {
        if let Some(v) = req.env {
            c.env = v;
        }
        if let Some(v) = timezone {
            c.timezone = v;
        }
        if let Some(v) = webhook {
            c.discord_webhook_url = v;
        }
        if let Some(v) = lifecycle {
            c.discord_lifecycle_webhook_url = v;
        }
        if let Some(v) = server_args {
            c.server_args = v;
        }
        if let Some(v) = admin_password {
            c.admin_password = v;
        }
        if let Some(h) = new_hash {
            c.password_hash = h;
        }
        c.game_port = game_port;
        c.pal_port = rest_port;
    })
    .map_err(|e| ns(ApiError::new(500, format!("設定を保存できません: {e}"))))?;
    if ports_changed || args_changed {
        app.write_server_env().map_err(|e| ns(ApiError::new(500, format!("palserver.env を書けません: {e}"))))?;
    }
    if tz_changed {
        app.reschedule_all();
    }
    if password_changed {
        // ほかの端末のログインは切る
        let current = auth::session_token(&headers);
        app.auth.clear_except(current.as_deref());
    }
    let mut v = settings_json(&app);
    v["result"] = json!("ok");
    v["restart_required"] = json!(args_changed);
    if ports_changed {
        v["notice"] = json!("ポートを変えたときは、ファイアウォールとルーターの開放も合わせて変えてください");
    }
    Ok(util::json_no_store(StatusCode::OK, v))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validators() {
        assert!(check_server_args("-publiclobby -useperfthreads").is_ok());
        assert!(check_server_args("-port=1").is_err());
        assert!(check_server_args("-x \"$(id)\"").is_err());
        assert!(check_ports(8211, 8212).is_ok());
        assert!(check_ports(8211, 8211).is_err());
        assert!(check_ports(8080, 8212).is_err());
        assert!(check_webhook("", "x").is_ok());
        assert!(check_webhook("https://discord.com/api/webhooks/1/abc", "x").is_ok());
        assert!(check_webhook("http://example.com/", "x").is_err());
        assert!(ct_eq("abc", "abc") && !ct_eq("abc", "abd") && !ct_eq("abc", "ab"));
    }
}
