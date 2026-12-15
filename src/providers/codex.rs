use crate::fs_util::{
    canonical_directory, data_size, ensure_real_dir, for_each_bounded_line, human_size,
    is_absolute_or_tilde, is_safe_session_id, normalize_text, operation_timeout, parse_timestamp,
    read_bounded_preview_lines, sanitize_single_line, sqlite_free_bytes, strip_ansi_escapes,
};
use crate::models::{
    ActionResult, DataEntry, DiscoveryResult, PreviewMessage, ProviderCapabilities, ProviderKind,
    Session, SessionRuntimeState,
};
use crate::providers::{
    Provider, collect_preview_messages, format_secs, reprobe_timeout, resolve_binary,
    resolve_home_root, run_noninteractive_command_with_env,
};
use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(unix)]
use tungstenite::{Message, WebSocket};

const APP_SERVER_SOURCE_KINDS: &[&str] = &[
    "cli",
    "vscode",
    "exec",
    "appServer",
    "subAgent",
    "subAgentReview",
    "subAgentCompact",
    "subAgentThreadSpawn",
    "subAgentOther",
    "unknown",
];

const INJECTED_USER_PREFIXES: &[&str] = &[
    "# AGENTS.md",
    "<environment_context>",
    "<permissions instructions>",
    "<collaboration_mode>",
    "<apps_instructions>",
    "<plugins_instructions>",
    "<skills_instructions>",
];

const SHARED_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
const STDERR_RING_CAP: usize = 100;
const JSONL_SCAN_MAX_LINE_BYTES: usize = 512 * 1024;
const MAX_APP_SERVER_PAGES: usize = 500;
const APP_SERVER_DRAIN_GRACE: Duration = Duration::from_millis(200);

const DATA_DESCRIPTIONS: &[(&str, (&str, &str))] = &[
    (
        ".tmp",
        (
            "可能包含当前插件市场根目录、插件副本和锁文件。",
            "不能按名称当作废弃临时文件整目录删除。",
        ),
    ),
    ("AGENTS.md", ("用户级 Agent 指令。", "删除会失去个人指令。")),
    ("auth.json", ("文件式登录凭据。", "删除可能需要重新登录。")),
    (
        "config.toml",
        ("用户级 Codex 配置。", "删除会失去个人设置。"),
    ),
    (
        "history.jsonl",
        ("本地命令或提示历史记录。", "删除会失去历史记录。"),
    ),
    (
        "session_index.jsonl",
        ("会话名称等索引。", "应由 Codex 管理。"),
    ),
    (
        "sessions",
        ("未归档的会话记录。", "请在会话视图通过 Codex 删除。"),
    ),
    (
        "archived_sessions",
        ("已归档的会话记录。", "请在会话视图通过 Codex 删除。"),
    ),
    (
        "cache",
        ("Codex 的本地缓存目录。", "各子目录的清理契约尚未确认。"),
    ),
    ("plugins", ("插件安装及其缓存。", "删除可能使插件不可用。")),
    ("skills", ("用户安装或创建的技能。", "删除会失去技能。")),
    ("rules", ("用户级规则。", "删除会失去规则。")),
    ("memories", ("Codex 保存的记忆内容。", "删除会失去记忆。")),
    (
        "automations",
        ("本地自动化配置与状态。", "删除可能使自动化失效。"),
    ),
    (
        "attachments",
        ("会话或工具关联的附件。", "删除可能影响已有会话。"),
    ),
    (
        "generated_images",
        ("生成的图片文件。", "删除会失去这些图片。"),
    ),
    (
        "computer-use",
        ("计算机操作功能的数据和组件。", "删除可能影响该功能。"),
    ),
    (
        "shell_snapshots",
        ("会话使用的 shell 环境快照。", "删除可能影响恢复会话。"),
    ),
    (
        "sqlite",
        ("Codex 的本地数据库目录。", "数据库文件不能逐个删除。"),
    ),
];

// Recognized names help explain cache contents, but do not establish a safe
// deletion contract for Codex versions that may use them differently.
const KNOWN_CACHE: &[(&str, &str)] = &[
    ("bundled_plugin_exclusions", "内置插件排除项缓存"),
    ("codex_app_directory", "Codex 应用目录缓存"),
    ("codex_apps_server_info", "Codex 应用服务信息缓存"),
    ("codex_apps_tools", "Codex 应用工具目录缓存"),
    ("remote_plugin_catalog", "远程插件目录缓存"),
];

fn lookup_data_description(name: &str) -> Option<(&'static str, &'static str)> {
    DATA_DESCRIPTIONS
        .iter()
        .find_map(|&(key, val)| if key == name { Some(val) } else { None })
}

fn lookup_known_cache(name: &str) -> Option<&'static str> {
    KNOWN_CACHE
        .iter()
        .find_map(|&(key, val)| if key == name { Some(val) } else { None })
}

fn is_numbered_sqlite(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix)
        .and_then(|rest| rest.strip_suffix(".sqlite"))
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

/// Error returned when the local Codex app-server cannot serve a request.
#[derive(Debug, Clone)]
struct AppServerError {
    message: String,
    rpc_code: Option<i64>,
    is_connection_refused: bool,
    is_not_found: bool,
}

impl AppServerError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            rpc_code: None,
            is_connection_refused: false,
            is_not_found: false,
        }
    }

    fn connection_refused(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            rpc_code: None,
            is_connection_refused: true,
            is_not_found: false,
        }
    }

    fn not_found(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            rpc_code: None,
            is_connection_refused: false,
            is_not_found: true,
        }
    }

    fn rpc(method: &str, error_obj: &Map<String, Value>) -> Self {
        let rpc_code = error_obj.get("code").and_then(Value::as_i64);
        let detail = error_obj
            .get("message")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .unwrap_or_else(|| {
                serde_json::to_string(error_obj).unwrap_or_else(|_| "unknown error".to_string())
            });
        Self {
            message: format!("{method}: {detail}"),
            rpc_code,
            is_connection_refused: false,
            is_not_found: false,
        }
    }

    fn is_method_not_found(&self) -> bool {
        self.rpc_code == Some(-32601)
            || self
                .message
                .to_ascii_lowercase()
                .contains("method not found")
    }
}

impl fmt::Display for AppServerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AppServerError {}

/// Synchronous JSON-RPC client over local Unix WebSocket or child-process stdio JSONL.
struct AppServerClient {
    transport: Transport,
    next_id: u64,
    timeout: Duration,
    stderr_lines: Arc<Mutex<VecDeque<String>>>,
    closed: bool,
}

enum Transport {
    #[cfg(unix)]
    WebSocket(Box<WebSocket<UnixStream>>),
    Stdio {
        child: Child,
        stdin: Option<ChildStdin>,
        stdout_rx: Receiver<Option<String>>,
        stdout_done_rx: Option<Receiver<()>>,
        stderr_done_rx: Option<Receiver<()>>,
    },
}

impl AppServerClient {
    /// Connect to the shared Codex app-server Unix domain socket and perform the WS + JSON-RPC handshake.
    ///
    /// Shares one deadline `min(2s, timeout)` across Unix connect, WebSocket upgrade, `initialize`,
    /// and `initialized`.
    #[cfg(unix)]
    fn connect_shared(socket_path: &Path, timeout: Duration) -> Result<Self, AppServerError> {
        if fs::symlink_metadata(socket_path).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(AppServerError::new(
                "shared WebSocket connection: socket path is a symlink",
            ));
        }

        let handshake_timeout = timeout.min(SHARED_HANDSHAKE_TIMEOUT);
        let handshake_deadline = Instant::now() + handshake_timeout;

        let stream = UnixStream::connect(socket_path).map_err(|err| {
            let msg = format!("shared WebSocket connection: {err}");
            match err.kind() {
                ErrorKind::ConnectionRefused => AppServerError::connection_refused(msg),
                ErrorKind::NotFound => AppServerError::not_found(msg),
                _ => AppServerError::new(msg),
            }
        })?;

        let remaining =
            Self::remaining_until(handshake_deadline, "shared service handshake timed out")?;
        let _ = stream.set_read_timeout(Some(remaining));
        let _ = stream.set_write_timeout(Some(remaining));

        let (ws, _response) = tungstenite::client("ws://localhost/", stream)
            .map_err(|err| AppServerError::new(format!("shared WebSocket connection: {err}")))?;

        let mut client = Self {
            transport: Transport::WebSocket(Box::new(ws)),
            next_id: 0,
            timeout,
            stderr_lines: Arc::new(Mutex::new(VecDeque::new())),
            closed: false,
        };

