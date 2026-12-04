//! INI の保存値と Palworld REST API の稼働値を比べる（/api/maintenance/config-diff）。
//!
//! 比較のときだけ値を正規化する（"True" と true、"1.0" と 1、括弧の中の並びなど）。
//! 画面に出す値は元のまま返す。秘密キー（AdminPassword など）は結果に含めない。

use std::collections::BTreeSet;

use serde_json::{json, Map, Value};

use crate::ini::{self, IniError};
use crate::pal::PalError;
use crate::state::App;
use crate::util::ApiError;

/// 比較専用の値
#[derive(Debug, PartialEq)]
enum Norm {
    Null,
    Bool(bool),
    Number(f64),
    Str(String),
    List(Vec<Item>),
    Mapping(Vec<(String, Norm)>),
}

/// 括弧で囲まれたリストの 1 要素（Key=Value か、ただの値）
#[derive(Debug, PartialEq)]
enum Item {
    Assign(String, Norm),
    Value(Norm),
}

fn closing_of(c: char) -> Option<char> {
    match c {
        '(' => Some(')'),
        '[' => Some(']'),
        '{' => Some('}'),
        _ => None,
    }
}

fn is_closing(c: char) -> bool {
    matches!(c, ')' | ']' | '}')
}

/// 引用符の中を飛ばしながら 1 文字ずつ見る。引用符の外の文字だけ f に渡す。
/// f が Some を返したらそこで止める。
fn scan_outside_quotes<T>(value: &str, mut f: impl FnMut(usize, char) -> Option<T>) -> (Option<T>, bool) {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (i, c) in value.char_indices() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == q {
                quote = None;
            }
            continue;
        }
        if c == '"' || c == '\'' {
            quote = Some(c);
            continue;
        }
        if let Some(r) = f(i, c) {
            return (Some(r), quote.is_none());
        }
    }
    (None, quote.is_none())
}

/// 文字列全体が 1 組の括弧で囲まれているか。
fn has_balanced_outer_pair(value: &str) -> bool {
    let mut chars = value.chars();
    let (Some(first), Some(last)) = (chars.next(), value.chars().last()) else {
        return false;
    };
    if value.chars().count() < 2 {
        return false;
    }
    let Some(expected) = closing_of(first) else {
        return false;
    };
    if last != expected {
        return false;
    }
    let last_index = value.len() - last.len_utf8();
    let mut stack: Vec<char> = Vec::new();
    // false を返したいときは Some(()) で止める
    let (broken, quote_closed) = scan_outside_quotes(value, |i, c| {
        if let Some(cl) = closing_of(c) {
            stack.push(cl);
        } else if is_closing(c) {
            if stack.pop() != Some(c) {
                return Some(());
            }
            // 最外の括弧が途中で閉じたものは「全体を囲む括弧」ではない
            if stack.is_empty() && i != last_index {
                return Some(());
            }
        }
        None
    });
    broken.is_none() && quote_closed && stack.is_empty()
}

/// 引用符とネストした括弧の内側を避けて、トップレベルの区切り文字で分ける。
fn split_top_level(value: &str, delimiter: char) -> Vec<String> {
    if value.trim().is_empty() {
        return Vec::new();
    }
    let mut parts = Vec::new();
    let mut start = 0;
    let mut stack: Vec<char> = Vec::new();
    scan_outside_quotes::<()>(value, |i, c| {
        if let Some(cl) = closing_of(c) {
            stack.push(cl);
        } else if is_closing(c) {
            if stack.last() == Some(&c) {
                stack.pop();
            }
        } else if c == delimiter && stack.is_empty() {
            parts.push(value[start..i].trim().to_string());
            start = i + c.len_utf8();
        }
        None
    });
    parts.push(value[start..].trim().to_string());
    parts
}

/// リスト要素の Key=Value をトップレベルの = で分ける。
fn split_assignment(value: &str) -> Option<(String, String)> {
    let mut stack: Vec<char> = Vec::new();
    let (found, _) = scan_outside_quotes(value, |i, c| {
        if let Some(cl) = closing_of(c) {
            stack.push(cl);
        } else if is_closing(c) {
            if stack.last() == Some(&c) {
                stack.pop();
            }
        } else if c == '=' && stack.is_empty() {
            return Some(i);
        }
        None
    });
    let i = found?;
    let key = value[..i].trim();
    if key.is_empty() {
        return None;
    }
    Some((key.to_string(), value[i + 1..].trim().to_string()))
}

