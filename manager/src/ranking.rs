//! プレイヤーランキング（累計プレイ時間・最高レベル・ログイン日数）。
//!
//! Palworld の REST API はプレイ時間を返さないため、/players を定期的に読み、
//! 前回と今回の両方にいた userId に実経過秒を足して累計を出す（誤差はサンプル間隔ほど）。
//!
//! データを失わないための作り:
//! - 変化があったサンプルごとに data_dir/ranking.json を原子的に書き直す
//! - 10 分ごとに ranking.json.bak へ写す（壊れたときの戻り先）
//! - 起動時に読み込み、続きから足していく（空にするのは画面の「収集データのリセット」だけ）
//! - 壊れたファイルは ranking.json.corrupt-日時 に退避してから .bak を使う
//!
//! 数え方:
//! - API が失敗したとき（Palworld 停止中など）と応答の形が不正なときは基準を捨て、その間は足さない
//! - サンプル間隔の 3 倍を超える空きも足さない
//! - ログイン日数は設定のタイムゾーンでの日付で「オンラインを見た日」の数
//! - 最高レベルは見た level の最大値（下がっても残す）

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::extract::{Query, State};
use axum::http::{header, HeaderValue};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::state::App;
use crate::util::{self, ApiError, ApiResult};

pub const SAMPLE_INTERVAL_SECONDS: u64 = 10;
/// サンプル間隔の何倍を超えたら異常な空きとして足さないか
const MAX_GAP_FACTOR: u64 = 3;
/// .bak へ写す間隔
const BACKUP_INTERVAL: Duration = Duration::from_secs(600);

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Entry {
    pub name: String,
    #[serde(rename = "accountName")]
    pub account_name: String,
    pub total_seconds: f64,
    pub max_level: u64,
    pub login_days: u64,
    pub last_login_date: Option<String>,
    pub first_seen: String,
    pub last_seen: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Data {
    pub version: u32,
    pub started_at: String,
    pub last_updated: Option<String>,
    pub players: BTreeMap<String, Entry>,
}

impl Data {
    fn empty(now_iso: String) -> Self {
        Data { version: 1, started_at: now_iso, last_updated: None, players: BTreeMap::new() }
    }
}

struct Inner {
    data: Data,
    /// 前回サンプルでオンラインだった userId（プロセス内だけ）
    prev_ids: HashSet<String>,
    /// 前回サンプルの時刻（単調時計）
    prev_at: Option<Instant>,
    last_backup: Option<Instant>,
}

pub struct Tracker {
    path: PathBuf,
    bak: PathBuf,
    inner: Mutex<Inner>,
    /// サンプリングの重なりを防ぐ
    sample_lock: tokio::sync::Mutex<()>,
}

/// 0 以上の有限な数に直す。直せなければ None。
fn non_negative(v: Option<&Value>) -> Option<f64> {
    let f = match v? {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.trim().parse::<f64>().ok()?,
        Value::Bool(b) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        _ => return None,
    };
    (f.is_finite() && f >= 0.0).then_some(f)
}

fn text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(Value::Bool(false)) => String::new(),
        Some(other) => other.to_string(),
    }
}

/// 読み込んだ JSON を型をそろえて Data にする。最低限の形でなければ None。
/// 手で直したり一部が壊れたりしたレコードがあっても落ちないよう、数は直せなければ 0 にし、
/// オブジェクトでないプレイヤーは捨てる。
fn sanitize(v: Value, now_iso: &str) -> Option<Data> {
    let obj = v.as_object()?;
    let players = obj.get("players")?.as_object()?;
    let mut out = BTreeMap::new();
    for (user_id, e) in players {
        let Some(e) = e.as_object() else {
            tracing::warn!("ranking.json の不正なレコードを捨てました: {user_id}");
            continue;
        };
        out.insert(
            user_id.clone(),
            Entry {
                name: text(e.get("name")),
                account_name: text(e.get("accountName")),
                total_seconds: non_negative(e.get("total_seconds")).unwrap_or(0.0),
                max_level: non_negative(e.get("max_level")).unwrap_or(0.0) as u64,
                login_days: non_negative(e.get("login_days")).unwrap_or(0.0) as u64,
                last_login_date: e.get("last_login_date").and_then(|v| v.as_str()).map(str::to_string),
                first_seen: text(e.get("first_seen")),
                last_seen: text(e.get("last_seen")),
            },
        );
    }
    Some(Data {
        version: 1,
        started_at: obj
            .get("started_at")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| now_iso.to_string()),
        last_updated: obj.get("last_updated").and_then(|v| v.as_str()).map(str::to_string),
        players: out,
    })
}

