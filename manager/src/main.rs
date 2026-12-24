//! Palworld 専用サーバーの管理画面（manager）。
//!
//! 本番では nginx が画面（静的ファイル）を配り、/api/ と /ws/ だけをここ（127.0.0.1:18080）へ流す。
//! 開発時は `--www <frontend>` を付けると、画面もこのプロセスから配る。
//!
//! 使い方:
//!   palworld-manager serve --listen 127.0.0.1:18080 --data-dir /var/lib/palworld-manager [--www DIR]
//!   palworld-manager reset-password --data-dir /var/lib/palworld-manager   （新しいパスワードを標準入力から読む）
//!   palworld-manager version

mod auth;
mod config;
mod config_diff;
mod cron;
mod data_reset;
mod discord;
mod history;
mod ini;
mod logs;
mod maintenance;
mod ops;
mod pal;
mod ranking;
mod schedule;
mod server;
mod setup;
mod shutdown;
mod state;
mod system;
mod util;
mod workspace;
mod world;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use axum::routing::{get, post};
use axum::{middleware, Router};

use crate::state::App;

const DEFAULT_LISTEN: &str = "127.0.0.1:18080";
const DEFAULT_DATA_DIR: &str = "/var/lib/palworld-manager";
/// 停止時に実行中の処理を待つ上限（systemd の TimeoutStopSec より短くする）
const SHUTDOWN_WAIT: Duration = Duration::from_secs(20);

struct Args {
    command: String,
    listen: String,
    data_dir: PathBuf,
    www: Option<PathBuf>,
}

fn usage() -> &'static str {
    "使い方:
  palworld-manager serve [--listen 127.0.0.1:18080] [--data-dir /var/lib/palworld-manager] [--www DIR]
  palworld-manager reset-password [--data-dir /var/lib/palworld-manager]
  palworld-manager version"
}

fn parse_args() -> Result<Args, String> {
    let mut it = std::env::args().skip(1);
    let command = it.next().unwrap_or_else(|| "serve".into());
    let mut args = Args {
        command,
        listen: DEFAULT_LISTEN.into(),
        data_dir: PathBuf::from(DEFAULT_DATA_DIR),
        www: None,
    };
    while let Some(flag) = it.next() {
        let mut value = || it.next().ok_or_else(|| format!("{flag} の値がありません"));
        match flag.as_str() {
            "--listen" => args.listen = value()?,
            "--data-dir" => args.data_dir = PathBuf::from(value()?),
            "--www" => args.www = Some(PathBuf::from(value()?)),
            "-h" | "--help" => return Err(String::new()),
            other => return Err(format!("知らないオプションです: {other}")),
        }
    }
    Ok(args)
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(msg) => {
            if !msg.is_empty() {
                eprintln!("{msg}");
            }
            eprintln!("{}", usage());
            return ExitCode::from(2);
        }
    };
    match args.command.as_str() {
        "serve" => serve(args),
        "reset-password" => reset_password(&args.data_dir),
        "version" | "--version" | "-V" => {
            println!("palworld-manager {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        "help" | "-h" | "--help" => {
            println!("{}", usage());
            ExitCode::SUCCESS
        }
        other => {
            eprintln!("知らないコマンドです: {other}\n{}", usage());
            ExitCode::from(2)
        }
    }
}

fn init_tracing() {
    use std::io::IsTerminal;
    // journald が時刻を付けるので、端末でないときは時刻と色を省く
    let tty = std::io::stderr().is_terminal();
    let builder = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_writer(std::io::stderr)
        .with_ansi(tty)
        .with_target(false);
    if tty {
        builder.init();
    } else {
        builder.without_time().init();
    }
}

fn serve(args: Args) -> ExitCode {
    init_tracing();
    let addr: SocketAddr = match args.listen.parse() {
        Ok(a) => a,
        Err(_) => {
            eprintln!("--listen の形式が不正です（例: 127.0.0.1:18080）: {}", args.listen);
            return ExitCode::from(2);
        }
    };
    if let Err(e) = std::fs::create_dir_all(&args.data_dir) {
        eprintln!("データフォルダを作れません（{}）: {e}", args.data_dir.display());
        return ExitCode::FAILURE;
    }
    // 常駐プロセスなのでスレッドは少なめにする
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(8)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("非同期ランタイムを作れません: {e}");
            return ExitCode::FAILURE;
        }
    };
    rt.block_on(run(addr, args.data_dir, args.www))
}

