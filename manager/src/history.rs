//! メトリクスとプレイヤーセッションの履歴（/api/history/*）。
//!
//! SQLite は使わず、data_dir/history/ にファイルで持つ。
//! - メトリクス: UTC の日ごとに metrics-YYYYMMDD.jsonl（1 行 1 サンプル、値は配列）。
//!   古い日のファイルは消すだけでよく、参照時も必要な日のファイルだけ読む。
//! - セッション: sessions.json（件数が少ないのでメモリに持ち、変わったら書き戻す）。

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use axum::extract::{Query, State};
use axum::Json;
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::state::App;
use crate::util::{self, ApiError, ApiResult};

pub const SAMPLE_INTERVAL_SECONDS: f64 = 30.0;
const SESSION_STALE_AFTER_SECONDS: f64 = SAMPLE_INTERVAL_SECONDS * 3.0;
const RETENTION_DAYS: i64 = 30;
const PURGE_INTERVAL_SECONDS: f64 = 60.0 * 60.0;
pub const MAX_QUERY_LIMIT: usize = 2000;

/// メトリクスの列（ファイルの配列の並び順。先頭は sampled_at）
const METRIC_COLUMNS: [&str; NCOLS] = [
    "game_available",
    "system_available",
    "server_fps",
    "server_frame_time_ms",
    "current_players",
    "max_players",
    "uptime_seconds",
    "basecamp_count",
    "game_days",
    "system_cpu_percent",
    "system_memory_percent",
    "system_memory_used_gb",
    "system_memory_total_gb",
    "system_disk_percent",
    "system_disk_used_gb",
    "system_disk_total_gb",
    "palworld_cpu_percent",
    "palworld_memory_mb",
    // 回線の受信（下り）・送信（上り）bit/s。古いファイルの行には無く、読むと None になる
    "system_net_rx_bps",
    "system_net_tx_bps",
];
/// 列の数
const NCOLS: usize = 20;
/// 整数として返す列
const INT_COLUMNS: [&str; 5] = ["current_players", "max_players", "basecamp_count", "game_days", "game_available"];

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Session {
    id: u64,
    user_id: String,
    player_name: String,
    account_name: String,
    started_at: f64,
    last_seen: f64,
    ended_at: Option<f64>,
    duration_seconds: Option<f64>,
}

#[derive(Serialize, Deserialize, Default)]
struct SessionFile {
    next_id: u64,
    sessions: Vec<Session>,
}

struct Inner {
    sessions: SessionFile,
    last_purge: Option<std::time::Instant>,
}

pub struct Store {
    dir: PathBuf,
    inner: Mutex<Inner>,
    /// サンプリングの重なりを防ぐ
    sample_lock: tokio::sync::Mutex<()>,
}

fn epoch_now() -> f64 {
    Utc::now().timestamp_millis() as f64 / 1000.0
}

fn iso(ts: f64) -> Option<String> {
    if !ts.is_finite() {
        return None;
    }
    let dt = DateTime::<Utc>::from_timestamp_millis((ts * 1000.0).round() as i64)?;
    Some(dt.to_rfc3339_opts(chrono::SecondsFormat::Micros, true))
}

