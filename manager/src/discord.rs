//! Discord Webhook 通知（メモリ・CPU・ディスク使用率の警告と、ゲームサーバーの起動・停止）。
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
pub const RESOURCE_CHECK_INTERVAL: Duration = Duration::from_secs(60);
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

/// 監視する指標。しきい値と通知の作りはどれも同じで、文面と添える項目だけが違う。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Metric {
    Memory,
    Cpu,
    Disk,
}

impl Metric {
    const ALL: [Metric; 3] = [Metric::Memory, Metric::Cpu, Metric::Disk];

    fn name(self) -> &'static str {
        match self {
            Metric::Memory => "メモリ使用率",
            Metric::Cpu => "CPU 使用率",
            Metric::Disk => "ディスク使用率",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Metric::Memory => "mem_percent",
            Metric::Cpu => "cpu_percent",
            Metric::Disk => "disk_percent",
        }
    }

    /// 上のレベルへ上げるのに、しきい値を続けて越えた回数がいくつ要るか。
    /// CPU はワールド保存などで一瞬だけ跳ねるので、2 回（約 2 分）続いたときだけ知らせる。
    fn rise_after(self) -> u32 {
        match self {
            Metric::Cpu => 2,
            _ => 1,
        }
    }

    fn critical_advice(self) -> &'static str {
        match self {
            Metric::Memory => "**サーバーの再起動を推奨します。**",
            Metric::Cpu => "**負荷の原因（接続人数・拠点のパル数など）を確認してください。**",
            Metric::Disk => "**空き容量を確保してください（古いバックアップの整理など）。**",
        }
    }

    fn value(self, metrics: &Value) -> Option<f64> {
        let v = metrics["system"][self.key()].as_f64()?;
        // ディスクが読めないときは 0.0 が入るので、合計が 0 なら測れていない扱いにする
        if self == Metric::Disk && metrics["system"]["disk_total_gb"].as_f64().unwrap_or(0.0) <= 0.0 {
            return None;
        }
        Some(v)
    }
}

fn pal_mem_text(pal: &Value) -> String {
    match (pal["running"].as_bool(), pal["mem_mb"].as_f64()) {
        (Some(true), Some(mb)) => format!("{:.1} GB (PID {})", mb / 1024.0, pal["pid"]),
        _ => "停止中".into(),
    }
}

fn pct_text(v: &Value) -> String {
    v.as_f64().map(|c| format!("{c:.1}%")).unwrap_or_else(|| "-".into())
}

fn build_metric_embed(metric: Metric, kind: &str, metrics: &Value, env_label: &str) -> Value {
    let sys = &metrics["system"];
    let pal = &metrics["palworld"];
    let name = metric.name();
    let pct = sys[metric.key()].as_f64().unwrap_or(0.0);
    let (title, desc, color) = match kind {
        "warning" => (
            format!("🟡 {name} Warning"),
            format!("{name}が **{WARNING_PERCENT:.0}%** を超えました。継続監視してください。"),
            COLOR_WARNING,
        ),
        "critical" => (
            format!("🔴 {name} Critical"),
            format!("{name}が **{CRITICAL_PERCENT:.0}%** を超えました。{}", metric.critical_advice()),
            COLOR_CRITICAL,
        ),
        _ => (format!("✅ {name}が正常に戻りました"), "しきい値を下回りました。".to_string(), COLOR_RECOVERED),
    };
    let head = json!({ "name": name, "value": format!("`{}` **{pct:.1}%**", bar(pct)), "inline": false });
    let rest = match metric {
        Metric::Memory => json!([
            { "name": "使用量", "value": format!("{} / {} GB", fmt_num(&sys["mem_used_gb"]), fmt_num(&sys["mem_total_gb"])), "inline": true },
            { "name": "Palworld プロセス", "value": pal_mem_text(pal), "inline": true },
            { "name": "CPU", "value": pct_text(&sys["cpu_percent"]), "inline": true },
        ]),
        Metric::Cpu => json!([
            { "name": "コア数", "value": fmt_num(&sys["cpu_count"]), "inline": true },
            { "name": "Palworld プロセス", "value": pct_text(&pal["cpu_percent"]), "inline": true },
            { "name": "メモリ", "value": pct_text(&sys["mem_percent"]), "inline": true },
        ]),
        Metric::Disk => {
            let free = match (sys["disk_total_gb"].as_f64(), sys["disk_used_gb"].as_f64()) {
                (Some(t), Some(u)) => format!("{:.1} GB", (t - u).max(0.0)),
                _ => "-".into(),
            };
            json!([
                { "name": "使用量", "value": format!("{} / {} GB", fmt_num(&sys["disk_used_gb"]), fmt_num(&sys["disk_total_gb"])), "inline": true },
                { "name": "空き", "value": free, "inline": true },
            ])
        }
    };
    let mut fields = vec![head];
    fields.extend(rest.as_array().cloned().unwrap_or_default());
    json!({
        "title": title,
        "description": desc,
        "color": color,
        "fields": fields,
        "footer": { "text": format!("Palworld Manager {env_label}") },
        "timestamp": util::now_utc_iso(),
    })
}

/// 1 つの指標の通知状態。
struct Watch {
    metric: Metric,
    level: Level,
    last_sent: Option<Instant>,
    /// 上のレベルの候補が続いた回数（CPU の一瞬の跳ねを無視するため）
    rising: u32,
}