async fn run(addr: SocketAddr, data_dir: PathBuf, www: Option<PathBuf>) -> ExitCode {
    let app = App::new(data_dir);
    app.prepare_setup();
    app.restore_schedules();
    app.restore_shutdown_schedule();
    app.reschedule_backup();

    // 常駐ループ
    tokio::spawn(app.clone().run_metrics_sampler());
    tokio::spawn(app.clone().run_discord_resource_loop());
    tokio::spawn(app.clone().run_discord_lifecycle_loop());
    tokio::spawn(app.clone().run_ranking_sampler());
    tokio::spawn(app.clone().run_history_sampler());
    tokio::spawn(tick_loop(app.clone()));

    let router = build_router(app.clone(), www);
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("{addr} で待ち受けできません: {e}");
            return ExitCode::FAILURE;
        }
    };
    tracing::info!("palworld-manager {} を {addr} で起動しました", env!("CARGO_PKG_VERSION"));

    let served = axum::serve(listener, router).with_graceful_shutdown(shutdown_signal()).await;

    // 後始末: 待機中のループを起こし、実行中の処理が区切りまで進むのを待つ
    tracing::info!("停止しています");
    app.stopping.cancel();
    app.cancel_all_schedules(SHUTDOWN_WAIT).await;
    app.maintenance_shutdown(SHUTDOWN_WAIT).await;
    app.backup_shutdown(SHUTDOWN_WAIT).await;
    match served {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("待ち受けが異常終了しました: {e}");
            ExitCode::FAILURE
        }
    }
}

