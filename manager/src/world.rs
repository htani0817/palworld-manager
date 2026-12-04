//! ワールドの Actor を集計する（/api/world/snapshot）。
//!
//! /game-data の生データは大きいので持たず、集計した結果（点は最大 10000 件）を
//! 15 秒だけキャッシュする。識別子や接続情報は表示用データに含めない。

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use axum::extract::{Query, State};
use axum::Json;
use serde_json::{json, Map, Value};

use crate::pal::PalError;
use crate::state::App;
use crate::util::{ApiError, ApiResult};

const CACHE_TTL: Duration = Duration::from_secs(15);
const DEFAULT_POINT_LIMIT: usize = 5000;
const MAX_POINT_LIMIT: usize = 10000;
const MAX_WARNINGS_PER_KIND: usize = 200;
const MAX_GUILDS: usize = 1000;
const MAX_TEXT_LENGTH: usize = 200;
const CHARACTER_UNIT_TYPES: [&str; 5] = ["Player", "OtomoPal", "BaseCampPal", "WildPal", "NPC"];
const COUNT_TYPES: [&str; 6] = ["Player", "OtomoPal", "BaseCampPal", "WildPal", "NPC", "PalBox"];
const WARNING_KINDS: [&str; 3] = ["low_hp", "hp_zero", "inactive"];

fn safe_text(v: &Value) -> Option<String> {
    v.as_str().map(|s| s.chars().take(MAX_TEXT_LENGTH).collect())
}

fn safe_float(v: &Value) -> Option<f64> {
    let n = match v {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    n.is_finite().then_some(n)
}

fn safe_int(v: &Value) -> Option<i64> {
    let n = safe_float(v)?;
    (n.fract() == 0.0 && n.abs() < 9.0e15).then_some(n as i64)
}

fn normalize_is_active(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::String(s) => match s.trim().to_lowercase().as_str() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// 表示用の 1 点（許可した項目だけ）
#[derive(Clone)]
struct Point {
    kind: &'static str,
    unit_type: Option<&'static str>,
    nickname: Option<String>,
    guild_name: Option<String>,
    level: Option<i64>,
    hp: Option<i64>,
    max_hp: Option<i64>,
    is_active: Option<bool>,
    x: Option<f64>,
    y: Option<f64>,
    z: Option<f64>,
}

impl Point {
    fn point_type(&self) -> Option<&'static str> {
        if self.kind == "PalBox" { Some("PalBox") } else { self.unit_type }
    }
    fn has_location(&self) -> bool {
        self.x.is_some() && self.y.is_some()
    }
    fn is_low_hp(&self) -> bool {
        matches!((self.hp, self.max_hp), (Some(hp), Some(max)) if max > 0 && hp > 0 && hp * 4 <= max)
    }
    fn is_hp_zero(&self) -> bool {
        matches!(self.hp, Some(hp) if hp <= 0)
    }
    fn to_json(&self) -> Value {
        json!({
            "type": self.kind,
            "unit_type": self.unit_type,
            "nickname": self.nickname,
            "guild_name": self.guild_name,
            "level": self.level,
            "hp": self.hp,
            "max_hp": self.max_hp,
            "is_active": self.is_active,
            "x": self.x,
            "y": self.y,
            "z": self.z,
        })
    }
}

/// 集計結果（点の選び出し前）
struct Aggregate {
    supported: bool,
    head: Map<String, Value>,
    candidates: Vec<Point>,
    total_points: usize,
}

/// 再現性のある簡単な乱数（リザーバーサンプリング用）
struct Lcg(u64);
impl Lcg {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((self.0 >> 33) as usize) % n.max(1)
    }
}