fn read_data(path: &std::path::Path, now_iso: &str) -> Option<Data> {
    let bytes = std::fs::read(path).ok()?;
    let v: Value = serde_json::from_slice(&bytes).ok()?;
    sanitize(v, now_iso)
}

/// /players の応答を検証してプレイヤーの配列を返す。
fn validate_players(resp: &Value) -> Result<Vec<&serde_json::Map<String, Value>>, &'static str> {
    let obj = resp.as_object().ok_or("応答がオブジェクトではありません")?;
    match obj.get("players") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(list)) => list
            .iter()
            .map(|p| p.as_object().ok_or("players の要素がオブジェクトではありません"))
            .collect(),
        Some(_) => Err("players がリストではありません"),
    }
}

/// 1 サンプル分を反映する（I/O なし）。戻り値は (今回オンラインの userId, 変化があったか)。
/// elapsed 秒は「前回もオンラインだった userId」にだけ足す（入った直後の人は次のサンプルから）。
fn apply_sample(
    data: &mut Data,
    players: &[&serde_json::Map<String, Value>],
    elapsed: f64,
    today: &str,
    now_iso: &str,
    prev_ids: &HashSet<String>,
) -> (HashSet<String>, bool) {
    let mut current = HashSet::new();
    let mut changed = false;
    for p in players {
        let user_id = text(p.get("userId")).trim().to_string();
        if user_id.is_empty() || !current.insert(user_id.clone()) {
            // 識別子がないもの、同じ応答内の重複は足さない
            continue;
        }
        let e = data.players.entry(user_id.clone()).or_insert_with(|| Entry {
            first_seen: now_iso.to_string(),
            last_seen: now_iso.to_string(),
            ..Entry::default()
        });
        // 表示名は最新の値で上書きする（名前は変わることがある）
        let name = text(p.get("name"));
        if !name.is_empty() {
            e.name = name;
        }
        let account = text(p.get("accountName"));
        if !account.is_empty() {
            e.account_name = account;
        }
        let level = non_negative(p.get("level")).unwrap_or(0.0) as u64;
        if level > e.max_level {
            e.max_level = level;
        }
        if e.last_login_date.as_deref() != Some(today) {
            e.last_login_date = Some(today.to_string());
            e.login_days += 1;
        }
        e.last_seen = now_iso.to_string();
        if elapsed > 0.0 && prev_ids.contains(&user_id) {
            e.total_seconds += elapsed;
        }
        changed = true;
    }
    if changed {
        data.last_updated = Some(now_iso.to_string());
    }
    (current, changed)
}

