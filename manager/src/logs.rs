//! /ws/logs: journalctl -f の出力を WebSocket で流す。

use std::process::Stdio;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::Response;
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncBufReadExt, BufReader};

use crate::state::App;

pub async fn ws_logs(State(app): State<App>, ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(move |socket| stream_logs(app, socket))
}

async fn stream_logs(app: App, socket: WebSocket) {
    let (mut tx, mut rx) = socket.split();
    if tx.send(Message::Text("[接続成功] ログストリームに接続しました".into())).await.is_err() {
        return;
    }
    if !cfg!(target_os = "linux") {
        let _ = tx.send(Message::Text("[情報] この OS では journalctl を使えないため、ログは表示されません".into())).await;
        // 切断されるまで待つ
        while let Some(Ok(_)) = rx.next().await {}
        return;
    }
    let svc = app.config().service_name;
    let mut cmd = tokio::process::Command::new("journalctl");
    cmd.args(["-f", "-u", &svc, "--output=cat", "--no-pager"])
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
    let mut lines = BufReader::new(stdout).lines();
    loop {
        tokio::select! {
            line = lines.next_line() => {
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
            _ = app.stopping.wait_timeout(std::time::Duration::from_secs(3600)) => {
                if app.stopping.is_set() { break; }
            }
        }
    }
    let _ = child.kill().await;
}
