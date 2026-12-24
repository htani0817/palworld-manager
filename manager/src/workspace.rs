//! 設定ファイルの編集と、設定・セーブの ZIP バックアップ（/api/files, /api/backups）。
//!
//! 扱えるのは次の 2 か所だけ。
//! - config: PalWorldSettings.ini と同じフォルダ（Engine.ini / Game.ini / GameUserSettings.ini を編集できる）
//! - saves:  Pal/Saved/SaveGames（.sav だけ）
//!
//! バックアップは data_dir/backups/<32桁の16進>.zip。中に manifest.json（各ファイルの大きさと SHA-256）を持ち、
//! 復元のときは全部を検証し、復元前の状態を自動で退避してから置き換える。途中で失敗したら置き換えた分を元に戻す。

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::{Path as UrlPath, Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use chrono::{DateTime, FixedOffset, Utc};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::config::Config;
use crate::cron::{Cron, Mode};
use crate::schedule::MISFIRE_GRACE;
use crate::state::App;
use crate::util::{self, ApiError, JsonBody};

pub const TEXT_LIMIT: usize = 1024 * 1024;
const CONFIG_NAMES: [&str; 3] = ["Engine.ini", "Game.ini", "GameUserSettings.ini"];
const MAX_FILES: usize = 50_000;
const MAX_BYTES: u64 = 20 * 1024 * 1024 * 1024;
/// 空き容量の余裕
const FREE_MARGIN: u64 = 100 * 1024 * 1024;
const CHUNK: usize = 1024 * 1024;

// ---- エラー ----

pub enum FileError {
    /// 404
    NotFound,
    /// 409（画面にそのまま出す説明）
    Rule(String),
    /// 400（中身は記録だけして画面には出さない）
    Io(String),
}

impl From<std::io::Error> for FileError {
    fn from(e: std::io::Error) -> Self {
        if e.kind() == std::io::ErrorKind::NotFound {
            FileError::NotFound
        } else {
            FileError::Io(e.to_string())
        }
    }
}

impl From<zip::result::ZipError> for FileError {
    fn from(e: zip::result::ZipError) -> Self {
        match e {
            zip::result::ZipError::Io(io) => io.into(),
            other => FileError::Io(other.to_string()),
        }
    }
}

impl FileError {
    fn to_api(&self) -> ApiError {
        match self {
            FileError::NotFound => ApiError::new(404, "指定したファイルが見つかりません"),
            FileError::Rule(m) => ApiError::new(409, m.clone()),
            FileError::Io(m) => {
                tracing::warn!("ファイル処理に失敗しました: {m}");
                ApiError::new(400, "ファイルを処理できません。形式とアクセス権限を確認してください")
            }
        }
        .no_store()
    }
    fn message(&self) -> String {
        match self {
            FileError::NotFound => "指定したファイルが見つかりません".into(),
            FileError::Rule(m) => m.clone(),
            FileError::Io(m) => {
                tracing::warn!("ファイル処理に失敗しました: {m}");
                "処理に失敗しました。保存先の権限と空き容量を確認してください".into()
            }
        }
    }
}

fn rule<T>(msg: &str) -> Result<T, FileError> {
    Err(FileError::Rule(msg.to_string()))
}

type FResult<T> = Result<T, FileError>;

// ---- 扱える場所 ----

#[derive(Clone)]
pub struct Roots {
    config: PathBuf,
    saves: PathBuf,
    settings_name: String,
    storage: PathBuf,
}

impl Roots {
    pub fn new(cfg: &Config, storage: PathBuf) -> Roots {
        let ini = cfg.settings_ini();
        let config = ini.parent().map(Path::to_path_buf).unwrap_or_default();
        // Pal/Saved/Config/LinuxServer → Pal/Saved/SaveGames
        let saves = config.parent().and_then(Path::parent).map(|p| p.join("SaveGames")).unwrap_or_default();
        let settings_name = ini.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        Roots { config, saves, settings_name, storage }
    }

    fn base(&self, top: &str) -> Option<&Path> {
        match top {
            "config" => Some(&self.config),
            "saves" => Some(&self.saves),
            _ => None,
        }
    }

    /// 相対キー（config/... saves/...）を検証して実パスにする。リンクと親への脱出は拒否する。
    fn safe_path(&self, key: &str, must_exist: bool) -> FResult<PathBuf> {
        if key.is_empty() || key.contains(['\\', ':', '\0']) {
            return rule("ファイルパスが不正です");
        }
        let parts: Vec<&str> = key.split('/').collect();
        if parts.iter().any(|p| p.is_empty() || *p == "." || *p == ".." || p.starts_with('.')) {
            return rule("ファイルパスが不正です");
        }
        let Some(base) = self.base(parts[0]) else {
            return rule("許可されていない領域です");
        };
        // 領域そのものと祖先も確かめる（フォルダの差し替え対策）
        for a in base.ancestors() {
            if a.is_symlink() {
                return rule("リンクされたディレクトリは扱えません");
            }
        }
        let mut path = base.to_path_buf();
        for part in &parts[1..] {
            path.push(part);
            if path.is_symlink() {
                return rule("リンクされたファイルは扱えません");
            }
        }
        if must_exist && !path.exists() {
            return Err(FileError::NotFound);
        }
        if path.exists() {
            let real = path.canonicalize()?;
            let real_base = base.canonicalize()?;
            if !real.starts_with(&real_base) {
                return rule("許可領域の外にはアクセスできません");
            }
        }
        Ok(path)
    }

    fn allowed_file(&self, key: &str) -> bool {
        let parts: Vec<&str> = key.split('/').collect();
        let name = parts.last().copied().unwrap_or("");
        match parts[0] {
            "config" => parts.len() == 2 && (CONFIG_NAMES.contains(&name) || name == self.settings_name),
            "saves" => name.to_ascii_lowercase().ends_with(".sav") && name.len() > 4,
            _ => false,
        }
    }

    /// バックアップの置き場所（設定・セーブ領域の外で、リンクでないこと）。
    fn storage(&self) -> FResult<PathBuf> {
        let path = &self.storage;
        for a in path.ancestors() {
            if a.is_symlink() {
                return rule("バックアップ保存先にリンクは利用できません");
            }
        }
        create_private_dir(path)?;
        let real = path.canonicalize()?;
        for root in [&self.config, &self.saves] {
            if let Ok(r) = root.canonicalize() {
                if real.starts_with(&r) {
                    return rule("バックアップ保存先は設定・セーブ領域の外に指定してください");
                }
            }
        }
        Ok(path.clone())
    }

    fn archive_path(&self, id: &str) -> FResult<PathBuf> {
        if id.len() != 32 || !id.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)) {
            return rule("バックアップIDが不正です");
        }
        let p = self.storage()?.join(format!("{id}.zip"));
        if p.is_symlink() {
            return rule("バックアップにリンクは利用できません");
        }
        Ok(p)
    }
}

