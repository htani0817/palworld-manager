//! PalWorldSettings.ini の OptionSettings 行の読み書きと、/api/ini ルーター。

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::LazyLock;

use axum::extract::State;
use axum::Json;
use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::state::App;
use crate::util::{ApiError, ApiResult, JsonBody};

// 行頭の OptionSettings=( ... ) を探す。`)` の直後で止め、行末の \r は消費しない。
static OPTION_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^OptionSettings=\((.*)\)").unwrap());
// 値はクォート文字列 / 括弧値 / 素の値（空も可）の 3 通り。
static KEY_VAL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(\w+)=("(?:[^"\\]|\\.)*"|\([^)]*\)|[^,)]*)"#).unwrap());

pub const MASK_KEYS: [&str; 2] = ["AdminPassword", "ServerPassword"];
pub const SECRET_PLACEHOLDER: &str = "********";

#[derive(Debug)]
pub enum IniError {
    NotFound(String),
    Invalid(String),
    Other(String),
}

impl std::fmt::Display for IniError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IniError::NotFound(s) | IniError::Invalid(s) | IniError::Other(s) => f.write_str(s),
        }
    }
}

struct Decoded {
    bom: bool,
    text: String,
}

fn decode(raw: &[u8]) -> Decoded {
    let bom = raw.starts_with(b"\xef\xbb\xbf");
    let body = if bom { &raw[3..] } else { raw };
    Decoded { bom, text: String::from_utf8_lossy(body).into_owned() }
}

fn unquote(val: &str) -> (String, bool) {
    if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
        let inner = &val[1..val.len() - 1];
        (inner.replace("\\\"", "\"").replace("\\\\", "\\"), true)
    } else {
        (val.to_string(), false)
    }
}

fn quote(val: &str) -> String {
    format!("\"{}\"", val.replace('\\', "\\\\").replace('"', "\\\""))
}

/// OptionSettings のキーと値（クォートを外した生値）。キーの順序を保つ。
fn parse_options(inner: &str) -> Vec<(String, String, bool)> {
    let mut out: Vec<(String, String, bool)> = Vec::new();
    for c in KEY_VAL_RE.captures_iter(inner) {
        let key = c[1].to_string();
        let (v, q) = unquote(&c[2]);
        if let Some(e) = out.iter_mut().find(|e| e.0 == key) {
            e.1 = v;
            e.2 = q;
        } else {
            out.push((key, v, q));
        }
    }
    out
}

/// INI を読み、OptionSettings のキーと値を返す（マスクなし）。ファイルが無ければ空。
pub fn read_ini(path: &Path) -> Result<Map<String, Value>, IniError> {
    let raw = match std::fs::read(path) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(IniError::Other(e.to_string())),
    };
    let d = decode(&raw);
    let Some(m) = OPTION_RE.captures(&d.text) else {
        return Ok(Map::new());
    };
    let mut result = Map::new();
    for (k, v, _) in parse_options(&m[1]) {
        result.insert(k, Value::String(v));
    }
    Ok(result)
}

/// 秘密キーを「設定済みかどうか」だけ分かる値に置き換える。
pub fn mask_secrets(data: &Map<String, Value>) -> Map<String, Value> {
    data.iter()
        .map(|(k, v)| {
            if MASK_KEYS.contains(&k.as_str()) {
                let empty = matches!(v, Value::String(s) if s.is_empty());
                (k.clone(), Value::String(if empty { String::new() } else { SECRET_PLACEHOLDER.into() }))
            } else {
                (k.clone(), v.clone())
            }
        })
        .collect()
}

pub fn secret_key_names() -> Vec<&'static str> {
    let mut v = MASK_KEYS.to_vec();
    v.sort();
    v
}

/// 指定キーの値を書き戻す。バックアップを作り、BOM と改行コードを保つ。
/// `allow_new` が true なら、存在しないキーは末尾に足す（初期設定用）。
pub fn write_ini(path: &Path, new_values: &BTreeMap<String, String>, allow_new: bool) -> Result<(), IniError> {
    let raw = match std::fs::read(path) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(IniError::NotFound(format!("設定ファイルが見つかりません: {}", path.display())))
        }
        Err(e) => return Err(IniError::Other(e.to_string())),
    };
    let d = decode(&raw);
    let Some(m) = OPTION_RE.captures(&d.text) else {
        return Err(IniError::Invalid("OptionSettings 行が見つかりません".into()));
    };
    let whole = m.get(0).unwrap();
    let mut entries = parse_options(&m[1]);
    for (key, val) in new_values {
        let idx = entries.iter().position(|e| &e.0 == key);
        if idx.is_none() && !allow_new {
            return Err(IniError::Invalid(format!("不明な設定キー: {key}")));
        }
        if MASK_KEYS.contains(&key.as_str()) && val == SECRET_PLACEHOLDER {
            return Err(IniError::Invalid(format!("{key} にプレースホルダ値は保存できません")));
        }
        match idx {
            Some(i) => {
                if entries[i].2 && (val.contains('\n') || val.contains('\r')) {
                    return Err(IniError::Invalid(format!("{key} の値に改行を含めることはできません")));
                }
                entries[i].1 = val.clone();
            }
            None => {
                // 新しいキー: 数値・真偽値以外はクォートする
                let is_plain = val.parse::<f64>().is_ok() || val == "True" || val == "False";
                if val.contains('\n') || val.contains('\r') {
                    return Err(IniError::Invalid(format!("{key} の値に改行を含めることはできません")));
                }
                entries.push((key.clone(), val.clone(), !is_plain));
            }
        }
    }
    let inner = entries
        .iter()
        .map(|(k, v, q)| if *q { format!("{k}={}", quote(v)) } else { format!("{k}={v}") })
        .collect::<Vec<_>>()
        .join(",");
    let new_text = format!("{}OptionSettings=({inner}){}", &d.text[..whole.start()], &d.text[whole.end()..]);

    // 元ファイルをそのまま退避してから書き換える
    let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let backup = path.with_file_name(format!("{stem}.ini.bak_{stamp}"));
    std::fs::copy(path, &backup).map_err(|e| IniError::Other(e.to_string()))?;

    let mut bytes = Vec::with_capacity(new_text.len() + 3);
    if d.bom {
        bytes.extend_from_slice(b"\xef\xbb\xbf");
    }
    bytes.extend_from_slice(new_text.as_bytes());
    std::fs::write(path, bytes).map_err(|e| IniError::Other(e.to_string()))
}