fn aggregate(payload: &Value, supported: bool) -> Aggregate {
    let empty = vec![];
    let actors = payload.get("ActorData").and_then(Value::as_array).unwrap_or(&empty);
    let mut counts: BTreeMap<&str, u64> = COUNT_TYPES.iter().map(|t| (*t, 0)).collect();
    // (guild_id, guild_name) → [player, otomo, basecamp, palbox]
    let mut guilds: HashMap<(Option<String>, Option<String>), [u64; 4]> = HashMap::new();
    let mut guilds_truncated = false;
    let mut points: Vec<Point> = Vec::new();
    let mut reps: BTreeMap<&'static str, Point> = BTreeMap::new();
    let mut total_points = 0usize;
    let mut rng = Lcg(0);
    let mut warnings: BTreeMap<&str, Vec<Value>> = WARNING_KINDS.iter().map(|k| (*k, vec![])).collect();
    let mut warning_totals: BTreeMap<&str, u64> = WARNING_KINDS.iter().map(|k| (*k, 0)).collect();

    for actor in actors {
        if !actor.is_object() {
            continue;
        }
        let (kind, unit_type, count_type): (&'static str, Option<&'static str>, &'static str) =
            match actor["Type"].as_str() {
                Some("Character") => {
                    let Some(u) = actor["UnitType"].as_str().and_then(|u| CHARACTER_UNIT_TYPES.iter().find(|t| **t == u))
                    else {
                        continue;
                    };
                    ("Character", Some(*u), *u)
                }
                Some("PalBox") => ("PalBox", None, "PalBox"),
                _ => continue,
            };
        *counts.get_mut(count_type).unwrap() += 1;
        let p = Point {
            kind,
            unit_type,
            nickname: safe_text(&actor["NickName"]),
            guild_name: safe_text(&actor["GuildName"]),
            level: safe_int(&actor["level"]),
            hp: safe_int(&actor["HP"]),
            max_hp: safe_int(&actor["MaxHP"]),
            is_active: normalize_is_active(&actor["IsActive"]),
            x: safe_float(&actor["LocationX"]),
            y: safe_float(&actor["LocationY"]),
            z: safe_float(&actor["LocationZ"]),
        };

        let gid = safe_text(&actor["GuildID"]).filter(|s| !s.is_empty());
        let gname = safe_text(&actor["GuildName"]);
        let has_guild = gid.is_some() || gname.as_deref().map(|s| !s.is_empty()).unwrap_or(false);
        let slot = match count_type {
            "Player" => Some(0),
            "OtomoPal" => Some(1),
            "BaseCampPal" => Some(2),
            "PalBox" => Some(3),
            _ => None,
        };
        if let (true, Some(slot)) = (has_guild, slot) {
            let key = (gid, gname);
            if let Some(g) = guilds.get_mut(&key) {
                g[slot] += 1;
            } else if guilds.len() >= MAX_GUILDS {
                guilds_truncated = true;
            } else {
                let mut g = [0u64; 4];
                g[slot] = 1;
                guilds.insert(key, g);
            }
        }

        if p.has_location() {
            total_points += 1;
            if let Some(t) = p.point_type() {
                reps.entry(t).or_insert_with(|| p.clone());
            }
            if points.len() < MAX_POINT_LIMIT {
                points.push(p.clone());
            } else {
                let r = rng.below(total_points);
                if r < MAX_POINT_LIMIT {
                    points[r] = p.clone();
                }
            }
        }
        for (kind, hit) in [("low_hp", p.is_low_hp()), ("hp_zero", p.is_hp_zero()), ("inactive", p.is_active == Some(false))] {
            if hit {
                *warning_totals.get_mut(kind).unwrap() += 1;
                let list = warnings.get_mut(kind).unwrap();
                if list.len() < MAX_WARNINGS_PER_KIND {
                    list.push(p.to_json());
                }
            }
        }
    }

    let mut guild_rows: Vec<_> = guilds.into_iter().collect();
    guild_rows.sort_by(|a, b| {
        (a.0 .1.as_deref().unwrap_or(""), a.0 .0.as_deref().unwrap_or(""))
            .cmp(&(b.0 .1.as_deref().unwrap_or(""), b.0 .0.as_deref().unwrap_or("")))
    });
    let guilds_json: Vec<Value> = guild_rows
        .iter()
        .map(|((_, name), c)| json!({ "guild_name": name, "player": c[0], "otomo": c[1], "basecamp": c[2], "palbox": c[3] }))
        .collect();

    let present: std::collections::HashSet<&str> = points.iter().filter_map(Point::point_type).collect();
    let mut candidates = points;
    for (t, p) in reps {
        if !present.contains(t) {
            candidates.push(p);
        }
    }

    let warnings_truncated: Map<String, Value> = WARNING_KINDS
        .iter()
        .map(|k| (k.to_string(), json!(warning_totals[k] as usize > warnings[k].len())))
        .collect();
    let mut head = Map::new();
    head.insert("supported".into(), json!(supported));
    head.insert("Time".into(), json!(safe_text(&payload["Time"])));
    head.insert("FPS".into(), json!(safe_float(&payload["FPS"])));
    head.insert("AverageFPS".into(), json!(safe_float(&payload["AverageFPS"])));
    head.insert("counts".into(), json!(counts));
    head.insert("returned_guilds".into(), json!(guilds_json.len()));
    head.insert("guilds".into(), Value::Array(guilds_json));
    head.insert("guilds_truncated".into(), json!(guilds_truncated));
    head.insert("warnings".into(), json!(warnings));
    head.insert("warning_totals".into(), json!(warning_totals));
    head.insert("warnings_truncated".into(), Value::Object(warnings_truncated));
    Aggregate { supported, head, candidates, total_points }
}

/// 同じ種別の点を全体から等間隔に選ぶ。
fn sample_evenly(items: &[&Point], count: usize) -> Vec<Point> {
    if count == 0 {
        return vec![];
    }
    if count >= items.len() {
        return items.iter().map(|p| (*p).clone()).collect();
    }
    if count == 1 {
        return vec![items[items.len() / 2].clone()];
    }
    let last = (items.len() - 1) as f64;
    (0..count).map(|i| items[(i as f64 * last / (count - 1) as f64).round() as usize].clone()).collect()
}

/// 種別を欠かさず、各種別の中でも全体を代表する点を選ぶ。
fn select_points(points: &[Point], limit: usize) -> Vec<Point> {
    if limit == 0 {
        return vec![];
    }
    if points.len() <= limit {
        return points.to_vec();
    }
    let buckets: Vec<(&str, Vec<&Point>)> = COUNT_TYPES
        .iter()
        .map(|t| (*t, points.iter().filter(|p| p.point_type() == Some(*t)).collect::<Vec<_>>()))
        .filter(|(_, v)| !v.is_empty())
        .collect();
    if limit < buckets.len() {
        return buckets.iter().take(limit).flat_map(|(_, v)| sample_evenly(v, 1)).collect();
    }
    let mut quotas: Vec<usize> = vec![1; buckets.len()];
    let mut remaining = limit - buckets.len();
    while remaining > 0 {
        // 今の抽出率がいちばん低い種別へ次の枠を回す
        let best = (0..buckets.len())
            .filter(|&i| quotas[i] < buckets[i].1.len())
            .max_by(|&a, &b| {
                let ra = buckets[a].1.len() as f64 / quotas[a] as f64;
                let rb = buckets[b].1.len() as f64 / quotas[b] as f64;
                ra.total_cmp(&rb).then(b.cmp(&a))
            });
        let Some(i) = best else { break };
        quotas[i] += 1;
        remaining -= 1;
    }
    buckets.iter().zip(quotas).flat_map(|((_, v), q)| sample_evenly(v, q)).collect()
}

fn render(agg: &Aggregate, limit: usize) -> Value {
    let selected = select_points(&agg.candidates, limit);
    let mut out = agg.head.clone();
    out.insert("supported".into(), json!(agg.supported));
    out.insert("total_points".into(), json!(agg.total_points));
    out.insert("returned_points".into(), json!(selected.len()));
    out.insert("truncated".into(), json!(agg.total_points > selected.len()));
    out.insert("points".into(), Value::Array(selected.iter().map(Point::to_json).collect()));
    Value::Object(out)
}

type Cache = tokio::sync::Mutex<Option<(Instant, Arc<Aggregate>)>>;

fn cache() -> &'static Cache {
    static C: OnceLock<Cache> = OnceLock::new();
    C.get_or_init(|| tokio::sync::Mutex::new(None))
}