fn create_private_dir(path: &Path) -> std::io::Result<()> {
    if path.is_dir() {
        return Ok(());
    }
    std::fs::create_dir_all(path)?;
    set_mode(path, 0o700)
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}
#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> std::io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn mode_of(meta: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o7777
}
#[cfg(not(unix))]
fn mode_of(_meta: &std::fs::Metadata) -> u32 {
    0o600
}

/// 空き容量（取れなければ None。そのときは確認を省く）。
#[cfg(unix)]
fn free_space(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    Some(st.f_bavail as u64 * st.f_frsize as u64)
}
#[cfg(not(unix))]
fn free_space(_path: &Path) -> Option<u64> {
    None
}

fn mtime(meta: &std::fs::Metadata) -> f64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn sha_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

fn is_sha_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

/// 足りない親フォルダを、ひとつ上のフォルダと同じ権限で作る。
fn ensure_directory(path: &Path) -> std::io::Result<()> {
    let mut missing = Vec::new();
    let mut cur = path;
    while !cur.exists() {
        missing.push(cur.to_path_buf());
        match cur.parent() {
            Some(p) => cur = p,
            None => break,
        }
    }
    for dir in missing.into_iter().rev() {
        let parent_mode = dir.parent().and_then(|p| p.metadata().ok()).map(|m| mode_of(&m)).unwrap_or(0o750);
        std::fs::create_dir(&dir)?;
        set_mode(&dir, parent_mode)?;
    }
    Ok(())
}

/// 同じフォルダに一時ファイルを作る（rename で置き換えるため）。
fn temp_in(dir: &Path, prefix: &str) -> std::io::Result<(PathBuf, File)> {
    for _ in 0..8 {
        let p = dir.join(format!("{prefix}{}", util::random_hex(8)));
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&p) {
            Ok(f) => return Ok((p, f)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other("一時ファイルを作れません"))
}

/// 置き換え後も元のファイルと同じ権限にする（新しいファイルは 0600）。
fn preserve_mode(incoming: &Path, target: &Path) -> std::io::Result<()> {
    let mode = target.metadata().map(|m| mode_of(&m)).unwrap_or(0o600);
    set_mode(incoming, mode)
}

fn ws_atomic_write(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().ok_or_else(|| std::io::Error::other("親フォルダがありません"))?;
    ensure_directory(dir)?;
    let (tmp, mut f) = temp_in(dir, ".manager-")?;
    let r = (|| {
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        preserve_mode(&tmp, path)?;
        std::fs::rename(&tmp, path)
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

// ---- ファイル一覧と編集 ----

fn listing(roots: &Roots, key: &str) -> FResult<Value> {
    let path = roots.safe_path(key, true)?;
    if !path.is_dir() {
        return rule("フォルダを指定してください");
    }
    let mut rows = Vec::new();
    for (scanned, child) in std::fs::read_dir(&path)?.enumerate() {
        if scanned >= 5000 {
            return rule("項目が多すぎます。より小さいフォルダを指定してください");
        }
        let child = child?;
        let name = child.file_name().to_string_lossy().into_owned();
        let child_key = format!("{key}/{name}");
        if roots.safe_path(&child_key, true).is_err() {
            continue;
        }
        let Ok(meta) = std::fs::metadata(child.path()) else { continue };
        let directory = meta.is_dir();
        if key.starts_with("config") && directory {
            continue;
        }
        if !directory && (!roots.allowed_file(&child_key) || !meta.is_file()) {
            continue;
        }
        rows.push(json!({
            "name": name,
            "path": child_key,
            "directory": directory,
            "size": if directory { Value::Null } else { json!(meta.len()) },
            "modified_at": mtime(&meta),
            "editable": key == "config" && CONFIG_NAMES.contains(&name.as_str()),
            "settings": key == "config" && name == roots.settings_name,
        }));
    }
    rows.sort_by(|a, b| {
        let da = a["directory"].as_bool().unwrap_or(false);
        let db = b["directory"].as_bool().unwrap_or(false);
        db.cmp(&da).then_with(|| {
            let na = a["name"].as_str().unwrap_or("").to_lowercase();
            let nb = b["name"].as_str().unwrap_or("").to_lowercase();
            na.cmp(&nb)
        })
    });
    Ok(json!({ "path": key, "entries": rows }))
}

fn secret_line() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r"(?im)^\s*[^;#\r\n]*(password|token|secret|webhook|api.?key)\s*=").expect("正規表現")
    })
}

/// エディターで開けるファイルを読み、(パス, 生のバイト列, 文字列) を返す。
fn read_editable(roots: &Roots, key: &str) -> FResult<(PathBuf, Vec<u8>, String)> {
    let path = roots.safe_path(key, true)?;
    let parts: Vec<&str> = key.split('/').collect();
    let name = parts.last().copied().unwrap_or("");
    if parts[0] != "config" || parts.len() != 2 || !CONFIG_NAMES.contains(&name) {
        return rule("このファイルはテキストエディターで開けません");
    }
    let meta = path.metadata()?;
    if !meta.is_file() || meta.len() > TEXT_LIMIT as u64 {
        return rule("編集可能なファイルは1 MiB以下です");
    }
    let mut raw = Vec::new();
    File::open(&path)?.take(TEXT_LIMIT as u64 + 1).read_to_end(&mut raw)?;
    if raw.len() > TEXT_LIMIT {
        return rule("編集可能なファイルは1 MiB以下です");
    }
    let body = raw.strip_prefix(b"\xef\xbb\xbf".as_slice()).unwrap_or(&raw);
    let Ok(text) = String::from_utf8(body.to_vec()) else {
        return Err(FileError::Io("UTF-8 ではありません".into()));
    };
    // 認証情報の入ったファイルは、生のままエディターに返さない（専用の設定画面を使う）
    if secret_line().is_match(&text) {
        return rule("認証情報を含むファイルはこのエディターでは開けません");
    }
    Ok((path, raw, text))
}

fn read_text(roots: &Roots, key: &str) -> FResult<Value> {
    let (_, raw, text) = read_editable(roots, key)?;
    Ok(json!({ "path": key, "content": text, "revision": sha_hex(&raw), "size": raw.len() }))
}

fn write_text(roots: &Roots, key: &str, content: &str, expected: &str) -> FResult<Value> {
    let (path, raw, _) = read_editable(roots, key)?;
    if sha_hex(&raw) != expected {
        return rule("別の操作でファイルが更新されています。再読込して変更を確認してください");
    }
    if content.contains('\0') || content.len() > TEXT_LIMIT {
        return rule("ファイル内容が不正、または1 MiBを超えています");
    }
    let backup = path.with_file_name(format!(
        "{}.bak_{}",
        path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
        &expected[..16]
    ));
    if !backup.exists() {
        ws_atomic_write(&backup, &raw)?;
    }
    // 改行コードと BOM は元のファイルに合わせる
    let newline = if raw.windows(2).any(|w| w == b"\r\n") { "\r\n" } else { "\n" };
    let normalized = content.replace("\r\n", "\n").replace('\r', "\n").replace('\n', newline);
    let mut encoded = Vec::with_capacity(normalized.len() + 3);
    if raw.starts_with(b"\xef\xbb\xbf") {
        encoded.extend_from_slice(b"\xef\xbb\xbf");
    }
    encoded.extend_from_slice(normalized.as_bytes());
    ws_atomic_write(&path, &encoded)?;
    Ok(json!({
        "path": key,
        "revision": sha_hex(&encoded),
        "backup": backup.file_name().map(|s| s.to_string_lossy().into_owned()),
        "restart_required": true,
    }))
}

