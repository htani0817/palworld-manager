//! /ws/logs: journalctl -f の出力を WebSocket で流す。

use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::response::Response;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, BufReader, Lines};
use tokio::process::ChildStdout;
use tokio::time::Instant;

use crate::state::App;

/// ログが出ない間も ping を送る間隔。途中の中継（Cloudflare など）に、無通信として切られないようにする。
const PING_INTERVAL: Duration = Duration::from_secs(30);
/// つなぎ直したときに、さかのぼって送る上限。
const MAX_RESUME: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Deserialize)]
pub struct LogsQuery {
    /// 画面が最後にログを受け取ってからの経過ミリ秒。初めてつなぐときは付かない
    resume_ms: Option<u64>,
}

pub async fn ws_logs(State(app): State<App>, Query(q): Query<LogsQuery>, ws: WebSocketUpgrade) -> Response {
    let resume = q.resume_ms.map(Duration::from_millis);
    ws.on_upgrade(move |socket| stream_logs(app, socket, resume))
}

/// journalctl の引数。resume があれば、その時間だけ前から続きを出す（受け取り済みの行を送り直さない）。
fn journal_args(svc: &str, resume: Option<Duration>, now: Duration) -> Vec<String> {
    let mut args: Vec<String> = ["-f", "-u", svc, "--output=cat", "--no-pager"].map(String::from).to_vec();
    if let Some(ago) = resume {
        let since = now.saturating_sub(ago.min(MAX_RESUME));
        // -f だけだと直近の 10 行に絞られるので、--no-tail で全部出す
        args.push("--no-tail".into());
        args.push(format!("--since=@{}.{:03}", since.as_secs(), since.subsec_millis()));
    }
    args
}

async fn stream_logs(app: App, socket: WebSocket, resume: Option<Duration>) {
    let (mut tx, mut rx) = socket.split();
    if tx.send(Message::Text("[接続成功] ログストリームに接続しました".into())).await.is_err() {
        return;
    }
    if !cfg!(target_os = "linux") {
        let _ = tx.send(Message::Text("[情報] この OS では journalctl を使えないため、ログは表示されません".into())).await;
        relay(&app, &mut tx, &mut rx, None).await;
        return;
    }
    let svc = app.config().service_name;
    let mut cmd = tokio::process::Command::new("journalctl");
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    cmd.args(journal_args(&svc, resume, now))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = tx.send(Message::Text(format!("[エラー] journalctl を起動できません: {e}").into())).await;
            return;
        }
    };
    let Some(stdout) = child.stdout.take() else { return };
    relay(&app, &mut tx, &mut rx, Some(BufReader::new(stdout).lines())).await;
    let _ = child.kill().await;
}

/// 切断か停止まで、ログの行と ping を送り続ける。lines が None なら ping だけを送る。
async fn relay(app: &App, tx: &mut SplitSink<WebSocket, Message>, rx: &mut SplitStream<WebSocket>, mut lines: Option<Lines<BufReader<ChildStdout>>>) {
    let mut ping = tokio::time::interval_at(Instant::now() + PING_INTERVAL, PING_INTERVAL);
    loop {
        let next_line = async {
            match lines.as_mut() {
                Some(l) => l.next_line().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            line = next_line => {
                match line {
                    Ok(Some(l)) => {
                        if tx.send(Message::Text(l.trim_end().to_string().into())).await.is_err() {
                            break;
                        }
                    }
                    _ => break,
                }
            }
            msg = rx.next() => {
                match msg {
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    _ => {}
                }
            }
            _ = ping.tick() => {
                if tx.send(Message::Ping(Default::default())).await.is_err() {
                    break;
                }
            }
            _ = app.stopping.wait_timeout(Duration::from_secs(3600)) => {
                if app.stopping.is_set() { break; }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_connection_uses_the_default_tail() {
        let args = journal_args("palworld", None, Duration::from_secs(1_000_000));
        assert_eq!(args, ["-f", "-u", "palworld", "--output=cat", "--no-pager"]);
    }

    #[test]
    fn reconnection_continues_from_the_last_line() {
        let now = Duration::from_millis(1_000_000_500);
        let args = journal_args("palworld", Some(Duration::from_millis(1_450)), now);
        assert_eq!(args[5..], ["--no-tail", "--since=@999999.050"]);
        // 長く離れていても 24 時間分まで。大きすぎる値でも落ちない
        let args = journal_args("palworld", Some(Duration::from_millis(u64::MAX)), now);
        assert_eq!(args[6], "--since=@913600.500");
        let args = journal_args("palworld", Some(Duration::from_secs(60)), Duration::from_secs(10));
        assert_eq!(args[6], "--since=@0.000");
    }
}