// ── ルーター ─────────────────────────────────────────────────────

async fn rest_fallback(app: &App) -> Value {
    let values = match app.pal_settings().await {
        Ok(Value::Object(m)) => Value::Object(mask_secrets(&m)),
        _ => json!({}),
    };
    json!({ "values": values, "source": "rest", "readonly": true, "secret_keys": secret_key_names() })
}

pub async fn get_settings(State(app): State<App>) -> ApiResult {
    let path = app.config().settings_ini();
    match read_ini(&path) {
        Ok(raw) if !raw.is_empty() => Ok(Json(json!({
            "values": mask_secrets(&raw),
            "source": "ini",
            "readonly": false,
            "secret_keys": secret_key_names(),
        }))),
        Ok(_) => Ok(Json(rest_fallback(&app).await)),
        Err(e) => {
            tracing::warn!("INI 読込に失敗したため REST にフォールバックします: {e}");
            Ok(Json(rest_fallback(&app).await))
        }
    }
}

#[derive(Deserialize)]
pub struct PatchReq {
    values: BTreeMap<String, String>,
}

pub async fn patch_settings(State(app): State<App>, JsonBody(req): JsonBody<PatchReq>) -> ApiResult {
    let _guard = app.ops.exclusive().await?;
    if req.values.is_empty() {
        return Err(ApiError::new(400, "values が空です"));
    }
    let path = app.config().settings_ini();
    let values = req.values.clone();
    let res = tokio::task::spawn_blocking(move || write_ini(&path, &values, false))
        .await
        .map_err(|e| ApiError::new(500, e.to_string()))?;
    match res {
        Ok(()) => {
            // AdminPassword を変えたら REST API の認証にも使う
            if let Some(pw) = req.values.get("AdminPassword") {
                if let Err(e) = app.update_config(|c| c.admin_password = pw.clone()) {
                    tracing::error!("REST API のパスワードを config.json に保存できません: {e}");
                }
            }
            Ok(Json(json!({ "result": "ok", "updated": req.values.keys().collect::<Vec<_>>() })))
        }
        Err(IniError::NotFound(s)) => Err(ApiError::new(404, s)),
        Err(IniError::Invalid(s)) => Err(ApiError::new(400, s)),
        Err(IniError::Other(s)) => Err(ApiError::new(500, s)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_keeps_quotes_and_crlf() {
        let dir = std::env::temp_dir().join(format!("pm-ini-{}", crate::util::random_hex(4)));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("PalWorldSettings.ini");
        std::fs::write(
            &p,
            "\u{feff}[/Script/Pal.PalGameWorldSettings]\r\nOptionSettings=(ServerName=\"A \\\"B\\\"\",ExpRate=1.000000,DenyTechnologyList=,AdminPassword=\"\")\r\n",
        )
        .unwrap();
        let r = read_ini(&p).unwrap();
        assert_eq!(r["ServerName"], "A \"B\"");
        assert_eq!(r["DenyTechnologyList"], "");
        let mut v = BTreeMap::new();
        v.insert("ExpRate".to_string(), "2.000000".to_string());
        v.insert("AdminPassword".to_string(), "pw".to_string());
        write_ini(&p, &v, false).unwrap();
        let raw = std::fs::read(&p).unwrap();
        assert!(raw.starts_with(b"\xef\xbb\xbf"));
        let text = String::from_utf8_lossy(&raw[3..]).into_owned();
        assert!(text.contains("OptionSettings=(ServerName=\"A \\\"B\\\"\",ExpRate=2.000000,DenyTechnologyList=,AdminPassword=\"pw\")\r\n"));
        let mut bad = BTreeMap::new();
        bad.insert("Nope".to_string(), "1".to_string());
        assert!(matches!(write_ini(&p, &bad, false), Err(IniError::Invalid(_))));
        let mut add = BTreeMap::new();
        add.insert("RESTAPIEnabled".to_string(), "True".to_string());
        write_ini(&p, &add, true).unwrap();
        assert_eq!(read_ini(&p).unwrap()["RESTAPIEnabled"], "True");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