// ---- バックアップ ----

fn collect(roots: &Roots, paths: &[String]) -> FResult<Vec<String>> {
    if paths.is_empty() || paths.len() > MAX_FILES {
        return rule("バックアップ対象の件数が不正です");
    }
    let mut selected = BTreeSet::new();
    let mut total: u64 = 0;
    let mut visited = 0usize;
    for key in paths {
        let path = roots.safe_path(key, true)?;
        let mut stack = vec![(key.clone(), path)];
        while let Some((ck, child)) = stack.pop() {
            visited += 1;
            if visited > MAX_FILES * 2 {
                return rule("バックアップ対象が多すぎます");
            }
            roots.safe_path(&ck, true)?;
            if child.is_dir() {
                for e in std::fs::read_dir(&child)? {
                    let e = e?;
                    let name = e.file_name().to_string_lossy().into_owned();
                    if !name.starts_with('.') {
                        stack.push((format!("{ck}/{name}"), e.path()));
                    }
                }
            } else if roots.allowed_file(&ck) && child.is_file() && !selected.contains(&ck) {
                total += child.metadata()?.len();
                selected.insert(ck);
                if total > MAX_BYTES || selected.len() > MAX_FILES {
                    return rule("バックアップ上限（20 GiB / 50,000ファイル）を超えています");
                }
            }
        }
    }
    if selected.is_empty() {
        return rule("対象の設定ファイルまたは .sav ファイルが見つかりません");
    }
    if let Some(free) = free_space(&roots.storage()?) {
        if free < total + FREE_MARGIN {
            return rule("バックアップ先の空き容量が不足しています");
        }
    }
    Ok(selected.into_iter().collect())
}

fn create(roots: &Roots, label: &str, description: &str, paths: &[String], consistency: &str) -> FResult<Value> {
    let selected = collect(roots, paths)?;
    let id = util::random_hex(16);
    let target = roots.archive_path(&id)?;
    let pending = target.with_extension("partial");
    let r = (|| -> FResult<Value> {
        let f = File::create(&pending)?;
        set_mode(&pending, 0o600)?;
        let mut zw = zip::ZipWriter::new(f);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .compression_level(Some(1))
            .large_file(true);
        let mut files = Vec::new();
        let mut total: u64 = 0;
        let mut buf = vec![0u8; CHUNK];
        for key in &selected {
            let path = roots.safe_path(key, true)?;
            let before = path.metadata()?;
            let mut src = File::open(&path)?;
            zw.start_file(key.as_str(), opts)?;
            let mut h = Sha256::new();
            let mut size: u64 = 0;
            loop {
                let n = src.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                size += n as u64;
                if total + size > MAX_BYTES {
                    return rule("バックアップ容量の上限を超えました");
                }
                h.update(&buf[..n]);
                zw.write_all(&buf[..n])?;
            }
            let after = path.metadata()?;
            if before.len() != after.len() || before.modified().ok() != after.modified().ok() {
                return rule("コピー中にファイルが変わりました。再実行またはサーバーを停止してください");
            }
            files.push(json!({ "path": key, "size": size, "sha256": hex::encode(h.finalize()) }));
            total += size;
        }
        let meta = json!({
            "id": id,
            "label": label,
            "description": description,
            "created_at": util::now_utc_iso(),
            "paths": paths,
            "consistency": consistency,
            "files": files,
            "total_bytes": total,
            "version": 1,
        });
        zw.start_file("manifest.json", opts)?;
        zw.write_all(serde_json::to_string(&meta).unwrap_or_default().as_bytes())?;
        let f = zw.finish()?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&pending, &target)?;
        Ok(meta)
    })();
    let _ = std::fs::remove_file(&pending);
    let mut meta = r?;
    meta["archive_bytes"] = json!(target.metadata().map(|m| m.len()).unwrap_or(0));
    Ok(meta)
}

fn detail(roots: &Roots, id: &str) -> FResult<Value> {
    let path = roots.archive_path(id)?;
    let mut za = zip::ZipArchive::new(File::open(&path)?)?;
    let mut text = String::new();
    {
        let mf = za.by_name("manifest.json")?;
        if mf.size() > 16 * 1024 * 1024 {
            return rule("バックアップの索引が大きすぎます");
        }
        mf.take(16 * 1024 * 1024).read_to_string(&mut text)?;
    }
    let mut data: Value = serde_json::from_str(&text).map_err(|e| FileError::Io(e.to_string()))?;
    let ok = data.get("id").and_then(Value::as_str) == Some(id)
        && data.get("version").and_then(Value::as_i64) == Some(1)
        && data.get("files").map(Value::is_array) == Some(true);
    if !ok {
        return rule("バックアップ形式が不正です");
    }
    let files = data["files"].as_array().cloned().unwrap_or_default();
    if files.len() > MAX_FILES {
        return rule("ファイル数の上限を超えています");
    }
    if !data["label"].is_string() || !data["description"].is_string() {
        return rule("バックアップの説明が不正です");
    }
    for e in &files {
        if !e["path"].is_string() {
            return rule("バックアップのファイル情報が不正です");
        }
        match e["size"].as_u64() {
            Some(s) if s <= MAX_BYTES => {}
            _ => return rule("バックアップのファイルサイズが不正です"),
        }
        if !e["sha256"].as_str().is_some_and(is_sha_hex) {
            return rule("バックアップのチェックサム形式が不正です");
        }
    }
    data["archive_bytes"] = json!(path.metadata()?.len());
    Ok(data)
}

/// 一覧に出す件数の上限。まとめて削除できる件数もこれに合わせる。
const LIST_LIMIT: usize = 500;

fn summaries(roots: &Roots) -> FResult<Vec<Value>> {
    let dir = roots.storage()?;
    let mut zips: Vec<(SystemTime, String)> = Vec::new();
    for e in std::fs::read_dir(&dir)? {
        let e = e?;
        let name = e.file_name().to_string_lossy().into_owned();
        if let Some(stem) = name.strip_suffix(".zip") {
            let t = e.metadata().and_then(|m| m.modified()).unwrap_or(UNIX_EPOCH);
            zips.push((t, stem.to_string()));
        }
    }
    zips.sort_by(|a, b| b.0.cmp(&a.0));
    let mut out = Vec::new();
    for (_, stem) in zips.into_iter().take(LIST_LIMIT) {
        match detail(roots, &stem) {
            Ok(mut d) => {
                let count = d["files"].as_array().map(Vec::len).unwrap_or(0);
                if let Some(o) = d.as_object_mut() {
                    o.remove("files");
                    o.insert("file_count".into(), json!(count));
                }
                out.push(d);
            }
            Err(_) => out.push(json!({ "id": stem, "label": "読み取れないバックアップ", "invalid": true })),
        }
    }
    Ok(out)
}

