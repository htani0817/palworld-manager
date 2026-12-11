//! manager が集めたデータのリセット（POST /api/data/reset）。
//!
//! 対象は次の 3 つで、画面で選んだものだけ空にする。
//! - ranking: プレイヤーランキング（ranking.json と ranking.json.bak）
//! - history: 稼働履歴（history/ のメトリクスとプレイヤーセッション）
//! - schedule_log: 再起動スケジュールの実行ログ（schedule_log.json）
//!
//! 消す前のファイルは data_dir/reset-archive/<日時>/ へ移す（手で戻せるように）。
//! 退避は新しい方から ARCHIVE_KEEP 回分だけ残し、古いものは消す。
//! 設定（config.json）、スケジュールそのもの、バックアップ、ワールドには触らない。

use std::path::{Path, PathBuf};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;
use serde_json::json;

use crate::state::App;
use crate::util::{self, ApiError, JsonBody};

/// 退避フォルダの置き場（data_dir からの相対）
const ARCHIVE_DIR: &str = "reset-archive";
/// 退避を残す回数
const ARCHIVE_KEEP: usize = 3;
/// リセットできる対象（画面の並び順）
const TARGETS: [&str; 3] = ["ranking", "history", "schedule_log"];

/// src があれば archive の下へ同じ名前で移す。無ければ何もしない。
pub fn move_into(archive: &Path, src: &Path) -> std::io::Result<()> {
    if !src.exists() {
        return Ok(());
    }
    std::fs::create_dir_all(archive)?;
    let name = src.file_name().ok_or_else(|| std::io::Error::other("ファイル名がありません"))?;
    std::fs::rename(src, archive.join(name))
}

/// 新しい退避フォルダの場所を決める（同じ秒に重なっても別の名前にする）。
fn new_archive_path(data_dir: &Path) -> PathBuf {
    let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
    data_dir.join(ARCHIVE_DIR).join(format!("{stamp}-{}", util::random_hex(2)))
}

/// 古い退避フォルダを消し、新しい方から keep 個だけ残す。名前が日時で始まるので名前順でよい。
fn prune_archives(root: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(root) else { return };
    let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    dirs.sort();
    if dirs.len() <= keep {
        return;
    }
    let over = dirs.len() - keep;
    for d in dirs.into_iter().take(over) {
        if let Err(e) = std::fs::remove_dir_all(&d) {
            tracing::warn!("古いリセット退避を消せません（{}）: {e}", d.display());
        }
    }
}

/// 対象の名前を確かめ、重複を除いて画面の並び順にそろえる。
fn normalize_targets(req: &[String]) -> Result<Vec<&'static str>, String> {
    if req.is_empty() {
        return Err("リセットする対象を 1 つ以上選んでください".into());
    }
    if let Some(bad) = req.iter().find(|t| !TARGETS.contains(&t.as_str())) {
        return Err(format!("不明な対象です: {bad}"));
    }
    Ok(TARGETS.iter().copied().filter(|t| req.iter().any(|r| r == t)).collect())
}

fn label(target: &str) -> &'static str {
    match target {
        "ranking" => "ランキング",
        "history" => "稼働履歴",
        "schedule_log" => "スケジュールの実行ログ",
        _ => "不明な対象",
    }
}

#[derive(Deserialize)]
pub struct ResetReq {
    confirm: String,
    targets: Vec<String>,
}