impl Watch {
    fn new(metric: Metric) -> Self {
        Watch { metric, level: Level::Normal, last_sent: None, rising: 0 }
    }

    /// 今回の値から、送るべき通知の種類を決める（送らないなら None）。
    /// 送信に成功したら commit() で状態を進める。
    fn decide(&mut self, pct: f64) -> Option<(Level, &'static str)> {
        let mut new = next_level(self.level, pct);
        if rank(new) > rank(self.level) {
            self.rising += 1;
            if self.rising < self.metric.rise_after() {
                new = self.level;
            }
        } else {
            self.rising = 0;
        }
        if new != self.level {
            return Some((new, kind_of(new)));
        }
        if new != Level::Normal && self.last_sent.map(|t| t.elapsed() >= REPEAT).unwrap_or(true) {
            return Some((new, kind_of(new)));
        }
        None
    }

    fn commit(&mut self, new: Level) {
        if rank(new) > rank(self.level) {
            self.rising = 0;
        }
        self.level = new;
        self.last_sent = Some(Instant::now());
    }
}

fn rank(l: Level) -> u8 {
    match l {
        Level::Normal => 0,
        Level::Warning => 1,
        Level::Critical => 2,
    }
}

fn kind_of(l: Level) -> &'static str {
    match l {
        Level::Normal => "recovered",
        Level::Warning => "warning",
        Level::Critical => "critical",
    }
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
        let mut embed = build_metric_embed(Metric::Memory, "recovered", &metrics, cfg.env_label());
        embed["title"] = json!("🔔 テスト通知");
        embed["description"] = json!("Discord Webhook の設定は正常です。");
        let sys = &metrics["system"];
        embed["fields"] = json!([
            { "name": "メモリ使用率", "value": pct_text(&sys["mem_percent"]), "inline": true },
            { "name": "CPU 使用率", "value": pct_text(&sys["cpu_percent"]), "inline": true },
            { "name": "ディスク使用率", "value": pct_text(&sys["disk_percent"]), "inline": true },
        ]);
        send_embed(&cfg.discord_webhook_url, embed).await
    }

    /// メモリ・CPU・ディスクの使用率を 1 分ごとに見て、しきい値を越えたら通知する。
    /// 越えたとき・さらに上がったとき・戻ったときに 1 回ずつ送り、越えたままなら 30 分ごとに送り直す。
    pub async fn run_discord_resource_loop(self) {
        let mut watches: Vec<Watch> = Metric::ALL.iter().map(|m| Watch::new(*m)).collect();
        loop {
            if self.stopping.wait_timeout(RESOURCE_CHECK_INTERVAL).await {
                return;
            }
            let cfg = self.config();
            if !cfg.discord_enabled() {
                continue;
            }
            let metrics = self.system_metrics().await;
            for w in watches.iter_mut() {
                let Some(pct) = w.metric.value(&metrics) else { continue };
                let Some((new, kind)) = w.decide(pct) else { continue };
                let embed = build_metric_embed(w.metric, kind, &metrics, cfg.env_label());
                if send_embed(&cfg.discord_webhook_url, embed).await.is_ok() {
                    w.commit(new);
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

    /// 送信に成功したものとして状態を進める。
    fn step(w: &mut Watch, pct: f64) -> Option<&'static str> {
        let (new, kind) = w.decide(pct)?;
        w.commit(new);
        Some(kind)
    }

    #[test]
    fn memory_and_disk_notify_at_first_crossing() {
        for m in [Metric::Memory, Metric::Disk] {
            let mut w = Watch::new(m);
            assert_eq!(step(&mut w, 50.0), None);
            assert_eq!(step(&mut w, 82.0), Some("warning"));
            assert_eq!(step(&mut w, 83.0), None, "越えたままなら 30 分は送り直さない");
            assert_eq!(step(&mut w, 91.0), Some("critical"));
            assert_eq!(step(&mut w, 40.0), Some("recovered"));
            assert_eq!(step(&mut w, 40.0), None);
        }
    }

    #[test]
    fn cpu_ignores_single_spike() {
        let mut w = Watch::new(Metric::Cpu);
        assert_eq!(step(&mut w, 99.0), None, "1 回だけの跳ねは送らない");
        assert_eq!(step(&mut w, 30.0), None);
        assert_eq!(step(&mut w, 85.0), None);
        assert_eq!(step(&mut w, 86.0), Some("warning"), "2 回続いたら送る");
        assert_eq!(step(&mut w, 95.0), None);
        assert_eq!(step(&mut w, 96.0), Some("critical"));
        assert_eq!(step(&mut w, 20.0), Some("recovered"), "戻るときは 1 回で送る");
    }

    #[test]
    fn disk_without_total_is_skipped() {
        let m = json!({ "system": { "disk_percent": 0.0, "disk_total_gb": 0.0 } });
        assert_eq!(Metric::Disk.value(&m), None);
        let m = json!({ "system": { "disk_percent": 91.0, "disk_total_gb": 100.0, "disk_used_gb": 91.0 } });
        assert_eq!(Metric::Disk.value(&m), Some(91.0));
        let e = build_metric_embed(Metric::Disk, "critical", &m, "");
        assert!(e["title"].as_str().unwrap().contains("ディスク使用率"));
        assert_eq!(e["fields"][2]["value"], "9.0 GB");
    }
}