impl Tracker {
    /// 保存済みのランキングを読み込む（起動時に 1 回）。
    pub fn load(path: PathBuf) -> Tracker {
        let bak = path.with_file_name("ranking.json.bak");
        let now_iso = util::now_utc_iso();
        let mut data = None;
        if path.exists() {
            data = read_data(&path, &now_iso);
            if data.is_none() {
                // 壊れたファイルは黙って捨てず、退避してから .bak を使う
                let q = path.with_file_name(format!(
                    "ranking.json.corrupt-{}",
                    chrono::Local::now().format("%Y%m%d_%H%M%S")
                ));
                match std::fs::rename(&path, &q) {
                    Ok(()) => tracing::error!("ranking.json が壊れていたため {} に退避しました", q.display()),
                    Err(e) => tracing::error!("壊れた ranking.json を退避できません: {e}"),
                }
            }
        }
        if data.is_none() && bak.exists() {
            data = read_data(&bak, &now_iso);
            if data.is_some() {
                tracing::warn!("ranking.json.bak からランキングを戻しました");
            }
        }
        Tracker {
            path,
            bak,
            inner: Mutex::new(Inner {
                data: data.unwrap_or_else(|| Data::empty(now_iso)),
                prev_ids: HashSet::new(),
                prev_at: None,
                last_backup: None,
            }),
            sample_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// 集めたランキングを空にする。今のファイルは archive へ移す（data_reset から呼ぶ）。
    /// サンプリングと重ならないよう sample_lock を取ってから行う。
    pub async fn reset(&self, archive: &Path) -> std::io::Result<()> {
        let _guard = self.sample_lock.lock().await;
        crate::data_reset::move_into(archive, &self.path)?;
        crate::data_reset::move_into(archive, &self.bak)?;
        let mut g = self.inner.lock().unwrap();
        g.data = Data::empty(util::now_utc_iso());
        g.prev_ids.clear();
        g.prev_at = None;
        g.last_backup = None;
        Ok(())
    }

    fn reset_baseline(&self) {
        let mut g = self.inner.lock().unwrap();
        g.prev_ids.clear();
        g.prev_at = None;
    }

    /// 画面に返す一覧（累計プレイ時間の降順）。
    pub fn view(&self) -> Value {
        let g = self.inner.lock().unwrap();
        let mut players: Vec<Value> = g
            .data
            .players
            .iter()
            .map(|(id, e)| {
                json!({
                    "userId": id,
                    "name": e.name,
                    "accountName": e.account_name,
                    "total_seconds": (e.total_seconds * 10.0).round() / 10.0,
                    "max_level": e.max_level,
                    "login_days": e.login_days,
                    "last_seen": if e.last_seen.is_empty() { Value::Null } else { json!(e.last_seen) },
                    "online": g.prev_ids.contains(id),
                })
            })
            .collect();
        players.sort_by(|a, b| {
            let fa = a["total_seconds"].as_f64().unwrap_or(0.0);
            let fb = b["total_seconds"].as_f64().unwrap_or(0.0);
            fb.total_cmp(&fa)
        });
        json!({
            "started_at": g.data.started_at,
            "updated": g.data.last_updated,
            "sample_interval": SAMPLE_INTERVAL_SECONDS,
            "players": players,
        })
    }
}

impl App {
    /// 1 回分のサンプリング。
    pub async fn ranking_sample(&self) {
        let _guard = self.ranking.sample_lock.lock().await;
        let resp = match self.pal_players().await {
            Ok(v) => v,
            Err(_) => {
                // Palworld 停止中などは足さない。基準を捨て、戻ったら取り直す
                self.ranking.reset_baseline();
                return;
            }
        };
        let players = match validate_players(&resp) {
            Ok(p) => p,
            Err(why) => {
                tracing::warn!("players の応答が不正のため、このサンプルは数えません: {why}");
                self.ranking.reset_baseline();
                return;
            }
        };
        let now_at = Instant::now();
        let now = util::now_in(self.config().tz());
        let today = now.format("%Y-%m-%d").to_string();
        let now_iso = util::iso_tz(&now);

        let (bytes, backup_due) = {
            let mut g = self.ranking.inner.lock().unwrap();
            let elapsed = match g.prev_at {
                Some(prev) => {
                    let gap = now_at.duration_since(prev);
                    // 異常な空き（処理の停滞など）は足さず、基準だけ進める
                    if gap > Duration::ZERO && gap <= Duration::from_secs(SAMPLE_INTERVAL_SECONDS * MAX_GAP_FACTOR) {
                        gap.as_secs_f64()
                    } else {
                        0.0
                    }
                }
                None => 0.0,
            };
            let prev_ids = std::mem::take(&mut g.prev_ids);
            let (current, changed) = apply_sample(&mut g.data, &players, elapsed, &today, &now_iso, &prev_ids);
            g.prev_ids = current;
            g.prev_at = Some(now_at);
            if !changed {
                return;
            }
            let due = g.last_backup.map_or(true, |t| now_at.duration_since(t) >= BACKUP_INTERVAL);
            if due {
                g.last_backup = Some(now_at);
            }
            let mut s = serde_json::to_vec_pretty(&g.data).unwrap_or_default();
            s.push(b'\n');
            (s, due)
        };

        let path = self.ranking.path.clone();
        let bak = self.ranking.bak.clone();
        let r = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            util::atomic_write(&path, &bytes, Some(0o600))?;
            if backup_due {
                // .bak も原子的に置き換える（書き換え中に落ちても正常な .bak を壊さない）
                if let Err(e) = util::atomic_write(&bak, &bytes, Some(0o600)) {
                    tracing::warn!("ranking.json.bak を更新できません: {e}");
                }
            }
            Ok(())
        })
        .await;
        match r {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::error!("ranking.json を保存できません: {e}"),
            Err(e) => tracing::error!("ranking.json の保存処理が落ちました: {e}"),
        }
    }