/// 前後の引用符を外す。"..." は JSON 文字列として読めればそれを使う。
fn decode_quoted(value: &str) -> String {
    let first = value.chars().next();
    let last = value.chars().last();
    let q = match (first, last) {
        (Some(a), Some(b)) if a == b && (a == '"' || a == '\'') && value.len() >= 2 => a,
        _ => return value.to_string(),
    };
    if q == '"' {
        if let Ok(s) = serde_json::from_str::<String>(value) {
            return s;
        }
    }
    let inner = &value[1..value.len() - 1];
    inner.replace(&format!("\\{q}"), &q.to_string()).replace("\\\\", "\\")
}

fn is_number_text(text: &str) -> bool {
    // ^[+-]?(?:\d+(?:\.\d*)?|\.\d+)(?:[eE][+-]?\d+)?$
    let b = text.as_bytes();
    let mut i = 0;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        i += 1;
    }
    let int_start = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    let int_digits = i - int_start;
    let mut frac_digits = 0;
    if i < b.len() && b[i] == b'.' {
        i += 1;
        let s = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        frac_digits = i - s;
    }
    if int_digits == 0 && frac_digits == 0 {
        return false;
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        i += 1;
        if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
            i += 1;
        }
        let s = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == s {
            return false;
        }
    }
    i == b.len()
}

fn normalise_list_item(value: &str) -> Item {
    match split_assignment(value) {
        Some((k, v)) => Item::Assign(k, normalise_text(&v)),
        None => Item::Value(normalise_text(value)),
    }
}

fn normalise_text(raw: &str) -> Norm {
    let mut text = raw.trim().to_string();
    let quoted = text.len() >= 2
        && text.starts_with(['"', '\''])
        && text.chars().next() == text.chars().last();
    if quoted {
        text = decode_quoted(&text).trim().to_string();
    }
    let lowered = text.to_lowercase();
    if lowered == "true" {
        return Norm::Bool(true);
    }
    if lowered == "false" {
        return Norm::Bool(false);
    }
    if is_number_text(&text) {
        if let Ok(n) = text.parse::<f64>() {
            if n.is_finite() {
                return Norm::Number(n);
            }
        }
    }
    if has_balanced_outer_pair(&text) {
        let first_len = text.chars().next().map(char::len_utf8).unwrap_or(1);
        let last_len = text.chars().last().map(char::len_utf8).unwrap_or(1);
        let inner = &text[first_len..text.len() - last_len];
        return Norm::List(split_top_level(inner, ',').iter().map(|p| normalise_list_item(p)).collect());
    }
    Norm::Str(text)
}

fn normalise(value: &Value) -> Norm {
    match value {
        Value::Null => Norm::Null,
        Value::Bool(b) => Norm::Bool(*b),
        Value::Number(n) => match n.as_f64() {
            Some(f) if f.is_finite() => Norm::Number(f),
            _ => Norm::Str(n.to_string()),
        },
        Value::String(s) => normalise_text(s),
        Value::Array(a) => Norm::List(a.iter().map(|v| Item::Value(normalise(v))).collect()),
        Value::Object(m) => {
            let mut entries: Vec<(String, Norm)> = m.iter().map(|(k, v)| (k.clone(), normalise(v))).collect();
            entries.sort_by_key(|(k, _)| k.to_lowercase());
            Norm::Mapping(entries)
        }
    }
}

/// 保存値と稼働値の差分を、秘密値を含めずに返す。
pub fn compare_settings(file: &Map<String, Value>, runtime: &Map<String, Value>, secret_keys: &[&str]) -> Value {
    let secrets: BTreeSet<String> = secret_keys.iter().map(|k| k.to_lowercase()).collect();
    let visible = |k: &String| !secrets.contains(&k.to_lowercase());
    let mut keys: Vec<&String> = file.keys().chain(runtime.keys()).filter(|k| visible(k)).collect();
    keys.sort_by(|a, b| (a.to_lowercase(), *a).cmp(&(b.to_lowercase(), *b)));
    keys.dedup();

    let (mut same, mut pending, mut file_only, mut runtime_only) = (0u64, 0u64, 0u64, 0u64);
    let mut items = Vec::with_capacity(keys.len());
    for key in keys {
        let fv = file.get(key);
        let rv = runtime.get(key);
        let status = match (fv, rv) {
            (Some(a), Some(b)) => {
                if normalise(a) == normalise(b) {
                    same += 1;
                    "same"
                } else {
                    pending += 1;
                    "pending"
                }
            }
            (Some(_), None) => {
                file_only += 1;
                "file_only"
            }
            _ => {
                runtime_only += 1;
                "runtime_only"
            }
        };
        items.push(json!({
            "key": key,
            "file_value": fv.cloned().unwrap_or(Value::Null),
            "runtime_value": rv.cloned().unwrap_or(Value::Null),
            "status": status,
        }));
    }
    json!({
        "items": items,
        "counts": { "same": same, "pending": pending, "file_only": file_only, "runtime_only": runtime_only },
    })
}