async fn cached_aggregate(app: &App) -> Result<Arc<Aggregate>, ApiError> {
    // 同時に来た要求は 1 回の取得にまとめる
    let mut g = cache().lock().await;
    if let Some((at, agg)) = g.as_ref() {
        if at.elapsed() < CACHE_TTL {
            return Ok(agg.clone());
        }
    }
    let agg = match app.pal_game_data().await {
        Ok(payload) => {
            if !payload.get("ActorData").map(Value::is_array).unwrap_or(false) {
                return Err(ApiError::new(502, "Palworld game-data API の応答を解釈できません"));
            }
            // 大きな JSON の集計は別スレッドで
            tokio::task::spawn_blocking(move || aggregate(&payload, true))
                .await
                .map_err(|_| ApiError::new(500, "ワールドの集計に失敗しました"))?
        }
        Err(PalError::Status(404, _)) => aggregate(&json!({}), false),
        Err(PalError::Status(code, _)) => {
            return Err(ApiError::new(502, format!("Palworld game-data API エラー: HTTP {code}")))
        }
        Err(PalError::Timeout) => return Err(ApiError::new(504, "Palworld game-data API がタイムアウトしました")),
        Err(PalError::Connect(_)) => return Err(ApiError::new(502, "Palworld game-data API に接続できません")),
        Err(PalError::Invalid(_)) => return Err(ApiError::new(502, "Palworld game-data API の応答を解釈できません")),
    };
    let agg = Arc::new(agg);
    *g = Some((Instant::now(), agg.clone()));
    Ok(agg)
}

