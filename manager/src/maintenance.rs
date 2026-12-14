//! 手動メンテナンス（再起動・更新）のジョブと /api/maintenance ルーター。
//!
//! Python 版は更新時に sudo パスワードを受け取り、サーバー側の update.sh を実行していた。
//! こちらは manager 自身が steamcmd で更新する（停止 → 更新 → 起動）。

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::ops::CancelFlag;
use crate::state::App;
use crate::util::{self, ApiError, JsonBody};

const ACTIVE: [&str; 6] = ["checking", "countdown", "saving", "restarting", "updating", "verifying"];
const VERIFY_TIMEOUT: Duration = Duration::from_secs(180);
const VERIFY_POLL: Duration = Duration::from_secs(2);
const VERIFY_INITIAL_DELAY: Duration = Duration::from_secs(2);
/// 保存・再起動の直前の予告から、実際に保存を始めるまでの待ち（接続者がいるときだけ）
const FINAL_NOTICE: Duration = Duration::from_secs(5);
/// カウントダウン中にゲーム内へ残り時間を予告する時点（秒）
const NOTICE_MARKS: [u64; 7] = [300, 240, 180, 120, 60, 30, 10];

/// 次に予告する残り秒数（left より小さい最大の時点。無ければ 0）。
fn next_mark(left: u64) -> u64 {
    NOTICE_MARKS.iter().copied().find(|m| *m < left).unwrap_or(0)
}

/// 残り秒数を「1分30秒」のように書く。
fn fmt_left(sec: u64) -> String {
    match (sec / 60, sec % 60) {
        (0, s) => format!("{s}秒"),
        (m, 0) => format!("{m}分"),
        (m, s) => format!("{m}分{s}秒"),
    }
}

#[derive(Serialize, Clone, Debug)]
pub struct JobState {
    status: String,
    started_at: Option<String>,
    finished_at: Option<String>,
    player_count: Option<u64>,
    error: Option<String>,
    action: Option<String>,
}

impl Default for JobState {
    fn default() -> Self {
        Self { status: "idle".into(), started_at: None, finished_at: None, player_count: None, error: None, action: None }
    }
}

#[derive(Default)]
struct Inner {
    state: JobState,
    cancel: Option<Arc<CancelFlag>>,
    /// ジョブのタスクが動いている
    task_alive: bool,
}

#[derive(Default)]
pub struct MaintState {
    inner: Mutex<Inner>,
}

impl MaintState {
    fn snapshot(&self) -> Value {
        serde_json::to_value(&self.inner.lock().unwrap().state).unwrap_or(json!({}))
    }
    fn set_status(&self, s: &str) {
        self.inner.lock().unwrap().state.status = s.into();
    }
    fn finish(&self, status: &str, error: Option<String>) {
        let mut g = self.inner.lock().unwrap();
        g.state.status = status.into();
        g.state.finished_at = Some(util::now_utc_iso());
        g.state.error = error;
        g.cancel = None;
    }
    fn reset(&self) {
        let mut g = self.inner.lock().unwrap();
        g.state = JobState::default();
        g.cancel = None;
    }
}

#[derive(Deserialize, Default, Debug)]
#[serde(deny_unknown_fields)]
pub struct StartJobReq {
    pub action: String,
    #[serde(default)]
    pub allow_players: bool,
    #[serde(default)]
    pub countdown_seconds: i64,
    #[serde(default)]
    pub message: Option<String>,
}

/// /players の応答から接続人数を数える（Python 版 count_connected_players と同じ規則）。
pub fn count_connected_players(payload: &Value) -> Result<u64, String> {
    if let Value::Array(a) = payload {
        return Ok(a.len() as u64);
    }
    let Value::Object(m) = payload else {
        return Err("/players の応答形式が不正です".into());
    };
    let mut counts = Vec::new();
    if let Some(p) = m.get("players") {
        match p {
            Value::Array(a) => counts.push(a.len() as u64),
            Value::Null => {}
            _ => return Err("/players の players が配列ではありません".into()),
        }
    }
    for key in ["player_count", "count"] {
        if let Some(v) = m.get(key) {
            let n = match v {
                Value::Number(n) => n.as_u64(),
                Value::String(s) if !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()) => s.parse().ok(),
                _ => None,
            };
            match n {
                Some(n) => counts.push(n),
                None => return Err(format!("/players の {key} が0以上の整数ではありません")),
            }
        }
    }
    counts.into_iter().max().ok_or_else(|| "/players の応答に接続者情報がありません".into())
}