        if let Err(err) = client.initialize(handshake_deadline) {
            client.close(false);
            return Err(err);
        }
        Ok(client)
    }

    #[cfg(not(unix))]
    fn connect_shared(_socket_path: &Path, _timeout: Duration) -> Result<Self, AppServerError> {
        Err(AppServerError::new(
            "shared Unix socket is unavailable on this platform",
        ))
    }

    /// Spawn a temporary `codex app-server` child process over stdio and perform the JSON-RPC handshake.
    fn connect_stdio(
        bin: &Path,
        codex_home: &Path,
        timeout: Duration,
    ) -> Result<Self, AppServerError> {
        let mut child = Command::new(bin)
            .arg("app-server")
            .env("CODEX_HOME", codex_home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| AppServerError::new(err.to_string()))?;

        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let (stdout_tx, stdout_rx) = mpsc::channel::<Option<String>>();
        let (stdout_done_tx, stdout_done_rx) = mpsc::channel::<()>();
        let stdout_spawned = thread::Builder::new()
            .name("codu-app-server-stdout".to_string())
            .spawn(move || {
                if let Some(stream) = stdout {
                    let mut reader = BufReader::new(stream);
                    let mut buf = Vec::new();
                    loop {
                        buf.clear();
                        match reader.read_until(b'\n', &mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                let line = String::from_utf8_lossy(&buf).into_owned();
                                if stdout_tx.send(Some(line)).is_err() {
                                    break;
                                }
                            }
                        }
                    }
                }
                let _ = stdout_tx.send(None);
                let _ = stdout_done_tx.send(());
            })
            .is_ok();

        let stderr_lines = Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_RING_CAP)));
        let stderr_buf = Arc::clone(&stderr_lines);
        let (stderr_done_tx, stderr_done_rx) = mpsc::channel::<()>();
        let stderr_spawned = thread::Builder::new()
            .name("codu-app-server-stderr".to_string())
            .spawn(move || {
                if let Some(stream) = stderr {
                    let mut reader = BufReader::new(stream);
                    let mut buf = Vec::new();
                    loop {
                        buf.clear();
                        match reader.read_until(b'\n', &mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                let line = String::from_utf8_lossy(&buf)
                                    .trim_end_matches(['\r', '\n'])
                                    .to_string();
                                if let Ok(mut guard) = stderr_buf.lock() {
                                    if guard.len() >= STDERR_RING_CAP {
                                        guard.pop_front();
                                    }
                                    guard.push_back(line);
                                }
                            }
                        }
                    }
                }
                let _ = stderr_done_tx.send(());
            })
            .is_ok();

        let mut client = Self {
            transport: Transport::Stdio {
                child,
                stdin,
                stdout_rx,
                stdout_done_rx: stdout_spawned.then_some(stdout_done_rx),
                stderr_done_rx: stderr_spawned.then_some(stderr_done_rx),
            },
            next_id: 0,
            timeout,
            stderr_lines,
            closed: false,
        };

        let handshake_deadline = Instant::now() + timeout;
        if let Err(err) = client.initialize(handshake_deadline) {
            client.close(false);
            return Err(err);
        }
        Ok(client)
    }

    fn remaining_until(deadline: Instant, msg: &str) -> Result<Duration, AppServerError> {
        let now = Instant::now();
        if now >= deadline {
            Err(AppServerError::new(msg))
        } else {
            Ok(deadline.saturating_duration_since(now))
        }
    }

    fn initialize(&mut self, deadline: Instant) -> Result<(), AppServerError> {
        let remaining = Self::remaining_until(deadline, "shared service handshake timed out")?;
        self.request(
            "initialize",
            json!({
                "clientInfo": {
                    "name": "codu",
                    "title": "codu",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }),
            Some(remaining),
        )?;
        let remaining = Self::remaining_until(deadline, "shared service handshake timed out")?;
        self.notify("initialized", json!({}), Some(remaining))?;
        Ok(())
    }

    fn send(
        &mut self,
        message: &Value,
        write_timeout: Option<Duration>,
    ) -> Result<(), AppServerError> {
        let payload = serde_json::to_string(message)
            .map_err(|err| AppServerError::new(format!("JSON serialize: {err}")))?;

        match &mut self.transport {
            #[cfg(unix)]
            Transport::WebSocket(ws) => {
                if let Some(dur) = write_timeout {
                    let _ = ws.get_mut().set_write_timeout(Some(dur));
                }
                ws.send(Message::Text(payload.into()))
                    .map_err(|err| AppServerError::new(format!("WebSocket send: {err}")))
            }
            Transport::Stdio { stdin, .. } => {
                let _ = write_timeout;
                let Some(pipe) = stdin.as_mut() else {
                    return Err(AppServerError::new("app-server stdin is unavailable"));
                };
                if let Err(err) = writeln!(pipe, "{payload}").and_then(|()| pipe.flush()) {
                    return Err(AppServerError::new(self.failure_message(&err.to_string())));
                }
                Ok(())
            }
        }
    }

    fn notify(
        &mut self,
        method: &str,
        params: Value,
        write_timeout: Option<Duration>,
    ) -> Result<(), AppServerError> {
        self.send(
            &json!({ "method": method, "params": params }),
            write_timeout,
        )
    }

    fn request(
        &mut self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<Map<String, Value>, AppServerError> {
        let request_timeout = timeout.unwrap_or(self.timeout);
        let deadline = Instant::now() + request_timeout;
        let request_id = self.next_id;
        self.next_id += 1;

        self.send(
            &json!({
                "method": method,
                "id": request_id,
                "params": params,
            }),
            Some(request_timeout),
        )?;

        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(AppServerError::new(self.failure_message(&format!(
                    "{method}: timed out after {} seconds",
                    format_secs(request_timeout)
                ))));
            }
            let remaining = deadline.saturating_duration_since(now);

            let line = match &mut self.transport {
                #[cfg(unix)]
                Transport::WebSocket(ws) => {
                    let _ = ws.get_mut().set_read_timeout(Some(remaining));
                    match ws.read() {
                        Ok(Message::Text(text)) => {
                            if text.is_empty() {
                                return Err(AppServerError::new(format!(
                                    "{method}: WebSocket closed"
                                )));
                            }
                            text.to_string()
                        }
                        Ok(Message::Ping(_)) | Ok(Message::Pong(_)) | Ok(Message::Frame(_)) => {
                            continue;
                        }
                        Ok(Message::Close(_)) => {
                            return Err(AppServerError::new(format!("{method}: WebSocket closed")));
                        }
                        Ok(Message::Binary(_)) => {
                            return Err(AppServerError::new(format!(
                                "{method}: expected a WebSocket text message"
                            )));
                        }
                        Err(tungstenite::Error::Io(err))
                            if matches!(
                                err.kind(),
                                ErrorKind::WouldBlock | ErrorKind::TimedOut
                            ) =>
                        {
                            return Err(AppServerError::new(self.failure_message(&format!(
                                "{method}: timed out after {} seconds",
                                format_secs(request_timeout)
                            ))));
                        }
                        Err(tungstenite::Error::Io(err))
                            if err.kind() == ErrorKind::Interrupted =>
                        {
                            continue;
                        }
                        Err(tungstenite::Error::ConnectionClosed)
                        | Err(tungstenite::Error::AlreadyClosed) => {
                            return Err(AppServerError::new(format!("{method}: WebSocket closed")));
                        }
                        Err(err) => {
                            return Err(AppServerError::new(format!(
                                "{method}: WebSocket receive: {err}"
                            )));
                        }
                    }
                }
                Transport::Stdio { stdout_rx, .. } => match stdout_rx.recv_timeout(remaining) {
                    Ok(Some(line)) => line,
                    Ok(None) | Err(RecvTimeoutError::Disconnected) => {
                        return Err(AppServerError::new(
                            self.failure_message(&format!("{method}: app-server exited")),
                        ));
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        return Err(AppServerError::new(self.failure_message(&format!(
                            "{method}: timed out after {} seconds",
                            format_secs(request_timeout)
                        ))));
                    }
                },
            };

            let Ok(Value::Object(message)) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if message.get("id").and_then(Value::as_u64) != Some(request_id) {
                continue;
            }
            if let Some(Value::Object(error_obj)) = message.get("error") {
                return Err(AppServerError::rpc(method, error_obj));
            }
            if let Some(Value::Object(result)) = message.get("result") {
                return Ok(result.clone());
            }
            return Err(AppServerError::new(format!("{method}: invalid response")));
        }
    }

    fn failure_message(&self, prefix: &str) -> String {
        let detail = self
            .stderr_lines
            .lock()
            .map(|guard| guard.iter().cloned().collect::<Vec<_>>().join("\n"))
            .unwrap_or_default();
        let trimmed = detail.trim();
        if trimmed.is_empty() {
            prefix.to_string()
        } else {
            format!("{prefix}: {trimmed}")
        }
    }

    fn close(&mut self, graceful: bool) {
        if self.closed {
            return;
        }
        self.closed = true;

        match &mut self.transport {
            #[cfg(unix)]
            Transport::WebSocket(ws) => {
                let short = Duration::from_millis(200);
                let _ = ws.get_mut().set_read_timeout(Some(short));
                let _ = ws.get_mut().set_write_timeout(Some(short));
                let _ = ws.close(None);
            }
            Transport::Stdio {
                child,
                stdin,
                stdout_done_rx,
                stderr_done_rx,
                ..
            } => {
                // Close stdin first to signal EOF to the child process.
                drop(stdin.take());

                if !graceful {
                    let _ = child.kill();
                    let _ = child.wait();
                } else {
                    let wait_deadline = Instant::now() + Duration::from_secs(2);
                    loop {
                        match child.try_wait() {
                            Ok(Some(_)) => break,
                            Ok(None) => {
                                if Instant::now() >= wait_deadline {
                                    let _ = child.kill();
                                    let _ = child.wait();
                                    break;
                                }
                                thread::sleep(Duration::from_millis(10));
                            }
                            Err(_) => {
                                let _ = child.kill();
                                let _ = child.wait();
                                break;
                            }
                        }
                    }
                }

                let drain_deadline = Instant::now() + APP_SERVER_DRAIN_GRACE;
                if let Some(rx) = stdout_done_rx.take() {
                    let rem = drain_deadline.saturating_duration_since(Instant::now());
                    let _ = rx.recv_timeout(rem);
                }
                if let Some(rx) = stderr_done_rx.take() {
                    let rem = drain_deadline.saturating_duration_since(Instant::now());
                    let _ = rx.recv_timeout(rem);
                }
            }
        }
    }
}

impl Drop for AppServerClient {
    fn drop(&mut self) {
        self.close(true);
    }
}

/// Map Codex thread `state` + raw `status` into conservative normalized `SessionRuntimeState`.
fn map_codex_runtime_state(state: &str, status: &str, is_shared: bool) -> SessionRuntimeState {
    if status == "active" || status.starts_with("active:") {
        SessionRuntimeState::Running
    } else if state == "archived" {
        SessionRuntimeState::Archived
    } else if is_shared && status == "idle" {
        SessionRuntimeState::Idle
    } else {
        SessionRuntimeState::Unknown
    }
}

/// Extract the compact runtime status name from an app-server thread object.
fn status_name(value: Option<&Value>) -> String {
    let Some(Value::Object(obj)) = value else {
        return "unknown".to_string();
    };
    let Some(status_type) = obj.get("type").and_then(Value::as_str) else {
        return "unknown".to_string();
    };
    if status_type != "active" {
        return status_type.to_string();
    }
    if let Some(Value::Array(flags)) = obj.get("activeFlags") {
        let names: Vec<&str> = flags.iter().filter_map(Value::as_str).collect();
        if !names.is_empty() {
            return format!("active:{}", names.join(","));
        }
    }
    "active".to_string()
}

/// Convert one app-server thread summary JSON object into a `Session`.
fn session_from_thread(
    thread: &Map<String, Value>,
    state: &str,
    is_shared: bool,
) -> Option<Session> {
    let session_id = thread.get("id").and_then(Value::as_str)?;
    if !is_safe_session_id(session_id) {
        return None;
    }
    let raw_cwd = thread.get("cwd").and_then(Value::as_str)?;
    let cwd = sanitize_single_line(raw_cwd);
    let updated_at = thread.get("updatedAt").and_then(Value::as_i64)?;
    let updated = DateTime::<Utc>::from_timestamp(updated_at, 0)?;

    let path = thread
        .get("path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);

    let (size_bytes, size_error) = match &path {
        None => (None, Some("未提供会话文件路径".to_string())),
        Some(p) => match fs::metadata(p) {
            Ok(meta) => (Some(meta.len()), None),
            Err(err) if err.kind() == ErrorKind::NotFound => {
                (None, Some("会话文件不存在".to_string()))
            }
            Err(err) => (None, Some(format!("无法读取文件大小：{err}"))),
        },
    };

    let name = thread
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty());
    let preview = thread
        .get("preview")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty());
    let title = name.or(preview).unwrap_or("（无名称或简介）");
    let status = sanitize_single_line(&status_name(thread.get("status")));
    let runtime_state = map_codex_runtime_state(state, &status, is_shared);

    Some(Session {
        dsh: None,
        source: ProviderKind::Codex,
        updated,
        state: state.to_string(),
        status,
        runtime_state,
        can_resume: true,
        has_official_delete: true,
        has_local_delete: false,
        is_current_dir: false,
        session_id: session_id.to_string(),
        size_bytes,
        size_error,
        title: normalize_text(title),
        cwd,
        path,
    })
}

fn list_app_server_pages(
    client: &mut AppServerClient,
    state: &str,
    directory: Option<&Path>,
    is_shared: bool,
    progress: &dyn Fn(String),
) -> Result<Vec<Session>, AppServerError> {
    let mut sessions = Vec::new();
    let mut cursor: Option<String> = None;
    let mut seen_cursors: HashSet<String> = HashSet::new();
    let mut page: usize = 0;
    let label = if state == "archived" {
        "已归档"
    } else {
        "未归档"
    };

    loop {
        page += 1;
        if page > MAX_APP_SERVER_PAGES {
            return Err(AppServerError::new(format!(
                "thread/list: exceeded max page limit ({MAX_APP_SERVER_PAGES})"
            )));
        }
        progress(format!(
            "正在读取{label}会话：第 {page} 页，已读取 {} 个",
            sessions.len()
        ));

        let mut params = Map::new();
        params.insert("archived".to_string(), Value::Bool(state == "archived"));
        params.insert(
            "cursor".to_string(),
            match &cursor {
                Some(c) => Value::String(c.clone()),
                None => Value::Null,
            },
        );
        params.insert("limit".to_string(), json!(200));
        params.insert("sortKey".to_string(), json!("updated_at"));
        params.insert("sortDirection".to_string(), json!("desc"));
        params.insert("sourceKinds".to_string(), json!(APP_SERVER_SOURCE_KINDS));

        let result = client.request("thread/list", Value::Object(params), None)?;
        let Some(Value::Array(data)) = result.get("data") else {
            return Err(AppServerError::new("thread/list: response is missing data"));
        };

        for value in data {
            if let Value::Object(thread) = value
                && let Some(session) = session_from_thread(thread, state, is_shared)
            {
                if let Some(target_dir) = directory
                    && (!is_absolute_or_tilde(&session.cwd)
                        || canonical_directory(Path::new(&session.cwd)) != target_dir)
                {
                    continue;
                }
                sessions.push(session);
            }
        }

        match result.get("nextCursor").and_then(Value::as_str) {
            Some(next) if !next.is_empty() => {
                if !seen_cursors.insert(next.to_string()) {
                    return Err(AppServerError::new(format!(
                        "thread/list: repeated pagination cursor {next:?}"
                    )));
                }
                cursor = Some(next.to_string());
            }
            _ => break,
        }
    }

    Ok(sessions)
}

fn is_injected_context(text: &str) -> bool {
    let stripped = text.trim_start();
    stripped.is_empty()
        || INJECTED_USER_PREFIXES
            .iter()
            .any(|prefix| stripped.starts_with(prefix))
        || stripped.contains("Side conversation boundary.")
}

fn extract_message_text(payload: &Map<String, Value>, allow_output_text: bool) -> String {
    let Some(content_val) = payload.get("content") else {
        return String::new();
    };
    let Some(content) = content_val.as_array() else {
        return content_val.as_str().map(normalize_text).unwrap_or_default();
    };
    let mut parts = Vec::new();
    for part in content {
        let Some(obj) = part.as_object() else {
            continue;
        };
        let part_type = obj.get("type").and_then(Value::as_str);
        let accepted = match part_type {
            Some("input_text") | Some("text") => true,
            Some("output_text") => allow_output_text,
            _ => false,
        };
        if !accepted {
            continue;
        }
        if let Some(text) = obj.get("text").and_then(Value::as_str) {
            parts.push(text);
        }
    }
    normalize_text(&parts.join("\n"))
}

fn parse_codex_preview_line(raw: &[u8]) -> Option<PreviewMessage> {
    let Value::Object(item) = serde_json::from_slice::<Value>(raw).ok()? else {
        return None;
    };
    if item.get("type").and_then(Value::as_str) != Some("response_item") {
        return None;
    }
    let Value::Object(payload) = item.get("payload")? else {
        return None;
    };
    if payload.get("type").and_then(Value::as_str) != Some("message") {
        return None;
    }
    match payload.get("role").and_then(Value::as_str)? {
        "user" => {
            let text = extract_message_text(payload, false);
            if is_injected_context(&text) {
                None
            } else {
                Some(PreviewMessage {
                    role: "用户".to_string(),
                    text,
                })
            }
        }
        "assistant" => {
            let text = extract_message_text(payload, true);
            if text.is_empty() {
                None
            } else {
                Some(PreviewMessage {
                    role: "助手".to_string(),
                    text,
                })
            }
        }
        _ => None,
    }
}