/// 全ファイル検証 → 復元前の自動退避 → 置き換え。失敗したら置き換えた分を元に戻す。
fn restore(roots: &Roots, id: &str) -> FResult<Value> {
    let data = detail(roots, id)?;
    let entries = data["files"].as_array().cloned().unwrap_or_default();
    let label = data["label"].as_str().unwrap_or("").to_string();
    let storage = roots.storage()?;
    let stage = storage.join(format!(".restore-{}", util::random_hex(8)));
    std::fs::create_dir(&stage)?;
    set_mode(&stage, 0o700)?;
    let r = restore_staged(roots, id, &entries, &label, &stage);
    let _ = std::fs::remove_dir_all(&stage);
    r
}

fn restore_staged(roots: &Roots, id: &str, entries: &[Value], label: &str, stage: &Path) -> FResult<Value> {
    let mut za = zip::ZipArchive::new(File::open(roots.archive_path(id)?)?)?;
    let names: Vec<String> = za.file_names().map(str::to_string).collect();
    if names.len() != names.iter().collect::<HashSet<_>>().len() {
        return rule("バックアップ内に重複ファイルがあります");
    }
    let mut keys: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    let mut total: u64 = 0;
    let mut buf = vec![0u8; CHUNK];
    for (index, e) in entries.iter().enumerate() {
        let key = e["path"].as_str().unwrap_or("").to_string();
        roots.safe_path(&key, false)?;
        if !roots.allowed_file(&key) || seen.contains(&key) {
            return rule("復元対象のパスが不正です");
        }
        let mut zf = za.by_name(&key)?;
        total += zf.size();
        if Some(zf.size()) != e["size"].as_u64() || total > MAX_BYTES {
            return rule("復元ファイルのサイズが不正です");
        }
        if let Some(free) = free_space(stage) {
            if free < zf.size() + FREE_MARGIN {
                return rule("復元用の空き容量が不足しています");
            }
        }
        let mut out = File::create(stage.join(index.to_string()))?;
        let mut h = Sha256::new();
        loop {
            let n = zf.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
            out.write_all(&buf[..n])?;
        }
        if Some(hex::encode(h.finalize()).as_str()) != e["sha256"].as_str() {
            return rule("バックアップのチェックサムが一致しません");
        }
        seen.insert(key.clone());
        keys.push(key);
    }
    if keys.is_empty() {
        return rule("復元対象が空です");
    }
    let mut existing = Vec::new();
    for k in &keys {
        if roots.safe_path(k, false)?.exists() {
            existing.push(k.clone());
        }
    }
    let recovery = if existing.is_empty() {
        None
    } else {
        Some(create(roots, "復元前の自動退避", label, &existing, "stopped")?)
    };

    // 元に戻すための写しは、置き換え先と同じフォルダに置く
    let mut rollback: HashMap<String, Option<PathBuf>> = HashMap::new();
    let mut written: Vec<String> = Vec::new();
    let r = (|| -> FResult<()> {
        for (index, key) in keys.iter().enumerate() {
            let target = roots.safe_path(key, false)?;
            let dir = target.parent().ok_or_else(|| FileError::Io("親フォルダがありません".into()))?;
            ensure_directory(dir)?;
            if target.exists() {
                let (old, f) = temp_in(dir, ".rollback-")?;
                drop(f);
                rollback.insert(key.clone(), Some(old.clone()));
                std::fs::copy(&target, &old)?;
                preserve_mode(&old, &target)?;
            } else {
                rollback.insert(key.clone(), None);
            }
            let (incoming, f) = temp_in(dir, ".restore-")?;
            drop(f);
            let step = (|| -> std::io::Result<()> {
                std::fs::copy(stage.join(index.to_string()), &incoming)?;
                std::fs::OpenOptions::new().write(true).open(&incoming)?.sync_all()?;
                preserve_mode(&incoming, &target)?;
                std::fs::rename(&incoming, &target)
            })();
            let _ = std::fs::remove_file(&incoming);
            step?;
            written.push(key.clone());
        }
        Ok(())
    })();
    if r.is_err() {
        for key in written.iter().rev() {
            if let Ok(target) = roots.safe_path(key, false) {
                match rollback.get(key) {
                    Some(Some(old)) => {
                        let _ = std::fs::rename(old, &target);
                    }
                    _ => {
                        let _ = std::fs::remove_file(&target);
                    }
                }
            }
        }
    }
    for old in rollback.values().flatten() {
        let _ = std::fs::remove_file(old);
    }
    r?;
    Ok(json!({
        "restored_files": keys.len(),
        "recovery_backup_id": recovery.as_ref().and_then(|m| m["id"].as_str()),
    }))
}

fn move_to_trash(roots: &Roots, id: &str) -> FResult<Value> {
    let path = roots.archive_path(id)?;
    if !path.exists() {
        return Err(FileError::NotFound);
    }
    let trash = roots.storage()?.join("trash");
    if trash.is_symlink() {
        return rule("ごみ箱にリンクは利用できません");
    }
    create_private_dir(&trash)?;
    std::fs::rename(&path, trash.join(format!("{id}.zip")))?;
    Ok(json!({ "result": "trashed", "id": id }))
}

/// まとめてごみ箱へ移す。1 件の失敗で止めず、移せた分と失敗した分を返す。
fn move_many_to_trash(roots: &Roots, ids: &[String]) -> Value {
    let mut seen = HashSet::new();
    let (mut trashed, mut failed) = (Vec::new(), Vec::new());
    for id in ids.iter().filter(|id| seen.insert(id.as_str())) {
        match move_to_trash(roots, id) {
            Ok(_) => trashed.push(json!(id)),
            Err(e) => failed.push(json!({ "id": id, "detail": e.message() })),
        }
    }
    json!({ "trashed": trashed, "failed": failed })
}

// ---- 定期バックアップの設定 ----

#[derive(Deserialize, Clone)]
pub struct ScheduleReq {
    enabled: bool,
    #[serde(default = "default_cron")]
    cron: String,
    #[serde(default = "default_sched_paths")]
    paths: Vec<String>,
}

fn default_cron() -> String {
    "0 3 * * *".into()
}
fn default_sched_paths() -> Vec<String> {
    vec!["config".into(), "saves".into()]
}

