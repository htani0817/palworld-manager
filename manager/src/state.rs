//! アプリ全体で共有する状態。

use std::ops::Deref;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use crate::config::Config;
use crate::ops::{CancelFlag, Ops};
use crate::{auth, history, maintenance, ranking, schedule, setup, shutdown, system, workspace};

pub struct AppInner {
    pub data_dir: PathBuf,
    config: RwLock<Config>,
    pub http: reqwest::Client,
    pub ops: Ops,
    pub auth: auth::AuthState,
    pub install: setup::InstallState,
    pub schedules: schedule::ScheduleState,
    pub shutdown_sched: shutdown::ShutdownState,
    pub maint: maintenance::MaintState,
    pub backup: workspace::BackupState,
    pub ranking: ranking::Tracker,
    pub history: history::Store,
    pub metrics: system::MetricsCache,
    /// manager 停止時に立てる（待機中の処理を起こす）
    pub stopping: Arc<CancelFlag>,
}

#[derive(Clone)]
pub struct App(Arc<AppInner>);

impl Deref for App {
    type Target = AppInner;
    fn deref(&self) -> &AppInner {
        &self.0
    }
}

impl App {
    pub fn new(data_dir: PathBuf) -> App {
        let config = Config::load(&data_dir.join("config.json"));
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .pool_max_idle_per_host(5)
            .build()
            .expect("HTTP クライアントを作れません");
        let ranking = ranking::Tracker::load(data_dir.join("ranking.json"));
        let history = history::Store::new(data_dir.join("history"));
        App(Arc::new(AppInner {
            schedules: schedule::ScheduleState::new(data_dir.join("schedules.json")),
            shutdown_sched: shutdown::ShutdownState::new(data_dir.join("shutdown_schedule.json")),
            backup: workspace::BackupState::new(data_dir.join("backups")),
            data_dir,
            config: RwLock::new(config),
            http,
            ops: Ops::default(),
            auth: auth::AuthState::default(),
            install: setup::InstallState::default(),
            maint: maintenance::MaintState::default(),
            ranking,
            history,
            metrics: system::MetricsCache::default(),
            stopping: CancelFlag::new(),
        }))
    }

    pub fn config_path(&self) -> PathBuf {
        self.data_dir.join("config.json")
    }

    /// 設定の写しを返す（ロックを長く持たないため）。
    pub fn config(&self) -> Config {
        self.config.read().unwrap().clone()
    }

    /// 設定を書き換えて保存する。
    pub fn update_config<F: FnOnce(&mut Config)>(&self, f: F) -> std::io::Result<()> {
        let snapshot = {
            let mut c = self.config.write().unwrap();
            f(&mut c);
            c.clone()
        };
        let r = snapshot.save(&self.config_path());
        if let Err(e) = &r {
            tracing::error!("config.json を保存できません: {e}");
        }
        r
    }
}
