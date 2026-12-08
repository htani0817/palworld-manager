//! マシンの使用状況（/proc から読む）と、/api/system ルーター。

use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use axum::Json;
use serde_json::{json, Value};

use crate::maintenance::StartJobReq;
use crate::state::App;
use crate::util::{self, ApiError, ApiResult};

pub const SAMPLE_INTERVAL: Duration = Duration::from_secs(3);
const STALE_AFTER_SECS: f64 = 3.0 * 3.0 + 5.0;

#[derive(Default)]
pub struct MetricsCache {
    cache: Mutex<Option<Value>>,
}

fn epoch_secs() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

/// 表示用に整える（制御文字を除き、空白を詰め、長さを抑える）。
fn sanitize_host_value(v: Option<&str>) -> String {
    let Some(v) = v else { return "Unknown".into() };
    let cleaned: String = v
        .chars()
        .filter(|c| !c.is_control() || c.is_whitespace())
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .collect();
    let joined = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut: String = joined.chars().take(128).collect();
    if cut.is_empty() { "Unknown".into() } else { cut }
}

fn host_info() -> Value {
    let text = std::fs::read_to_string("/etc/os-release").unwrap_or_default();
    let get = |key: &str| -> Option<String> {
        text.lines().find_map(|l| {
            let (k, v) = l.split_once('=')?;
            (k.trim() == key).then(|| v.trim().trim_matches('"').trim_matches('\'').to_string())
        })
    };
    json!({
        "os_name": sanitize_host_value(get("NAME").as_deref()),
        "os_version": sanitize_host_value(get("VERSION_ID").as_deref()),
        "os_pretty_name": sanitize_host_value(get("PRETTY_NAME").as_deref()),
    })
}

/// /proc/net/dev の 1 行分（受信・送信の累計バイト数）。
#[derive(Clone, Debug, PartialEq)]
pub struct NetCounter {
    pub name: String,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}

/// /proc/net/dev の本文を読む。先頭 2 行は見出し。
pub fn parse_net_dev(text: &str) -> Vec<NetCounter> {
    text.lines()
        .skip(2)
        .filter_map(|line| {
            let (name, rest) = line.split_once(':')?;
            let f: Vec<u64> = rest.split_whitespace().filter_map(|x| x.parse().ok()).collect();
            // 受信は 1 列目、送信は 9 列目がバイト数
            Some(NetCounter { name: name.trim().to_string(), rx_bytes: *f.first()?, tx_bytes: *f.get(8)? })
        })
        .collect()
}

/// 集計する NIC を選ぶ。物理 NIC（/sys/class/net/<名前>/device があるもの）を優先し、
/// 1 つも無ければ（コンテナなど）lo 以外をすべて使う。
pub fn pick_interfaces(all: &[NetCounter], is_physical: impl Fn(&str) -> bool) -> Vec<NetCounter> {
    let phys: Vec<NetCounter> = all.iter().filter(|c| is_physical(&c.name)).cloned().collect();
    if !phys.is_empty() {
        return phys;
    }
    all.iter().filter(|c| c.name != "lo").cloned().collect()
}

fn is_physical_nic(name: &str) -> bool {
    std::path::Path::new("/sys/class/net").join(name).join("device").exists()
}

/// 前回値との差分で CPU 使用率を出すための状態（サンプラーだけが持つ）。
pub struct Sampler {
    host: Value,
    prev_cpu: Option<(u64, u64)>,
    /// 前回の NIC 累計値と測った時刻
    prev_net: Option<(Vec<NetCounter>, Instant)>,
    pal_pid: Option<u32>,
    prev_pal: Option<(u32, u64, Instant)>,
    clk_tck: f64,
    cpu_count: usize,
}