    /// 定期サンプリング（初期設定が終わってから動く）。
    pub async fn run_ranking_sampler(self) {
        loop {
            if self.config().setup_completed() {
                self.ranking_sample().await;
            }
            if self.stopping.wait_timeout(Duration::from_secs(SAMPLE_INTERVAL_SECONDS)).await {
                break;
            }
        }
    }
}

// ---- API ----

pub async fn ranking(State(app): State<App>) -> ApiResult {
    Ok(Json(app.ranking.view()))
}

const METRICS: [&str; 3] = ["total_seconds", "max_level", "login_days"];
const CSV_HEADERS: [&str; 8] = [
    "順位",
    "名前",
    "アカウント",
    "累計プレイ時間（秒）",
    "最高Lv",
    "ログイン日数",
    "最終ログイン（ISO 8601）",
    "状態",
];

/// 表計算ソフトが数式として読みうる文字列を、文字列のまま固定する。
fn safe_cell(s: &str) -> String {
    let stripped = s.trim_start();
    let formula = ['=', '+', '-', '@', '＝', '＋', '－', '＠'];
    if s.starts_with(['\t', '\r', '\n']) || stripped.starts_with(formula) {
        format!("'{s}")
    } else {
        s.to_string()
    }
}

/// CSV の 1 セル（必要なときだけ "" で囲む）。
fn csv_field(s: &str) -> String {
    if s.contains([',', '"', '\r', '\n']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

fn num_text(v: &Value) -> String {
    match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else {
                let f = n.as_f64().unwrap_or(0.0);
                if f.fract() == 0.0 { format!("{f:.1}") } else { f.to_string() }
            }
        }
        _ => "0".into(),
    }
}