fn finite(v: &Value, min: Option<f64>) -> Option<f64> {
    let n = match v {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    if !n.is_finite() || min.map(|m| n < m).unwrap_or(false) {
        return None;
    }
    Some(n)
}

fn safe_text(v: &Value, max: usize) -> String {
    match v {
        Value::String(s) => s.chars().take(max).collect(),
        Value::Number(n) => n.to_string().chars().take(max).collect(),
        _ => String::new(),
    }
}

fn day_file(dir: &Path, date: NaiveDate) -> PathBuf {
    dir.join(format!("metrics-{}.jsonl", date.format("%Y%m%d")))
}

fn date_of(ts: f64) -> NaiveDate {
    DateTime::<Utc>::from_timestamp(ts.floor() as i64, 0).map(|d| d.date_naive()).unwrap_or_default()
}

/// 1 サンプル（ファイルの 1 行）
struct Row {
    at: f64,
    values: [Option<f64>; NCOLS],
}

impl Row {
    fn get(&self, col: &str) -> Option<f64> {
        METRIC_COLUMNS.iter().position(|c| *c == col).and_then(|i| self.values[i])
    }

    fn parse(line: &str) -> Option<Row> {
        let arr: Vec<Value> = serde_json::from_str(line).ok()?;
        let at = arr.first().and_then(|v| v.as_f64()).filter(|v| v.is_finite())?;
        let mut values = [None; NCOLS];
        for (i, v) in arr.iter().skip(1).take(NCOLS).enumerate() {
            values[i] = v.as_f64().filter(|v| v.is_finite() && *v >= 0.0);
        }
        Some(Row { at, values })
    }

    fn to_json(&self, index: usize) -> Value {
        let mut m = serde_json::Map::new();
        m.insert("id".into(), json!(index + 1));
        m.insert("sampled_at".into(), json!(iso(self.at)));
        m.insert("sampled_at_epoch".into(), json!(self.at));
        for (i, col) in METRIC_COLUMNS.iter().enumerate() {
            let v = self.values[i];
            let out = if *col == "game_available" || *col == "system_available" {
                json!(v.unwrap_or(0.0) > 0.0)
            } else if INT_COLUMNS.contains(col) {
                json!(v.map(|x| x as i64))
            } else {
                json!(v)
            };
            m.insert((*col).into(), out);
        }
        Value::Object(m)
    }
}

impl Store {
    pub fn new(dir: PathBuf) -> Self {
        let sessions = util::read_json(&dir.join("sessions.json"))
            .and_then(|v| serde_json::from_value::<SessionFile>(v).ok())
            .unwrap_or_default();
        Self {
            dir,
            inner: Mutex::new(Inner { sessions, last_purge: None }),
            sample_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// 集めた履歴（メトリクスとセッション）を空にする。history/ ごと archive へ移す（data_reset から呼ぶ）。
    /// サンプリングと重ならないよう sample_lock を取ってから行う。次のサンプルでフォルダを作り直す。
    pub async fn reset(&self, archive: &Path) -> std::io::Result<()> {
        let _guard = self.sample_lock.lock().await;
        let mut g = self.inner.lock().unwrap();
        crate::data_reset::move_into(archive, &self.dir)?;
        g.sessions = SessionFile::default();
        Ok(())
    }

    fn save_sessions(&self, file: &SessionFile) {
        let v = serde_json::to_value(file).unwrap_or(json!({}));
        if let Err(e) = std::fs::create_dir_all(&self.dir).and_then(|_| util::write_json_atomic(&self.dir.join("sessions.json"), &v, None)) {
            tracing::error!("セッション履歴を保存できません: {e}");
        }
    }

    fn record_metrics(&self, at: f64, game: Option<&Value>, system: Option<&Value>) -> std::io::Result<()> {
        let empty = json!({});
        let g = game.unwrap_or(&empty);
        let s = system.map(|s| &s["system"]).unwrap_or(&empty);
        let p = system.map(|s| &s["palworld"]).unwrap_or(&empty);
        let f = |v: &Value| finite(v, Some(0.0));
        let int = |v: &Value| f(v).map(|x| x.trunc());
        let row: Vec<Value> = vec![
            json!(at),
            json!(if game.is_some() { 1 } else { 0 }),
            json!(if system.is_some() { 1 } else { 0 }),
            json!(f(&g["serverfps"])),
            json!(f(&g["serverframetime"])),
            json!(int(&g["currentplayernum"])),
            json!(int(&g["maxplayernum"])),
            json!(f(&g["uptime"])),
            json!(int(&g["basecampnum"])),
            json!(int(&g["days"])),
            json!(f(&s["cpu_percent"])),
            json!(f(&s["mem_percent"])),
            json!(f(&s["mem_used_gb"])),
            json!(f(&s["mem_total_gb"])),
            json!(f(&s["disk_percent"])),
            json!(f(&s["disk_used_gb"])),
            json!(f(&s["disk_total_gb"])),
            json!(f(&p["cpu_percent"])),
            json!(f(&p["mem_mb"])),
            json!(f(&s["net_rx_bps"])),
            json!(f(&s["net_tx_bps"])),
        ];
        std::fs::create_dir_all(&self.dir)?;
        let mut file = std::fs::OpenOptions::new().create(true).append(true).open(day_file(&self.dir, date_of(at)))?;
        let mut line = serde_json::to_string(&row).unwrap_or_default();
        line.push('\n');
        file.write_all(line.as_bytes())
    }

    /// 期間内のサンプルを時間順に f へ渡す（日ごとのファイルを順に読む）。
    fn for_each_metric(&self, since: f64, until: f64, mut f: impl FnMut(Row)) {
        let mut date = date_of(since);
        let last = date_of(until);
        while date <= last {
            if let Ok(file) = std::fs::File::open(day_file(&self.dir, date)) {
                let mut rows: Vec<Row> = BufReader::new(file)
                    .lines()
                    .map_while(Result::ok)
                    .filter_map(|l| Row::parse(&l))
                    .filter(|r| r.at >= since && r.at <= until)
                    .collect();
                // 時計の巻き戻りがあっても時間順にする
                rows.sort_by(|a, b| a.at.total_cmp(&b.at));
                rows.into_iter().for_each(&mut f);
            }
            let Some(next) = date.succ_opt() else { break };
            date = next;
        }
    }

    /// 開始・継続・終了をセッションへ反映する。プレイヤー一覧が壊れていたら何もしない。
    fn update_sessions(&self, players: &Value, at: f64) -> Result<Value, String> {
        let list = players.as_array().ok_or("players がリストではありません")?;
        let mut current: BTreeMap<String, (String, String)> = BTreeMap::new();
        for p in list {
            if !p.is_object() {
                return Err("players の要素がオブジェクトではありません".into());
            }
            let uid = safe_text(&p["userId"], 256).trim().to_string();
            if uid.is_empty() {
                return Err("userId のないプレイヤーが含まれています".into());
            }
            current.entry(uid).or_insert((safe_text(&p["name"], 512), safe_text(&p["accountName"], 512)));
        }
        let (mut started, mut updated, mut ended) = (0, 0, 0);
        let mut g = self.inner.lock().unwrap();
        let file = &mut g.sessions;
        let active: HashMap<String, usize> = file
            .sessions
            .iter()
            .enumerate()
            .filter(|(_, s)| s.ended_at.is_none())
            .map(|(i, s)| (s.user_id.clone(), i))
            .collect();
        let mut new_sessions = Vec::new();
        for (uid, (name, account)) in &current {
            let start_new = match active.get(uid) {
                None => true,
                Some(&i) => {
                    let s = &mut file.sessions[i];
                    if at - s.last_seen > SESSION_STALE_AFTER_SECONDS {
                        // 長く見えなかった人は前のセッションを閉じて新しく始める
                        let end = (s.last_seen + SAMPLE_INTERVAL_SECONDS).max(s.started_at);
                        s.ended_at = Some(end);
                        s.duration_seconds = Some((end - s.started_at).max(0.0));
                        ended += 1;
                        true
                    } else {
                        s.last_seen = at.max(s.last_seen);
                        if !name.is_empty() {
                            s.player_name = name.clone();
                        }
                        if !account.is_empty() {
                            s.account_name = account.clone();
                        }
                        updated += 1;
                        false
                    }
                }
            };
            if start_new {
                new_sessions.push((uid.clone(), name.clone(), account.clone()));
                started += 1;
            }
        }
        for (uid, &i) in &active {
            if current.contains_key(uid) {
                continue;
            }
            let s = &mut file.sessions[i];
            let end = at.min(s.last_seen + SAMPLE_INTERVAL_SECONDS).max(s.started_at);
            s.ended_at = Some(end);
            s.duration_seconds = Some((end - s.started_at).max(0.0));
            ended += 1;
        }
        for (uid, name, account) in new_sessions {
            file.next_id += 1;
            file.sessions.push(Session {
                id: file.next_id,
                user_id: uid,
                player_name: name,
                account_name: account,
                started_at: at,
                last_seen: at,
                ended_at: None,
                duration_seconds: None,
            });
        }
        if started + updated + ended > 0 {
            self.save_sessions(&g.sessions);
        }
        Ok(json!({ "started": started, "updated": updated, "ended": ended, "active": current.len() }))
    }

    /// 長く観測できない開いたセッションを最終観測付近で閉じる。
    fn expire_stale(&self, now: f64) -> usize {
        let mut g = self.inner.lock().unwrap();
        let mut n = 0;
        for s in g.sessions.sessions.iter_mut() {
            if s.ended_at.is_none() && s.last_seen < now - SESSION_STALE_AFTER_SECONDS {
                let end = (s.last_seen + SAMPLE_INTERVAL_SECONDS).max(s.started_at);
                s.ended_at = Some(end);
                s.duration_seconds = Some((end - s.started_at).max(0.0));
                n += 1;
            }
        }
        if n > 0 {
            self.save_sessions(&g.sessions);
        }
        n
    }

    /// 1 時間に 1 回、保持期間を過ぎた日のファイルと終了済みセッションを消す。
    fn purge_if_due(&self, now: f64) {
        let mut g = self.inner.lock().unwrap();
        if g.last_purge.map(|t| t.elapsed().as_secs_f64() < PURGE_INTERVAL_SECONDS).unwrap_or(false) {
            return;
        }
        g.last_purge = Some(std::time::Instant::now());
        let cutoff = now - (RETENTION_DAYS * 86_400) as f64;
        let cutoff_date = date_of(cutoff);
        if let Ok(entries) = std::fs::read_dir(&self.dir) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                let Some(d) = name.strip_prefix("metrics-").and_then(|s| s.strip_suffix(".jsonl")) else { continue };
                if let Ok(date) = NaiveDate::parse_from_str(d, "%Y%m%d") {
                    if date < cutoff_date {
                        let _ = std::fs::remove_file(e.path());
                    }
                }
            }
        }
        let before = g.sessions.sessions.len();
        g.sessions.sessions.retain(|s| s.ended_at.map(|e| e >= cutoff).unwrap_or(true));
        if g.sessions.sessions.len() != before {
            self.save_sessions(&g.sessions);
        }
    }

    fn session_json(s: &Session, now: f64) -> Value {
        let open = s.ended_at.is_none();
        let stale = open && now - s.last_seen > SESSION_STALE_AFTER_SECONDS;
        let duration = if open {
            let end = if stale {
                (s.last_seen + SAMPLE_INTERVAL_SECONDS).max(s.started_at)
            } else {
                now.max(s.last_seen).max(s.started_at)
            };
            (end - s.started_at).max(0.0)
        } else {
            s.duration_seconds.unwrap_or_else(|| (s.ended_at.unwrap_or(s.started_at) - s.started_at).max(0.0))
        };
        json!({
            "id": s.id,
            "name": s.player_name,
            "account_name": s.account_name,
            "started_at": iso(s.started_at),
            "last_seen": iso(s.last_seen),
            "ended_at": s.ended_at.and_then(iso),
            "duration_seconds": duration,
            "active": open && !stale,
            "stale": stale,
        })
    }
}

fn downsample_indices(total: usize, limit: usize) -> Vec<usize> {
    if total <= limit {
        return (0..total).collect();
    }
    if limit == 1 {
        return vec![total - 1];
    }
    let last = (total - 1) as f64;
    (0..limit).map(|i| (i as f64 * last / (limit - 1) as f64).round() as usize).collect()
}

fn average(v: &[f64]) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    let r = v.iter().sum::<f64>() / v.len() as f64;
    r.is_finite().then_some(r)
}