impl ScheduleReq {
    fn validate(&self) -> Result<(), String> {
        if self.cron.chars().count() > 80 {
            return Err("cron式が長すぎます".into());
        }
        if self.paths.is_empty() || self.paths.len() > 2 || self.paths.iter().any(|p| p != "config" && p != "saves") {
            return Err("対象は config と saves から選んでください".into());
        }
        Cron::parse(&self.cron, Mode::Std).map_err(|_| "cron式が不正です（分 時 日 月 曜日の5項目）".to_string())?;
        Ok(())
    }
    fn to_json(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("enabled".into(), json!(self.enabled));
        m.insert("cron".into(), json!(self.cron));
        m.insert("paths".into(), json!(self.paths));
        m
    }
}

// ---- 状態 ----

pub struct BackupState {
    dir: PathBuf,
    job: Mutex<Option<Value>>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// 次の定期バックアップ
    next: Mutex<Option<DateTime<FixedOffset>>>,
    /// 定期バックアップの実行中
    sched_running: std::sync::atomic::AtomicBool,
    /// schedule.json の読み書きを 1 つずつ通す
    file_lock: Mutex<()>,
}

impl BackupState {
    pub fn new(dir: PathBuf) -> Self {
        BackupState {
            dir,
            job: Mutex::new(None),
            task: Mutex::new(None),
            next: Mutex::new(None),
            sched_running: std::sync::atomic::AtomicBool::new(false),
            file_lock: Mutex::new(()),
        }
    }

    fn schedule_file(&self) -> PathBuf {
        self.dir.join("schedule.json")
    }

    /// schedule.json を読む（無ければ既定値）。壊れていれば Err。
    fn read_schedule(&self, tz_name: &str) -> Result<Map<String, Value>, String> {
        let _g = self.file_lock.lock().unwrap();
        self.read_schedule_locked(tz_name)
    }

    fn read_schedule_locked(&self, tz_name: &str) -> Result<Map<String, Value>, String> {
        let path = self.schedule_file();
        if !path.exists() {
            let mut m = ScheduleReq { enabled: false, cron: default_cron(), paths: default_sched_paths() }.to_json();
            m.insert("timezone".into(), json!(tz_name));
            return Ok(m);
        }
        let v = util::read_json(&path).ok_or("schedule.json を読めません")?;
        let req: ScheduleReq = serde_json::from_value(v.clone()).map_err(|e| e.to_string())?;
        req.validate()?;
        let mut m = req.to_json();
        if let Some(last) = v.get("last_run").filter(|l| l.is_object()) {
            m.insert("last_run".into(), last.clone());
        }
        Ok(m)
    }

    fn write_schedule_locked(&self, m: &Map<String, Value>) -> std::io::Result<()> {
        create_private_dir(&self.dir)?;
        util::write_json_atomic(&self.schedule_file(), &Value::Object(m.clone()), Some(0o600))
    }

    fn set_job(&self, f: impl FnOnce(&mut Map<String, Value>)) {
        if let Some(Value::Object(m)) = self.job.lock().unwrap().as_mut() {
            f(m);
        }
    }

    fn job_snapshot(&self) -> Option<Value> {
        self.job.lock().unwrap().clone()
    }
}

// ---- ワールドリセット ----

/// SaveGames/<番号>/<ワールドID>/Level.sav を持つフォルダを探し、キー（saves/0/<ID>）で返す。
/// リンクや「.」で始まる名前はたどらない。
fn find_worlds(roots: &Roots) -> FResult<Vec<String>> {
    let mut out = Vec::new();
    if !roots.saves.is_dir() {
        return Ok(out);
    }
    for user in std::fs::read_dir(&roots.saves)? {
        let user = user?;
        let un = user.file_name().to_string_lossy().into_owned();
        if un.starts_with('.') || !user.file_type()?.is_dir() {
            continue;
        }
        for w in std::fs::read_dir(user.path())? {
            let w = w?;
            let wn = w.file_name().to_string_lossy().into_owned();
            if wn.starts_with('.') || !w.file_type()?.is_dir() {
                continue;
            }
            if w.path().join("Level.sav").is_file() {
                out.push(format!("saves/{un}/{wn}"));
            }
        }
    }
    out.sort();
    Ok(out)
}

/// ワールドを退避バックアップしてから削除する。サーバーは止めてから呼ぶこと。
/// 次にサーバーが起動したとき、新しいワールドが作られる。設定ファイルには触らない。
fn reset_world(roots: &Roots) -> FResult<Value> {
    let worlds = find_worlds(roots)?;
    if worlds.is_empty() {
        return rule("リセットするワールドが見つかりません");
    }
    // 退避に失敗したら何も消さない
    let meta = create(roots, "ワールドリセット前の自動退避", "ワールドリセットの直前に自動で作成", &worlds, "stopped")?;
    for key in &worlds {
        let path = roots.safe_path(key, true)?;
        std::fs::remove_dir_all(&path)?;
    }
    Ok(json!({ "backup_id": meta["id"], "removed_worlds": worlds }))
}

fn roots_of(app: &App) -> Roots {
    Roots::new(&app.config(), app.backup.dir.clone())
}

/// 同期のファイル処理を別スレッドで動かす（呼び出し側が途中で切れても最後まで走る）。
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> FResult<T> + Send + 'static) -> FResult<T> {
    match tokio::task::spawn_blocking(f).await {
        Ok(r) => r,
        Err(e) => Err(FileError::Io(format!("処理スレッドが落ちました: {e}"))),
    }
}

enum Action {
    Create { label: String, description: String, paths: Vec<String> },
    Restore { id: String },
    ResetWorld,
}

impl App {
    /// systemd の状態。systemctl が無い環境（開発用）では停止中として扱う。
    async fn service_state_for_backup(&self) -> Option<String> {
        if !crate::ops::systemd_available() {
            return Some("inactive".into());
        }
        let out = self.service_active_state().await;
        let s = out.stdout.trim().to_string();
        matches!(s.as_str(), "active" | "inactive" | "failed").then_some(s)
    }

    /// バックアップ・復元ジョブを始める。ほかの操作中なら 409。
    fn start_backup_job(&self, action: Action) -> Result<Value, ApiError> {
        let Some(token) = self.ops.reserve_manual() else {
            return Err(ApiError::new(409, "メンテナンスまたはバックアップ操作が実行中です").no_store());
        };
        let name = match &action {
            Action::Create { .. } => "create",
            Action::Restore { .. } => "restore",
            Action::ResetWorld => "reset",
        };
        let job = json!({
            "id": util::random_hex(16),
            "action": name,
            "state": "queued",
            "message": "準備中",
            "started_at": util::now_utc_iso(),
        });
        *self.backup.job.lock().unwrap() = Some(job.clone());
        let app = self.clone();
        let handle = tokio::spawn(async move {
            app.execute_backup_job(token, action).await;
        });
        *self.backup.task.lock().unwrap() = Some(handle);
        Ok(job)
    }

