//! Discord Webhook 通知（メモリ使用率の警告と、ゲームサーバーの起動・停止）。
//!
//! TLS ライブラリを抱えないよう、送信は curl に任せる。URL と本文は標準入力の設定で渡し、
//! コマンドライン（ps で見える）に Webhook URL を出さない。

use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::state::App;
use crate::util;

const WARNING_PERCENT: f64 = 80.0;
const CRITICAL_PERCENT: f64 = 90.0;
const RECOVER_MARGIN: f64 = 5.0;
const REPEAT: Duration = Duration::from_secs(30 * 60);
pub const MEMORY_CHECK_INTERVAL: Duration = Duration::from_secs(60);
pub const LIFECYCLE_CHECK_INTERVAL: Duration = Duration::from_secs(10);

const COLOR_WARNING: u32 = 16098851;
const COLOR_CRITICAL: u32 = 15748429;
const COLOR_RECOVERED: u32 = 4176208;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Level {
    Normal,
    Warning,
    Critical,
}

fn with_wait(url: &str) -> String {
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{url}{sep}wait=true")
}

/// curl の設定ファイル内の "..." 用に逃がす。
fn curl_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

/// JSON を POST して、HTTP ステータスを返す。
pub async fn post_json(url: &str, body: &Value, timeout: Duration) -> Result<u16, String> {
    let null_dev = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let config = format!(
        "url = {}\nheader = \"Content-Type: application/json\"\ndata-binary = {}\noutput = {}\nwrite-out = \"%{{http_code}}\"\nsilent\nshow-error\nmax-time = {}\n",
        curl_quote(url),
        curl_quote(&body.to_string()),
        curl_quote(null_dev),
        timeout.as_secs().max(1),
    );
    let out = util::run_cmd("curl", &["--config", "-"], Some(config.as_bytes()), timeout + Duration::from_secs(5)).await;
    let code: u16 = out.stdout.trim().parse().unwrap_or(0);
    if out.code != 0 || code == 0 {
        tracing::warn!("Discord への送信に失敗しました: {}", out.stderr);
        return Err("Discord への接続に失敗しました".into());
    }
    Ok(code)
}

async fn send_embed(url: &str, embed: Value) -> Result<(), String> {
    let body = json!({ "username": "Palworld Manager", "embeds": [embed] });
    let code = post_json(&with_wait(url), &body, Duration::from_secs(10)).await?;
    if !(200..300).contains(&code) {
        tracing::warn!("Discord 通知が失敗しました: HTTP {code}");
        return Err(format!("Discord からエラー応答（HTTP {code}）"));
    }
    Ok(())
}

fn bar(pct: f64) -> String {
    let filled = ((pct / 10.0).round() as i64).clamp(0, 10) as usize;
    "█".repeat(filled) + &"░".repeat(10 - filled)
}

fn fmt_num(v: &Value) -> String {
    match v.as_f64() {
        Some(f) => format!("{f}"),
        None => "-".into(),
    }
}

fn build_embed(kind: &str, metrics: &Value, env_label: &str) -> Value {
    let sys = &metrics["system"];
    let pal = &metrics["palworld"];
    let mem_pct = sys["mem_percent"].as_f64().unwrap_or(0.0);
    let (title, desc, color) = match kind {
        "warning" => (
            "🟡 メモリ使用率 Warning".to_string(),
            format!("メモリ使用率が **{WARNING_PERCENT:.0}%** を超えました。継続監視してください。"),
            COLOR_WARNING,
        ),
        "critical" => (
            "🔴 メモリ使用率 Critical".to_string(),
            format!("メモリ使用率が **{CRITICAL_PERCENT:.0}%** を超えました。**サーバーの再起動を推奨します。**"),
            COLOR_CRITICAL,
        ),
        _ => ("✅ メモリ使用率が正常に戻りました".to_string(), "しきい値を下回りました。".to_string(), COLOR_RECOVERED),
    };
    let pal_text = match (pal["running"].as_bool(), pal["mem_mb"].as_f64()) {
        (Some(true), Some(mb)) => format!("{:.1} GB (PID {})", mb / 1024.0, pal["pid"]),
        _ => "停止中".into(),
    };
    let cpu = sys["cpu_percent"].as_f64().map(|c| format!("{c:.1}%")).unwrap_or_else(|| "-".into());
    json!({
        "title": title,
        "description": desc,
        "color": color,
        "fields": [
            { "name": "メモリ使用率", "value": format!("`{}` **{mem_pct:.1}%**", bar(mem_pct)), "inline": false },
            { "name": "使用量", "value": format!("{} / {} GB", fmt_num(&sys["mem_used_gb"]), fmt_num(&sys["mem_total_gb"])), "inline": true },
            { "name": "Palworld プロセス", "value": pal_text, "inline": true },
            { "name": "CPU", "value": cpu, "inline": true },
        ],
        "footer": { "text": format!("Palworld Manager {env_label}") },
        "timestamp": util::now_utc_iso(),
    })
}