fn max_of(v: &[f64]) -> Option<f64> {
    v.iter().copied().reduce(f64::max)
}

impl App {
    /// 30 秒ごとに 1 回: ゲームのメトリクス・プレイヤー・システムを取り、取れた分だけ残す。
    pub async fn history_sample(&self) {
        let store = &self.history;
        let _guard = store.sample_lock.lock().await;
        let at = epoch_now();
        let (game, players, system) = tokio::join!(self.pal_metrics(), self.pal_players(), self.system_metrics());
        let game = game.ok().filter(Value::is_object);
        let system = Some(system).filter(|v| v["system"].is_object());
        let players = players.ok().filter(Value::is_object);

        let st = self.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let store = &st.history;
            if game.is_some() || system.is_some() {
                if let Err(e) = store.record_metrics(at, game.as_ref(), system.as_ref()) {
                    tracing::error!("メトリクス履歴を保存できません: {e}");
                }
            }
            if let Some(p) = players {
                if let Err(e) = store.update_sessions(&p["players"], at) {
                    tracing::warn!("players 応答をセッション履歴へ反映できません: {e}");
                }
            }
            store.expire_stale(at);
            store.purge_if_due(at);
        })
        .await;
    }

    pub async fn run_history_sampler(self) {
        loop {
            if self.config().setup_completed() {
                self.history_sample().await;
            }
            if self.stopping.wait_timeout(Duration::from_secs_f64(SAMPLE_INTERVAL_SECONDS)).await {
                return;
            }
        }
    }
}

