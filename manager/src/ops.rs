//! サーバー操作の排他制御・中止フラグ・systemctl 呼び出し。
//!
//! Python 版の maintenance_operation_lock / 手動メンテナンス予約 / palworld-update.service 確認を
//! 1 プロセス内の状態に置き換えている（更新処理は manager 自身が行うため）。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{Notify, OwnedMutexGuard};

use crate::state::App;
use crate::util::{self, ApiError};

/// 直近の再起動から、この秒数以内なら自動再起動を省略する。
pub const RESTART_DEBOUNCE: Duration = Duration::from_secs(600);

#[derive(Default)]
pub struct Ops {
    /// メンテナンス・バックアップ・REST の書き込み操作を 1 つずつ通すロック
    pub op_lock: Arc<tokio::sync::Mutex<()>>,
    /// 手動メンテナンス（再起動・更新）の予約トークン
    manual: Mutex<Option<u64>>,
    next_token: AtomicU64,
    /// steamcmd による導入・更新の実行中
    pub updating: AtomicBool,
    last_restart: Mutex<Option<Instant>>,
}

impl Ops {
    pub fn lock_held(&self) -> bool {
        self.op_lock.try_lock().is_err()
    }
    pub fn manual_pending(&self) -> bool {
        self.manual.lock().unwrap().is_some()
    }
    pub fn update_in_progress(&self) -> bool {
        self.updating.load(Ordering::SeqCst)
    }
    /// 手動メンテナンスを予約する。ロック中や予約済みなら None。
    pub fn reserve_manual(&self) -> Option<u64> {
        if self.lock_held() {
            return None;
        }
        let mut m = self.manual.lock().unwrap();
        if m.is_some() {
            return None;
        }
        let token = self.next_token.fetch_add(1, Ordering::SeqCst) + 1;
        *m = Some(token);
        Some(token)
    }
    pub fn release_manual(&self, token: u64) {
        let mut m = self.manual.lock().unwrap();
        if *m == Some(token) {
            *m = None;
        }
    }
    pub fn mark_restart_completed(&self) {
        *self.last_restart.lock().unwrap() = Some(Instant::now());
    }
    pub fn restart_was_recent(&self) -> bool {
        self.last_restart
            .lock()
            .unwrap()
            .map(|t| t.elapsed() < RESTART_DEBOUNCE)
            .unwrap_or(false)
    }

    /// REST の書き込み・INI 保存など向けの排他（operation_guard.exclusive_mutation）。
    pub async fn exclusive(&self) -> Result<OwnedMutexGuard<()>, ApiError> {
        if self.lock_held() || self.manual_pending() {
            return Err(ApiError::new(409, "メンテナンスまたはバックアップ操作が実行中です"));
        }
        let guard = self.op_lock.clone().lock_owned().await;
        if self.manual_pending() || self.update_in_progress() {
            return Err(ApiError::new(409, "サーバー更新中か、更新状態を確認できません"));
        }
        Ok(guard)
    }
}

/// 中止要求のフラグ。待機中でもすぐ起こせる。
#[derive(Default)]
pub struct CancelFlag {
    set: AtomicBool,
    notify: Notify,
}

impl CancelFlag {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
    pub fn cancel(&self) {
        self.set.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }
    pub fn is_set(&self) -> bool {
        self.set.load(Ordering::SeqCst)
    }
    /// dur だけ待つ。途中で中止されたら true。
    pub async fn wait_timeout(&self, dur: Duration) -> bool {
        let notified = self.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.is_set() {
            return true;
        }
        tokio::select! {
            _ = &mut notified => true,
            _ = tokio::time::sleep(dur) => self.is_set(),
        }
    }
}

/// Linux 以外（開発用の Windows など）では systemctl を呼ばない。
pub fn systemd_available() -> bool {
    cfg!(target_os = "linux")
}

impl App {
    /// `systemctl --no-ask-password <action> <service>`。権限は polkit ルールで与える。
    pub async fn systemctl(&self, action: &str, timeout: Duration) -> util::CmdOutput {
        let svc = self.config().service_name.clone();
        if !systemd_available() {
            return util::CmdOutput {
                code: 1,
                stdout: String::new(),
                stderr: "この OS では systemctl を使えません".into(),
            };
        }
        util::run_cmd("systemctl", &["--no-ask-password", action, &svc], None, timeout).await
    }

    /// systemctl is-active の結果（active / inactive / failed など）。
    pub async fn service_active_state(&self) -> util::CmdOutput {
        let svc = self.config().service_name.clone();
        if !systemd_available() {
            return util::CmdOutput { code: 3, stdout: "unknown".into(), stderr: "この OS では systemctl を使えません".into() };
        }
        util::run_cmd("systemctl", &["is-active", &svc], None, Duration::from_secs(15)).await
    }

    /// 保存済みワールドのあとに再起動し、active になったかを確かめる。
    pub async fn restart_service_checked(&self) -> Result<(), String> {
        let out = self.systemctl("restart", Duration::from_secs(120)).await;
        if out.stderr == "タイムアウトしました" {
            return Err("systemctl restart がタイムアウト/中断されました".into());
        }
        if out.code != 0 {
            return Err(if out.stderr.is_empty() { format!("exit {}", out.code) } else { out.stderr });
        }
        let st = self.service_active_state().await;
        if st.stdout != "active" {
            return Err(format!("再起動後の状態が active ではありません（{}）", st.stdout));
        }
        Ok(())
    }

    /// 失敗しても止めないアナウンス。
    pub async fn announce_quiet(&self, msg: &str) {
        if let Err(e) = self.pal_announce(msg).await {
            tracing::warn!("アナウンスに失敗しました: {e}");
        }
    }
}