    async fn execute_backup_job(&self, token: u64, action: Action) {
        let st = &self.backup;
        let r: Result<(Value, &str), String> = async {
            let _guard = self.ops.op_lock.clone().lock_owned().await;
            if self.ops.update_in_progress() {
                return Err("サーバー更新中か、更新状態を確認できません".to_string());
            }
            let status = self
                .service_state_for_backup()
                .await
                .ok_or_else(|| "サーバーの稼働状態を確定できません".to_string())?;
            st.set_job(|j| {
                j.insert("state".into(), json!("running"));
            });
            let roots = roots_of(self);
            match action {
                Action::Restore { id } => {
                    if status == "active" {
                        return Err("復元する前にサーバーを停止してください".into());
                    }
                    st.set_job(|j| {
                        j.insert("message".into(), json!("検証・復元前退避・復元を実行しています"));
                    });
                    let v = blocking(move || restore(&roots, &id)).await.map_err(|e| e.message())?;
                    Ok((v, "復元が完了しました"))
                }
                Action::Create { label, description, paths } => {
                    if status == "active" {
                        st.set_job(|j| {
                            j.insert("message".into(), json!("ワールドを保存しています"));
                        });
                        self.pal_save().await.map_err(|e| {
                            tracing::warn!("バックアップ前の保存に失敗しました: {e}");
                            "ワールドを保存できません。サーバー接続を確認してください".to_string()
                        })?;
                    }
                    st.set_job(|j| {
                        j.insert("message".into(), json!("ファイルをバックアップしています"));
                    });
                    let consistency = if status == "active" { "live" } else { "stopped" };
                    let meta = blocking(move || create(&roots, &label, &description, &paths, consistency))
                        .await
                        .map_err(|e| e.message())?;
                    let count = meta["files"].as_array().map(Vec::len).unwrap_or(0);
                    Ok((json!({ "backup_id": meta["id"], "file_count": count }), "バックアップを作成しました"))
                }
                Action::ResetWorld => {
                    let was_running = status == "active";
                    if was_running {
                        st.set_job(|j| {
                            j.insert("message".into(), json!("サーバーを停止しています"));
                        });
                        self.announce_quiet("ワールドリセットのため、サーバーを停止します").await;
                        let out = self.systemctl("stop", Duration::from_secs(120)).await;
                        if out.code != 0 {
                            return Err(format!("サーバーを停止できません: {}", out.stderr));
                        }
                        if self.service_active_state().await.stdout.trim() == "active" {
                            return Err("サーバーが停止しませんでした".into());
                        }
                    }
                    st.set_job(|j| {
                        j.insert("message".into(), json!("ワールドを退避してから削除しています"));
                    });
                    let res = blocking(move || reset_world(&roots)).await.map_err(|e| e.message());
                    // 失敗しても、もともと動いていたなら起動し直す
                    if was_running {
                        st.set_job(|j| {
                            j.insert("message".into(), json!("サーバーを起動しています"));
                        });
                        let out = self.systemctl("start", Duration::from_secs(60)).await;
                        if out.code != 0 {
                            let why = format!("サーバーを起動できません: {}", out.stderr);
                            return Err(match res {
                                Ok(_) => format!("ワールドはリセットしましたが、{why}"),
                                Err(e) => format!("{e}（{why}）"),
                            });
                        }
                    }
                    let v = res?;
                    let msg = if was_running {
                        "ワールドをリセットし、サーバーを起動しました"
                    } else {
                        "ワールドをリセットしました。次の起動で新しいワールドが作られます"
                    };
                    Ok((v, msg))
                }
            }
        }
        .await;
        st.set_job(|j| {
            match &r {
                Ok((result, msg)) => {
                    j.insert("state".into(), json!("completed"));
                    j.insert("message".into(), json!(msg));
                    j.insert("result".into(), result.clone());
                }
                Err(msg) => {
                    j.insert("state".into(), json!("failed"));
                    j.insert("message".into(), json!(msg));
                }
            }
            j.insert("finished_at".into(), json!(util::now_utc_iso()));
        });
        self.ops.release_manual(token);
    }

    /// 定期バックアップの予定を組み直す。
    pub fn reschedule_backup(&self) {
        let cfg = self.config();
        let next = match self.backup.read_schedule(&cfg.timezone) {
            Ok(m) if m.get("enabled").and_then(Value::as_bool) == Some(true) => m
                .get("cron")
                .and_then(Value::as_str)
                .and_then(|c| Cron::parse(c, Mode::Std).ok())
                .and_then(|c| c.next_after(&Utc::now().with_timezone(&cfg.tz())))
                .map(|t| t.fixed_offset()),
            Ok(_) => None,
            Err(e) => {
                tracing::warn!("バックアップ予約を読み込めません: {e}");
                None
            }
        };
        *self.backup.next.lock().unwrap() = next;
    }

    /// 1 秒ごとに呼ぶ。時刻になった定期バックアップを始める。
    pub fn backup_tick(&self) {
        let now = Utc::now();
        let due = {
            let mut next = self.backup.next.lock().unwrap();
            match *next {
                Some(t) if t <= now => {
                    *next = None;
                    Some(t)
                }
                _ => None,
            }
        };
        let Some(at) = due else { return };
        // 次回を先に登録する
        self.reschedule_backup();
        let late = (now - at.with_timezone(&Utc)).to_std().unwrap_or_default();
        if late > MISFIRE_GRACE {
            tracing::warn!("定期バックアップは実行時刻を過ぎていたため実行しません");
            return;
        }
        use std::sync::atomic::Ordering;
        if self.backup.sched_running.swap(true, Ordering::SeqCst) {
            tracing::warn!("定期バックアップは前回の実行中のため今回を飛ばします");
            return;
        }
        let app = self.clone();
        tokio::spawn(async move {
            app.scheduled_backup().await;
            app.backup.sched_running.store(false, Ordering::SeqCst);
        });
    }

    async fn scheduled_backup(&self) {
        let tz_name = self.config().timezone;
        let Ok(saved) = self.backup.read_schedule(&tz_name) else { return };
        if saved.get("enabled").and_then(Value::as_bool) != Some(true) {
            return;
        }
        let paths: Vec<String> = saved
            .get("paths")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_else(default_sched_paths);
        let cron = saved.get("cron").and_then(Value::as_str).unwrap_or("").to_string();
        let last_run = match self.start_backup_job(Action::Create {
            label: "定期バックアップ".into(),
            description: cron,
            paths,
        }) {
            Ok(_) => {
                let handle = self.backup.task.lock().unwrap().take();
                if let Some(h) = handle {
                    let _ = h.await;
                }
                let job = self.backup.job_snapshot().unwrap_or(Value::Null);
                json!({ "state": job["state"], "message": job["message"], "at": job["finished_at"] })
            }
            Err(_) => json!({
                "state": "skipped",
                "message": "他のメンテナンス操作が実行中のためスキップ",
                "at": util::now_utc_iso(),
            }),
        };
        // 実行中に変わった予約を古い内容で上書きしないよう、読み直してから last_run だけ書く
        let st = &self.backup;
        let _g = st.file_lock.lock().unwrap();
        if let Ok(mut latest) = st.read_schedule_locked(&tz_name) {
            latest.remove("timezone");
            latest.insert("last_run".into(), last_run);
            if let Err(e) = st.write_schedule_locked(&latest) {
                tracing::warn!("バックアップ予約の結果を保存できません: {e}");
            }
        }
    }