type ParsedSessionJsonl = (
    Option<Map<String, Value>>,
    Option<String>,
    Option<DateTime<Utc>>,
);

fn read_session_jsonl(path: &Path) -> ParsedSessionJsonl {
    let mut meta: Option<Map<String, Value>> = None;
    let mut intro: Option<String> = None;
    let mut latest: Option<DateTime<Utc>> = None;

    let res = for_each_bounded_line(path, JSONL_SCAN_MAX_LINE_BYTES, |raw| {
        let Ok(Value::Object(item)) = serde_json::from_slice::<Value>(raw) else {
            return true;
        };

        if let Some(ts) = item
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_timestamp)
            && latest.is_none_or(|cur| ts > cur)
        {
            latest = Some(ts);
        }

        let Some(Value::Object(payload)) = item.get("payload") else {
            return true;
        };

        let item_type = item.get("type").and_then(Value::as_str);
        if item_type == Some("session_meta") {
            if let Some(ts) = payload
                .get("timestamp")
                .and_then(Value::as_str)
                .and_then(parse_timestamp)
                && latest.is_none_or(|cur| ts > cur)
            {
                latest = Some(ts);
            }
            meta = Some(payload.clone());
            return true;
        }

        if intro.is_none()
            && item_type == Some("response_item")
            && payload.get("type").and_then(Value::as_str) == Some("message")
            && payload.get("role").and_then(Value::as_str) == Some("user")
        {
            let text = extract_message_text(payload, false);
            if !is_injected_context(&text) {
                intro = Some(text);
            }
        }
        true
    });

    if res.is_err() {
        return (None, None, None);
    }

    (meta, intro, latest)
}

fn load_session_index(root: &Path) -> HashMap<String, String> {
    let mut titles = HashMap::new();
    let path = root.join("session_index.jsonl");
    let _ = for_each_bounded_line(&path, JSONL_SCAN_MAX_LINE_BYTES, |raw| {
        let Ok(Value::Object(item)) = serde_json::from_slice::<Value>(raw) else {
            return true;
        };
        if let (Some(session_id), Some(title)) = (
            item.get("id").and_then(Value::as_str),
            item.get("thread_name").and_then(Value::as_str),
        ) && is_safe_session_id(session_id)
        {
            let normalized = normalize_text(title);
            if !normalized.is_empty() {
                titles.insert(session_id.to_string(), normalized);
            }
        }
        true
    });
    titles
}

fn collect_jsonl_files(dir: &Path) -> Vec<PathBuf> {
    let mut result = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                stack.push(path);
            } else if file_type.is_file()
                && path.extension().and_then(|e| e.to_str()) == Some("jsonl")
            {
                result.push(path);
            }
        }
    }
    result
}

fn describe_data_entry(root: &Path, path: &Path, kind: &str) -> (String, String, String, String) {
    let rel = path.strip_prefix(root).unwrap_or(path);
    let parts: Vec<String> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();

    if kind == "链接" {
        return (
            "符号链接；目标内容不计入本目录。".to_string(),
            "不会在 codu 中删除。".to_string(),
            "文件类型".to_string(),
            "只读".to_string(),
        );
    }

    let Some(name) = parts.first().map(String::as_str) else {
        return (
            "用途未确认。".to_string(),
            "删除影响未确认。".to_string(),
            "未确认".to_string(),
            "只读".to_string(),
        );
    };

    if parts.len() == 1 && matches!(name, "sessions" | "archived_sessions") {
        let (description, impact) = lookup_data_description(name).unwrap_or(("", ""));
        return (
            description.to_string(),
            impact.to_string(),
            "Codex 会话接口".to_string(),
            "会话".to_string(),
        );
    }

    if parts.len() == 2
        && name == "cache"
        && let Some(cache_desc) = lookup_known_cache(&parts[1])
    {
        return (
            format!("{cache_desc}；位于 Codex 缓存目录。"),
            "尚未核实该目录的清理契约，当前只允许查看。".to_string(),
            "路径名称；删除行为未验证".to_string(),
            "核查".to_string(),
        );
    }

    if parts.len() == 1 && is_numbered_sqlite(name, "thread_history_") {
        return (
            "会话分页历史库；保存 turn、item 及其索引和 JSONL 投影进度。".to_string(),
            "直接删除会使历史暂时不可读；部分投影可在恢复会话时重建，但无完整恢复保证。"
                .to_string(),
            "Codex 会话接口及当前 SQLite 表结构".to_string(),
            "只读".to_string(),
        );
    }

    if parts.len() == 1 && is_numbered_sqlite(name, "logs_") {
        return (
            "Codex 的 SQLite 诊断日志库。".to_string(),
            "不能逐文件删除。".to_string(),
            "当前 SQLite 表结构".to_string(),
            "只读".to_string(),
        );
    }

    if parts.len() == 1
        && let Some((description, impact)) = lookup_data_description(name)
    {
        let basis = if matches!(name, "auth.json" | "config.toml" | "history.jsonl") {
            "OpenAI 官方配置文档"
        } else {
            "文件名及本地目录结构"
        };
        return (
            description.to_string(),
            impact.to_string(),
            basis.to_string(),
            "只读".to_string(),
        );
    }

    if matches!(name, "sessions" | "archived_sessions") {
        return (
            "会话记录的一部分。".to_string(),
            "请在会话视图通过 Codex 删除。".to_string(),
            "Codex 会话接口".to_string(),
            "只读".to_string(),
        );
    }

    let file_name = path
        .file_name()
        .map(|s| s.to_string_lossy())
        .unwrap_or_default();
    if [
        ".sqlite",
        ".sqlite-wal",
        ".sqlite-shm",
        ".db",
        ".db-wal",
        ".db-shm",
    ]
    .iter()
    .any(|ext| file_name.ends_with(ext))
    {
        return (
            "疑似 Codex 本地数据库或其日志。".to_string(),
            "逐个删除可能损坏数据。".to_string(),
            "文件名".to_string(),
            "只读".to_string(),
        );
    }

    if lookup_data_description(name).is_some() {
        return (
            format!("位于 {name}/；具体文件用途未逐项确认。"),
            "删除影响未确认。".to_string(),
            "父目录用途".to_string(),
            "只读".to_string(),
        );
    }

    (
        "用途未确认。".to_string(),
        "删除影响未确认。".to_string(),
        "未确认".to_string(),
        "只读".to_string(),
    )
}

/// Provider for local OpenAI Codex CLI sessions and `$CODEX_HOME` data.
pub struct CodexProvider {
    root: PathBuf,
    bin: Option<PathBuf>,
    timeout: Duration,
}

impl CodexProvider {
    /// Construct a `CodexProvider` from environment variables (`CODEX_HOME`, `CODEX_BIN`, `CODU_TIMEOUT`).
    pub fn from_env() -> Self {
        Self {
            root: resolve_home_root("CODEX_HOME", &[".codex"]),
            bin: resolve_binary("CODEX_BIN", "codex"),
            timeout: operation_timeout(),
        }
    }

    /// Construct a `CodexProvider` with explicit configuration (primarily for testing).
    pub fn with_config(root: PathBuf, bin: Option<PathBuf>, timeout: Duration) -> Self {
        Self { root, bin, timeout }
    }

    fn shared_socket_path(&self) -> PathBuf {
        self.root
            .join("app-server-control")
            .join("app-server-control.sock")
    }

    fn query_app_server(
        &self,
        client: &mut AppServerClient,
        directory: Option<&Path>,
        is_shared: bool,
        progress: &dyn Fn(String),
    ) -> Result<Vec<Session>, AppServerError> {
        let mut rows: HashMap<String, Session> = HashMap::new();
        for state in ["active", "archived"] {
            for session in list_app_server_pages(client, state, directory, is_shared, progress)? {
                let replace = rows
                    .get(&session.session_id)
                    .is_none_or(|existing| session.updated > existing.updated);
                if replace {
                    rows.insert(session.session_id.clone(), session);
                }
            }
        }
        progress(format!("已读取 {} 个会话，正在结束查询连接", rows.len()));
        let mut result: Vec<Session> = rows.into_values().collect();
        result.sort_by_key(|a| std::cmp::Reverse(a.updated));
        Ok(result)
    }

    fn discover_sessions_local(
        &self,
        directory: Option<&Path>,
        progress: &dyn Fn(String),
    ) -> Vec<Session> {
        progress("Codex 服务不可用，正在读取本地会话索引".to_string());
        let titles = load_session_index(&self.root);
        let mut rows: HashMap<String, Session> = HashMap::new();
        let mut checked: usize = 0;

        for (relative, state) in [("sessions", "active"), ("archived_sessions", "archived")] {
            let session_dir = self.root.join(relative);
            progress(format!("正在扫描 {relative}/，已检查 {checked} 个文件"));
            let Ok(real_dir) = ensure_real_dir(&session_dir) else {
                continue;
            };
            for path in collect_jsonl_files(&real_dir) {
                checked += 1;
                progress(format!("正在扫描 {relative}/，已检查 {checked} 个文件"));
                let (Some(meta), intro, updated) = read_session_jsonl(&path) else {
                    continue;
                };
                let Some(session_id) = meta
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| is_safe_session_id(s))
                else {
                    continue;
                };
                let cwd = sanitize_single_line(
                    meta.get("cwd").and_then(Value::as_str).unwrap_or_default(),
                );

                if let Some(target_dir) = directory
                    && (!is_absolute_or_tilde(&cwd)
                        || canonical_directory(Path::new(&cwd)) != target_dir)
                {
                    continue;
                }

                let Ok(file_meta) = fs::metadata(&path) else {
                    continue;
                };
                let updated = updated.unwrap_or_else(|| {
                    file_meta
                        .modified()
                        .map(DateTime::<Utc>::from)
                        .unwrap_or_else(|_| DateTime::<Utc>::from_timestamp(0, 0).unwrap())
                });
                let title = titles
                    .get(session_id)
                    .cloned()
                    .or(intro)
                    .unwrap_or_else(|| "（无名称或简介）".to_string());
                let status = "unknown".to_string();
                let runtime_state = map_codex_runtime_state(state, &status, false);

                let candidate = Session {
                    dsh: None,
                    source: ProviderKind::Codex,
                    updated,
                    state: state.to_string(),
                    status,
                    runtime_state,
                    can_resume: true,
                    has_official_delete: true,
                    has_local_delete: false,
                    is_current_dir: false,
                    session_id: session_id.to_string(),
                    size_bytes: Some(file_meta.len()),
                    size_error: None,
                    title,
                    cwd,
                    path: Some(path),
                };

                let replace = rows
                    .get(session_id)
                    .is_none_or(|existing| candidate.updated > existing.updated);
                if replace {
                    rows.insert(session_id.to_string(), candidate);
                }
            }
        }

        let mut result: Vec<Session> = rows.into_values().collect();
        result.sort_by_key(|a| std::cmp::Reverse(a.updated));
        result
    }

    fn run_codex_action(&self, args: &[&str]) -> ActionResult {
        let Some(ref bin) = self.bin else {
            return ActionResult::err("找不到 codex 命令");
        };
        let env_overrides = [("CODEX_HOME", self.root.as_os_str())];
        let out = match run_noninteractive_command_with_env(bin, args, &env_overrides, self.timeout)
        {
            Ok(out) => out,
            Err(err) => return ActionResult::err(normalize_text(&strip_ansi_escapes(&err))),
        };

        let stderr_clean = normalize_text(&strip_ansi_escapes(&out.stderr));
        let stdout_clean = normalize_text(&strip_ansi_escapes(&out.stdout));
        let output = if !stderr_clean.is_empty() {
            stderr_clean
        } else {
            stdout_clean
        };

        if out.success {
            ActionResult::ok(output)
        } else {
            let detail = if output.is_empty() {
                format!("codex 返回状态码 {}", out.exit_code.unwrap_or(-1))
            } else {
                output
            };
            ActionResult::err(detail)
        }
    }

    fn classify_shared_connect(
        res: Result<AppServerClient, AppServerError>,
    ) -> Result<Option<AppServerClient>, String> {
        match res {
            Ok(client) => Ok(Some(client)),
            Err(err) if err.is_connection_refused || err.is_not_found => Ok(None),
            Err(err) => Err(format!(
                "无法连接共享 Codex 服务（已中止 CLI 降级）：{}",
                normalize_text(&err.to_string())
            )),
        }
    }

    fn connect_shared_for_action(&self) -> Result<Option<AppServerClient>, String> {
        let socket_path = self.shared_socket_path();
        if let Some(sock_dir) = socket_path.parent() {
            match fs::symlink_metadata(sock_dir) {
                Ok(dmeta) if dmeta.file_type().is_symlink() || !dmeta.is_dir() => {
                    return Err(
                        "共享 Codex socket 目录异常（符号链接或非目录），已中止连接".to_string()
                    );
                }
                Ok(_) => {}
                Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
                Err(err) => {
                    return Err(format!("无法检查共享 Codex socket 目录：{err}"));
                }
            }
        }
        match fs::symlink_metadata(&socket_path) {
            Ok(lmeta) if lmeta.file_type().is_symlink() => {
                return Err("共享 Codex socket 是符号链接，已中止连接".to_string());
            }
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(format!("无法检查共享 Codex socket：{err}"));
            }
        }
        Self::classify_shared_connect(AppServerClient::connect_shared(&socket_path, self.timeout))
    }

    fn ensure_shared_thread_not_running(
        &self,
        client: &mut AppServerClient,
        session_id: &str,
        require_idle: bool,
        abort_msg: &str,
    ) -> Result<(), String> {
        let read_params = json!({
            "threadId": session_id,
            "includeTurns": false,
        });
        match client.request(
            "thread/read",
            read_params,
            Some(reprobe_timeout(self.timeout)),
        ) {
            Ok(result) => {
                let Some(thread) = result.get("thread") else {
                    return Err("复核未返回目标会话，已中止操作".into());
                };
                if thread.get("id").and_then(Value::as_str) != Some(session_id) {
                    return Err("复核返回的会话 ID 与目标不一致，已中止操作".into());
                }
                let status_val = thread.get("status");
                let live_status = status_name(status_val);
                if live_status == "active" || live_status.starts_with("active:") {
                    client.close(true);
                    return Err(abort_msg.to_string());
                }
                if require_idle && live_status != "idle" {
                    return Err("会话状态已变为未知，请刷新后重新确认删除".into());
                }
                Ok(())
            }
            Err(err) if err.is_method_not_found() && !require_idle => Ok(()),
            Err(err) => {
                client.close(false);
                Err(normalize_text(&err.to_string()))
            }
        }
    }
}