/// ジョブの途中結果。
enum Flow {
    Done,
    Cancelled,
    Skipped(String),
}

impl App {
    async fn connected_players(&self) -> Result<u64, String> {
        let payload = self.pal_players().await.map_err(|e| e.to_string())?;
        count_connected_players(&payload)
    }

    async fn service_is_active(&self) -> bool {
        self.service_active_state().await.stdout == "active"
    }

    /// 手動メンテナンスを始める。受け付けたら現在の状態を返す（処理は裏で続く）。
    pub async fn start_maintenance_job(&self, req: StartJobReq) -> Result<Value, ApiError> {
        if req.action != "restart" && req.action != "update" {
            return Err(ApiError::new(422, "action は restart または update で指定してください"));
        }
        if !(0..=300).contains(&req.countdown_seconds) {
            return Err(ApiError::new(422, "countdown_seconds は 0 から 300 の整数で指定してください"));
        }
        if req.message.as_ref().map(|m| m.chars().count() > 500).unwrap_or(false) {
            return Err(ApiError::new(422, "message は500文字以内で指定してください"));
        }
        let ms = &self.maint;
        let token = {
            let mut g = ms.inner.lock().unwrap();
            if g.task_alive || ACTIVE.contains(&g.state.status.as_str()) {
                return Err(ApiError::new(409, "別のメンテナンスジョブが実行中です"));
            }
            let Some(token) = self.ops.reserve_manual() else {
                return Err(ApiError::new(409, "別のサーバー操作またはメンテナンスが実行中です"));
            };
            g.state = JobState {
                status: "checking".into(),
                started_at: Some(util::now_utc_iso()),
                action: Some(req.action.clone()),
                ..Default::default()
            };
            g.cancel = None;
            token
        };
        let fail_admission = |e: ApiError| {
            ms.reset();
            self.ops.release_manual(token);
            Err(e)
        };
        if self.ops.update_in_progress() {
            return fail_admission(ApiError::new(409, "サーバーの導入・更新が実行中です"));
        }
        // 更新は止まっているサーバーにもかけられる（その場合は人数確認と保存を省く）
        let was_running = req.action == "restart" || self.service_is_active().await;
        let mut player_count = 0;
        if was_running {
            match self.connected_players().await {
                Ok(n) => player_count = n,
                Err(e) => {
                    let msg = format!("接続中プレイヤーの確認に失敗しました: {e}");
                    ms.finish("failed", Some(msg.clone()));
                    self.ops.release_manual(token);
                    return Err(ApiError::new(502, msg));
                }
            }
        }
        if player_count > 0 && !req.allow_players {
            return fail_admission(ApiError::new(
                409,
                format!("接続中のプレイヤーが {player_count} 人いるため実行しません。allow_players=true を明示すると実行できます"),
            ));
        }
        let flag = CancelFlag::new();
        let snapshot = {
            let mut g = ms.inner.lock().unwrap();
            g.state.player_count = Some(player_count);
            g.cancel = Some(flag.clone());
            g.task_alive = true;
            serde_json::to_value(&g.state).unwrap_or(json!({}))
        };
        let app = self.clone();
        tokio::spawn(async move {
            let r = app.execute_maintenance(&req, was_running, &flag).await;
            match r {
                Ok(Flow::Done) => ms_finish(&app, "completed", None),
                Ok(Flow::Cancelled) => ms_finish(&app, "cancelled", None),
                Ok(Flow::Skipped(why)) => ms_finish(&app, "skipped", Some(why)),
                Err(e) => ms_finish(&app, "failed", Some(e)),
            }
            app.maint.inner.lock().unwrap().task_alive = false;
            app.ops.release_manual(token);
        });
        Ok(snapshot)
    }

