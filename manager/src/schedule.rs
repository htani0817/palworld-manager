//! 定期再起動・単発再起動のスケジュール（/api/schedule）。
//!
//! Python 版（APScheduler）の代わりに、1 秒ごとの tick で実行時刻を確かめる。
//! - 実行時刻を 300 秒以上過ぎていたら実行しない（misfire grace）
//! - 同じスケジュールは同時に 1 つだけ実行する

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path, State};
use axum::Json;
use chrono::{DateTime, FixedOffset, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Notify;

use crate::cron::{Cron, Mode};
use crate::ops::CancelFlag;
use crate::state::App;
use crate::util::{self, ApiError, ApiResult, JsonBody};

pub const MISFIRE_GRACE: Duration = Duration::from_secs(300);

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Entry {
    pub id: String,
    pub label: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cron: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_at: Option<String>,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_result: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

#[derive(Default)]
struct Inner {
    entries: Vec<Entry>,
    /// 登録済み（実行待ち）のスケジュールと次回時刻
    next: HashMap<String, DateTime<FixedOffset>>,
    running: HashSet<String>,
    cancel: HashMap<String, Arc<CancelFlag>>,
    /// 再起動の最終段階に入り、止められないもの
    uncancellable: HashSet<String>,
}

pub struct ScheduleState {
    path: PathBuf,
    inner: Mutex<Inner>,
    active_runs: AtomicUsize,
    runs_done: Notify,
    /// 実行ログ（schedule_log.json）。古い順に並べ、LOG_LIMIT 件を超えたら古いものから消す
    log_path: PathBuf,
    log: Mutex<Vec<LogEntry>>,
}

/// 実行ログに残す件数の上限
pub const LOG_LIMIT: usize = 200;

/// 実行ログ 1 件。1 回の実行（または実行しなかった判断）につき 1 件。
///
/// result は次のいずれか。
/// - running: 実行中（予告・保存・再起動の途中）
/// - completed: 再起動まで終わった
/// - cancelled: 予告中に取り消した
/// - skipped: 条件により今回は実行しなかった（直近に再起動済み、前回が実行中など）
/// - failed: 失敗した（保存失敗、再起動失敗、Manager 再起動による中断など）
/// - missed: 実行時刻を過ぎていたため実行しなかった
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct LogEntry {
    pub id: String,
    pub schedule_id: String,
    pub label: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub result: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// 本来の実行予定時刻
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_at: Option<String>,
    pub started_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
}

/// ログを末尾に足し、上限を超えた分を先頭（古い方）から消す。
fn push_capped(entries: &mut Vec<LogEntry>, e: LogEntry, limit: usize) {
    entries.push(e);
    if entries.len() > limit {
        let over = entries.len() - limit;
        entries.drain(..over);
    }
}

/// 実行中のまま残ったログを「中断」にする（Manager が途中で止まった場合）。変えたら true。
fn interrupt_running(entries: &mut [LogEntry], now: &str) -> bool {
    let mut changed = false;
    for e in entries.iter_mut().filter(|e| e.result == "running") {
        e.result = "failed".into();
        let step = e.message.take().map(|m| format!("（直前の段階: {m}）")).unwrap_or_default();
        e.message = Some(format!("Manager 再起動により中断されました{step}"));
        e.finished_at = Some(now.to_string());
        changed = true;
    }
    changed
}

/// 再起動処理の結果。
pub enum RestartOutcome {
    Ok,
    Cancelled,
    Skipped(String),
    Failed(String),
}

impl ScheduleState {
    pub fn new(path: PathBuf) -> Self {
        let entries = util::read_json(&path)
            .and_then(|v| serde_json::from_value::<Vec<Entry>>(v).ok())
            .unwrap_or_default();
        let log_path = path.with_file_name("schedule_log.json");
        let mut log = util::read_json(&log_path)
            .and_then(|v| serde_json::from_value::<Vec<LogEntry>>(v).ok())
            .unwrap_or_default();
        if log.len() > LOG_LIMIT {
            let over = log.len() - LOG_LIMIT;
            log.drain(..over);
        }
        Self {
            path,
            inner: Mutex::new(Inner { entries, ..Default::default() }),
            active_runs: AtomicUsize::new(0),
            runs_done: Notify::new(),
            log_path,
            log: Mutex::new(log),
        }
    }

    fn save(&self, inner: &Inner) {
        let v = serde_json::to_value(&inner.entries).unwrap_or(json!([]));
        if let Err(e) = util::write_json_atomic(&self.path, &v, None) {
            tracing::error!("schedules.json を保存できません: {e}");
        }
    }

    fn save_log(&self, log: &[LogEntry]) {
        let v = serde_json::to_value(log).unwrap_or(json!([]));
        if let Err(e) = util::write_json_atomic(&self.log_path, &v, None) {
            tracing::error!("schedule_log.json を保存できません: {e}");
        }
    }

    /// 実行ログを空にする。今のファイルは archive へ移す（data_reset から呼ぶ）。
    /// 実行中の 1 件は、終わったときに結果を書き込めるよう残す。
    pub fn reset_log(&self, archive: &std::path::Path) -> std::io::Result<()> {
        let mut log = self.log.lock().unwrap();
        crate::data_reset::move_into(archive, &self.log_path)?;
        log.retain(|e| e.result == "running");
        self.save_log(&log);
        Ok(())
    }

    /// ログを 1 件足して保存する。足したログの ID を返す。
    fn log_push(&self, mut e: LogEntry) -> String {
        e.id = util::short_id();
        let id = e.id.clone();
        let mut log = self.log.lock().unwrap();
        push_capped(&mut log, e, LOG_LIMIT);
        self.save_log(&log);
        id
    }

    /// 実行中ログの途中経過（いまの段階）を書き換える。
    fn log_progress(&self, log_id: &str, msg: &str) {
        let mut log = self.log.lock().unwrap();
        if let Some(e) = log.iter_mut().rev().find(|e| e.id == log_id && e.result == "running") {
            e.message = Some(msg.to_string());
            self.save_log(&log);
        }
    }

    /// 実行中ログを結果で閉じる。
    fn log_finish(&self, log_id: &str, result: &str, message: Option<String>, finished_at: String) {
        let mut log = self.log.lock().unwrap();
        if let Some(e) = log.iter_mut().rev().find(|e| e.id == log_id) {
            e.result = result.to_string();
            e.message = message;
            e.finished_at = Some(finished_at);
            self.save_log(&log);
        }
    }
}

/// その場で結果が決まる（実行しなかった）ログを作る。
fn instant_log(e: &Entry, result: &str, message: &str, scheduled_at: Option<String>, now: &str) -> LogEntry {
    LogEntry {
        id: String::new(),
        schedule_id: e.id.clone(),
        label: e.label.clone(),
        kind: e.kind.clone(),
        result: result.into(),
        message: Some(message.into()),
        scheduled_at,
        started_at: now.to_string(),
        finished_at: Some(now.to_string()),
    }
}

/// スケジュールの次回時刻を計算する。登録しないもの（終わった単発など）は None。
fn next_time(entry: &Entry, tz: Tz, now: DateTime<Utc>) -> Option<DateTime<FixedOffset>> {
    match entry.kind.as_str() {
        "cron" => {
            let c = Cron::parse(entry.cron.as_deref()?, Mode::Aps).ok()?;
            c.next_after(&now.with_timezone(&tz)).map(|d| d.fixed_offset())
        }
        "once" => {
            if entry.status != "pending" {
                return None;
            }
            DateTime::parse_from_rfc3339(entry.run_at.as_deref()?).ok()
        }
        _ => None,
    }
}

fn entry_json(e: &Entry, next: Option<&DateTime<FixedOffset>>, tz: Tz) -> Value {
    let mut v = serde_json::to_value(e).unwrap_or(json!({}));
    v["next_run"] = match next {
        Some(d) => json!(util::iso_tz(&d.with_timezone(&tz))),
        None => Value::Null,
    };
    v["active"] = json!(next.is_some());
    v
}

const STEPS: [(&str, u64); 4] = [
    ("5分後にサーバーを再起動します", 240),
    ("1分後にサーバーを再起動します", 30),
    ("30秒後にサーバーを再起動します", 25),
    ("まもなく再起動します。ご注意ください", 5),
];

impl App {
    /// 起動時: 中断されたものを失敗にし、残りを登録し直す。
    pub fn restore_schedules(&self) {
        let st = &self.schedules;
        let tz = self.config().tz();
        let now = Utc::now();
        let now_s = util::iso_tz(&now.with_timezone(&tz));
        let mut missed = Vec::new();
        {
            let mut inner = st.inner.lock().unwrap();
            for e in inner.entries.iter_mut() {
                if e.status == "running" || e.status == "cancelling" {
                    e.status = "failed".into();
                    e.last_error = Some("Manager 再起動により中断されました".into());
                }
                if e.kind == "once" && e.status == "pending" {
                    let past = e
                        .run_at
                        .as_deref()
                        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                        .map(|d| d <= now)
                        .unwrap_or(true);
                    if past {
                        e.status = "failed".into();
                        e.last_error = Some("Manager 停止中に実行時刻を過ぎました".into());
                        missed.push(instant_log(e, "missed", "Manager 停止中に実行時刻を過ぎました", e.run_at.clone(), &now_s));
                    }
                }
            }
            let next: HashMap<_, _> = inner
                .entries
                .iter()
                .filter_map(|e| next_time(e, tz, now).map(|t| (e.id.clone(), t)))
                .collect();
            inner.next = next;
            st.save(&inner);
        }
        // 実行ログ: 途中で止まったものを中断扱いにし、過ぎた単発を記録する
        let mut log = st.log.lock().unwrap();
        let mut changed = interrupt_running(&mut log, &now_s);
        for mut m in missed {
            m.id = util::short_id();
            push_capped(&mut log, m, LOG_LIMIT);
            changed = true;
        }
        if changed {
            st.save_log(&log);
        }
    }

    /// タイムゾーン変更時などに、繰り返しスケジュールの次回時刻を計算し直す。
    pub fn reschedule_all(&self) {
        let tz = self.config().tz();
        let now = Utc::now();
        let mut inner = self.schedules.inner.lock().unwrap();
        let ids: Vec<String> = inner.next.keys().cloned().collect();
        for id in ids {
            if let Some(e) = inner.entries.iter().find(|e| e.id == id).cloned() {
                match next_time(&e, tz, now) {
                    Some(t) => inner.next.insert(id, t),
                    None => inner.next.remove(&id),
                };
            }
        }
    }

    /// 1 秒ごとに呼ぶ。実行時刻になったものを起動する。
    pub fn schedule_tick(&self) {
        let st = &self.schedules;
        let tz = self.config().tz();
        let now = Utc::now();
        let mut to_run = Vec::new();
        let mut events = Vec::new();
        {
            let mut inner = st.inner.lock().unwrap();
            let due: Vec<(String, DateTime<FixedOffset>)> =
                inner.next.iter().filter(|(_, t)| **t <= now).map(|(k, t)| (k.clone(), *t)).collect();
            if due.is_empty() {
                return;
            }
            let mut changed = false;
            for (id, at) in due {
                let Some(entry) = inner.entries.iter().find(|e| e.id == id).cloned() else {
                    inner.next.remove(&id);
                    continue;
                };
                let late = (now - at.with_timezone(&Utc)).to_std().unwrap_or_default();
                let is_cron = entry.kind == "cron";
                // 次回の登録（繰り返しは次の時刻、単発は登録解除）
                if is_cron {
                    match next_time(&entry, tz, now) {
                        Some(t) => inner.next.insert(id.clone(), t),
                        None => inner.next.remove(&id),
                    };
                } else {
                    inner.next.remove(&id);
                }
                let at_s = util::iso_tz(&at.with_timezone(&tz));
                let now_s = util::iso_tz(&now.with_timezone(&tz));
                if inner.running.contains(&id) {
                    tracing::warn!("スケジュール {id} は前回の実行中のため今回を飛ばします");
                    events.push(instant_log(&entry, "skipped", "前回の実行が終わっていないため、今回は飛ばしました", Some(at_s), &now_s));
                    continue;
                }
                if late > MISFIRE_GRACE {
                    tracing::warn!("スケジュール {id} は実行時刻を過ぎていたため実行しません");
                    events.push(instant_log(
                        &entry,
                        "missed",
                        &format!("実行時刻を {} 分過ぎていたため実行しませんでした", late.as_secs() / 60),
                        Some(at_s),
                        &now_s,
                    ));
                    if !is_cron {
                        if let Some(e) = inner.entries.iter_mut().find(|e| e.id == id) {
                            e.status = "failed".into();
                            e.last_error = Some("実行時刻を過ぎていたため実行しませんでした".into());
                            changed = true;
                        }
                    }
                    continue;
                }
                to_run.push((id, at_s));
            }
            if changed {
                st.save(&inner);
            }
        }
        for e in events {
            st.log_push(e);
        }
        for (id, at_s) in to_run {
            let app = self.clone();
            tokio::spawn(async move { app.run_schedule_job(id, at_s).await });
        }
    }

    async fn run_schedule_job(&self, id: String, scheduled_at: String) {
        let st = &self.schedules;
        let tz = self.config().tz();
        let flag = CancelFlag::new();
        let started = util::iso_tz(&util::now_in(tz));
        let (label, kind) = {
            let mut inner = st.inner.lock().unwrap();
            let Some(e) = inner.entries.iter_mut().find(|e| e.id == id) else { return };
            e.status = "running".into();
            e.last_run = Some(started.clone());
            let out = (e.label.clone(), e.kind.clone());
            inner.running.insert(id.clone());
            inner.cancel.insert(id.clone(), flag.clone());
            st.save(&inner);
            out
        };
        let log_id = st.log_push(LogEntry {
            id: String::new(),
            schedule_id: id.clone(),
            label: label.clone(),
            kind,
            result: "running".into(),
            message: Some("開始しました".into()),
            scheduled_at: Some(scheduled_at),
            started_at: started,
            finished_at: None,
        });
        st.active_runs.fetch_add(1, Ordering::SeqCst);

        let outcome = self.restart_coordinator(&label, &id, &flag, Some(&log_id)).await;

        {
            let (result, message) = match &outcome {
                RestartOutcome::Ok => ("completed", Some("再起動が完了しました".to_string())),
                RestartOutcome::Cancelled => ("cancelled", Some("予告中に取り消されました".to_string())),
                RestartOutcome::Skipped(r) => ("skipped", Some(r.clone())),
                RestartOutcome::Failed(e) => ("failed", Some(e.clone())),
            };
            st.log_finish(&log_id, result, message, util::iso_tz(&util::now_in(tz)));
        }

        {
            let mut inner = st.inner.lock().unwrap();
            inner.running.remove(&id);
            inner.cancel.remove(&id);
            inner.uncancellable.remove(&id);
            let pos = inner.entries.iter().position(|e| e.id == id);
            if let Some(i) = pos {
                let (result, error) = match &outcome {
                    RestartOutcome::Ok => ("completed", None),
                    RestartOutcome::Cancelled => ("cancelled", None),
                    RestartOutcome::Skipped(r) => ("skipped", Some(r.clone())),
                    RestartOutcome::Failed(e) => ("failed", Some(e.clone())),
                };
                if inner.entries[i].kind == "cron" {
                    let e = &mut inner.entries[i];
                    e.status = "pending".into();
                    e.last_result = Some(result.into());
                    e.last_error = if result == "failed" { error } else { None };
                } else {
                    match outcome {
                        RestartOutcome::Ok => {
                            inner.entries.remove(i);
                        }
                        RestartOutcome::Cancelled => inner.entries[i].status = "cancelled".into(),
                        _ => {
                            let e = &mut inner.entries[i];
                            e.status = "failed".into();
                            e.last_error = error;
                        }
                    }
                }
            }
            st.save(&inner);
        }
        if st.active_runs.fetch_sub(1, Ordering::SeqCst) == 1 {
            st.runs_done.notify_waiters();
        }
    }

    /// 予告アナウンス → 保存 → 再起動。止められるのは保存の前まで。
    /// log_id を渡すと、実行ログの「いまの段階」を書き換えながら進める。
    pub async fn restart_coordinator(
        &self,
        label: &str,
        job_id: &str,
        flag: &CancelFlag,
        log_id: Option<&str>,
    ) -> RestartOutcome {
        let progress = |msg: &str| {
            if let Some(l) = log_id {
                self.schedules.log_progress(l, msg);
            }
        };
        progress("ほかの操作が終わるのを待っています");
        let _guard = self.ops.op_lock.clone().lock_owned().await;
        if flag.is_set() {
            return RestartOutcome::Cancelled;
        }
        if self.ops.manual_pending() {
            return RestartOutcome::Skipped("手動メンテナンスが予約されているためスキップしました".into());
        }
        if self.ops.restart_was_recent() {
            return RestartOutcome::Skipped("直近に再起動済みのためスキップしました".into());
        }
        if self.ops.update_in_progress() {
            return RestartOutcome::Failed("サーバーの導入・更新が実行中です".into());
        }
        for (msg, wait) in STEPS {
            progress(&format!("予告中: {msg}"));
            self.announce_quiet(&format!("[自動再起動] {label}: {msg}")).await;
            if flag.wait_timeout(Duration::from_secs(wait)).await {
                self.announce_quiet(&format!("[自動再起動] {label}: 再起動を中止しました")).await;
                return RestartOutcome::Cancelled;
            }
        }
        progress("ワールドを保存しています");
        if let Err(e) = self.pal_save().await {
            return RestartOutcome::Failed(format!("ワールド保存に失敗したため再起動を中止しました: {e}"));
        }
        self.schedules.inner.lock().unwrap().uncancellable.insert(job_id.to_string());
        progress("サービスを再起動しています");
        match self.restart_service_checked().await {
            Ok(()) => {
                self.ops.mark_restart_completed();
                RestartOutcome::Ok
            }
            Err(e) => RestartOutcome::Failed(e),
        }
    }

    /// manager 停止時: 予告中の再起動を止め、実行中のものが終わるのを待つ。
    pub async fn cancel_all_schedules(&self, max_wait: Duration) {
        let st = &self.schedules;
        {
            let inner = st.inner.lock().unwrap();
            for f in inner.cancel.values() {
                f.cancel();
            }
        }
        let wait = async {
            loop {
                let notified = st.runs_done.notified();
                if st.active_runs.load(Ordering::SeqCst) == 0 {
                    break;
                }
                notified.await;
            }
        };
        let _ = tokio::time::timeout(max_wait, wait).await;
    }
}

// ── ルーター ─────────────────────────────────────────────────────

pub async fn list(State(app): State<App>) -> Json<Value> {
    let tz = app.config().tz();
    let inner = app.schedules.inner.lock().unwrap();
    let out: Vec<Value> = inner.entries.iter().map(|e| entry_json(e, inner.next.get(&e.id), tz)).collect();
    Json(Value::Array(out))
}

/// 実行ログ（新しい順）。
pub async fn log(State(app): State<App>) -> Json<Value> {
    let log = app.schedules.log.lock().unwrap();
    let out: Vec<Value> = log.iter().rev().map(|e| serde_json::to_value(e).unwrap_or(json!({}))).collect();
    Json(Value::Array(out))
}

#[derive(Deserialize)]
pub struct CreateReq {
    #[serde(default)]
    label: String,
    #[serde(default = "default_kind", rename = "type")]
    kind: String,
    #[serde(default)]
    cron: Option<String>,
    #[serde(default)]
    run_at: Option<String>,
}

fn default_kind() -> String {
    "cron".into()
}

pub async fn create(State(app): State<App>, JsonBody(req): JsonBody<CreateReq>) -> ApiResult {
    let tz = app.config().tz();
    let now = Utc::now();
    let label = if req.label.trim().is_empty() { "定期再起動".to_string() } else { req.label.trim().to_string() };
    let mut entry = Entry {
        id: util::short_id(),
        label,
        kind: req.kind.clone(),
        cron: None,
        run_at: None,
        status: "pending".into(),
        last_run: None,
        last_result: None,
        last_error: None,
    };
    match req.kind.as_str() {
        "once" => {
            let Some(s) = req.run_at.as_deref().filter(|s| !s.trim().is_empty()) else {
                return Err(ApiError::new(400, "run_at（実行日時）を指定してください"));
            };
            let at = util::parse_local_datetime(s, tz).ok_or_else(|| ApiError::new(400, "日時の形式が不正です"))?;
            if at <= now {
                return Err(ApiError::new(400, "過去の日時は指定できません"));
            }
            entry.run_at = Some(util::iso_tz(&at.with_timezone(&tz)));
        }
        "cron" => {
            let Some(expr) = req.cron.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
                return Err(ApiError::new(400, "cron 式を指定してください"));
            };
            Cron::parse(expr, Mode::Aps).map_err(|e| ApiError::new(400, e))?;
            entry.cron = Some(expr.split_whitespace().collect::<Vec<_>>().join(" "));
        }
        _ => return Err(ApiError::new(400, "type は cron または once で指定してください")),
    }
    let st = &app.schedules;
    let mut inner = st.inner.lock().unwrap();
    let next = next_time(&entry, tz, now);
    if let Some(t) = next {
        inner.next.insert(entry.id.clone(), t);
    }
    let v = entry_json(&entry, next.as_ref(), tz);
    inner.entries.push(entry);
    st.save(&inner);
    Ok(Json(v))
}

pub async fn delete(State(app): State<App>, Path(id): Path<String>) -> ApiResult {
    let st = &app.schedules;
    let mut inner = st.inner.lock().unwrap();
    let Some(pos) = inner.entries.iter().position(|e| e.id == id) else {
        return Err(ApiError::new(404, "スケジュールが見つかりません"));
    };
    let result = if inner.uncancellable.contains(&id) {
        json!({ "result": "removed", "warning": "再起動処理が最終段階に入っているため、この再起動は停止できません" })
    } else if let Some(flag) = inner.running.contains(&id).then(|| inner.cancel.get(&id).cloned()).flatten() {
        flag.cancel();
        json!({ "result": "ok", "cancelled_running": true })
    } else {
        json!({ "result": "ok", "cancelled_running": false })
    };
    inner.entries.remove(pos);
    inner.next.remove(&id);
    st.save(&inner);
    Ok(Json(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(id: &str, result: &str) -> LogEntry {
        LogEntry {
            id: id.into(),
            schedule_id: "s1".into(),
            label: "定期再起動".into(),
            kind: "cron".into(),
            result: result.into(),
            message: Some("予告中: 5分後にサーバーを再起動します".into()),
            scheduled_at: Some("2026-12-09T00:00:00+09:00".into()),
            started_at: "2026-12-09T00:00:00+09:00".into(),
            finished_at: None,
        }
    }

    #[test]
    fn push_capped_drops_oldest() {
        let mut v = Vec::new();
        for i in 0..5 {
            push_capped(&mut v, sample(&i.to_string(), "completed"), 3);
        }
        let ids: Vec<&str> = v.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["2", "3", "4"]);
    }

    #[test]
    fn interrupt_running_marks_failed_with_last_step() {
        let mut v = vec![sample("a", "completed"), sample("b", "running")];
        assert!(interrupt_running(&mut v, "2026-12-09T00:03:00+09:00"));
        assert_eq!(v[0].result, "completed");
        assert_eq!(v[1].result, "failed");
        assert_eq!(v[1].finished_at.as_deref(), Some("2026-12-09T00:03:00+09:00"));
        let msg = v[1].message.as_deref().unwrap();
        assert!(msg.starts_with("Manager 再起動により中断されました"));
        assert!(msg.contains("予告中"));
        // もう実行中は無いので 2 回目は変化なし
        assert!(!interrupt_running(&mut v, "x"));
    }

    #[test]
    fn log_roundtrips_and_reloads_capped() {
        let dir = std::env::temp_dir().join(format!("pm-schedlog-{}", util::short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let st = ScheduleState::new(dir.join("schedules.json"));
        let id = st.log_push(sample("", "running"));
        st.log_progress(&id, "ワールドを保存しています");
        st.log_finish(&id, "completed", Some("再起動が完了しました".into()), "2026-12-09T00:05:10+09:00".into());
        // 読み直しても同じ内容
        let again = ScheduleState::new(dir.join("schedules.json"));
        let log = again.log.lock().unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].result, "completed");
        assert_eq!(log[0].message.as_deref(), Some("再起動が完了しました"));
        assert_eq!(log[0].finished_at.as_deref(), Some("2026-12-09T00:05:10+09:00"));
        drop(log);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