fn next_level(cur: Level, pct: f64) -> Level {
    match cur {
        Level::Critical => {
            if pct >= CRITICAL_PERCENT - RECOVER_MARGIN {
                Level::Critical
            } else if pct >= WARNING_PERCENT - RECOVER_MARGIN {
                Level::Warning
            } else {
                Level::Normal
            }
        }
        Level::Warning => {
            if pct >= CRITICAL_PERCENT {
                Level::Critical
            } else if pct >= WARNING_PERCENT - RECOVER_MARGIN {
                Level::Warning
            } else {
                Level::Normal
            }
        }
        Level::Normal => {
            if pct >= CRITICAL_PERCENT {
                Level::Critical
            } else if pct >= WARNING_PERCENT {
                Level::Warning
            } else {
                Level::Normal
            }
        }
    }
}

impl App {
    pub async fn discord_send_test(&self) -> Result<(), String> {
        let cfg = self.config();
        let metrics = self.system_metrics().await;
        let mut embed = build_embed("recovered", &metrics, cfg.env_label());
        embed["title"] = json!("🔔 テスト通知");
        embed["description"] = json!("Discord Webhook の設定は正常です。");
        send_embed(&cfg.discord_webhook_url, embed).await
    }

    /// メモリ使用率を 1 分ごとに見て、しきい値を越えたら通知する。
    pub async fn run_discord_memory_loop(self) {
        let mut level = Level::Normal;
        let mut last_sent: Option<Instant> = None;
        loop {
            if self.stopping.wait_timeout(MEMORY_CHECK_INTERVAL).await {
                return;
            }
            let cfg = self.config();
            if !cfg.discord_enabled() {
                continue;
            }
            let metrics = self.system_metrics().await;
            let Some(pct) = metrics["system"]["mem_percent"].as_f64() else { continue };
            let new = next_level(level, pct);
            if new != level {
                let kind = match new {
                    Level::Normal => "recovered",
                    Level::Warning => "warning",
                    Level::Critical => "critical",
                };
                if send_embed(&cfg.discord_webhook_url, build_embed(kind, &metrics, cfg.env_label())).await.is_ok() {
                    level = new;
                    last_sent = Some(Instant::now());
                }
            } else if new != Level::Normal && last_sent.map(|t| t.elapsed() >= REPEAT).unwrap_or(true) {
                let kind = if new == Level::Critical { "critical" } else { "warning" };
                if send_embed(&cfg.discord_webhook_url, build_embed(kind, &metrics, cfg.env_label())).await.is_ok() {
                    last_sent = Some(Instant::now());
                }
            }
        }
    }

    /// ゲームサーバーの起動・停止の変化を通知する（最初の 1 回は記録だけ）。
    pub async fn run_discord_lifecycle_loop(self) {
        let mut prev: Option<bool> = None;
        loop {
            if self.stopping.wait_timeout(LIFECYCLE_CHECK_INTERVAL).await {
                return;
            }
            let cfg = self.config();
            if cfg.discord_lifecycle_webhook_url.is_empty() {
                continue;
            }
            let st = self.service_active_state().await;
            if st.stdout == "unknown" || st.stdout.is_empty() {
                continue;
            }
            let running = st.stdout == "active";
            if prev == Some(running) {
                continue;
            }
            let was = prev;
            prev = Some(running);
            if was.is_none() {
                continue;
            }
            let svc = &cfg.service_name;
            let (title, color) = if running {
                (format!("🟢 {svc} が起動しました"), COLOR_RECOVERED)
            } else {
                (format!("🔴 {svc} が停止しました"), COLOR_CRITICAL)
            };
            let embed = json!({
                "title": title,
                "color": color,
                "footer": { "text": "Palworld Manager" },
                "timestamp": util::now_utc_iso(),
            });
            let _ = send_embed(&cfg.discord_lifecycle_webhook_url, embed).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_have_hysteresis() {
        assert_eq!(next_level(Level::Normal, 79.0), Level::Normal);
        assert_eq!(next_level(Level::Normal, 81.0), Level::Warning);
        assert_eq!(next_level(Level::Warning, 76.0), Level::Warning);
        assert_eq!(next_level(Level::Warning, 74.0), Level::Normal);
        assert_eq!(next_level(Level::Critical, 86.0), Level::Critical);
        assert_eq!(next_level(Level::Critical, 80.0), Level::Warning);
        assert_eq!(bar(54.0), "█████░░░░░");
        assert_eq!(curl_quote("a\"b\\c"), "\"a\\\"b\\\\c\"");
    }
}