    async fn execute_maintenance(&self, req: &StartJobReq, was_running: bool, flag: &CancelFlag) -> Result<Flow, String> {
        let ms = &self.maint;
        let message = req.message.as_deref().filter(|m| !m.is_empty());
        let what = if req.action == "restart" { "再起動" } else { "アップデートのため停止" };
        if message.is_some() || req.countdown_seconds > 0 {
            let _g = self.ops.op_lock.clone().lock_owned().await;
            ms.set_status("countdown");
            if let Some(m) = message {
                self.pal_announce(m).await.map_err(|e| format!("アナウンスに失敗しました: {e}"))?;
            }
            // 残り時間をゲーム内に予告しながら待つ（止まっているサーバーには送らない）
            let mut left = req.countdown_seconds.max(0) as u64;
            let mut first = true;
            while left > 0 && !flag.is_set() {
                if was_running {
                    if first {
                        self.announce_quiet(&format!("[メンテナンス] {}後にサーバーを{what}します", fmt_left(left))).await;
                    } else {
                        self.announce_quiet(&format!("[メンテナンス] あと{}でサーバーを{what}します", fmt_left(left))).await;
                    }
                }
                first = false;
                let next = next_mark(left);
                if flag.wait_timeout(Duration::from_secs(left - next)).await {
                    break;
                }
                left = next;
            }
            if flag.is_set() {
                if was_running {
                    self.announce_quiet(&format!("[メンテナンス] サーバーの{what}を中止しました")).await;
                }
                return Ok(Flow::Cancelled);
            }
        }
        let _g = self.ops.op_lock.clone().lock_owned().await;
        if flag.is_set() {
            return Ok(Flow::Cancelled);
        }
        if self.ops.update_in_progress() {
            return Err("サーバーの導入・更新が実行中です".into());
        }
        if req.action == "restart" && self.ops.restart_was_recent() {
            return Ok(Flow::Skipped("直近に再起動済みのため再起動を省略しました".into()));
        }
        if was_running {
            let n = self.connected_players().await.map_err(|e| format!("保存直前の接続者確認に失敗しました: {e}"))?;
            ms.inner.lock().unwrap().state.player_count = Some(n);
            if n > 0 && !req.allow_players {
                return Err(format!("保存直前にプレイヤー接続を確認したため実行しませんでした（接続中: {n}人）"));
            }
            // 保存と再起動の直前に、ゲーム内へ最後の予告を出して少し待つ（失敗しても止めない）
            ms.set_status("countdown");
            self.announce_quiet(&format!("[メンテナンス] まもなくサーバーを{what}します。ワールドを保存します")).await;
            if n > 0 && flag.wait_timeout(FINAL_NOTICE).await {
                self.announce_quiet(&format!("[メンテナンス] サーバーの{what}を中止しました")).await;
                return Ok(Flow::Cancelled);
            }
            {
                let mut g = ms.inner.lock().unwrap();
                if flag.is_set() || g.state.status == "cancelled" {
                    return Ok(Flow::Cancelled);
                }
                g.state.status = "saving".into();
            }
            self.pal_save().await.map_err(|e| format!("ワールド保存に失敗しました: {e}"))?;
        }
        if req.action == "restart" {
            ms.set_status("restarting");
            self.restart_service_checked().await.map_err(|e| format!("再起動に失敗しました: {e}"))?;
        } else {
            ms.set_status("updating");
            self.run_server_update(was_running).await.map_err(|e| format!("更新に失敗しました: {e}"))?;
        }
        if was_running {
            ms.set_status("verifying");
            self.verify_restored().await.map_err(|e| format!("復旧確認に失敗しました: {e}"))?;
            self.ops.mark_restart_completed();
        }
        Ok(Flow::Done)
    }

    /// 停止 → steamcmd で更新 → （動いていたなら）起動。
    async fn run_server_update(&self, was_running: bool) -> Result<(), String> {
        if self.ops.updating.swap(true, Ordering::SeqCst) {
            return Err("サーバーの導入・更新が実行中です".into());
        }
        let r = async {
            if was_running {
                let out = self.systemctl("stop", Duration::from_secs(120)).await;
                if out.code != 0 {
                    return Err(format!("サーバーを停止できません: {}", out.stderr));
                }
            }
            let log = |line: &str| tracing::info!("[更新] {line}");
            self.steam_install_or_update(&log).await?;
            if was_running {
                let out = self.systemctl("start", Duration::from_secs(60)).await;
                if out.code != 0 {
                    return Err(format!("サーバーを起動できません: {}", out.stderr));
                }
            }
            Ok(())
        }
        .await;
        self.ops.updating.store(false, Ordering::SeqCst);
        r
    }