fn build_csv(view: &Value, metric: &str) -> Vec<u8> {
    let mut players: Vec<&Value> = view["players"].as_array().map(|a| a.iter().collect()).unwrap_or_default();
    // 選んだ指標の降順、同じなら累計時間の降順、さらに userId の昇順で並べる
    players.sort_by(|a, b| {
        let m = |p: &Value| p[metric].as_f64().unwrap_or(0.0);
        let t = |p: &Value| p["total_seconds"].as_f64().unwrap_or(0.0);
        let s = |p: &Value, k: &str| p[k].as_str().unwrap_or("").to_string();
        m(b).total_cmp(&m(a))
            .then(t(b).total_cmp(&t(a)))
            .then(s(a, "userId").cmp(&s(b, "userId")))
            .then(s(a, "name").cmp(&s(b, "name")))
            .then(s(a, "accountName").cmp(&s(b, "accountName")))
    });
    let mut out = String::from("\u{feff}");
    out.push_str(&CSV_HEADERS.join(","));
    out.push_str("\r\n");
    for (i, p) in players.iter().enumerate() {
        let name = p["name"].as_str().filter(|s| !s.is_empty()).unwrap_or("(不明)");
        let row = [
            (i + 1).to_string(),
            safe_cell(name),
            safe_cell(p["accountName"].as_str().unwrap_or("")),
            num_text(&p["total_seconds"]),
            num_text(&p["max_level"]),
            num_text(&p["login_days"]),
            safe_cell(p["last_seen"].as_str().unwrap_or("")),
            if p["online"].as_bool() == Some(true) { "オンライン" } else { "オフライン" }.to_string(),
        ];
        let cells: Vec<String> = row.iter().map(|c| csv_field(c)).collect();
        out.push_str(&cells.join(","));
        out.push_str("\r\n");
    }
    out.into_bytes()
}

pub async fn export_csv(State(app): State<App>, Query(q): Query<HashMap<String, String>>) -> Result<Response, ApiError> {
    let metric = q.get("metric").map(String::as_str).unwrap_or("");
    if !METRICS.contains(&metric) {
        return Err(ApiError::new(422, "metric は total_seconds / max_level / login_days のどれかを指定してください"));
    }
    let body = build_csv(&app.ranking.view(), metric);
    let mut res = body.into_response();
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/csv; charset=utf-8"));
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"ranking-{metric}.csv\"")) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    util::apply_no_store(h);
    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn players(v: &Value) -> Vec<&serde_json::Map<String, Value>> {
        validate_players(v).unwrap()
    }

    #[test]
    fn adds_time_only_for_continuing_players() {
        let mut d = Data::empty("t0".into());
        let resp = json!({"players": [{"userId": "a", "name": "A", "level": 5}, {"userId": "a"}]});
        let (ids, changed) = apply_sample(&mut d, &players(&resp), 10.0, "2026-12-04", "t1", &HashSet::new());
        assert!(changed);
        assert_eq!(d.players["a"].total_seconds, 0.0);
        assert_eq!(d.players["a"].login_days, 1);
        let resp2 = json!({"players": [{"userId": "a", "level": 3}]});
        apply_sample(&mut d, &players(&resp2), 10.0, "2026-12-04", "t2", &ids);
        let e = &d.players["a"];
        assert_eq!(e.total_seconds, 10.0);
        assert_eq!(e.max_level, 5);
        assert_eq!(e.login_days, 1);
        assert_eq!(e.name, "A");
    }

    #[test]
    fn rejects_bad_shapes_and_sanitizes() {
        assert!(validate_players(&json!({"players": "x"})).is_err());
        assert!(validate_players(&json!({"players": [1]})).is_err());
        assert!(validate_players(&json!({})).unwrap().is_empty());
        let d = sanitize(
            json!({"players": {"a": {"total_seconds": "12.5", "max_level": -3}, "b": 1}}),
            "now",
        )
        .unwrap();
        assert_eq!(d.players.len(), 1);
        assert_eq!(d.players["a"].total_seconds, 12.5);
        assert_eq!(d.players["a"].max_level, 0);
        assert!(sanitize(json!([]), "now").is_none());
    }

    #[test]
    fn csv_guards_formulas() {
        let view = json!({"players": [
            {"userId": "1", "name": "=cmd", "accountName": "a,b", "total_seconds": 5.0, "max_level": 2, "login_days": 1, "last_seen": "x", "online": true}
        ]});
        let s = String::from_utf8(build_csv(&view, "max_level")).unwrap();
        assert!(s.starts_with('\u{feff}'));
        assert!(s.contains("1,'=cmd,\"a,b\",5.0,2,1,x,オンライン\r\n"));
    }
}