/// 1 秒ごとに予約（再起動・停止・バックアップ）の時刻を確かめる。
async fn tick_loop(app: App) {
    let mut iv = tokio::time::interval(Duration::from_secs(1));
    iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        iv.tick().await;
        if app.stopping.is_set() {
            break;
        }
        app.schedule_tick();
        app.shutdown_tick();
        app.backup_tick();
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = match signal(SignalKind::terminate()) {
            Ok(s) => s,
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
        tokio::select! {
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn build_router(app: App, www: Option<PathBuf>) -> Router {
    let api = Router::new()
        // 認証と初期設定
        .route("/api/auth/state", get(auth::auth_state))
        .route("/api/auth/check", get(auth::auth_check))
        .route("/api/auth/login", post(auth::login))
        .route("/api/auth/logout", post(auth::logout))
        .route("/api/setup", post(setup::setup))
        .route("/api/setup/status", get(setup::status))
        .route("/api/setup/install", post(setup::install))
        .route("/api/settings", get(setup::get_app_settings).put(setup::put_app_settings))
        .route("/api/config/env", get(workspace::env_info))
        // ゲームサーバー（REST API 経由）
        .route("/api/server/info", get(server::info))
        .route("/api/server/players", get(server::players))
        .route("/api/server/settings", get(server::settings))
        .route("/api/server/metrics", get(server::metrics))
        .route("/api/server/announce", post(server::announce))
        .route("/api/server/kick", post(server::kick))
        .route("/api/server/ban", post(server::ban))
        .route("/api/server/unban", post(server::unban))
        .route("/api/server/save", post(server::save))
        .route("/api/server/shutdown", post(server::shutdown))
        .route("/api/server/stop", post(server::stop))
        // マシンとサービス
        .route("/api/system/metrics", get(system::metrics))
        .route("/api/system/service-status", get(system::service_status))
        .route("/api/system/start", post(system::start))
        .route("/api/system/stop", post(system::stop))
        .route("/api/system/restart", post(system::restart))
        .route("/api/system/update", post(system::update))
        .route("/api/system/notify-status", get(system::notify_status))
        .route("/api/system/notify-test", post(system::notify_test))
        // PalWorldSettings.ini
        .route("/api/ini/settings", get(ini::get_settings).patch(ini::patch_settings))
        // 予約
        .route("/api/schedule/", get(schedule::list).post(schedule::create))
        .route("/api/schedule/log", get(schedule::log))
        .route("/api/schedule/{id}", axum::routing::delete(schedule::delete))
        .route(
            "/api/shutdown-schedule/",
            get(shutdown::get_status).post(shutdown::set).delete(shutdown::clear),
        )
        // 集計
        .route("/api/ranking/", get(ranking::ranking))
        .route("/api/ranking/export.csv", get(ranking::export_csv))
        .route("/api/world/snapshot", get(world::snapshot))
        .route("/api/world/reset", post(workspace::reset_world_api))
        .route("/api/history/metrics", get(history::metrics))
        .route("/api/history/sessions", get(history::sessions))
        .route("/api/history/summary", get(history::summary))
        .route("/api/data/reset", post(data_reset::reset))
        // メンテナンス
        .route("/api/maintenance/config-diff", get(maintenance::config_diff))
        .route("/api/maintenance/jobs", post(maintenance::create_job))
        .route(
            "/api/maintenance/jobs/current",
            get(maintenance::current_job).delete(maintenance::cancel_job),
        )
        // ファイルとバックアップ
        .route("/api/files", get(workspace::list_files))
        .route("/api/files/content", get(workspace::file_content).put(workspace::write_file))
        .route("/api/backups", get(workspace::list_backups).post(workspace::create_backup))
        .route("/api/backups/delete", post(workspace::delete_backups))
        .route("/api/backups/jobs/current", get(workspace::backup_job))
        .route("/api/backups/schedule", get(workspace::get_schedule).put(workspace::put_schedule))
        .route("/api/backups/{id}", get(workspace::get_backup).delete(workspace::delete_backup))
        .route("/api/backups/{id}/restore", post(workspace::restore_backup))
        // ログ
        .route("/ws/logs", get(logs::ws_logs));

    let mut router = api;
    if let Some(dir) = www {
        // 開発用: 画面も配る（本番は nginx が配る）
        router = router.fallback_service(tower_http::services::ServeDir::new(dir));
    }
    router
        .layer(middleware::from_fn_with_state(app.clone(), auth::require_auth))
        .layer(middleware::from_fn(auth::origin_guard))
        .layer(axum::extract::DefaultBodyLimit::max(2 * 1024 * 1024 + 64 * 1024))
        .with_state(app)
}

/// 管理画面のパスワードを再設定する（忘れたとき用）。
/// 動いている manager は古い設定を持ったままなので、終わったら再起動してもらう。
fn reset_password(data_dir: &std::path::Path) -> ExitCode {
    let path = data_dir.join("config.json");
    if !path.exists() {
        eprintln!("{} がありません。先に画面から初期設定をしてください", path.display());
        return ExitCode::FAILURE;
    }
    eprintln!("新しいパスワードを入力してください（{} 文字以上）:", auth::MIN_PASSWORD_LEN);
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).is_err() {
        eprintln!("入力を読めません");
        return ExitCode::FAILURE;
    }
    let pw = line.trim_end_matches(['\r', '\n']);
    if pw.chars().count() < auth::MIN_PASSWORD_LEN {
        eprintln!("パスワードは {} 文字以上にしてください", auth::MIN_PASSWORD_LEN);
        return ExitCode::FAILURE;
    }
    let hash = match auth::hash_password(pw) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("パスワードを処理できません: {e}");
            return ExitCode::FAILURE;
        }
    };
    let owner = file_owner(&path);
    let mut cfg = config::Config::load(&path);
    cfg.password_hash = hash;
    if let Err(e) = cfg.save(&path) {
        eprintln!("設定を保存できません: {e}");
        return ExitCode::FAILURE;
    }
    // root で実行しても、manager（palworld ユーザー）が読めるよう持ち主を戻す
    restore_owner(&path, owner);
    println!("パスワードを変更しました。反映するには manager を再起動してください:");
    println!("  sudo systemctl restart palworld-manager");
    ExitCode::SUCCESS
}

#[cfg(unix)]
fn file_owner(path: &std::path::Path) -> Option<(u32, u32)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|m| (m.uid(), m.gid()))
}
#[cfg(not(unix))]
fn file_owner(_path: &std::path::Path) -> Option<(u32, u32)> {
    None
}

#[cfg(unix)]
fn restore_owner(path: &std::path::Path, owner: Option<(u32, u32)>) {
    use std::os::unix::ffi::OsStrExt;
    let Some((uid, gid)) = owner else { return };
    let Ok(c) = std::ffi::CString::new(path.as_os_str().as_bytes()) else { return };
    // 失敗しても（root でない場合など）元から持ち主は同じなので問題ない
    unsafe {
        libc::chown(c.as_ptr(), uid, gid);
    }
}
#[cfg(not(unix))]
fn restore_owner(_path: &std::path::Path, _owner: Option<(u32, u32)>) {}