pub async fn snapshot(State(app): State<App>, Query(q): Query<HashMap<String, String>>) -> ApiResult {
    let limit = match q.get("limit") {
        None => DEFAULT_POINT_LIMIT,
        Some(s) => match s.parse::<usize>() {
            Ok(n) if n <= MAX_POINT_LIMIT => n,
            _ => return Err(ApiError::new(422, format!("limit は 0〜{MAX_POINT_LIMIT} で指定してください"))),
        },
    };
    let agg = cached_aggregate(&app).await?;
    Ok(Json(render(&agg, limit)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregates_actors() {
        let payload = json!({
            "FPS": 60,
            "ActorData": [
                { "Type": "Character", "UnitType": "Player", "NickName": "A", "GuildID": "g1", "GuildName": "G", "HP": 10, "MaxHP": 100, "LocationX": 1.0, "LocationY": 2.0 },
                { "Type": "Character", "UnitType": "WildPal", "HP": 0, "IsActive": "false", "LocationX": 3, "LocationY": 4 },
                { "Type": "PalBox", "GuildID": "g1", "GuildName": "G", "LocationX": 5, "LocationY": 6 },
                { "Type": "Character", "UnitType": "Unknown" },
                "broken"
            ]
        });
        let v = render(&aggregate(&payload, true), 2);
        assert_eq!(v["counts"]["Player"], 1);
        assert_eq!(v["counts"]["PalBox"], 1);
        assert_eq!(v["guilds"][0]["player"], 1);
        assert_eq!(v["guilds"][0]["palbox"], 1);
        assert!(v["guilds"][0].get("guild_id").is_none());
        assert_eq!(v["warning_totals"]["low_hp"], 1);
        assert_eq!(v["warning_totals"]["hp_zero"], 1);
        assert_eq!(v["warning_totals"]["inactive"], 1);
        assert_eq!(v["total_points"], 3);
        assert_eq!(v["returned_points"], 2);
        assert_eq!(v["truncated"], true);
    }

    #[test]
    fn unsupported_is_empty() {
        let v = render(&aggregate(&json!({}), false), 10);
        assert_eq!(v["supported"], false);
        assert_eq!(v["points"], json!([]));
    }
}
