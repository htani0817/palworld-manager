//! サーバー終了の予約（/api/shutdown-schedule）。予約は 1 件だけ持つ。

use std::path::PathBuf;
use std::sync::Mutex;

use axum::extract::State;
use axum::Json;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::schedule::MISFIRE_GRACE;
use crate::state::App;
use crate::util::{self, ApiError, ApiResult, JsonBody};

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Entry {
    shutdown_at: String,
    label: String,
    status: String,
    created_at: String,
    updated_at: String,
    last_error: Option<String>,
}

impl Entry {
    fn at(&self) -> Option<DateTime<Utc>> {
        DateTime::parse_from_rfc3339(&self.shutdown_at).ok().map(|d| d.with_timezone(&Utc))
    }
}

pub struct ShutdownState {
    path: PathBuf,
    entry: Mutex<Option<Entry>>,
}

impl ShutdownState {
    pub fn new(path: PathBuf) -> Self {
        let entry = util::read_json(&path).and_then(|v| serde_json::from_value::<Entry>(v).ok());
        Self { path, entry: Mutex::new(entry) }
    }

    fn save(&self, entry: &Option<Entry>) {
        let r = match entry {
            Some(e) => util::write_json_atomic(&self.path, &serde_json::to_value(e).unwrap_or(json!({})), None),
            None => match std::fs::remove_file(&self.path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            },
        };
        if let Err(e) = r {
            tracing::error!("shutdown_schedule.json を保存できません: {e}");
        }
    }
}

fn status_json(entry: &Option<Entry>) -> Value {
    let Some(e) = entry else {
        return json!({ "state": "none" });
    };
    let mut v = serde_json::to_value(e).unwrap_or(json!({}));
    let now = Utc::now();
    match e.at() {
        Some(at) if at > now => {
            let secs = (at - now).num_seconds().max(0);
            v["state"] = json!("countdown");
            v["days_remaining"] = json!((secs + 86_399) / 86_400);
        }
        _ => v["state"] = json!("reached"),
    }
    v
}

impl App {
    /// 起動時: 中断された停止処理と、停止中に過ぎた予約を失敗にする。
    pub fn restore_shutdown_schedule(&self) {
        let st = &self.shutdown_sched;
        let mut g = st.entry.lock().unwrap();
        let Some(e) = g.as_mut() else { return };
        let now = Utc::now();
        let mut changed = false;
        if e.status == "running" {
            e.status = "failed".into();
            e.last_error = Some("Manager 再起動により中断されました".into());
            changed = true;
        } else if e.status == "pending" && e.at().map(|a| a <= now).unwrap_or(true) {
            e.status = "failed".into();
            e.last_error = Some("Manager 停止中に実行時刻を過ぎました。手動で停止してください".into());
            changed = true;
        }
        if changed {
            e.updated_at = util::now_utc_iso();
            st.save(&g);
        }
    }

    /// 1 秒ごとに呼ぶ。
    pub fn shutdown_tick(&self) {
        let st = &self.shutdown_sched;
        let now = Utc::now();
        {
            let mut g = st.entry.lock().unwrap();
            let Some(e) = g.as_mut() else { return };
            if e.status != "pending" {
                return;
            }
            let Some(at) = e.at() else { return };
            if at > now {
                return;
            }
            if (now - at).to_std().unwrap_or_default() > MISFIRE_GRACE {
                e.status = "failed".into();
                e.last_error = Some("実行時刻を過ぎていたため停止しませんでした。手動で停止してください".into());
                e.updated_at = util::now_utc_iso();
                st.save(&g);
                return;
            }
            e.status = "running".into();
            e.updated_at = util::now_utc_iso();
            st.save(&g);
        }
        let app = self.clone();
        tokio::spawn(async move {
            let r = app.run_service_control("stop").await;
            let st = &app.shutdown_sched;
            let mut g = st.entry.lock().unwrap();
            if let Some(e) = g.as_mut() {
                match r {
                    Ok(()) => {
                        e.status = "completed".into();
                        e.last_error = None;
                    }
                    Err(err) => {
                        e.status = "failed".into();
                        e.last_error = Some(err.detail);
                    }
                }
                e.updated_at = util::now_utc_iso();
                st.save(&g);
            }
        });
    }
}

// ── ルーター ─────────────────────────────────────────────────────

pub async fn get_status(State(app): State<App>) -> Json<Value> {
    Json(status_json(&app.shutdown_sched.entry.lock().unwrap()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetReq {
    shutdown_at: String,
    #[serde(default)]
    label: Option<String>,
}

pub async fn set(State(app): State<App>, JsonBody(req): JsonBody<SetReq>) -> ApiResult {
    let tz = app.config().tz();
    let at = util::parse_local_datetime(&req.shutdown_at, tz).ok_or_else(|| ApiError::new(400, "日時の形式が不正です"))?;
    if at <= Utc::now() {
        return Err(ApiError::new(400, "過去の日時は指定できません"));
    }
    let label = req.label.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| "サーバー終了".into());
    let st = &app.shutdown_sched;
    let mut g = st.entry.lock().unwrap();
    if g.as_ref().map(|e| e.status == "running").unwrap_or(false) {
        return Err(ApiError::new(409, "停止処理の実行中は変更できません"));
    }
    let now = util::now_utc_iso();
    *g = Some(Entry {
        shutdown_at: util::iso_tz(&at.with_timezone(&tz)),
        label,
        status: "pending".into(),
        created_at: now.clone(),
        updated_at: now,
        last_error: None,
    });
    st.save(&g);
    Ok(Json(status_json(&g)))
}

pub async fn clear(State(app): State<App>) -> ApiResult {
    let st = &app.shutdown_sched;
    let mut g = st.entry.lock().unwrap();
    if g.as_ref().map(|e| e.status == "running").unwrap_or(false) {
        return Err(ApiError::new(409, "停止処理の実行中は取り消せません"));
    }
    *g = None;
    st.save(&g);
    Ok(Json(json!({ "state": "none" })))
}