// ── ルーター ─────────────────────────────────────────────────────

fn param_hours(q: &HashMap<String, String>) -> Result<f64, ApiError> {
    match q.get("hours") {
        None => Ok(24.0),
        Some(s) => match s.parse::<f64>() {
            Ok(h) if h.is_finite() && h > 0.0 => Ok(h.min(24.0 * 365.0)),
            _ => Err(ApiError::new(422, "hours は 0 より大きい数で指定してください")),
        },
    }
}

fn param_limit(q: &HashMap<String, String>, default: usize) -> Result<usize, ApiError> {
    match q.get("limit") {
        None => Ok(default),
        Some(s) => match s.parse::<usize>() {
            Ok(n) if (1..=MAX_QUERY_LIMIT).contains(&n) => Ok(n),
            _ => Err(ApiError::new(422, format!("limit は 1〜{MAX_QUERY_LIMIT} で指定してください"))),
        },
    }
}

pub async fn metrics(State(app): State<App>, Query(q): Query<HashMap<String, String>>) -> ApiResult {
    let hours = param_hours(&q)?;
    let limit = param_limit(&q, 500)?;
    let until = epoch_now();
    let since = until - hours * 3600.0;
    let points = tokio::task::spawn_blocking(move || {
        let store = &app.history;
        // 1 回目で件数を数え、2 回目で間引いた行だけ取り出す（全件をメモリに載せない）
        let mut total = 0usize;
        store.for_each_metric(since, until, |_| total += 1);
        let pick = downsample_indices(total, limit);
        let mut out = Vec::with_capacity(pick.len());
        let mut i = 0usize;
        let mut k = 0usize;
        store.for_each_metric(since, until, |row| {
            while k < pick.len() && pick[k] == i {
                out.push(row.to_json(i));
                k += 1;
            }
            i += 1;
        });
        out
    })
    .await
    .map_err(|_| ApiError::new(500, "履歴を読めませんでした"))?;
    Ok(Json(json!({ "hours": hours, "count": points.len(), "metrics": points })))
}