    /// manager 停止時: 動いているバックアップ・復元が終わるまで待つ。
    pub async fn backup_shutdown(&self, max_wait: Duration) {
        let handle = self.backup.task.lock().unwrap().take();
        if let Some(h) = handle {
            if !h.is_finished() {
                tracing::info!("バックアップ処理の終了を待っています");
                let _ = tokio::time::timeout(max_wait, h).await;
            }
        }
    }
}

// ---- API ----

fn ok(v: Value) -> Response {
    util::json_no_store(StatusCode::OK, v)
}

fn unprocessable(msg: &str) -> ApiError {
    ApiError::new(422, msg).no_store()
}

pub async fn list_files(State(app): State<App>, Query(q): Query<HashMap<String, String>>) -> Result<Response, ApiError> {
    let key = q.get("path").cloned().unwrap_or_else(|| "config".into());
    if key.len() > 1024 {
        return Err(unprocessable("path が長すぎます"));
    }
    let roots = roots_of(&app);
    blocking(move || listing(&roots, &key)).await.map(ok).map_err(|e| e.to_api())
}

pub async fn file_content(State(app): State<App>, Query(q): Query<HashMap<String, String>>) -> Result<Response, ApiError> {
    let Some(key) = q.get("path").cloned().filter(|k| k.len() <= 1024) else {
        return Err(unprocessable("path を指定してください"));
    };
    let roots = roots_of(&app);
    blocking(move || read_text(&roots, &key)).await.map(ok).map_err(|e| e.to_api())
}

#[derive(Deserialize)]
pub struct FileWrite {
    path: String,
    content: String,
    revision: String,
}

pub async fn write_file(State(app): State<App>, JsonBody(req): JsonBody<FileWrite>) -> Result<Response, ApiError> {
    if req.path.len() > 1024 || req.content.chars().count() > TEXT_LIMIT || !is_sha_hex(&req.revision) {
        return Err(unprocessable("リクエストの形式が不正です"));
    }
    let _guard = app.ops.exclusive().await.map_err(ApiError::no_store)?;
    let roots = roots_of(&app);
    blocking(move || write_text(&roots, &req.path, &req.content, &req.revision))
        .await
        .map(ok)
        .map_err(|e| e.to_api())
}

pub async fn backup_job(State(app): State<App>) -> Response {
    ok(json!({ "job": app.backup.job_snapshot() }))
}

#[derive(Deserialize)]
pub struct BackupReq {
    label: String,
    #[serde(default)]
    description: String,
    #[serde(default = "default_sched_paths")]
    paths: Vec<String>,
}

pub async fn create_backup(State(app): State<App>, JsonBody(req): JsonBody<BackupReq>) -> Result<Response, ApiError> {
    let label_len = req.label.chars().count();
    if label_len == 0 || label_len > 80 {
        return Err(unprocessable("名前は1〜80文字で入力してください"));
    }
    if req.description.chars().count() > 500 {
        return Err(unprocessable("説明は500文字以内で入力してください"));
    }
    if req.paths.is_empty() || req.paths.len() > 100 || req.paths.iter().any(|p| p.is_empty() || p.len() > 1024) {
        return Err(unprocessable("対象の指定が不正です"));
    }
    let job = app.start_backup_job(Action::Create { label: req.label, description: req.description, paths: req.paths })?;
    Ok(util::json_no_store(StatusCode::ACCEPTED, json!({ "job": job })))
}

pub async fn list_backups(State(app): State<App>) -> Result<Response, ApiError> {
    let roots = roots_of(&app);
    blocking(move || summaries(&roots))
        .await
        .map(|v| ok(json!({ "backups": v })))
        .map_err(|e| e.to_api())
}

pub async fn get_backup(State(app): State<App>, UrlPath(id): UrlPath<String>) -> Result<Response, ApiError> {
    let roots = roots_of(&app);
    blocking(move || detail(&roots, &id)).await.map(ok).map_err(|e| e.to_api())
}

#[derive(Deserialize)]
pub struct RestoreReq {
    confirm: String,
}

pub async fn restore_backup(
    State(app): State<App>,
    UrlPath(id): UrlPath<String>,
    JsonBody(req): JsonBody<RestoreReq>,
) -> Result<Response, ApiError> {
    if req.confirm != "RESTORE" {
        return Err(unprocessable("confirm に RESTORE を指定してください"));
    }
    let job = app.start_backup_job(Action::Restore { id })?;
    Ok(util::json_no_store(StatusCode::ACCEPTED, json!({ "job": job })))
}

#[derive(Deserialize)]
pub struct ResetReq {
    confirm: String,
}

/// ワールドリセット。稼働中なら停止 → 退避バックアップ → 削除 → 起動、をジョブで行う。
pub async fn reset_world_api(State(app): State<App>, JsonBody(req): JsonBody<ResetReq>) -> Result<Response, ApiError> {
    if req.confirm != "RESET" {
        return Err(unprocessable("confirm に RESET を指定してください"));
    }
    let job = app.start_backup_job(Action::ResetWorld)?;
    Ok(util::json_no_store(StatusCode::ACCEPTED, json!({ "job": job })))
}

pub async fn delete_backup(State(app): State<App>, UrlPath(id): UrlPath<String>) -> Result<Response, ApiError> {
    let _guard = app.ops.exclusive().await.map_err(ApiError::no_store)?;
    let roots = roots_of(&app);
    blocking(move || move_to_trash(&roots, &id)).await.map(ok).map_err(|e| e.to_api())
}

#[derive(Deserialize)]
pub struct DeleteReq {
    ids: Vec<String>,
}

pub async fn delete_backups(State(app): State<App>, JsonBody(req): JsonBody<DeleteReq>) -> Result<Response, ApiError> {
    if req.ids.is_empty() || req.ids.len() > LIST_LIMIT {
        return Err(unprocessable("削除するバックアップの指定が不正です"));
    }
    let _guard = app.ops.exclusive().await.map_err(ApiError::no_store)?;
    let roots = roots_of(&app);
    blocking(move || Ok(move_many_to_trash(&roots, &req.ids))).await.map(ok).map_err(|e: FileError| e.to_api())
}

pub async fn get_schedule(State(app): State<App>) -> Result<Response, ApiError> {
    let tz_name = app.config().timezone;
    let st_app = app.clone();
    let tzn = tz_name.clone();
    let mut m = blocking(move || st_app.backup.read_schedule(&tzn).map_err(FileError::Io))
        .await
        .map_err(|e| e.to_api())?;
    let next = *app.backup.next.lock().unwrap();
    m.insert("timezone".into(), json!(tz_name));
    m.insert("next_run".into(), json!(next.map(|t| util::iso_tz(&t))));
    Ok(ok(Value::Object(m)))
}

