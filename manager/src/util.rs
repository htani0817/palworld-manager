//! 共通処理: API エラー、ファイルの原子的書き込み、外部コマンド実行、時刻の扱い。

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, FixedOffset, NaiveDateTime, TimeZone, Utc};
use chrono_tz::Tz;
use serde_json::{json, Value};
use tokio::io::AsyncReadExt;

/// FastAPI 版と同じ `{"detail": "..."}` 形式で返すエラー。
#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub detail: String,
    pub no_store: bool,
}

impl ApiError {
    pub fn new(status: u16, detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            detail: detail.into(),
            no_store: false,
        }
    }
    pub fn no_store(mut self) -> Self {
        self.no_store = true;
        self
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut res = (self.status, Json(json!({ "detail": self.detail }))).into_response();
        if self.no_store {
            apply_no_store(res.headers_mut());
        }
        res
    }
}

pub type ApiResult<T = Json<Value>> = Result<T, ApiError>;

/// 秘密値を含みうる応答をキャッシュさせないためのヘッダー。
pub fn apply_no_store(h: &mut HeaderMap) {
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store, private"));
    h.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    h.insert(header::EXPIRES, HeaderValue::from_static("0"));
    h.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
}

/// JSON を no-store ヘッダー付きで返す。
pub fn json_no_store(status: StatusCode, v: Value) -> Response {
    let mut res = (status, Json(v)).into_response();
    apply_no_store(res.headers_mut());
    res
}

/// 一時ファイルに書いてから rename する（途中で落ちても壊れたファイルを残さない）。
pub fn atomic_write(path: &Path, data: &[u8], mode: Option<u32>) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file_name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let tmp = path.with_file_name(format!(".{}.tmp-{}", file_name, std::process::id()));
    {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let m = mode.unwrap_or(0o644);
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(m))?;
    }
    #[cfg(not(unix))]
    let _ = mode;
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

pub fn write_json_atomic(path: &Path, v: &Value, mode: Option<u32>) -> std::io::Result<()> {
    let mut s = serde_json::to_string_pretty(v).unwrap_or_else(|_| "{}".into());
    s.push('\n');
    atomic_write(path, s.as_bytes(), mode)
}

pub fn read_json(path: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// 外部コマンドの実行結果（終了コード, 標準出力, 標準エラー）。
pub struct CmdOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// 外部コマンドをタイムアウト付きで実行する。タイムアウト時はプロセスグループごと止める。
pub async fn run_cmd(
    program: &str,
    args: &[&str],
    stdin_data: Option<&[u8]>,
    timeout: Duration,
) -> CmdOutput {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .stdin(if stdin_data.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return CmdOutput { code: 127, stdout: String::new(), stderr: format!("{program} を実行できません: {e}") }
        }
    };
    if let (Some(data), Some(mut sin)) = (stdin_data, child.stdin.take()) {
        use tokio::io::AsyncWriteExt;
        let _ = sin.write_all(data).await;
        drop(sin);
    }
    let mut out = child.stdout.take();
    let mut err = child.stderr.take();
    let read_out = async {
        let mut buf = Vec::new();
        if let Some(o) = out.as_mut() {
            let _ = o.read_to_end(&mut buf).await;
        }
        buf
    };
    let read_err = async {
        let mut buf = Vec::new();
        if let Some(e) = err.as_mut() {
            let _ = e.read_to_end(&mut buf).await;
        }
        buf
    };
    let pid = child.id();
    let fut = async {
        let (o, e, status) = tokio::join!(read_out, read_err, child.wait());
        (o, e, status)
    };
    match tokio::time::timeout(timeout, fut).await {
        Ok((o, e, status)) => CmdOutput {
            code: status.ok().and_then(|s| s.code()).unwrap_or(-1),
            stdout: String::from_utf8_lossy(&o).trim().to_string(),
            stderr: String::from_utf8_lossy(&e).trim().to_string(),
        },
        Err(_) => {
            kill_group(pid);
            CmdOutput { code: 1, stdout: String::new(), stderr: "タイムアウトしました".into() }
        }
    }
}

/// プロセスグループごと SIGKILL する（Linux 以外では何もしない）。
pub fn kill_group(pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
}

/// 現在時刻（UTC）を ISO 8601 で返す。
pub fn now_utc_iso() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, false)
}

pub fn parse_tz(name: &str) -> Tz {
    name.parse::<Tz>().unwrap_or(chrono_tz::Asia::Tokyo)
}

/// 指定タイムゾーンの現在時刻。
pub fn now_in(tz: Tz) -> DateTime<Tz> {
    Utc::now().with_timezone(&tz)
}

/// タイムゾーン付きの ISO 8601 文字列（秒まで）。
pub fn iso_tz<T: TimeZone>(dt: &DateTime<T>) -> String
where
    T::Offset: std::fmt::Display,
{
    dt.fixed_offset().to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
}

/// 画面から届く日時を解釈する。オフセット無しなら設定のタイムゾーンとみなす。
pub fn parse_local_datetime(s: &str, tz: Tz) -> Option<DateTime<FixedOffset>> {
    let s = s.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt);
    }
    let s2 = s.replace(' ', "T");
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M"] {
        if let Ok(n) = NaiveDateTime::parse_from_str(&s2, fmt) {
            return tz.from_local_datetime(&n).earliest().map(|d| d.fixed_offset());
        }
    }
    None
}

/// ランダムな 16 進文字列（バイト数 n → 長さ 2n）。
pub fn random_hex(n: usize) -> String {
    let mut buf = vec![0u8; n];
    getrandom::fill(&mut buf).expect("乱数を取得できません");
    hex::encode(buf)
}

/// 先頭 8 文字の ID（Python 版の uuid4()[:8] に相当）。
pub fn short_id() -> String {
    random_hex(4)
}

/// JSON 本文の受け口。形式エラーは Python 版と同じく 422 {"detail": ...}（no-store）で返す。
pub struct JsonBody<T>(pub T);

impl<T, S> axum::extract::FromRequest<S> for JsonBody<T>
where
    T: serde::de::DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request(req: axum::extract::Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(v)) => Ok(JsonBody(v)),
            Err(e) => {
                tracing::debug!("リクエスト本文を解釈できません: {e}");
                Err(ApiError::new(422, "リクエストの形式が不正です").no_store())
            }
        }
    }
}