pub async fn sessions(State(app): State<App>, Query(q): Query<HashMap<String, String>>) -> ApiResult {
    let limit = param_limit(&q, 100)?;
    let active_only = match q.get("active_only").map(|s| s.to_lowercase()) {
        None => false,
        Some(s) if ["true", "1", "yes", "on"].contains(&s.as_str()) => true,
        Some(s) if ["false", "0", "no", "off"].contains(&s.as_str()) => false,
        Some(_) => return Err(ApiError::new(422, "active_only は true か false で指定してください")),
    };
    let now = epoch_now();
    let g = app.history.inner.lock().unwrap();
    let mut list: Vec<&Session> = g
        .sessions
        .sessions
        .iter()
        .filter(|s| !active_only || (s.ended_at.is_none() && s.last_seen >= now - SESSION_STALE_AFTER_SECONDS))
        .collect();
    list.sort_by(|a, b| b.started_at.total_cmp(&a.started_at).then(b.id.cmp(&a.id)));
    let items: Vec<Value> = list.into_iter().take(limit).map(|s| Store::session_json(s, now)).collect();
    Ok(Json(json!({ "count": items.len(), "active_only": active_only, "sessions": items })))
}

pub async fn summary(State(app): State<App>, Query(q): Query<HashMap<String, String>>) -> ApiResult {
    let hours = param_hours(&q)?;
    let until = epoch_now();
    let since = until - hours * 3600.0;
    let app2 = app.clone();
    let (samples, fps, frame, players, cpu, mem, palmem) = tokio::task::spawn_blocking(move || {
        let (mut n, mut fps, mut frame, mut players, mut cpu, mut mem, mut palmem) =
            (0usize, vec![], vec![], vec![], vec![], vec![], vec![]);
        app2.history.for_each_metric(since, until, |r| {
            n += 1;
            fps.extend(r.get("server_fps"));
            frame.extend(r.get("server_frame_time_ms"));
            players.extend(r.get("current_players").map(f64::trunc));
            cpu.extend(r.get("system_cpu_percent"));
            mem.extend(r.get("system_memory_percent"));
            palmem.extend(r.get("palworld_memory_mb"));
        });
        (n, fps, frame, players, cpu, mem, palmem)
    })
    .await
    .map_err(|_| ApiError::new(500, "履歴を読めませんでした"))?;

    let g = app.history.inner.lock().unwrap();
    let in_window: Vec<&Session> = g
        .sessions
        .sessions
        .iter()
        .filter(|s| {
            s.started_at <= until
                && match s.ended_at {
                    Some(e) => e >= since,
                    None => s.last_seen + SAMPLE_INTERVAL_SECONDS >= since,
                }
        })
        .collect();
    let unique: std::collections::HashSet<&str> = in_window.iter().map(|s| s.user_id.as_str()).collect();
    let mut durations = Vec::new();
    let mut active = 0;
    for s in &in_window {
        let v = Store::session_json(s, until);
        if v["active"] == json!(true) {
            active += 1;
        }
        durations.extend(v["duration_seconds"].as_f64());
    }
    Ok(Json(json!({
        "hours": hours,
        "since": iso(since),
        "until": iso(until),
        "metric_samples": samples,
        "peak_fps": max_of(&fps),
        "avg_fps": average(&fps),
        "avg_frame_time_ms": average(&frame),
        "peak_players": max_of(&players).map(|x| x as i64),
        "avg_players": average(&players),
        "unique_players": unique.len(),
        "session_count": in_window.len(),
        "active_sessions": active,
        "avg_session_duration_seconds": average(&durations),
        "avg_system_cpu_percent": average(&cpu),
        "peak_system_memory_percent": max_of(&mem),
        "peak_palworld_memory_mb": max_of(&palmem),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_store(name: &str) -> Store {
        let dir = std::env::temp_dir().join(format!("pm-history-test-{name}-{}", util::random_hex(4)));
        Store::new(dir)
    }

    #[test]
    fn downsamples_with_ends() {
        assert_eq!(downsample_indices(3, 5), vec![0, 1, 2]);
        assert_eq!(downsample_indices(10, 1), vec![9]);
        assert_eq!(downsample_indices(10, 3), vec![0, 5, 9]);
    }

    #[test]
    fn sessions_start_continue_end() {
        let st = tmp_store("sessions");
        let t = 1_800_000_000.0;
        let p = json!([{ "userId": "u1", "name": "A", "accountName": "a" }]);
        assert_eq!(st.update_sessions(&p, t).unwrap()["started"], 1);
        assert_eq!(st.update_sessions(&p, t + 30.0).unwrap()["updated"], 1);
        assert_eq!(st.update_sessions(&json!([]), t + 60.0).unwrap()["ended"], 1);
        // 壊れた応答では何も変えない
        assert!(st.update_sessions(&json!([{ "name": "x" }]), t + 90.0).is_err());
        let g = st.inner.lock().unwrap();
        let s = &g.sessions.sessions[0];
        assert_eq!(s.ended_at, Some(t + 60.0));
        assert_eq!(s.duration_seconds, Some(60.0));
        drop(g);
        let _ = std::fs::remove_dir_all(&st.dir);
    }

    #[test]
    fn records_and_reads_metrics() {
        let st = tmp_store("metrics");
        let t = 1_800_000_000.0;
        let game = json!({ "serverfps": 60, "currentplayernum": 2 });
        let sys = json!({ "system": { "cpu_percent": 12.5 }, "palworld": { "mem_mb": 1000.0 } });
        st.record_metrics(t, Some(&game), Some(&sys)).unwrap();
        st.record_metrics(t + 30.0, None, Some(&sys)).unwrap();
        let mut rows = vec![];
        st.for_each_metric(t - 1.0, t + 31.0, |r| rows.push(r.to_json(rows.len())));
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["server_fps"], json!(60.0));
        assert_eq!(rows[0]["current_players"], json!(2));
        assert_eq!(rows[1]["game_available"], json!(false));
        assert_eq!(rows[1]["system_cpu_percent"], json!(12.5));
        let _ = std::fs::remove_dir_all(&st.dir);
    }
}