fn runtime_error(e: &PalError) -> String {
    match e {
        PalError::Status(code, _) => format!("Palworld REST API /settings が HTTP {code} を返しました"),
        PalError::Timeout => "Palworld REST API /settings に接続できません: タイムアウトしました".into(),
        PalError::Connect(d) | PalError::Invalid(d) => {
            let d = d.trim();
            if d.is_empty() {
                "Palworld REST API /settings から稼働値を取得できません".into()
            } else {
                format!("Palworld REST API /settings に接続できません: {d}")
            }
        }
    }
}

/// INI と REST API を読み、差分を返す。
pub async fn get_config_diff(app: &App) -> Result<Value, ApiError> {
    let path = app.config().settings_ini();
    if !path.exists() {
        return Err(ApiError::new(404, format!("INI 設定ファイルが見つかりません: {}", path.display())));
    }
    if !path.is_file() {
        return Err(ApiError::new(500, format!("INI 設定パスがファイルではありません: {}", path.display())));
    }
    let file = match ini::read_ini(&path) {
        Ok(m) => m,
        Err(IniError::Other(e)) => return Err(ApiError::new(500, format!("INI 設定ファイルを読み込めません: {e}"))),
        Err(e) => return Err(ApiError::new(500, format!("INI 設定の解析に失敗しました: {e}"))),
    };
    if file.is_empty() {
        return Err(ApiError::new(500, "INI 設定に OptionSettings が見つからないか、値が空です"));
    }
    let runtime = app.pal_settings().await.map_err(|e| ApiError::new(502, runtime_error(&e)))?;
    let Value::Object(runtime) = runtime else {
        return Err(ApiError::new(502, "Palworld REST API /settings の応答が設定オブジェクトではありません"));
    };
    Ok(compare_settings(&file, &runtime, &ini::MASK_KEYS))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn normalises_scalars() {
        assert_eq!(normalise(&json!("True")), normalise(&json!(true)));
        assert_eq!(normalise(&json!("1.000000")), normalise(&json!(1)));
        assert_eq!(normalise(&json!("\"abc\"")), normalise(&json!("abc")));
        assert_ne!(normalise(&json!("1")), normalise(&json!("2")));
        assert!(!is_number_text("."));
        assert!(!is_number_text("1e"));
        assert!(is_number_text("-.5E+3"));
    }

    #[test]
    fn normalises_lists() {
        assert_eq!(normalise_text("(A,B)"), normalise_text("( A , B )"));
        assert_eq!(normalise_text("(Key=1.0,X=\"y\")"), normalise_text("(Key=1,X=y)"));
        assert_ne!(normalise_text("(A,B)"), normalise_text("(B,A)"));
        // 途中で閉じる括弧は全体を囲む括弧ではない
        assert!(!has_balanced_outer_pair("(a)(b)"));
        assert!(has_balanced_outer_pair("((a),\"x)\")"));
        assert_eq!(split_top_level("a,(b,c),'d,e'", ','), vec!["a", "(b,c)", "'d,e'"]);
    }

    #[test]
    fn compares_and_hides_secrets() {
        let file = map(json!({ "ExpRate": "1.000000", "AdminPassword": "x", "ServerName": "A", "OnlyFile": "1" }));
        let runtime = map(json!({ "ExpRate": 1, "adminpassword": "x", "ServerName": "B", "OnlyRuntime": 2 }));
        let r = compare_settings(&file, &runtime, &ini::MASK_KEYS);
        assert_eq!(r["counts"], json!({ "same": 1, "pending": 1, "file_only": 1, "runtime_only": 1 }));
        let keys: Vec<&str> = r["items"].as_array().unwrap().iter().map(|i| i["key"].as_str().unwrap()).collect();
        assert_eq!(keys, vec!["ExpRate", "OnlyFile", "OnlyRuntime", "ServerName"]);
    }
}