/// 選んだ対象を空にする。途中で失敗したら、そこまでに済んだ対象を添えて 500 を返す。
pub async fn reset(State(app): State<App>, JsonBody(req): JsonBody<ResetReq>) -> Result<Response, ApiError> {
    if req.confirm != "RESET" {
        return Err(ApiError::new(422, "confirm に RESET を指定してください").no_store());
    }
    let targets = normalize_targets(&req.targets).map_err(|m| ApiError::new(422, m).no_store())?;
    let archive = new_archive_path(&app.data_dir);
    let mut done: Vec<&str> = Vec::new();
    for t in &targets {
        let r = match *t {
            "ranking" => app.ranking.reset(&archive).await,
            "history" => app.history.reset(&archive).await,
            _ => app.schedules.reset_log(&archive),
        };
        if let Err(e) = r {
            tracing::error!("{}をリセットできません: {e}", label(t));
            let finished = if done.is_empty() {
                String::new()
            } else {
                format!("（{} はリセット済み）", done.iter().map(|d| label(d)).collect::<Vec<_>>().join("・"))
            };
            return Err(ApiError::new(500, format!("{}をリセットできません: {e}{finished}", label(t))).no_store());
        }
        done.push(t);
    }
    tracing::info!("収集データをリセットしました: {}（退避先 {}）", done.join(","), archive.display());
    let root = app.data_dir.join(ARCHIVE_DIR);
    let _ = tokio::task::spawn_blocking(move || prune_archives(&root, ARCHIVE_KEEP)).await;
    let archive_name = archive.strip_prefix(&app.data_dir).unwrap_or(&archive).to_string_lossy().replace('\\', "/");
    Ok(util::json_no_store(
        StatusCode::OK,
        json!({
            "reset": done,
            "archive": if archive.exists() { json!(archive_name) } else { json!(null) },
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_targets() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(normalize_targets(&v(&["history", "ranking", "history"])).unwrap(), vec!["ranking", "history"]);
        assert!(normalize_targets(&v(&[])).is_err());
        assert!(normalize_targets(&v(&["config"])).is_err());
    }

    #[tokio::test]
    async fn resets_selected_targets_only() {
        let dir = std::env::temp_dir().join(format!("pm-reset-app-{}", util::random_hex(4)));
        std::fs::create_dir_all(dir.join("history")).unwrap();
        std::fs::write(
            dir.join("ranking.json"),
            r#"{"version":1,"started_at":"x","last_updated":null,"players":{"u1":{"name":"A","total_seconds":60}}}"#,
        )
        .unwrap();
        std::fs::write(dir.join("history").join("metrics-20260101.jsonl"), "[1,1]\n").unwrap();
        std::fs::write(dir.join("schedule_log.json"), "[]").unwrap();
        let app = App::new(dir.clone());
        assert_eq!(app.ranking.view()["players"].as_array().unwrap().len(), 1);

        // 確認語が違うと何もしない
        let bad = ResetReq { confirm: "reset".into(), targets: vec!["ranking".into()] };
        assert!(reset(State(app.clone()), JsonBody(bad)).await.is_err());
        assert!(dir.join("ranking.json").exists());

        let req = ResetReq { confirm: "RESET".into(), targets: vec!["ranking".into(), "history".into()] };
        assert!(reset(State(app.clone()), JsonBody(req)).await.is_ok());
        assert!(app.ranking.view()["players"].as_array().unwrap().is_empty());
        assert!(!dir.join("ranking.json").exists());
        assert!(!dir.join("history").exists());
        // 選んでいない対象は残る
        assert!(dir.join("schedule_log.json").exists());
        let arcs: Vec<_> = std::fs::read_dir(dir.join(ARCHIVE_DIR)).unwrap().flatten().collect();
        assert_eq!(arcs.len(), 1);
        assert!(arcs[0].path().join("ranking.json").exists());
        assert!(arcs[0].path().join("history").join("metrics-20260101.jsonl").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn moves_and_prunes() {
        let root = std::env::temp_dir().join(format!("pm-reset-test-{}", util::random_hex(4)));
        let src = root.join("a.json");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&src, "{}").unwrap();
        let arc = root.join("arc").join("20260101_000000-aa");
        move_into(&arc, &src).unwrap();
        assert!(!src.exists());
        assert!(arc.join("a.json").exists());
        // 無いファイルは何もしない
        move_into(&arc, &root.join("none.json")).unwrap();
        for n in ["20260102_000000-aa", "20260103_000000-aa", "20260104_000000-aa"] {
            std::fs::create_dir_all(root.join("arc").join(n)).unwrap();
        }
        prune_archives(&root.join("arc"), 3);
        assert!(!arc.exists());
        assert!(root.join("arc").join("20260104_000000-aa").exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