    /// REST API /info が応答するまで待つ。
    pub async fn verify_restored(&self) -> Result<(), String> {
        let deadline = tokio::time::Instant::now() + VERIFY_TIMEOUT;
        tokio::time::sleep(VERIFY_INITIAL_DELAY).await;
        loop {
            let last = match self.pal_info().await {
                Ok(_) => return Ok(()),
                Err(e) => e.to_string(),
            };
            let now = tokio::time::Instant::now();
            if now >= deadline || self.stopping.is_set() {
                return Err(format!(
                    "Palworld REST API /info が {} 秒以内に復旧しませんでした（最終エラー: {last}）",
                    VERIFY_TIMEOUT.as_secs()
                ));
            }
            tokio::time::sleep(VERIFY_POLL.min(deadline - now)).await;
        }
    }

    /// manager 停止時: カウントダウン中なら止め、少しだけ終わりを待つ。
    pub async fn maintenance_shutdown(&self, max_wait: Duration) {
        {
            let g = self.maint.inner.lock().unwrap();
            if g.state.status == "countdown" {
                if let Some(f) = &g.cancel {
                    f.cancel();
                }
            }
        }
        let end = tokio::time::Instant::now() + max_wait;
        while self.maint.inner.lock().unwrap().task_alive && tokio::time::Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
}

fn ms_finish(app: &App, status: &str, error: Option<String>) {
    app.maint.finish(status, error);
}

// ── ルーター ─────────────────────────────────────────────────────

pub async fn create_job(State(app): State<App>, JsonBody(req): JsonBody<StartJobReq>) -> Result<Response, ApiError> {
    let v = app.start_maintenance_job(req).await.map_err(|e| e.no_store())?;
    Ok(util::json_no_store(StatusCode::ACCEPTED, v))
}

pub async fn current_job(State(app): State<App>) -> Response {
    let mut v = app.maint.snapshot();
    let status = v["status"].as_str().unwrap_or("idle").to_string();
    if !ACTIVE.contains(&status.as_str()) && app.ops.update_in_progress() {
        v["status"] = json!("updating");
        v["action"] = json!("update");
        v["detail"] = json!("サーバーの導入・更新が実行中です");
    }
    util::json_no_store(StatusCode::OK, v)
}

pub async fn cancel_job(State(app): State<App>) -> Result<Response, ApiError> {
    let mut g = app.maint.inner.lock().unwrap();
    let cancellable = g.state.status == "countdown" && g.cancel.is_some() && g.task_alive;
    if !cancellable {
        return Err(ApiError::new(409, "キャンセルできるのはカウントダウン中のジョブだけです").no_store());
    }
    if let Some(f) = &g.cancel {
        f.cancel();
    }
    g.state.status = "cancelled".into();
    g.state.finished_at = Some(util::now_utc_iso());
    g.state.error = None;
    let v = serde_json::to_value(&g.state).unwrap_or(json!({}));
    Ok(util::json_no_store(StatusCode::OK, v))
}

pub async fn config_diff(State(app): State<App>) -> Result<axum::Json<Value>, ApiError> {
    crate::config_diff::get_config_diff(&app).await.map(axum::Json)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn countdown_notice_marks() {
        // 60 秒なら 60→30→10→0 の順に予告する
        let mut left = 60;
        let mut seen = vec![left];
        while left > 0 {
            left = next_mark(left);
            seen.push(left);
        }
        assert_eq!(seen, vec![60, 30, 10, 0]);
        assert_eq!(next_mark(5), 0);
        assert_eq!(next_mark(90), 60);
        assert_eq!(fmt_left(90), "1分30秒");
        assert_eq!(fmt_left(120), "2分");
        assert_eq!(fmt_left(30), "30秒");
    }

    #[test]
    fn counts_players() {
        assert_eq!(count_connected_players(&json!([1, 2])).unwrap(), 2);
        assert_eq!(count_connected_players(&json!({"players": [1], "count": "3"})).unwrap(), 3);
        assert!(count_connected_players(&json!({"players": 1})).is_err());
        assert!(count_connected_players(&json!({"count": -1})).is_err());
        assert!(count_connected_players(&json!({})).is_err());
        assert!(count_connected_players(&json!("x")).is_err());
    }
}