impl Provider for CodexProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Codex
    }

    fn label(&self) -> &'static str {
        ProviderKind::Codex.label()
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            can_archive: true,
            can_delete_official: true,
            can_delete_local: false,
            can_resume: true,
            can_purge_project: false,
        }
    }

    fn root_dir(&self) -> PathBuf {
        self.root.clone()
    }

    fn discover_sessions(
        &self,
        directory: Option<&Path>,
        progress: &dyn Fn(String),
    ) -> DiscoveryResult {
        let canon_dir = directory.map(canonical_directory);
        let dir_ref = canon_dir.as_deref();
        let mut errors: Vec<String> = Vec::new();

        // Tier 1: Shared Unix socket WebSocket app-server.
        progress("正在连接已有的 Codex 服务".to_string());
        let socket_path = self.shared_socket_path();
        match AppServerClient::connect_shared(&socket_path, self.timeout) {
            Ok(mut client) => match self.query_app_server(&mut client, dir_ref, true, progress) {
                Ok(sessions) => {
                    client.close(true);
                    return DiscoveryResult {
                        unreadable_root: None,
                        sessions,
                        fallback_note: None,
                    };
                }
                Err(err) => {
                    client.close(false);
                    errors.push(err.to_string());
                }
            },
            Err(err) => errors.push(err.to_string()),
        }

        // Tier 2: Temporary stdio `codex app-server`.
        if let Some(ref bin) = self.bin {
            progress("共享连接不可用，正在启动独立 Codex 服务".to_string());
            match AppServerClient::connect_stdio(bin, &self.root, self.timeout) {
                Ok(mut client) => {
                    match self.query_app_server(&mut client, dir_ref, false, progress) {
                        Ok(sessions) => {
                            client.close(true);
                            return DiscoveryResult {
                                unreadable_root: None,
                                sessions,
                                fallback_note: None,
                            };
                        }
                        Err(err) => {
                            client.close(false);
                            errors.push(err.to_string());
                        }
                    }
                }
                Err(err) => errors.push(err.to_string()),
            }
        } else {
            errors.push("codex executable was not found".to_string());
        }

        // Tier 3: Local JSONL compatibility fallback.
        let sessions = self.discover_sessions_local(dir_ref, progress);
        DiscoveryResult {
            unreadable_root: None,
            sessions,
            fallback_note: Some(errors.join("; ")),
        }
    }

    fn delete_session(&self, session: &Session, _allow_local_delete: bool) -> ActionResult {
        if !is_safe_session_id(&session.session_id) {
            return ActionResult::err("会话 ID 包含非法字符，拒绝删除");
        }
        if session.runtime_state == SessionRuntimeState::Running {
            return ActionResult::err("会话正在运行，默认禁止删除");
        }

        let mut client = match self.connect_shared_for_action() {
            Ok(Some(client)) => client,
            Ok(None) if session.runtime_state == SessionRuntimeState::Idle => {
                return ActionResult::err("共享服务已断开，无法确认仍为空闲，请刷新后重新确认删除");
            }
            Ok(None) => {
                // Socket absent or stale (ConnectionRefused) BEFORE sending `thread/delete`; safe to fall back.
                return self.run_codex_action(&["delete", "--force", &session.session_id]);
            }
            Err(msg) => return ActionResult::err(msg),
        };

        // Pre-delete live status check on the shared socket before sending `thread/delete`.
        if let Err(msg) = self.ensure_shared_thread_not_running(
            &mut client,
            &session.session_id,
            session.runtime_state == SessionRuntimeState::Idle,
            "会话正在运行，已中止删除",
        ) {
            return ActionResult::err(msg);
        }

        // Once connected and initialized, send `thread/delete` and NEVER retry via another
        // server or CLI path (even on timeout or rejection).
        let params = json!({ "threadId": session.session_id });
        match client.request("thread/delete", params, None) {
            Ok(_) => {
                client.close(true);
                ActionResult::ok("")
            }
            Err(err) => {
                client.close(false);
                ActionResult::err(normalize_text(&err.to_string()))
            }
        }
    }

    fn toggle_archive(&self, session: &Session) -> ActionResult {
        if !is_safe_session_id(&session.session_id) {
            return ActionResult::err("会话 ID 包含非法字符，拒绝归档");
        }
        if session.runtime_state == SessionRuntimeState::Running {
            return ActionResult::err("会话正在运行，默认禁止归档");
        }
        match self.connect_shared_for_action() {
            Ok(Some(mut client)) => {
                if let Err(msg) = self.ensure_shared_thread_not_running(
                    &mut client,
                    &session.session_id,
                    false,
                    "会话正在运行，已中止归档",
                ) {
                    return ActionResult::err(msg);
                }
                client.close(true);
            }
            Ok(None) => {}
            Err(msg) => return ActionResult::err(msg),
        }
        let action = if session.state == "archived" {
            "unarchive"
        } else {
            "archive"
        };
        self.run_codex_action(&[action, &session.session_id])
    }

    fn resume_command(&self, session: &Session) -> Result<Vec<String>, String> {
        if !is_safe_session_id(&session.session_id) {
            return Err("会话 ID 包含非法字符，拒绝恢复".to_string());
        }
        let Some(ref bin) = self.bin else {
            return Err("找不到 codex 命令".to_string());
        };
        Ok(vec![
            bin.to_string_lossy().into_owned(),
            "resume".to_string(),
            session.session_id.clone(),
        ])
    }

    fn resume_env(&self) -> Vec<(String, PathBuf)> {
        vec![("CODEX_HOME".to_string(), self.root.clone())]
    }

    fn session_preview(&self, session: &Session, max_messages: usize) -> Vec<PreviewMessage> {
        if max_messages == 0 || !is_safe_session_id(&session.session_id) {
            return Vec::new();
        }
        let Some(ref path) = session.path else {
            return Vec::new();
        };
        let Ok(lines) = read_bounded_preview_lines(path) else {
            return Vec::new();
        };
        collect_preview_messages(lines, max_messages, parse_codex_preview_line)
    }

    fn list_data_entries(&self, directory: &Path) -> std::io::Result<Vec<DataEntry>> {
        let mut entries = Vec::new();
        let mut seen: HashSet<(u64, u64)> = HashSet::new();

        for child in fs::read_dir(directory)? {
            let Ok(child) = child else {
                continue;
            };
            let path = child.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            let kind: &'static str = if meta.file_type().is_symlink() {
                "链接"
            } else if meta.is_dir() {
                "目录"
            } else {
                "文件"
            };
            let (description, impact, basis, action) = describe_data_entry(&self.root, &path, kind);
            let (size_bytes, complete) = data_size(&path, &mut seen);
            let updated = meta
                .modified()
                .map(DateTime::<Utc>::from)
                .unwrap_or_else(|_| DateTime::<Utc>::from_timestamp(0, 0).unwrap());

            entries.push(DataEntry {
                source: ProviderKind::Codex,
                path,
                kind,
                size_bytes,
                updated,
                description,
                impact,
                basis,
                action: if complete {
                    action
                } else {
                    "只读".to_string()
                },
                complete,
                purge_target: None,
            });
        }

        Ok(entries)
    }

    fn data_advice(&self, entries: &[DataEntry]) -> Vec<String> {
        let by_name: HashMap<String, &DataEntry> = entries
            .iter()
            .filter_map(|entry| {
                entry
                    .path
                    .file_name()
                    .map(|n| (n.to_string_lossy().into_owned(), entry))
            })
            .collect();

        let sessions: u64 = ["sessions", "archived_sessions"]
            .iter()
            .filter_map(|&name| by_name.get(name))
            .map(|entry| entry.size_bytes)
            .sum();
        let cache = by_name.get("cache").map(|e| e.size_bytes).unwrap_or(0);
        let plugins = by_name.get("plugins").map(|e| e.size_bytes).unwrap_or(0);
        let temporary = by_name.get(".tmp").map(|e| e.size_bytes).unwrap_or(0);

        let free_values: Vec<Option<u64>> = entries
            .iter()
            .filter(|entry| {
                entry.kind == "文件"
                    && entry
                        .path
                        .file_name()
                        .is_some_and(|n| n.to_string_lossy().ends_with(".sqlite"))
            })
            .map(|entry| sqlite_free_bytes(&entry.path))
            .collect();

        let free_label = if !free_values.is_empty() && free_values.iter().all(Option::is_some) {
            let total_free: u64 = free_values.iter().flatten().copied().sum();
            format!("约 {}", human_size(Some(total_free)))
        } else {
            "未能完整估算".to_string()
        };

        vec![
            format!(
                "会话 {}：进入 sessions/ 按 2 找大文件；用 Codex 删除，归档不省空间。",
                human_size(Some(sessions))
            ),
            format!("数据库空闲页 {free_label}：有压缩潜力；当前只读，不直接删除数据库或 WAL。"),
            format!(
                "插件 {}、.tmp {}：用 Codex 卸载不用的插件；.tmp 可能正在使用。",
                human_size(Some(plugins)),
                human_size(Some(temporary))
            ),
            format!(
                "缓存 {}：未验证各子目录的清理契约，先查看用途。",
                human_size(Some(cache))
            ),
        ]
    }

    fn purge_project(
        &self,
        _project_dir: &Path,
        _target_path: &str,
        _dry_run: bool,
    ) -> ActionResult {
        ActionResult::err("Codex 不支持按项目清理")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn noop_progress(_msg: String) {}

    #[test]
    fn test_codex_jsonl_fallback_discovers_renames_and_skips_injected_and_bad_lines() {
        let root_dir = TempDir::new().unwrap();
        let proj_a = TempDir::new().unwrap();
        let proj_b = TempDir::new().unwrap();
        let proj_a_str = proj_a.path().to_string_lossy().into_owned();
        let proj_b_str = proj_b.path().to_string_lossy().into_owned();

        // Write session_index.jsonl with a rename override and a bad line.
        fs::write(
            root_dir.path().join("session_index.jsonl"),
            concat!(
                "{not valid json\n",
                "{\"id\":\"sess-1\",\"thread_name\":\"  Renamed   Title  \"}\n",
            ),
        )
        .unwrap();

        // Active session with injected context, side conversation boundary, and malformed line.
        let active_dir = root_dir.path().join("sessions/2026/12/06");
        fs::create_dir_all(&active_dir).unwrap();
        let sess1_path = active_dir.join("rollout-sess-1.jsonl");
        let sess1_lines = [
            "broken json line{{{".to_string(),
            json!({
                "timestamp": "2026-12-06T01:00:00Z",
                "type": "session_meta",
                "payload": {
                    "id": "sess-1",
                    "cwd": proj_a_str,
                    "timestamp": "2026-12-06T01:00:00Z"
                }
            })
            .to_string(),
            json!({
                "timestamp": "2026-12-06T01:01:00Z",
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "# AGENTS.md instructions here"}]
                }
            })
            .to_string(),
            json!({
                "timestamp": "2026-12-06T01:02:00Z",
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "Original user prompt"}]
                }
            })
            .to_string(),
        ];
        fs::write(&sess1_path, sess1_lines.join("\n") + "\n").unwrap();

        // Archived session testing all injected prefixes + Side conversation boundary skipping.
        let archived_dir = root_dir.path().join("archived_sessions");
        fs::create_dir_all(&archived_dir).unwrap();
        let sess2_path = archived_dir.join("rollout-sess-2.jsonl");
        let sess2_lines = [
            json!({
                "timestamp": "2026-12-06T02:00:00Z",
                "type": "session_meta",
                "payload": {
                    "id": "sess-2",
                    "cwd": proj_b_str,
                    "timestamp": "2026-12-06T02:00:00Z"
                }
            })
            .to_string(),
            json!({
                "timestamp": "2026-12-06T02:01:00Z",
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "<environment_context>foo</environment_context>"}]
                }
            })
            .to_string(),
            json!({
                "timestamp": "2026-12-06T02:02:00Z",
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "Prefix text Side conversation boundary. suffix"}]
                }
            })
            .to_string(),
            json!({
                "timestamp": "2026-12-06T02:03:00Z",
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "  Real   archived   prompt  "}]
                }
            })
            .to_string(),
        ];
        fs::write(&sess2_path, sess2_lines.join("\n") + "\n").unwrap();

        // Provider with no codex binary -> falls back to local JSONL.
        let provider =
            CodexProvider::with_config(root_dir.path().to_path_buf(), None, Duration::from_secs(5));
        let all = provider.discover_sessions(None, &noop_progress);
        assert!(all.fallback_note.is_some());
        assert_eq!(all.sessions.len(), 2);

        // Sorted descending by updated: sess-2 (02:03) before sess-1 (01:02).
        assert_eq!(all.sessions[0].session_id, "sess-2");
        assert_eq!(all.sessions[0].state, "archived");
        assert_eq!(all.sessions[0].title, "Real archived prompt");
        assert_eq!(all.sessions[0].source, ProviderKind::Codex);

        assert_eq!(all.sessions[1].session_id, "sess-1");
        assert_eq!(all.sessions[1].state, "active");
        assert_eq!(all.sessions[1].title, "Renamed Title");

        // Exact directory filtering.
        let filtered = provider.discover_sessions(Some(proj_a.path()), &noop_progress);
        assert_eq!(filtered.sessions.len(), 1);
        assert_eq!(filtered.sessions[0].session_id, "sess-1");

        // Missing root returns empty list without panicking.
        let missing_provider = CodexProvider::with_config(
            root_dir.path().join("does-not-exist"),
            None,
            Duration::from_secs(5),
        );
        let empty = missing_provider.discover_sessions(None, &noop_progress);
        assert!(empty.sessions.is_empty());
        assert!(empty.fallback_note.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn test_codex_stdio_app_server_paginates_and_drains_large_stderr() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let fake_session_file = dir.path().join("s1.jsonl");
        fs::write(&fake_session_file, "hello world").unwrap();
        let fake_session_path = fake_session_file.to_string_lossy().into_owned();

        let script_path = dir.path().join("fake-codex.py");
        let script = format!(
            r#"#!/usr/bin/env python3
import json, sys

# Emit >120KB to stderr to verify the stderr drainer prevents pipe deadlock.
for i in range(1500):
    sys.stderr.write(f"stderr log line {{i:04d}} " + ("x" * 70) + "\n")
sys.stderr.flush()

for raw in sys.stdin:
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        sys.stdout.write(json.dumps({{"id": req_id, "result": {{"ok": True}}}}) + "\n")
        sys.stdout.flush()
    elif method == "initialized":
        continue
    elif method == "thread/list":
        params = msg.get("params", {{}})
        archived = params.get("archived", False)
        cursor = params.get("cursor")
        if archived:
            result = {{"data": [], "nextCursor": None}}
        elif cursor is None:
            result = {{
                "data": [{{
                    "id": "stdio-1",
                    "cwd": "/repo/one",
                    "updatedAt": 1733440000,
                    "path": {fake_session_path:?},
                    "name": "Page One Thread",
                    "status": {{"type": "active", "activeFlags": ["waitingOnApproval"]}},
                }}],
                "nextCursor": "page-2",
            }}
        else:
            result = {{
                "data": [{{
                    "id": "stdio-2",
                    "cwd": "/repo/two",
                    "updatedAt": 1733440100,
                    "path": None,
                    "preview": "Page Two Preview",
                    "status": {{"type": "idle"}},
                }}],
                "nextCursor": None,
            }}
        sys.stdout.write(json.dumps({{"id": req_id, "result": result}}) + "\n")
        sys.stdout.flush()
"#
        );
        fs::write(&script_path, script).unwrap();
        let mut perms = fs::metadata(&script_path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script_path, perms).unwrap();

        let provider = CodexProvider::with_config(
            dir.path().to_path_buf(),
            Some(script_path),
            Duration::from_secs(10),
        );

        let result = provider.discover_sessions(None, &noop_progress);
        assert!(
            result.fallback_note.is_none(),
            "expected stdio app-server success, got fallback: {:?}",
            result.fallback_note
        );
        assert_eq!(result.sessions.len(), 2);

        // Sorted descending by updatedAt: stdio-2 then stdio-1.
        assert_eq!(result.sessions[0].session_id, "stdio-2");
        assert_eq!(result.sessions[0].status, "idle");
        assert_eq!(result.sessions[0].title, "Page Two Preview");
        assert_eq!(result.sessions[0].size_bytes, None);
        assert!(result.sessions[0].size_error.is_some());

        assert_eq!(result.sessions[1].session_id, "stdio-1");
        assert_eq!(result.sessions[1].status, "active:waitingOnApproval");
        assert_eq!(result.sessions[1].title, "Page One Thread");
        assert_eq!(result.sessions[1].size_bytes, Some(11));
    }

    #[cfg(unix)]
    #[test]
    fn test_codex_shared_websocket_lists_and_deletes_without_retry() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;

        // Use /tmp with a short prefix so macOS AF_UNIX SUN_LEN (104 bytes) is never exceeded.
        let root = tempfile::Builder::new()
            .prefix("c")
            .tempdir_in("/tmp")
            .unwrap();
        let sock_dir = root.path().join("app-server-control");
        fs::create_dir_all(&sock_dir).unwrap();
        let sock_path = sock_dir.join("app-server-control.sock");

        // Sentinel CLI script: if delete_session ever falls back to CLI after server rejection,
        // this script creates `cli_called.txt` so the test catches the bug.
        let sentinel_file = root.path().join("cli_called.txt");
        let fake_cli = root.path().join("fake-codex.sh");
        fs::write(
            &fake_cli,
            format!(
                "#!/bin/sh\necho \"$@\" > \"{}\"\nexit 0\n",
                sentinel_file.display()
            ),
        )
        .unwrap();
        let mut perms = fs::metadata(&fake_cli).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_cli, perms).unwrap();

        let listener = UnixListener::bind(&sock_path).unwrap();
        let server_thread = thread::spawn(move || {
            // Handle 4 connections:
            // 1) discover_sessions -> thread/list (active + archived)
            // 2) delete_session("ws-ok") -> thread/read (idle) -> thread/delete returns ok
            // 3) delete_session("ws-reject") -> thread/read (idle) -> thread/delete returns JSON-RPC error
            // 4) delete_session("ws-timeout") -> thread/read (idle) -> thread/delete delays past timeout
            for _ in 0..4 {
                let (stream, _) = listener.accept().unwrap();
                let mut ws = tungstenite::accept(stream).unwrap();
                while let Ok(msg) = ws.read() {
                    let Message::Text(text) = msg else {
                        if matches!(msg, Message::Close(_)) {
                            break;
                        }
                        continue;
                    };
                    let req: Value = serde_json::from_str(&text).unwrap();
                    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                    let id = req.get("id").cloned();

                    let resp = match method {
                        "initialize" => Some(json!({"id": id, "result": {"ok": true}})),
                        "initialized" => None,
                        "thread/list" => {
                            let archived = req
                                .get("params")
                                .and_then(|p| p.get("archived"))
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            let data = if archived {
                                json!([])
                            } else {
                                json!([{
                                    "id": "ws-ok",
                                    "cwd": "/repo/ws",
                                    "updatedAt": 1733450000,
                                    "path": null,
                                    "name": "Shared WS Thread",
                                    "status": {"type": "idle"}
                                }])
                            };
                            Some(json!({"id": id, "result": {"data": data, "nextCursor": null}}))
                        }
                        "thread/read" => {
                            let params = req.get("params").and_then(Value::as_object).unwrap();
                            assert_eq!(
                                params.get("includeTurns").and_then(Value::as_bool),
                                Some(false),
                                "thread/read must pass includeTurns: false"
                            );
                            let thread_id =
                                params.get("threadId").and_then(Value::as_str).unwrap_or("");
                            Some(json!({
                                "id": id,
                                "result": {
                                    "thread": {
                                        "id": thread_id,
                                        "status": {"type": "idle"}
                                    }
                                }
                            }))
                        }
                        "thread/delete" => {
                            let thread_id = req
                                .get("params")
                                .and_then(|p| p.get("threadId"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if thread_id == "ws-ok" {
                                Some(json!({"id": id, "result": {}}))
                            } else if thread_id == "ws-timeout" {
                                thread::sleep(Duration::from_millis(600));
                                None
                            } else {
                                Some(json!({
                                    "id": id,
                                    "error": {"code": -32000, "message": "cannot delete active thread"}
                                }))
                            }
                        }
                        _ => Some(json!({"id": id, "error": {"message": "unknown method"}})),
                    };

                    if let Some(reply) = resp {
                        let _ = ws.send(Message::Text(reply.to_string().into()));
                    }
                }
            }
        });

        let provider = CodexProvider::with_config(
            root.path().to_path_buf(),
            Some(fake_cli.clone()),
            Duration::from_secs(5),
        );

        // 1. Listing via shared WebSocket.
        let disc = provider.discover_sessions(None, &noop_progress);
        assert!(disc.fallback_note.is_none());
        assert_eq!(disc.sessions.len(), 1);
        assert_eq!(disc.sessions[0].session_id, "ws-ok");
        assert_eq!(disc.sessions[0].status, "idle");
        assert_eq!(disc.sessions[0].runtime_state, SessionRuntimeState::Idle);

        // 2. Delete via shared WebSocket (succeeds via thread/read -> thread/delete).
        let ok_res = provider.delete_session(&disc.sessions[0], false);
        assert!(ok_res.ok, "expected shared delete ok, got: {:?}", ok_res);
        assert!(!sentinel_file.exists());

        // 3. Delete rejected by server -> MUST NOT fall back to CLI `codex delete`.
        let mut rejected_session = disc.sessions[0].clone();
        rejected_session.session_id = "ws-reject".to_string();
        let err_res = provider.delete_session(&rejected_session, false);
        assert!(!err_res.ok);
        assert!(
            err_res.detail.contains("cannot delete active thread"),
            "unexpected error detail: {}",
            err_res.detail
        );
        assert!(
            !sentinel_file.exists(),
            "CLI fallback must NOT be invoked after thread/delete was sent"
        );

        // 4. Timeout after thread/delete -> MUST NOT fall back to CLI `codex delete`.
        let fast_timeout_provider = CodexProvider::with_config(
            root.path().to_path_buf(),
            Some(fake_cli),
            Duration::from_millis(250),
        );
        let mut timeout_session = disc.sessions[0].clone();
        timeout_session.session_id = "ws-timeout".to_string();
        let timeout_res = fast_timeout_provider.delete_session(&timeout_session, false);
        assert!(!timeout_res.ok);
        assert!(
            !sentinel_file.exists(),
            "CLI fallback must NOT be invoked after thread/delete timed out"
        );

        server_thread.join().unwrap();
    }

    #[test]
    fn test_codex_data_view_classifies_entries_and_sqlite_advice() {
        let root = TempDir::new().unwrap();
        fs::create_dir_all(root.path().join("sessions")).unwrap();
        fs::create_dir_all(root.path().join("cache/codex_app_directory")).unwrap();

        // Write a valid 100-byte SQLite header with page_size=4096 and freelist_count=4 (16.0K).
        let mut sqlite_header = [0u8; 100];
        sqlite_header[0..16].copy_from_slice(b"SQLite format 3\0");
        sqlite_header[16..18].copy_from_slice(&4096u16.to_be_bytes());
        sqlite_header[36..40].copy_from_slice(&4u32.to_be_bytes());
        fs::write(root.path().join("thread_history_1.sqlite"), sqlite_header).unwrap();

        let provider =
            CodexProvider::with_config(root.path().to_path_buf(), None, Duration::from_secs(5));

        let root_entries = provider.list_data_entries(root.path()).unwrap();
        let by_name: HashMap<String, &DataEntry> = root_entries
            .iter()
            .map(|e| {
                (
                    e.path.file_name().unwrap().to_string_lossy().into_owned(),
                    e,
                )
            })
            .collect();

        assert_eq!(by_name["sessions"].action, "会话");
        assert_eq!(by_name["sessions"].source, ProviderKind::Codex);
        assert_eq!(by_name["thread_history_1.sqlite"].action, "只读");
        assert!(
            by_name["thread_history_1.sqlite"]
                .description
                .contains("会话分页历史库")
        );

        let cache_entries = provider
            .list_data_entries(&root.path().join("cache"))
            .unwrap();
        assert_eq!(cache_entries.len(), 1);
        assert_eq!(cache_entries[0].action, "核查");
        assert!(cache_entries[0].description.contains("Codex 应用目录缓存"));

        let advice = provider.data_advice(&root_entries);
        assert_eq!(advice.len(), 4);
        assert!(
            advice[1].contains("约 16.0K"),
            "expected SQLite freelist advice '约 16.0K', got: {}",
            advice[1]
        );
    }

    #[test]
    fn test_codex_conservative_runtime_state_mapping() {
        // 1) Shared app-server mapping
        #[cfg(unix)]
        {
            use std::os::unix::net::UnixListener;

            let root = tempfile::Builder::new()
                .prefix("cs")
                .tempdir_in("/tmp")
                .unwrap();
            let sock_dir = root.path().join("app-server-control");
            fs::create_dir_all(&sock_dir).unwrap();
            let sock_path = sock_dir.join("app-server-control.sock");
            let listener = UnixListener::bind(&sock_path).unwrap();

            let server = thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                let mut ws = tungstenite::accept(stream).unwrap();
                while let Ok(msg) = ws.read() {
                    let Message::Text(text) = msg else {
                        if matches!(msg, Message::Close(_)) {
                            break;
                        }
                        continue;
                    };
                    let req: Value = serde_json::from_str(&text).unwrap();
                    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                    let id = req.get("id").cloned();
                    let resp = match method {
                        "initialize" => Some(json!({"id": id, "result": {"ok": true}})),
                        "initialized" => None,
                        "thread/list" => {
                            let archived = req
                                .get("params")
                                .and_then(|p| p.get("archived"))
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            let data = if archived {
                                json!([
                                    {
                                        "id": "s-archived",
                                        "cwd": "/repo/a",
                                        "updatedAt": 1733450001,
                                        "path": null,
                                        "name": "Archived",
                                        "status": {"type": "notLoaded"}
                                    }
                                ])
                            } else {
                                json!([
                                    {
                                        "id": "s-active",
                                        "cwd": "/repo/a",
                                        "updatedAt": 1733450006,
                                        "path": null,
                                        "name": "Active",
                                        "status": {"type": "active"}
                                    },
                                    {
                                        "id": "s-approval",
                                        "cwd": "/repo/a",
                                        "updatedAt": 1733450005,
                                        "path": null,
                                        "name": "Approval",
                                        "status": {"type": "active", "activeFlags": ["waitingOnApproval"]}
                                    },
                                    {
                                        "id": "s-idle",
                                        "cwd": "/repo/a",
                                        "updatedAt": 1733450004,
                                        "path": null,
                                        "name": "Idle",
                                        "status": {"type": "idle"}
                                    },
                                    {
                                        "id": "s-not-loaded",
                                        "cwd": "/repo/a",
                                        "updatedAt": 1733450003,
                                        "path": null,
                                        "name": "NotLoaded",
                                        "status": {"type": "notLoaded"}
                                    },
                                    {
                                        "id": "s-sys-err",
                                        "cwd": "/repo/a",
                                        "updatedAt": 1733450002,
                                        "path": null,
                                        "name": "SysErr",
                                        "status": {"type": "systemError"}
                                    },
                                    {
                                        "id": "--bad-ws",
                                        "cwd": "/repo/a",
                                        "updatedAt": 1733450000,
                                        "path": null,
                                        "name": "Unsafe",
                                        "status": {"type": "idle"}
                                    }
                                ])
                            };
                            Some(json!({"id": id, "result": {"data": data, "nextCursor": null}}))
                        }
                        _ => None,
                    };
                    if let Some(reply) = resp {
                        let _ = ws.send(Message::Text(reply.to_string().into()));
                    }
                }
            });

            let provider =
                CodexProvider::with_config(root.path().to_path_buf(), None, Duration::from_secs(5));
            let disc = provider.discover_sessions(None, &noop_progress);
            assert!(disc.fallback_note.is_none());
            let by_id: HashMap<&str, &Session> = disc
                .sessions
                .iter()
                .map(|s| (s.session_id.as_str(), s))
                .collect();
            assert!(!by_id.contains_key("--bad-ws"));
            assert_eq!(
                by_id["s-active"].runtime_state,
                SessionRuntimeState::Running
            );
            assert_eq!(
                by_id["s-approval"].runtime_state,
                SessionRuntimeState::Running
            );
            assert_eq!(by_id["s-idle"].runtime_state, SessionRuntimeState::Idle);
            assert_eq!(
                by_id["s-not-loaded"].runtime_state,
                SessionRuntimeState::Unknown
            );
            assert_eq!(
                by_id["s-sys-err"].runtime_state,
                SessionRuntimeState::Unknown
            );
            assert_eq!(
                by_id["s-archived"].runtime_state,
                SessionRuntimeState::Archived
            );
            for s in &disc.sessions {
                assert!(s.can_resume);
                assert!(s.has_official_delete);
                assert!(!s.has_local_delete);
            }
            server.join().unwrap();
        }

        // 2) Temporary stdio app-server mapping (idle -> Unknown)
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let dir = TempDir::new().unwrap();
            let script_path = dir.path().join("fake-codex-stdio.py");
            fs::write(
                &script_path,
                r#"#!/usr/bin/env python3
import json, sys

for raw in sys.stdin:
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        sys.stdout.write(json.dumps({"id": req_id, "result": {"ok": True}}) + "\n")
        sys.stdout.flush()
    elif method == "initialized":
        continue
    elif method == "thread/list":
        archived = msg.get("params", {}).get("archived", False)
        if archived:
            data = [{
                "id": "t-archived",
                "cwd": "/repo/b",
                "updatedAt": 1733450101,
                "path": None,
                "name": "Archived",
                "status": {"type": "idle"},
            }]
        else:
            data = [
                {
                    "id": "t-active",
                    "cwd": "/repo/b",
                    "updatedAt": 1733450105,
                    "path": None,
                    "name": "Active",
                    "status": {"type": "active"},
                },
                {
                    "id": "t-idle",
                    "cwd": "/repo/b",
                    "updatedAt": 1733450104,
                    "path": None,
                    "name": "Idle",
                    "status": {"type": "idle"},
                },
                {
                    "id": "t-not-loaded",
                    "cwd": "/repo/b",
                    "updatedAt": 1733450103,
                    "path": None,
                    "name": "NotLoaded",
                    "status": {"type": "notLoaded"},
                },
                {
                    "id": "t-sys-err",
                    "cwd": "/repo/b",
                    "updatedAt": 1733450102,
                    "path": None,
                    "name": "SysErr",
                    "status": {"type": "systemError"},
                },
            ]
        sys.stdout.write(json.dumps({"id": req_id, "result": {"data": data, "nextCursor": None}}) + "\n")
        sys.stdout.flush()
"#,
            )
            .unwrap();
            let mut perms = fs::metadata(&script_path).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&script_path, perms).unwrap();

            let provider = CodexProvider::with_config(
                dir.path().to_path_buf(),
                Some(script_path),
                Duration::from_secs(5),
            );
            let disc = provider.discover_sessions(None, &noop_progress);
            assert!(disc.fallback_note.is_none());
            let by_id: HashMap<&str, &Session> = disc
                .sessions
                .iter()
                .map(|s| (s.session_id.as_str(), s))
                .collect();
            assert_eq!(
                by_id["t-active"].runtime_state,
                SessionRuntimeState::Running
            );
            assert_eq!(by_id["t-idle"].runtime_state, SessionRuntimeState::Unknown);
            assert_eq!(
                by_id["t-not-loaded"].runtime_state,
                SessionRuntimeState::Unknown
            );
            assert_eq!(
                by_id["t-sys-err"].runtime_state,
                SessionRuntimeState::Unknown
            );
            assert_eq!(
                by_id["t-archived"].runtime_state,
                SessionRuntimeState::Archived
            );
        }

        // 3) Local JSONL fallback: active -> Unknown, archived -> Archived, rejects unsafe IDs,
        //    and skips > 512 KiB lines without OOM.
        let local_root = TempDir::new().unwrap();
        let active_dir = local_root.path().join("sessions/2026/12/14");
        let archived_dir = local_root.path().join("archived_sessions");
        fs::create_dir_all(&active_dir).unwrap();
        fs::create_dir_all(&archived_dir).unwrap();

        let huge_line = format!(
            "{{\"timestamp\":\"2026-12-14T01:01:00Z\",\"type\":\"response_item\",\"payload\":{{\"type\":\"tool_output\",\"data\":\"{}\"}}}}",
            "a".repeat(600 * 1024)
        );
        let active_jsonl = [
            json!({
                "timestamp": "2026-12-14T01:00:00Z",
                "type": "session_meta",
                "payload": {"id": "local-active", "cwd": "/repo/c", "timestamp": "2026-12-14T01:00:00Z"}
            })
            .to_string(),
            huge_line,
            json!({
                "timestamp": "2026-12-14T01:02:00Z",
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "Prompt after huge line"}]
                }
            })
            .to_string(),
        ];
        fs::write(active_dir.join("ok.jsonl"), active_jsonl.join("\n") + "\n").unwrap();

        for (fname, bad_id) in [("bad1.jsonl", "--bad"), ("bad2.jsonl", "../escape")] {
            let content = json!({
                "timestamp": "2026-12-14T01:00:00Z",
                "type": "session_meta",
                "payload": {"id": bad_id, "cwd": "/repo/c", "timestamp": "2026-12-14T01:00:00Z"}
            })
            .to_string();
            fs::write(active_dir.join(fname), content + "\n").unwrap();
        }

        fs::write(
            archived_dir.join("arch.jsonl"),
            json!({
                "timestamp": "2026-12-14T02:00:00Z",
                "type": "session_meta",
                "payload": {"id": "local-archived", "cwd": "/repo/c", "timestamp": "2026-12-14T02:00:00Z"}
            })
            .to_string()
                + "\n",
        )
        .unwrap();

        let local_provider = CodexProvider::with_config(
            local_root.path().to_path_buf(),
            None,
            Duration::from_secs(5),
        );
        let local_disc = local_provider.discover_sessions(None, &noop_progress);
        assert!(local_disc.fallback_note.is_some());
        assert_eq!(local_disc.sessions.len(), 2);
        let local_map: HashMap<&str, &Session> = local_disc
            .sessions
            .iter()
            .map(|s| (s.session_id.as_str(), s))
            .collect();
        assert!(!local_map.contains_key("--bad"));
        assert!(!local_map.contains_key("../escape"));
        assert_eq!(
            local_map["local-active"].runtime_state,
            SessionRuntimeState::Unknown
        );
        assert_eq!(local_map["local-active"].title, "Prompt after huge line");
        assert_eq!(
            local_map["local-archived"].runtime_state,
            SessionRuntimeState::Archived
        );
        assert!(local_map["local-active"].can_resume);
        assert!(local_map["local-active"].has_official_delete);
        assert!(!local_map["local-active"].has_local_delete);
    }

    #[cfg(unix)]
    #[test]
    fn test_codex_delete_blocks_running_and_toctou_thread_read() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::{AtomicBool, Ordering};

        let root = tempfile::Builder::new()
            .prefix("cd")
            .tempdir_in("/tmp")
            .unwrap();
        let sock_dir = root.path().join("app-server-control");
        fs::create_dir_all(&sock_dir).unwrap();
        let sock_path = sock_dir.join("app-server-control.sock");

        let sentinel_file = root.path().join("cli_called.txt");
        let fake_cli = root.path().join("fake-codex.sh");
        fs::write(
            &fake_cli,
            format!(
                "#!/bin/sh\necho \"$@\" > \"{}\"\nexit 0\n",
                sentinel_file.display()
            ),
        )
        .unwrap();
        let mut perms = fs::metadata(&fake_cli).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_cli, perms).unwrap();

        let active_abort_sent_delete = Arc::new(AtomicBool::new(false));
        let active_abort_flag = Arc::clone(&active_abort_sent_delete);

        let listener = UnixListener::bind(&sock_path).unwrap();
        let server = thread::spawn(move || {
            // Active, two old-server replies, then idle -> unknown and already unknown.
            for conn_idx in 0..6 {
                let (stream, _) = listener.accept().unwrap();
                let mut ws = tungstenite::accept(stream).unwrap();
                while let Ok(msg) = ws.read() {
                    let Message::Text(text) = msg else {
                        if matches!(msg, Message::Close(_)) {
                            break;
                        }
                        continue;
                    };
                    let req: Value = serde_json::from_str(&text).unwrap();
                    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                    let id = req.get("id").cloned();

                    let resp = match method {
                        "initialize" => Some(json!({"id": id, "result": {"ok": true}})),
                        "initialized" => None,
                        "thread/read" => match conn_idx {
                            0 => Some(json!({
                                "id": id,
                                "result": {"thread": {"id": "sess-now-active", "status": {"type": "active"}}}
                            })),
                            5 => Some(json!({
                                "id": id, "result": {"thread": {"id": "other", "status": {"type":"idle"}}}
                            })),
                            3 | 4 => Some(json!({
                                "id": id, "result": {"thread": {"id": "sess-live", "status": {"type":"notLoaded"}}}
                            })),
                            1 => Some(json!({
                                "id": id,
                                "error": {"code": -32601, "message": "not implemented"}
                            })),
                            _ => Some(json!({
                                "id": id,
                                "error": {"message": "Method not found"}
                            })),
                        },
                        "thread/delete" => {
                            if matches!(conn_idx, 0 | 3 | 5) {
                                active_abort_flag.store(true, Ordering::SeqCst);
                            }
                            Some(json!({"id": id, "result": {}}))
                        }
                        _ => Some(json!({"id": id, "error": {"message": "unexpected"}})),
                    };

                    if let Some(reply) = resp {
                        let _ = ws.send(Message::Text(reply.to_string().into()));
                    }
                }
            }
        });

        let provider = CodexProvider::with_config(
            root.path().to_path_buf(),
            Some(fake_cli),
            Duration::from_secs(5),
        );

        let make_sess = |id: &str, runtime_state: SessionRuntimeState| Session {
            dsh: None,
            source: ProviderKind::Codex,
            updated: DateTime::<Utc>::from_timestamp(1733450000, 0).unwrap(),
            state: "active".to_string(),
            status: "idle".to_string(),
            runtime_state,
            can_resume: true,
            has_official_delete: true,
            has_local_delete: false,
            is_current_dir: false,
            session_id: id.to_string(),
            size_bytes: None,
            size_error: None,
            title: "t".to_string(),
            cwd: "/repo".to_string(),
            path: None,
        };

        // 1) Running session rejected immediately without socket or CLI call.
        let running = make_sess("sess-running", SessionRuntimeState::Running);
        assert!(!provider.delete_session(&running, false).ok);
        assert!(!provider.toggle_archive(&running).ok);
        assert!(!sentinel_file.exists());

        // 2) Unsafe session IDs rejected immediately across all actions.
        for bad_id in ["--bad", "../escape"] {
            let bad = make_sess(bad_id, SessionRuntimeState::Idle);
            assert!(!provider.delete_session(&bad, false).ok);
            assert!(!provider.toggle_archive(&bad).ok);
            assert!(provider.resume_command(&bad).is_err());
            assert!(provider.session_preview(&bad, 6).is_empty());
        }
        assert!(!sentinel_file.exists());

        // 3) Conn 0: thread/read reports active -> abort BEFORE thread/delete.
        let toctou_active = make_sess("sess-now-active", SessionRuntimeState::Idle);
        let aborted = provider.delete_session(&toctou_active, false);
        assert!(!aborted.ok);
        assert!(!active_abort_sent_delete.load(Ordering::SeqCst));
        assert!(!sentinel_file.exists());

        // 4) Conn 1: thread/read returns -32601 -> proceeds to thread/delete.
        let old_server_1 = make_sess("sess-old-1", SessionRuntimeState::Unknown);
        let ok_1 = provider.delete_session(&old_server_1, false);
        assert!(
            ok_1.ok,
            "expected -32601 fallback to thread/delete: {ok_1:?}"
        );

        // 5) Conn 2: thread/read returns "Method not found" -> proceeds to thread/delete.
        let old_server_2 = make_sess("sess-old-2", SessionRuntimeState::Unknown);
        let ok_2 = provider.delete_session(&old_server_2, false);
        assert!(
            ok_2.ok,
            "expected method-not-found fallback to thread/delete: {ok_2:?}"
        );
        let idle = make_sess("sess-live", SessionRuntimeState::Idle);
        let result = provider.delete_session(&idle, false);
        assert!(!result.ok && result.detail.contains("未知"));
        assert!(!active_abort_sent_delete.load(Ordering::SeqCst));
        let unknown = make_sess("sess-live", SessionRuntimeState::Unknown);
        assert!(provider.delete_session(&unknown, false).ok);
        assert!(!provider.delete_session(&idle, false).ok);
        assert!(!active_abort_sent_delete.load(Ordering::SeqCst));
        assert!(!sentinel_file.exists());

        server.join().unwrap();
    }

    #[test]
    fn test_codex_session_preview_bounded_and_filters_injected() {
        use crate::models::PreviewMessage;

        let dir = TempDir::new().unwrap();
        let make_msg = |role: &str, content_type: &str, text: &str| -> String {
            json!({
                "timestamp": "2026-12-14T01:00:00Z",
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": role,
                    "content": [{"type": content_type, "text": text}]
                }
            })
            .to_string()
        };

        // 1) Large (> 700 KiB) JSONL with injected prefix, first user prompt, oversized 300 KiB line,
        //    and recent user/assistant turns.
        let large_path = dir.path().join("large.jsonl");
        let mut lines = Vec::new();
        lines.push(
            json!({
                "timestamp": "2026-12-14T01:00:00Z",
                "type": "session_meta",
                "payload": {"id": "prev-large", "cwd": "/repo/p"}
            })
            .to_string(),
        );
        lines.push(make_msg(
            "user",
            "input_text",
            "# AGENTS.md injected instructions",
        ));
        lines.push(make_msg(
            "user",
            "input_text",
            "<environment_context>pwd</environment_context>",
        ));
        lines.push(make_msg("user", "input_text", "First real user prompt"));
        // Pad past 256 KiB head window using middle turns + filler events
        let filler = json!({
            "timestamp": "2026-12-14T01:00:01Z",
            "type": "response_item",
            "payload": {"type": "reasoning", "summary": "x".repeat(4000)}
        })
        .to_string();
        for _ in 0..115 {
            lines.push(filler.clone());
        }
        // Oversized 300 KiB line in the tail region (> 256 KiB preview line cap)
        lines.push(
            json!({
                "timestamp": "2026-12-14T01:00:02Z",
                "type": "response_item",
                "payload": {"type": "function_call_output", "output": "z".repeat(300 * 1024)}
            })
            .to_string(),
        );
        lines.push(make_msg("user", "input_text", "Recent U1"));
        lines.push(make_msg("assistant", "output_text", "Recent A1"));
        lines.push(make_msg("user", "input_text", "Recent U2"));
        lines.push(make_msg("assistant", "output_text", "Recent A2"));
        lines.push(make_msg("user", "input_text", "Recent U3"));
        lines.push(make_msg("assistant", "output_text", "Recent A3"));
        let large_content = lines.join("\n") + "\n";
        assert!(large_content.len() > 700 * 1024);
        fs::write(&large_path, large_content).unwrap();

        let provider =
            CodexProvider::with_config(dir.path().to_path_buf(), None, Duration::from_secs(5));
        let large_session = Session {
            dsh: None,
            source: ProviderKind::Codex,
            updated: DateTime::<Utc>::from_timestamp(1733450000, 0).unwrap(),
            state: "active".to_string(),
            status: "idle".to_string(),
            runtime_state: SessionRuntimeState::Idle,
            can_resume: true,
            has_official_delete: true,
            has_local_delete: false,
            is_current_dir: false,
            session_id: "prev-large".to_string(),
            size_bytes: None,
            size_error: None,
            title: "Preview Test".to_string(),
            cwd: "/repo/p".to_string(),
            path: Some(large_path),
        };

        let preview = provider.session_preview(&large_session, 6);
        assert_eq!(
            preview,
            vec![
                PreviewMessage {
                    role: "用户".to_string(),
                    text: "First real user prompt".to_string(),
                },
                PreviewMessage {
                    role: "助手".to_string(),
                    text: "Recent A1".to_string(),
                },
                PreviewMessage {
                    role: "用户".to_string(),
                    text: "Recent U2".to_string(),
                },
                PreviewMessage {
                    role: "助手".to_string(),
                    text: "Recent A2".to_string(),
                },
                PreviewMessage {
                    role: "用户".to_string(),
                    text: "Recent U3".to_string(),
                },
                PreviewMessage {
                    role: "助手".to_string(),
                    text: "Recent A3".to_string(),
                },
            ]
        );

        // 2) Small file (<= 512 KiB): first user prompt must not be duplicated.
        let small_path = dir.path().join("small.jsonl");
        let small_lines = [
            make_msg("user", "input_text", "Only user prompt"),
            make_msg("assistant", "output_text", "Only assistant reply"),
        ];
        fs::write(&small_path, small_lines.join("\n") + "\n").unwrap();
        let mut small_session = large_session.clone();
        small_session.session_id = "prev-small".to_string();
        small_session.path = Some(small_path);
        assert_eq!(
            provider.session_preview(&small_session, 6),
            vec![
                PreviewMessage {
                    role: "用户".to_string(),
                    text: "Only user prompt".to_string(),
                },
                PreviewMessage {
                    role: "助手".to_string(),
                    text: "Only assistant reply".to_string(),
                },
            ]
        );

        // 3) Overlapping file (~600 KiB) where first user sits inside both head (0..256K)
        //    and tail (file_len-512K..file_len): must not duplicate first user prompt.
        let overlap_path = dir.path().join("overlap.jsonl");
        let mut ov_lines = Vec::new();
        for _ in 0..40 {
            ov_lines.push(filler.clone()); // ~160 KiB before first user
        }
        ov_lines.push(make_msg("user", "input_text", "Overlap first user"));
        for _ in 0..110 {
            ov_lines.push(filler.clone()); // ~440 KiB after first user -> total ~600 KiB
        }
        ov_lines.push(make_msg("assistant", "output_text", "Overlap final reply"));
        let ov_content = ov_lines.join("\n") + "\n";
        assert!(ov_content.len() > 512 * 1024 && ov_content.len() < 700 * 1024);
        fs::write(&overlap_path, ov_content).unwrap();

        let mut ov_session = large_session;
        ov_session.session_id = "prev-overlap".to_string();
        ov_session.path = Some(overlap_path);
        assert_eq!(
            provider.session_preview(&ov_session, 6),
            vec![
                PreviewMessage {
                    role: "用户".to_string(),
                    text: "Overlap first user".to_string(),
                },
                PreviewMessage {
                    role: "助手".to_string(),
                    text: "Overlap final reply".to_string(),
                },
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_codex_busy_socket_fails_closed_stale_falls_back_and_archive_guards() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;

        let root = tempfile::Builder::new()
            .prefix("cb")
            .tempdir_in("/tmp")
            .unwrap();
        let sock_dir = root.path().join("app-server-control");
        fs::create_dir_all(&sock_dir).unwrap();
        let sock_path = sock_dir.join("app-server-control.sock");

        let cli_log = root.path().join("cli_calls.log");
        let fake_cli = root.path().join("fake-codex.sh");
        fs::write(
            &fake_cli,
            format!(
                "#!/bin/sh\nprintf '%s|%s\\n' \"${{CODEX_HOME:-unset}}\" \"$*\" >> \"{}\"\nexit 0\n",
                cli_log.display()
            ),
        )
        .unwrap();
        let mut perms = fs::metadata(&fake_cli).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_cli, perms).unwrap();

        // 1) Busy shared socket (accepts connection, stalls handshake) -> BOTH delete & archive MUST fail closed!
        let listener = UnixListener::bind(&sock_path).unwrap();
        let busy_server = thread::spawn(move || {
            for _ in 0..2 {
                let (stream, _) = listener.accept().unwrap();
                thread::sleep(Duration::from_millis(450));
                drop(stream);
            }
        });

        let fast_provider = CodexProvider::with_config(
            root.path().to_path_buf(),
            Some(fake_cli.clone()),
            Duration::from_millis(180),
        );
        let sess = Session {
            dsh: None,
            source: ProviderKind::Codex,
            updated: DateTime::<Utc>::from_timestamp(1733450000, 0).unwrap(),
            state: "active".to_string(),
            status: "idle".to_string(),
            runtime_state: SessionRuntimeState::Idle,
            can_resume: true,
            has_official_delete: true,
            has_local_delete: false,
            is_current_dir: false,
            session_id: "sess-busy".to_string(),
            size_bytes: None,
            size_error: None,
            title: "t".to_string(),
            cwd: "/repo".to_string(),
            path: None,
        };
        let busy_del = fast_provider.delete_session(&sess, false);
        assert!(!busy_del.ok);
        let busy_arch = fast_provider.toggle_archive(&sess);
        assert!(!busy_arch.ok);
        assert!(
            !cli_log.exists(),
            "CLI fallback must NOT be invoked when shared socket exists and handshake fails/times out"
        );
        busy_server.join().unwrap();

        // 2) Live shared socket reporting `active` on `thread/read` blocks `toggle_archive`,
        //    while `idle` allows `toggle_archive` and passes `CODEX_HOME`.
        let _ = fs::remove_file(&sock_path);
        let listener2 = UnixListener::bind(&sock_path).unwrap();
        let archive_guard_server = thread::spawn(move || {
            for conn_idx in 0..2 {
                let (stream, _) = listener2.accept().unwrap();
                let mut ws = tungstenite::accept(stream).unwrap();
                while let Ok(msg) = ws.read() {
                    let Message::Text(text) = msg else {
                        if matches!(msg, Message::Close(_)) {
                            break;
                        }
                        continue;
                    };
                    let req: Value = serde_json::from_str(&text).unwrap();
                    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                    let id = req.get("id").cloned();
                    let resp = match method {
                        "initialize" => Some(json!({"id": id, "result": {"ok": true}})),
                        "initialized" => None,
                        "thread/read" => {
                            let st = if conn_idx == 0 {
                                json!({"type": "active"})
                            } else {
                                json!({"type": "idle"})
                            };
                            Some(
                                json!({"id": id, "result": {"thread": {"id": "sess-busy", "status": st}}}),
                            )
                        }
                        _ => None,
                    };
                    if let Some(reply) = resp {
                        let _ = ws.send(Message::Text(reply.to_string().into()));
                    }
                }
            }
        });

        let provider = CodexProvider::with_config(
            root.path().to_path_buf(),
            Some(fake_cli),
            Duration::from_secs(5),
        );
        assert!(!provider.toggle_archive(&sess).ok);
        assert!(
            !cli_log.exists(),
            "archive must abort when thread/read reports active"
        );

        assert!(provider.toggle_archive(&sess).ok);
        archive_guard_server.join().unwrap();
        let calls_after_live = fs::read_to_string(&cli_log).unwrap();
        assert_eq!(
            calls_after_live.trim(),
            format!("{}|archive sess-busy", root.path().display())
        );

        // 3) Stale socket file (`ConnectionRefused` after listener dropped) safely falls back to CLI with `CODEX_HOME`.
        assert!(!provider.delete_session(&sess, false).ok);
        assert!(!fs::read_to_string(&cli_log).unwrap().contains("delete"));
        let unknown = Session {
            runtime_state: SessionRuntimeState::Unknown,
            ..sess.clone()
        };
        let stale_del = provider.delete_session(&unknown, false);
        assert!(stale_del.ok, "stale socket should fall back: {stale_del:?}");
        let calls_after_stale = fs::read_to_string(&cli_log).unwrap();
        assert!(
            calls_after_stale.contains(&format!(
                "{}|delete --force sess-busy",
                root.path().display()
            )),
            "calls={calls_after_stale}"
        );
        assert_eq!(
            provider.resume_env(),
            vec![("CODEX_HOME".to_string(), root.path().to_path_buf())]
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_codex_cursor_cycle_page_cap_canonical_dir_filter_and_codex_home() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let proj = dir.path().join("proj");
        fs::create_dir_all(&proj).unwrap();
        let proj_str = proj.to_string_lossy().into_owned();

        // Create a symlink alias to `proj` to test canonical client-side directory filtering.
        let alias = dir.path().join("proj-link");
        std::os::unix::fs::symlink(&proj, &alias).unwrap();
        let alias_str = alias.to_string_lossy().into_owned();

        // 1) Cursor cycle + CODEX_HOME propagation + grandchild pipe non-hang on `codex app-server`.
        let env_record = dir.path().join("app_server_env.txt");
        let mode_file = dir.path().join("mode");
        let script_path = dir.path().join("fake-codex-app.py");
        fs::write(
            &script_path,
            format!(
                r#"#!/usr/bin/env python3
import json, os, subprocess, sys

mode = open({mode:?}).read().strip()
with open({env_record:?}, "w") as f:
    f.write(os.environ.get("CODEX_HOME", "unset"))

# Spawn detached grandchild holding stdout/stderr open on exit when mode == "pipe_leak"
if mode == "pipe_leak":
    subprocess.Popen(["sleep", "5"], stdout=sys.stdout, stderr=sys.stderr)

for raw in sys.stdin:
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        sys.stdout.write(json.dumps({{"id": req_id, "result": {{"ok": True}}}}) + "\n")
        sys.stdout.flush()
    elif method == "initialized":
        continue
    elif method == "thread/list":
        params = msg.get("params", {{}})
        archived = params.get("archived", False)
        cursor = params.get("cursor")
        if mode == "cycle":
            # Repeating cursor "loop-1" must terminate with AppServerError
            res = {{"data": [], "nextCursor": "loop-1"}}
        elif mode == "cap":
            n = 0 if cursor is None else int(cursor) + 1
            res = {{"data": [], "nextCursor": str(n)}}
        else:
            if archived:
                res = {{"data": [], "nextCursor": None}}
            else:
                res = {{
                    "data": [
                        {{
                            "id": "match-symlink",
                            "cwd": {alias_str:?},
                            "updatedAt": 1733450000,
                            "path": None,
                            "name": "Match",
                            "status": {{"type": "idle"}}
                        }},
                        {{
                            "id": "rel-dot",
                            "cwd": ".",
                            "updatedAt": 1733450001,
                            "path": None,
                            "name": "Relative Dot",
                            "status": {{"type": "idle"}}
                        }},
                        {{
                            "id": "ctrl-cwd",
                            "cwd": "/tmp/a\t\x1b[31mb",
                            "updatedAt": 1733450002,
                            "path": None,
                            "name": "Ctrl",
                            "status": {{"type": "idle"}}
                        }}
                    ],
                    "nextCursor": None
                }}
        sys.stdout.write(json.dumps({{"id": req_id, "result": res}}) + "\n")
        sys.stdout.flush()
"#,
                mode = mode_file,
                env_record = env_record,
                alias_str = alias_str,
            ),
        )
        .unwrap();
        let mut perms = fs::metadata(&script_path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script_path, perms).unwrap();

        let provider = CodexProvider::with_config(
            dir.path().to_path_buf(),
            Some(script_path.clone()),
            Duration::from_secs(5),
        );

        // Verify canonical directory filtering & CODEX_HOME & pipe_leak non-hang on close
        fs::write(&mode_file, "pipe_leak").unwrap();
        let start = Instant::now();
        let disc = provider.discover_sessions(Some(Path::new(&proj_str)), &noop_progress);
        let elapsed = start.elapsed();
        assert!(
            disc.fallback_note.is_none(),
            "fallback={:?}",
            disc.fallback_note
        );
        assert!(
            elapsed < Duration::from_millis(1500),
            "AppServerClient::close must not hang on grandchild pipes (elapsed={elapsed:?})"
        );
        assert_eq!(disc.sessions.len(), 1);
        assert_eq!(disc.sessions[0].session_id, "match-symlink");
        assert_eq!(
            fs::read_to_string(&env_record).unwrap(),
            dir.path().to_string_lossy()
        );

        // Verify cwd sanitization at ingestion on unfiltered discovery
        let all = provider.discover_sessions(None, &noop_progress);
        let ctrl_sess = all
            .sessions
            .iter()
            .find(|s| s.session_id == "ctrl-cwd")
            .unwrap();
        assert!(!ctrl_sess.cwd.contains('\t'));
        assert!(!ctrl_sess.cwd.contains('\x1b'));

        // Verify cursor cycle aborts quickly with error in fallback_note
        fs::write(&mode_file, "cycle").unwrap();
        let cycle_disc = provider.discover_sessions(None, &noop_progress);
        let cycle_note = cycle_disc.fallback_note.unwrap_or_default();
        assert!(
            cycle_note.contains("repeated pagination cursor"),
            "expected cursor cycle error, got: {cycle_note}"
        );

        // Verify >500 page cap aborts with error in fallback_note
        fs::write(&mode_file, "cap").unwrap();
        let cap_disc = provider.discover_sessions(None, &noop_progress);
        let cap_note = cap_disc.fallback_note.unwrap_or_default();
        assert!(
            cap_note.contains("exceeded max page limit"),
            "expected page limit error, got: {cap_note}"
        );

        // 2) Symlinked `sessions/` and `archived_sessions/` are skipped in local fallback.
        let local_root = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        fs::write(
            outside.path().join("s.jsonl"),
            format!(
                "{}\n",
                json!({
                    "timestamp": "2026-12-14T01:00:00Z",
                    "type": "session_meta",
                    "payload": {"id": "outside-sess", "cwd": proj_str}
                })
            ),
        )
        .unwrap();
        std::os::unix::fs::symlink(outside.path(), local_root.path().join("sessions")).unwrap();
        std::os::unix::fs::symlink(outside.path(), local_root.path().join("archived_sessions"))
            .unwrap();
        let local_provider = CodexProvider::with_config(
            local_root.path().to_path_buf(),
            None,
            Duration::from_secs(5),
        );
        let local_disc = local_provider.discover_sessions(None, &noop_progress);
        assert!(local_disc.sessions.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn test_codex_action_sanitization_symlinked_socket_and_not_found_race() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;

        // 1) run_codex_action strips ANSI CSI/OSC and collapses newlines/control chars.
        let dir = TempDir::new().unwrap();
        let mode_file = dir.path().join("mode.txt");
        let fake_codex = dir.path().join("fake-codex.sh");
        fs::write(
            &fake_codex,
            format!(
                r#"#!/bin/sh
mode=$(cat "{mode_file}" 2>/dev/null || echo "")
if [ "$mode" = "ok_stdout" ]; then
    printf "\033[32m\033[0m" >&2
    printf "\033[32marchived\033[0m\nnext\tline\033]0;evil\007\n"
    exit 0
fi
printf "\033[31merror\nline\033[0m\t\033]0;osc\007detail\n" >&2
exit 1
"#,
                mode_file = mode_file.display()
            ),
        )
        .unwrap();
        let mut perms = fs::metadata(&fake_codex).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_codex, perms).unwrap();

        let provider = CodexProvider::with_config(
            dir.path().to_path_buf(),
            Some(fake_codex.clone()),
            Duration::from_secs(5),
        );
        fs::write(&mode_file, "ok_stdout").unwrap();
        let ok_res = provider.run_codex_action(&["archive", "id-1"]);
        assert!(ok_res.ok);
        assert_eq!(ok_res.detail, "archived next line");

        fs::write(&mode_file, "err_stderr").unwrap();
        let err_res = provider.run_codex_action(&["delete", "--force", "id-1"]);
        assert!(!err_res.ok);
        assert_eq!(err_res.detail, "error line detail");

        // 2) Symlinked shared socket fails closed (Err) without touching target or CLI fallback.
        let outside = tempfile::Builder::new()
            .prefix("cx-sym")
            .tempdir_in("/tmp")
            .unwrap();
        let real_sock = outside.path().join("real.sock");
        let _listener = UnixListener::bind(&real_sock).unwrap();

        let sock_root = tempfile::Builder::new()
            .prefix("cx-root")
            .tempdir_in("/tmp")
            .unwrap();
        let sock_dir = sock_root.path().join("app-server-control");
        fs::create_dir_all(&sock_dir).unwrap();
        let sock_path = sock_dir.join("app-server-control.sock");
        std::os::unix::fs::symlink(&real_sock, &sock_path).unwrap();

        let sym_provider = CodexProvider::with_config(
            sock_root.path().to_path_buf(),
            Some(fake_codex.clone()),
            Duration::from_secs(5),
        );
        let sym_err = match sym_provider.connect_shared_for_action() {
            Ok(_) => panic!("symlinked socket must fail closed"),
            Err(err) => err,
        };
        assert!(sym_err.contains("符号链接"), "err={sym_err}");

        let sess = Session {
            dsh: None,
            source: ProviderKind::Codex,
            updated: DateTime::<Utc>::from_timestamp(1733450000, 0).unwrap(),
            state: "active".to_string(),
            status: "idle".to_string(),
            runtime_state: SessionRuntimeState::Idle,
            can_resume: true,
            has_official_delete: true,
            has_local_delete: false,
            is_current_dir: false,
            session_id: "sess-sym".to_string(),
            size_bytes: None,
            size_error: None,
            title: "t".to_string(),
            cwd: "/repo".to_string(),
            path: None,
        };
        assert!(!sym_provider.delete_session(&sess, false).ok);
        assert!(!sym_provider.toggle_archive(&sess).ok);

        // Symlinked `app-server-control/` directory also fails closed.
        let sock_root2 = tempfile::Builder::new()
            .prefix("cx-dirsym")
            .tempdir_in("/tmp")
            .unwrap();
        std::os::unix::fs::symlink(outside.path(), sock_root2.path().join("app-server-control"))
            .unwrap();
        let dir_sym_provider = CodexProvider::with_config(
            sock_root2.path().to_path_buf(),
            Some(fake_codex),
            Duration::from_secs(5),
        );
        assert!(dir_sym_provider.connect_shared_for_action().is_err());

        // 3) UnixStream::connect ErrorKind::NotFound maps to is_not_found and Ok(None) (race fallback).
        let missing_sock = outside.path().join("vanished.sock");
        let err = match AppServerClient::connect_shared(&missing_sock, Duration::from_secs(1)) {
            Ok(_) => panic!("missing socket should error"),
            Err(err) => err,
        };
        assert!(err.is_not_found, "expected is_not_found=true, got {err:?}");
        assert!(matches!(
            CodexProvider::classify_shared_connect(Err(err)),
            Ok(None)
        ));
    }
}