pub async fn put_schedule(State(app): State<App>, JsonBody(req): JsonBody<ScheduleReq>) -> Result<Response, ApiError> {
    if let Err(msg) = req.validate() {
        return Err(unprocessable(&msg));
    }
    {
        let st = &app.backup;
        let _g = st.file_lock.lock().unwrap();
        let mut data = req.to_json();
        // 前回の結果は残す
        if let Ok(old) = st.read_schedule_locked(&app.config().timezone) {
            if let Some(l) = old.get("last_run") {
                data.insert("last_run".into(), l.clone());
            }
        }
        if let Err(e) = st.write_schedule_locked(&data) {
            tracing::error!("バックアップ予約を保存できません: {e}");
            return Err(ApiError::new(500, "予約を登録できませんでした").no_store());
        }
    }
    app.reschedule_backup();
    get_schedule(State(app)).await
}

/// 画面の環境表示用（/api/config/env）。
pub async fn env_info(State(app): State<App>) -> axum::Json<Value> {
    let c = app.config();
    axum::Json(json!({
        "env": c.env,
        "label": c.env_label(),
        "color": c.env_color(),
        "is_production": c.is_production(),
        "pal_host": c.pal_host,
        "pal_port": c.pal_port,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_roots(name: &str) -> (PathBuf, Roots) {
        let base = std::env::temp_dir().join(format!("pm-ws-{name}-{}", util::random_hex(4)));
        let cfg_dir = base.join("server/Pal/Saved/Config/LinuxServer");
        let saves = base.join("server/Pal/Saved/SaveGames/0/world");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::create_dir_all(&saves).unwrap();
        std::fs::write(cfg_dir.join("PalWorldSettings.ini"), "[x]\nAdminPassword=secret\n").unwrap();
        std::fs::write(cfg_dir.join("Engine.ini"), "\u{feff}[Core]\r\nA=1\r\n").unwrap();
        std::fs::write(saves.join("Level.sav"), b"level-data").unwrap();
        std::fs::write(saves.join("note.txt"), b"x").unwrap();
        let cfg = Config { server_dir: base.join("server").to_string_lossy().into_owned(), ..Config::default() };
        let roots = Roots::new(&cfg, base.join("backups"));
        (base, roots)
    }

    #[test]
    fn rejects_bad_keys() {
        let (base, r) = temp_roots("keys");
        for k in ["", "config/../x", "config/.hidden", "other/x", "config\\x", "config//x"] {
            assert!(r.safe_path(k, false).is_err(), "{k}");
        }
        assert!(r.allowed_file("config/Engine.ini"));
        assert!(r.allowed_file("config/PalWorldSettings.ini"));
        assert!(!r.allowed_file("config/x/Engine.ini"));
        assert!(r.allowed_file("saves/0/world/Level.sav"));
        assert!(!r.allowed_file("saves/0/world/note.txt"));
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn edits_keep_bom_and_newlines() {
        let (base, r) = temp_roots("edit");
        assert!(matches!(read_text(&r, "config/PalWorldSettings.ini"), Err(FileError::Rule(_))));
        let cur = read_text(&r, "config/Engine.ini").ok().unwrap();
        let rev = cur["revision"].as_str().unwrap().to_string();
        let res = write_text(&r, "config/Engine.ini", "[Core]\nA=2\n", &rev).ok().unwrap();
        assert_eq!(res["restart_required"], json!(true));
        let raw = std::fs::read(r.config.join("Engine.ini")).unwrap();
        assert_eq!(raw, "\u{feff}[Core]\r\nA=2\r\n".as_bytes());
        assert!(matches!(write_text(&r, "config/Engine.ini", "x", &rev), Err(FileError::Rule(_))));
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn backup_and_restore_roundtrip() {
        let (base, r) = temp_roots("bk");
        let meta = create(&r, "t", "", &["config".into(), "saves".into()], "stopped").ok().unwrap();
        let id = meta["id"].as_str().unwrap().to_string();
        assert_eq!(meta["files"].as_array().unwrap().len(), 3);
        let list = summaries(&r).ok().unwrap();
        assert_eq!(list[0]["file_count"], json!(3));
        std::fs::write(r.saves.join("0/world/Level.sav"), b"changed").unwrap();
        let res = restore(&r, &id).ok().unwrap();
        assert_eq!(res["restored_files"], json!(3));
        assert!(res["recovery_backup_id"].is_string());
        assert_eq!(std::fs::read(r.saves.join("0/world/Level.sav")).unwrap(), b"level-data");
        assert!(move_to_trash(&r, &id).is_ok());
        assert!(matches!(detail(&r, &id), Err(FileError::NotFound)));
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn trashes_many_and_reports_failures() {
        let (base, r) = temp_roots("many");
        let mut ids: Vec<String> = (0..3)
            .map(|_| create(&r, "t", "", &["config".into()], "stopped").ok().unwrap()["id"].as_str().unwrap().to_string())
            .collect();
        let keep = ids.pop().unwrap();
        let missing = "0".repeat(32);
        // 重複、存在しない id、パスを含む id が混ざっても、残りは移す
        let req = vec![ids[0].clone(), ids[0].clone(), missing.clone(), format!("../{keep}"), ids[1].clone()];
        let res = move_many_to_trash(&r, &req);
        assert_eq!(res["trashed"], json!(ids));
        let failed: Vec<&str> = res["failed"].as_array().unwrap().iter().map(|f| f["id"].as_str().unwrap()).collect();
        assert_eq!(failed, vec![missing.as_str(), req[3].as_str()]);
        let list = summaries(&r).ok().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["id"], json!(keep));
        assert!(r.storage().ok().unwrap().join("trash").join(format!("{}.zip", ids[0])).is_file());
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn reset_world_backs_up_then_removes() {
        let (base, r) = temp_roots("reset");
        std::fs::create_dir_all(r.saves.join("0/world/Players")).unwrap();
        std::fs::write(r.saves.join("0/world/Players/p.sav"), b"player").unwrap();
        // Level.sav が無いフォルダはワールドとして扱わない
        std::fs::create_dir_all(r.saves.join("0/empty")).unwrap();
        assert_eq!(find_worlds(&r).ok().unwrap(), vec!["saves/0/world".to_string()]);
        let res = reset_world(&r).ok().unwrap();
        assert!(!r.saves.join("0/world").exists());
        assert!(r.saves.join("0/empty").exists());
        let id = res["backup_id"].as_str().unwrap().to_string();
        let d = detail(&r, &id).ok().unwrap();
        assert_eq!(d["files"].as_array().unwrap().len(), 2);
        // ワールドが無ければ何もしない
        assert!(matches!(reset_world(&r), Err(FileError::Rule(_))));
        let _ = std::fs::remove_dir_all(base);
    }
}