impl Sampler {
    pub fn new() -> Self {
        #[cfg(unix)]
        let clk = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
        #[cfg(not(unix))]
        let clk = 100.0;
        Self {
            host: host_info(),
            prev_cpu: None,
            prev_net: None,
            pal_pid: None,
            prev_pal: None,
            clk_tck: if clk > 0.0 { clk } else { 100.0 },
            cpu_count: std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1),
        }
    }

    /// /proc/stat の合計時間と待機時間。
    fn read_cpu_times() -> Option<(u64, u64)> {
        let text = std::fs::read_to_string("/proc/stat").ok()?;
        let line = text.lines().next()?;
        let nums: Vec<u64> = line.split_whitespace().skip(1).filter_map(|x| x.parse().ok()).collect();
        if nums.len() < 4 {
            return None;
        }
        // guest / guest_nice は user / nice に含まれるので除く
        let total: u64 = nums.iter().take(8).sum();
        let idle = nums[3] + nums.get(4).copied().unwrap_or(0);
        Some((total, idle))
    }

    fn meminfo() -> Option<(u64, u64)> {
        let text = std::fs::read_to_string("/proc/meminfo").ok()?;
        let get = |key: &str| -> Option<u64> {
            text.lines()
                .find(|l| l.starts_with(key))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|x| x.parse::<u64>().ok())
                .map(|kb| kb * 1024)
        };
        Some((get("MemTotal:")?, get("MemAvailable:")?))
    }

    #[cfg(unix)]
    fn disk() -> Option<(f64, f64, f64)> {
        let path = std::ffi::CString::new("/").ok()?;
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(path.as_ptr(), &mut st) } != 0 {
            return None;
        }
        let frsize = st.f_frsize as f64;
        let total = st.f_blocks as f64 * frsize;
        let used = (st.f_blocks as f64 - st.f_bfree as f64) * frsize;
        let avail = st.f_bavail as f64 * frsize;
        let pct = if used + avail > 0.0 { used / (used + avail) * 100.0 } else { 0.0 };
        Some((total, used, pct))
    }
    #[cfg(not(unix))]
    fn disk() -> Option<(f64, f64, f64)> {
        None
    }

    fn proc_comm(pid: u32) -> Option<String> {
        std::fs::read_to_string(format!("/proc/{pid}/comm")).ok().map(|s| s.trim().to_string())
    }

    fn proc_rss(pid: u32) -> Option<u64> {
        let text = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        text.lines()
            .find(|l| l.starts_with("VmRSS:"))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|x| x.parse::<u64>().ok())
            .map(|kb| kb * 1024)
    }

    fn proc_cpu_ticks(pid: u32) -> Option<u64> {
        let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // comm に空白や括弧が入っても大丈夫なよう、最後の ')' 以降を読む
        let rest = &text[text.rfind(')')? + 2..];
        let f: Vec<&str> = rest.split_whitespace().collect();
        // rest の先頭は state（全体の 3 番目）。utime=14, stime=15 番目
        let utime: u64 = f.get(11)?.parse().ok()?;
        let stime: u64 = f.get(12)?.parse().ok()?;
        Some(utime + stime)
    }

    /// PalServer のプロセスを探す。PalServer-Linux を優先し、無ければ RSS 最大のもの。
    fn find_pal() -> Option<u32> {
        let mut cands: Vec<(u32, String)> = Vec::new();
        for e in std::fs::read_dir("/proc").ok()?.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
            if let Some(name) = Self::proc_comm(pid) {
                if name.contains("PalServer") {
                    cands.push((pid, name));
                }
            }
        }
        if let Some((pid, _)) = cands.iter().find(|(_, n)| n.contains("PalServer-Linux")) {
            return Some(*pid);
        }
        cands.into_iter().max_by_key(|(pid, _)| Self::proc_rss(*pid).unwrap_or(0)).map(|(p, _)| p)
    }

    fn pal_pid(&mut self) -> Option<u32> {
        if let Some(pid) = self.pal_pid {
            if Self::proc_comm(pid).map(|n| n.contains("PalServer")).unwrap_or(false) {
                return Some(pid);
            }
            self.pal_pid = None;
            self.prev_pal = None;
        }
        self.pal_pid = Self::find_pal();
        self.pal_pid
    }

    /// NIC ごとの受信・送信速度（bit/s）と、その合計。前回値が無ければ速度は None。
    fn net_rates(&mut self, now: Instant) -> (Option<f64>, Option<f64>, Vec<Value>) {
        let Ok(text) = std::fs::read_to_string("/proc/net/dev") else {
            return (None, None, Vec::new());
        };
        let cur = pick_interfaces(&parse_net_dev(&text), is_physical_nic);
        let prev = self.prev_net.replace((cur.clone(), now));
        let Some((prev, at)) = prev else {
            let list = cur.iter().map(|c| json!({ "name": c.name, "rx_bps": null, "tx_bps": null })).collect();
            return (None, None, list);
        };
        let secs = now.duration_since(at).as_secs_f64();
        if secs <= 0.0 {
            return (None, None, Vec::new());
        }
        let (mut rx_sum, mut tx_sum) = (0.0, 0.0);
        let mut list = Vec::new();
        for c in &cur {
            // 前回に無かった NIC や、カウンタが戻った（再作成された）NIC は今回の合計に入れない
            let Some(p) = prev.iter().find(|p| p.name == c.name) else { continue };
            if c.rx_bytes < p.rx_bytes || c.tx_bytes < p.tx_bytes {
                continue;
            }
            let rx = (c.rx_bytes - p.rx_bytes) as f64 * 8.0 / secs;
            let tx = (c.tx_bytes - p.tx_bytes) as f64 * 8.0 / secs;
            rx_sum += rx;
            tx_sum += tx;
            list.push(json!({ "name": c.name, "rx_bps": rx.round(), "tx_bps": tx.round() }));
        }
        (Some(rx_sum.round()), Some(tx_sum.round()), list)
    }

    /// 1 回分を測る。warming は前回値が無く CPU 使用率を出せないとき。
    pub fn sample(&mut self) -> Value {
        let now = Instant::now();
        let (net_rx, net_tx, net_ifaces) = self.net_rates(now);
        let cpu_now = Self::read_cpu_times();
        let cpu_percent = match (self.prev_cpu, cpu_now) {
            (Some((pt, pi)), Some((t, i))) if t > pt => {
                let dt = (t - pt) as f64;
                let di = i.saturating_sub(pi) as f64;
                Some(round1(((dt - di) / dt * 100.0).clamp(0.0, 100.0)))
            }
            _ => None,
        };
        let warming = self.prev_cpu.is_none();
        self.prev_cpu = cpu_now;

        let (mem_total, mem_used, mem_pct) = match Self::meminfo() {
            Some((total, avail)) => {
                let used = total.saturating_sub(avail) as f64;
                (total as f64, used, if total > 0 { used / total as f64 * 100.0 } else { 0.0 })
            }
            None => (0.0, 0.0, 0.0),
        };
        let (disk_total, disk_used, disk_pct) = Self::disk().unwrap_or((0.0, 0.0, 0.0));
        let gb = 1024.0f64.powi(3);

        let mut pal = json!({ "pid": null, "cpu_percent": null, "mem_mb": null, "running": false });
        if let Some(pid) = self.pal_pid() {
            let ticks = Self::proc_cpu_ticks(pid);
            let rss = Self::proc_rss(pid);
            if let (Some(ticks), Some(rss)) = (ticks, rss) {
                let pal_cpu = match self.prev_pal {
                    Some((ppid, pticks, pat)) if ppid == pid => {
                        let secs = now.duration_since(pat).as_secs_f64();
                        if secs > 0.0 {
                            let pct = (ticks.saturating_sub(pticks) as f64 / self.clk_tck) / secs * 100.0;
                            Some(round1(pct / self.cpu_count as f64))
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                self.prev_pal = Some((pid, ticks, now));
                pal = json!({
                    "pid": pid,
                    "cpu_percent": pal_cpu,
                    "mem_mb": round1(rss as f64 / 1024.0 / 1024.0),
                    "running": true,
                });
            }
        }
        json!({
            "host": self.host,
            "system": {
                "cpu_percent": cpu_percent,
                "cpu_count": self.cpu_count,
                "mem_total_gb": round1(mem_total / gb),
                "mem_used_gb": round1(mem_used / gb),
                "mem_percent": round1(mem_pct),
                "disk_total_gb": round1(disk_total / gb),
                "disk_used_gb": round1(disk_used / gb),
                "disk_percent": round1(disk_pct),
                // 回線の受信（下り）・送信（上り）。単位は bit/s
                "net_rx_bps": net_rx,
                "net_tx_bps": net_tx,
                "net_interfaces": net_ifaces,
            },
            "palworld": pal,
            "warming": warming,
            "stale": false,
            "sampled_at": epoch_secs(),
        })
    }
}

impl App {
    /// サンプラーが最後に測った値。まだ無ければその場で 1 回測る。
    pub async fn system_metrics(&self) -> Value {
        let cached = self.metrics.cache.lock().unwrap().clone();
        if let Some(mut v) = cached {
            let age = epoch_secs() - v["sampled_at"].as_f64().unwrap_or(0.0);
            v["stale"] = json!(age > STALE_AFTER_SECS);
            return v;
        }
        let mut v = tokio::task::spawn_blocking(|| Sampler::new().sample()).await.unwrap_or_else(|_| json!({}));
        v["warming"] = json!(true);
        v
    }

    /// 3 秒ごとに測ってキャッシュする。
    pub async fn run_metrics_sampler(self) {
        let mut sampler = Sampler::new();
        // 1 回目は CPU の基準値を取るだけ
        let _ = sampler.sample();
        loop {
            if self.stopping.wait_timeout(SAMPLE_INTERVAL).await {
                return;
            }
            let (s, snap) = tokio::task::spawn_blocking(move || {
                let snap = sampler.sample();
                (sampler, snap)
            })
            .await
            .expect("サンプラーが異常終了しました");
            sampler = s;
            *self.metrics.cache.lock().unwrap() = Some(snap);
        }
    }
}

// ── ルーター ─────────────────────────────────────────────────────

pub async fn metrics(State(app): State<App>) -> Json<Value> {
    Json(app.system_metrics().await)
}

pub async fn service_status(State(app): State<App>) -> Json<Value> {
    let svc = app.config().service_name;
    let out = app.service_active_state().await;
    let known = ["active", "inactive", "failed", "activating", "deactivating", "reloading"];
    if known.contains(&out.stdout.as_str()) {
        return Json(json!({ "service": svc, "status": out.stdout, "running": out.stdout == "active", "query_ok": true }));
    }
    let status = if out.stdout.is_empty() { "unknown".to_string() } else { out.stdout };
    let error = if out.stderr.is_empty() { format!("exit {}", out.code) } else { out.stderr };
    Json(json!({ "service": svc, "status": status, "running": null, "query_ok": false, "error": error }))
}

impl App {
    /// systemctl start / stop を排他付きで実行する。
    pub async fn run_service_control(&self, action: &str) -> Result<(), ApiError> {
        if self.ops.lock_held() || self.ops.manual_pending() {
            return Err(ApiError::new(409, "メンテナンス操作が実行中です"));
        }
        let out = {
            let _g = self.ops.op_lock.clone().lock_owned().await;
            if self.ops.manual_pending() {
                return Err(ApiError::new(409, "メンテナンス操作が実行中です"));
            }
            if self.ops.update_in_progress() {
                return Err(ApiError::new(409, "サーバーの導入・更新が実行中です"));
            }
            self.systemctl(action, Duration::from_secs(30)).await
        };
        if out.code != 0 {
            return Err(ApiError::new(500, format!("{action} 失敗: {}", out.stderr)));
        }
        Ok(())
    }
}

pub async fn start(State(app): State<App>) -> ApiResult {
    app.run_service_control("start").await?;
    Ok(Json(json!({ "result": "ok" })))
}

pub async fn stop(State(app): State<App>) -> ApiResult {
    app.run_service_control("stop").await?;
    Ok(Json(json!({ "result": "ok" })))
}

pub async fn restart(State(app): State<App>) -> Result<Response, ApiError> {
    let req = StartJobReq { action: "restart".into(), ..Default::default() };
    let v = app.start_maintenance_job(req).await?;
    Ok(util::json_no_store(StatusCode::ACCEPTED, v))
}

pub async fn update(State(app): State<App>) -> Result<Response, ApiError> {
    let req = StartJobReq { action: "update".into(), ..Default::default() };
    let v = app.start_maintenance_job(req).await.map_err(|e| e.no_store())?;
    Ok(util::json_no_store(StatusCode::ACCEPTED, v))
}

pub async fn notify_status(State(app): State<App>) -> Json<Value> {
    Json(json!({ "discord_enabled": app.config().discord_enabled() }))
}

pub async fn notify_test(State(app): State<App>) -> ApiResult {
    if !app.config().discord_enabled() {
        return Err(ApiError::new(400, "Discord の Webhook URL が設定されていません（設定画面で登録してください）"));
    }
    app.discord_send_test().await.map_err(|e| ApiError::new(502, e))?;
    Ok(Json(json!({ "result": "ok" })))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NET_DEV: &str = "Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo:  1000      10    0    0    0     0          0         0     1000      10    0    0    0     0       0          0
  ens18: 5000000   4000    0    0    0     0          0         0  2000000   3000    0    0    0     0       0          0
docker0:   300       3    0    0    0     0          0         0      400       4    0    0    0     0       0          0
";

    #[test]
    fn parses_net_dev() {
        let v = parse_net_dev(NET_DEV);
        assert_eq!(v.len(), 3);
        assert_eq!(v[1], NetCounter { name: "ens18".into(), rx_bytes: 5_000_000, tx_bytes: 2_000_000 });
    }

    #[test]
    fn picks_physical_first_then_non_loopback() {
        let v = parse_net_dev(NET_DEV);
        let phys = pick_interfaces(&v, |n| n == "ens18");
        assert_eq!(phys.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["ens18"]);
        // 物理 NIC が見つからない（コンテナなど）ときは lo 以外すべて
        let all = pick_interfaces(&v, |_| false);
        assert_eq!(all.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["ens18", "docker0"]);
    }
}
