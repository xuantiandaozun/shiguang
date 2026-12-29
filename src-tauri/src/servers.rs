//! Local SQLite connections and plaintext credentials, plus isolated SSH/SFTP tasks.
include!("server_terminal.inc.rs");
include!("server_sftp.inc.rs");
use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use ssh2::{ExtendedData, OpenFlags, OpenType, RenameFlags, Session, Sftp};
use std::{
    collections::HashMap,
    io::{Read, Seek, SeekFrom, Write},
    net::{Shutdown, TcpStream, ToSocketAddrs},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU32, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

const SSH_KEEPALIVE_INTERVAL_SECS: u32 = 15;
const TCP_KEEPALIVE_TIME: Duration = Duration::from_secs(15);
const TCP_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5);
const HANDSHAKE_TIMEOUT_SECS: u64 = 15;
const LONG_OP_TIMEOUT_SECS: u64 = 120;
const SFTP_RESUME_MAX_ATTEMPTS: usize = 3;
const LIBSSH2_ERROR_EAGAIN: i32 = -37;
use tauri::{Emitter, Manager};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Server {
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub group: String,
    pub tags: Vec<String>,
    pub note: String,
    pub auth: String,
    pub private_key: String,
    pub fingerprint: Option<String>,
    pub allow_host_key_changes: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<i64>,
}
impl Server {
    // First use pins the key under the config lock, before sending credentials.
    fn accepts_host_key(&self, fp: &str) -> bool {
        !fp.is_empty() && self.fingerprint.as_deref().is_none_or(|pin| {
            pin == fp || self.allow_host_key_changes
        })
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub struct RemoteTask {
    pub id: String,
    pub server_id: String,
    pub server_name: String,
    pub kind: String,
    pub status: String,
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub log_path: String,
}
struct TaskEntry {
    info: RemoteTask,
    cancel: CancellationToken,
    socket: Option<TcpStream>,
    notify_session: Option<i64>,
    awaiting: Arc<AtomicU32>,
}

struct RemoteAwaitGuard(Arc<AtomicU32>);

impl Drop for RemoteAwaitGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}
enum TerminalInput {
    Data(Vec<u8>),
    Resize(u32, u32),
    Close,
}
struct TerminalEntry {
    generation: u64,
    sender: std::sync::mpsc::Sender<TerminalInput>,
    output: Vec<u8>,
    status: String,
    error: Option<String>,
    completion: String,
}
pub struct ServerHub {
    terminals: Mutex<HashMap<String, TerminalEntry>>,
    terminal_generation: AtomicU64,
    config: Mutex<()>,
    db: Mutex<Connection>,
    tasks: Mutex<HashMap<String, TaskEntry>>,
    dir: PathBuf,
}

fn required<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow!("缺少参数 {key}"))
}
fn normalize_tags(raw: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    for item in raw {
        let tag: String = item.trim().trim_start_matches('#').trim().chars().take(32).collect();
        if tag.is_empty() {
            continue;
        }
        if !out.iter().any(|existing: &String| existing.eq_ignore_ascii_case(&tag)) {
            out.push(tag);
            if out.len() >= 20 {
                break;
            }
        }
    }
    out
}

fn validate(s: &Server) -> Result<()> {
    if s.name.trim().is_empty()
        || s.host.trim().is_empty()
        || s.username.trim().is_empty()
        || s.port == 0
    {
        bail!("名称、主机、用户名和有效端口不能为空");
    }
    if s.host
        .contains(|c: char| c.is_whitespace() || c.is_control())
        || s.username.contains(|c: char| c.is_control())
    {
        bail!("主机或用户名包含无效字符");
    }
    if !["password", "key", "agent"].contains(&s.auth.as_str()) {
        bail!("认证方式必须为 password、key 或 agent");
    }
    if s.auth == "key" && !Path::new(&s.private_key).is_absolute() {
        bail!("私钥必须为本机绝对路径");
    }
    Ok(())
}
impl ServerHub {
    pub fn new(dir: &Path) -> Result<Self> {
        let conn = Connection::open(dir.join("servers.db"))?;
        conn.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE IF NOT EXISTS servers(id TEXT PRIMARY KEY, data TEXT NOT NULL); CREATE TABLE IF NOT EXISTS server_secrets(id TEXT PRIMARY KEY, secret TEXT NOT NULL); CREATE TABLE IF NOT EXISTS remote_tasks(id TEXT PRIMARY KEY, data TEXT NOT NULL);")?;
        conn.execute_batch("CREATE TABLE IF NOT EXISTS server_usage(server_id TEXT PRIMARY KEY, last_used INTEGER NOT NULL);")?;
        let mut tasks = HashMap::new();
        {
            let mut stmt =
                conn.prepare("SELECT data FROM remote_tasks ORDER BY rowid DESC LIMIT 200")?;
            for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
                let mut info: RemoteTask = serde_json::from_str(&row?)?;
                if info.status == "running" {
                    info.status = "unknown".into();
                    info.error = Some("拾光曾退出，远程执行状态未知，请核实后再操作".into());
                }
                tasks.insert(
                    info.id.clone(),
                    TaskEntry {
                        info,
                        cancel: CancellationToken::new(),
                        socket: None,
                        notify_session: None,
                        awaiting: Arc::new(AtomicU32::new(0)),
                    },
                );
            }
        }
        let dir = dir.join("remote-tasks");
        std::fs::create_dir_all(&dir)?;
        Ok(Self {
            terminals: Mutex::new(HashMap::new()),
            terminal_generation: AtomicU64::new(0),
            config: Mutex::new(()),
            db: Mutex::new(conn),
            tasks: Mutex::new(tasks),
            dir,
        })
    }
    fn secret(&self, id: &str) -> Result<String> {
        use rusqlite::OptionalExtension;
        Ok(self
            .db
            .lock()
            .unwrap()
            .query_row("SELECT secret FROM server_secrets WHERE id=?1", [id], |r| {
                r.get(0)
            })
            .optional()?
            .unwrap_or_default())
    }
    #[cfg(test)]
    fn set_secret(&self, id: &str, value: &str) -> Result<()> {
        self.db.lock().unwrap().execute(
            "INSERT OR REPLACE INTO server_secrets(id,secret) VALUES(?1,?2)",
            params![id, value],
        )?;
        Ok(())
    }
    fn list(&self) -> Result<Vec<Server>> {
        let db = self.db.lock().unwrap();
        let mut stmt = db.prepare("SELECT s.data, u.last_used FROM servers s LEFT JOIN server_usage u ON u.server_id=s.id ORDER BY COALESCE(u.last_used,0) DESC, s.rowid DESC")?;
        let mut result = Vec::new();
        for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?)))? {
            let (raw, last_used) = row?;
            let mut server: Server = serde_json::from_str(&raw)?;
            server.last_used_at = last_used;
            result.push(server);
        }
        Ok(result)
    }
    fn touch_usage(&self, id: &str) {
        if let Err(error) = self.db.lock().unwrap().execute(
            "INSERT INTO server_usage(server_id,last_used) VALUES(?1,?2) ON CONFLICT(server_id) DO UPDATE SET last_used=excluded.last_used",
            params![id, chrono::Utc::now().timestamp_millis()],
        ) {
            log::warn!("记录服务器使用时间失败: {error}");
        }
    }
    fn get(&self, id: &str) -> Result<Server> {
        let raw: String = self
            .db
            .lock()
            .unwrap()
            .query_row("SELECT data FROM servers WHERE id=?1", [id], |r| r.get(0))
            .context("服务器连接不存在")?;
        Ok(serde_json::from_str(&raw)?)
    }
    fn save(&self, server: &Server) -> Result<()> {
        let mut persisted = server.clone();
        persisted.last_used_at = None;
        self.db.lock().unwrap().execute(
            "INSERT OR REPLACE INTO servers(id,data) VALUES(?1,?2)",
            params![persisted.id, serde_json::to_string(&persisted)?],
        )?;
        Ok(())
    }
    fn save_with_secret(&self, server: &Server, secret: Option<&str>) -> Result<()> {
        let mut persisted = server.clone();
        persisted.last_used_at = None;
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO servers(id,data) VALUES(?1,?2)",
            params![persisted.id, serde_json::to_string(&persisted)?],
        )?;
        if let Some(value) = secret {
            tx.execute(
                "INSERT OR REPLACE INTO server_secrets(id,secret) VALUES(?1,?2)",
                params![persisted.id, value],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
    fn delete(&self, id: &str) -> Result<()> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        tx.execute("DELETE FROM server_secrets WHERE id=?1", [id])?;
        tx.execute("DELETE FROM server_usage WHERE server_id=?1", [id])?;
        tx.execute("DELETE FROM servers WHERE id=?1", [id])?;
        tx.commit()?;
        Ok(())
    }
    fn busy(&self, id: &str) -> bool {
        if self.terminals.lock().unwrap().get(id).is_some_and(|t| t.status == "connected" || t.status == "connecting") { return true; }
        self.tasks
            .lock()
            .unwrap()
            .values()
            .any(|t| t.info.server_id == id && t.info.status == "running")
    }
    fn update_task(&self, id: &str, f: impl FnOnce(&mut RemoteTask)) -> Result<()> {
        let mut tasks = self.tasks.lock().unwrap();
        let entry = tasks.get_mut(id).ok_or_else(|| anyhow!("任务不存在"))?;
        f(&mut entry.info);
        self.db.lock().unwrap().execute(
            "INSERT OR REPLACE INTO remote_tasks(id,data) VALUES(?1,?2)",
            params![id, serde_json::to_string(&entry.info)?],
        )?;
        Ok(())
    }
    pub fn list_running_tasks(&self) -> Vec<RemoteTask> {
        let mut out: Vec<RemoteTask> = self
            .tasks
            .lock()
            .unwrap()
            .values()
            .filter(|t| t.info.status == "running")
            .map(|t| t.info.clone())
            .collect();
        out.sort_by(|a, b| b.started_at.cmp(&a.started_at));
        out
    }

    pub fn cancel_task(&self, app: &tauri::AppHandle, id: &str) -> Result<()> {
        let mut changed = false;
        {
            let mut tasks = self.tasks.lock().unwrap();
            let t = tasks.get_mut(id).ok_or_else(|| anyhow!("任务不存在"))?;
            if t.info.status == "running" {
                t.cancel.cancel();
                if let Some(socket) = t.socket.take() {
                    let _ = socket.shutdown(Shutdown::Both);
                }
                t.info.status = "cancelled".into();
                if t.info.error.is_none() {
                    t.info.error = Some("已主动断开并取消任务；远程进程可能仍运行，请核实实际状态".into());
                }
                if t.info.finished_at.is_none() {
                    t.info.finished_at = Some(chrono::Utc::now().to_rfc3339());
                }
                self.db.lock().unwrap().execute(
                    "INSERT OR REPLACE INTO remote_tasks(id,data) VALUES(?1,?2)",
                    params![id, serde_json::to_string(&t.info)?],
                )?;
                changed = true;
            }
        }
        if changed {
            let _ = app.emit("remote-tasks-changed", ());
        }
        Ok(())
    }

    pub(crate) fn export_for_sync(&self) -> Result<Vec<(Server, String)>> {
        let list = self.list()?;
        let mut out = Vec::with_capacity(list.len());
        for s in list {
            let sec = self.secret(&s.id).unwrap_or_default();
            out.push((s, sec));
        }
        Ok(out)
    }

    pub(crate) fn export_one_for_sync(&self, id: &str) -> Result<(Server, String)> {
        let s = self.get(id)?;
        let sec = self.secret(id).unwrap_or_default();
        Ok((s, sec))
    }

    pub(crate) fn import_from_sync(&self, server: &Server, secret: Option<&str>) -> Result<()> {
        let _guard = self.config.lock().unwrap();
        let mut incoming = server.clone();
        // A desktop exception is local to this machine and endpoint.
        incoming.allow_host_key_changes = self.get(&server.id).is_ok_and(|local| {
            local.host == server.host && local.port == server.port && local.allow_host_key_changes
        });
        self.save_with_secret(&incoming, secret)
    }

    pub(crate) fn delete_from_sync(&self, id: &str) -> Result<()> {
        self.delete(id)
    }

    pub(crate) fn get_server_info(&self, id: &str) -> Result<Server> {
        self.get(id)
    }

    pub(crate) fn exec_blocking(&self, server_id: &str, command: &str) -> Result<(i32, String, String)> {
        self.with_deploy_session(server_id, |session| Self::session_exec(session, command))
    }

    /// 复用单条 SSH 会话执行部署全流程：对偶发 KEX 协商错误（Session(-8)）自动重试，并放大 SFTP 传输超时。
    pub(crate) fn with_deploy_session<T>(
        &self,
        server_id: &str,
        f: impl FnOnce(&Session) -> Result<T>,
    ) -> Result<T> {
        let server = self.get(server_id)?;
        let mut last_err = None;
        let mut connected = None;
        for attempt in 0..3 {
            match connect_with_socket(self, &server) {
                Ok((session, socket)) => {
                    // 部署阶段包含 8MB+ 二进制 SFTP 上传与 curl 下载，放宽至 120s
                    configure_long_operation_timeouts(&session, &socket);
                    connected = Some(session);
                    break;
                }
                Err(e) => {
                    let transient = is_transient_ssh_error(&e);
                    last_err = Some(e);
                    if transient && attempt < 2 {
                        std::thread::sleep(Duration::from_millis(600 * (attempt as u64 + 1)));
                        continue;
                    }
                    break;
                }
            }
        }
        let session = connected.ok_or_else(|| {
            last_err.unwrap_or_else(|| anyhow!("无法建立 SSH 会话"))
        })?;
        f(&session)
    }

    pub(crate) fn session_exec(session: &Session, command: &str) -> Result<(i32, String, String)> {
        let mut channel = session.channel_session()?;
        channel.exec(command)?;
        let mut stdout = String::new();
        let mut stderr = String::new();
        channel.read_to_string(&mut stdout)?;
        channel.stderr().read_to_string(&mut stderr)?;
        channel.wait_close()?;
        let code = channel.exit_status().unwrap_or(-1);
        Ok((code, stdout, stderr))
    }

    pub(crate) fn session_upload_bytes(
        session: &Session,
        remote_path: &str,
        bytes: &[u8],
    ) -> Result<()> {
        let sftp = session.sftp()?;
        let mut file = sftp.open_mode(
            Path::new(remote_path),
            OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE,
            0o755,
            ssh2::OpenType::File,
        )?;
        for chunk in bytes.chunks(64 * 1024) {
            if let Err(err) = file.write_all(chunk) {
                let err: anyhow::Error = err.into();
                if !is_sftp_protocol_error(&err) {
                    abort_broken_sftp_file(session, &mut file, true);
                }
                return Err(err);
            }
        }
        file.flush()?;
        file.close()?;
        Ok(())
    }

    fn task(&self, id: &str, offset: Option<u64>) -> Result<Value> {
        let info = self
            .tasks
            .lock()
            .unwrap()
            .get(id)
            .ok_or_else(|| anyhow!("任务不存在"))?
            .info
            .clone();
        let mut file = std::fs::File::open(&info.log_path)?;
        let len = file.metadata()?.len();
        let start = offset.unwrap_or(len.saturating_sub(16000)).min(len);
        file.seek(SeekFrom::Start(start))?;
        let mut bytes = vec![];
        file.take(32000).read_to_end(&mut bytes)?;
        Ok(
            json!({"task":info,"output":String::from_utf8_lossy(&bytes),"output_offset":start,"next_offset":start+bytes.len() as u64,"has_more":(start+bytes.len() as u64)<len}),
        )
    }
}

fn configure_tcp_socket(socket: &TcpStream) {
    if let Err(err) = socket.set_nodelay(true) {
        log::debug!("设置 TCP_NODELAY 失败: {err}");
    }
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(TCP_KEEPALIVE_TIME)
        .with_interval(TCP_KEEPALIVE_INTERVAL);
    if let Err(err) = socket2::SockRef::from(socket).set_tcp_keepalive(&keepalive) {
        log::warn!("开启 TCP Keepalive 失败: {err}");
    }
}

fn configure_long_operation_timeouts(session: &Session, socket: &TcpStream) {
    let timeout = Duration::from_secs(LONG_OP_TIMEOUT_SECS);
    let _ = socket.set_read_timeout(Some(timeout));
    let _ = socket.set_write_timeout(Some(timeout));
    session.set_timeout((LONG_OP_TIMEOUT_SECS * 1000) as u32);
}

fn is_ssh_eagain(err: &ssh2::Error) -> bool {
    err.code() == ssh2::ErrorCode::Session(LIBSSH2_ERROR_EAGAIN)
}

fn is_ssh_transport_error(err: &ssh2::Error) -> bool {
    matches!(
        err.code(),
        ssh2::ErrorCode::Session(-7 | -13 | -24 | -30 | -43)
    )
}

fn find_ssh2_error(err: &anyhow::Error) -> Option<&ssh2::Error> {
    for cause in err.chain() {
        if let Some(ssh_err) = cause.downcast_ref::<ssh2::Error>() {
            return Some(ssh_err);
        }
        if let Some(io_err) = cause.downcast_ref::<std::io::Error>() {
            if let Some(ssh_err) = io_err.get_ref().and_then(|e| e.downcast_ref::<ssh2::Error>()) {
                return Some(ssh_err);
            }
        }
    }
    None
}

fn is_transient_ssh_error(err: &anyhow::Error) -> bool {
    if let Some(ssh_err) = find_ssh2_error(err) {
        if is_ssh_transport_error(ssh_err)
            || is_ssh_eagain(ssh_err)
            || matches!(
                ssh_err.code(),
                ssh2::ErrorCode::Session(-8 | -9 | -12 | -14 | -31 | -40 | -42)
            )
        {
            return true;
        }
    }
    for cause in err.chain() {
        if let Some(io_err) = cause.downcast_ref::<std::io::Error>() {
            if matches!(
                io_err.kind(),
                std::io::ErrorKind::TimedOut
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::Interrupted
                    | std::io::ErrorKind::WouldBlock
            ) {
                return true;
            }
        }
    }
    let msg = format!("{err:#}").to_ascii_lowercase();
    [
        "session(-7)",
        "session(-8)",
        "session(-9)",
        "session(-13)",
        "session(-37)",
        "session(-43)",
        "exchange encryption keys",
        "timed out",
        "api timeout",
        "wouldblock",
        "transport read",
        "connection reset",
        "broken pipe",
        "unexpected eof",
    ]
    .iter()
    .any(|needle| msg.contains(needle))
}

fn is_sftp_protocol_error(err: &anyhow::Error) -> bool {
    find_ssh2_error(err).is_some_and(|e| matches!(e.code(), ssh2::ErrorCode::SFTP(_)))
}

fn shutdown_session_socket(session: &Session) {
    #[cfg(windows)]
    {
        use std::os::windows::io::{AsRawSocket, BorrowedSocket};
        let raw = session.as_raw_socket();
        // SAFETY: `session` owns the live TCP socket for the duration of this call.
        let borrowed = unsafe { BorrowedSocket::borrow_raw(raw) };
        let _ = socket2::SockRef::from(&borrowed).shutdown(Shutdown::Both);
    }
    #[cfg(unix)]
    {
        use std::os::unix::io::{AsRawFd, BorrowedFd};
        let raw = session.as_raw_fd();
        // SAFETY: `session` owns the live TCP socket for the duration of this call.
        let borrowed = unsafe { BorrowedFd::borrow_raw(raw) };
        let _ = socket2::SockRef::from(&borrowed).shutdown(Shutdown::Both);
    }
}

/// Work around a libssh2 1.11.1 heap over-read crash in `_libssh2_channel_write`:
/// if `libssh2_sftp_write`/`libssh2_sftp_read` fails (e.g. timeout or cancel) while
/// `channel->write_state == libssh2_NB_state_created`, `channel->write_bufwrite` still
/// holds the previous payload length (up to ~30 KiB). When `ssh2::File::drop` then calls
/// `libssh2_sftp_close_handle`, `_libssh2_channel_write` skips state init and passes the
/// ~17-byte `close_packet` with the stale 30 KiB length to `memcpy`, triggering `0xc0000005`.
///
/// Shutting down the socket and performing one non-blocking write/read on the same handle
/// makes `_libssh2_channel_write` reuse its valid in-flight `chunk->packet`, fail fast with
/// `LIBSSH2_ERROR_SOCKET_SEND`, and reset `channel->write_state = libssh2_NB_state_idle`.
fn abort_broken_sftp_file(session: &Session, file: &mut ssh2::File, is_write: bool) {
    shutdown_session_socket(session);
    session.set_keepalive(false, 0);
    session.set_timeout(1000);
    session.set_blocking(false);
    if is_write {
        let _ = file.write(&[]);
    } else {
        let _ = file.read(&mut []);
    }
}

fn sleep_with_cancel(duration: Duration, cancel: &CancellationToken) -> Result<()> {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        if cancel.is_cancelled() {
            bail!("已取消");
        }
        let step = (deadline - Instant::now()).min(Duration::from_millis(100));
        std::thread::sleep(step);
    }
    if cancel.is_cancelled() {
        bail!("已取消");
    }
    Ok(())
}

fn maybe_send_keepalive(session: &Session, next_keepalive: &mut Instant) -> Result<()> {
    let now = Instant::now();
    if now < *next_keepalive {
        return Ok(());
    }
    match session.keepalive_send() {
        Ok(seconds_to_next) => {
            let wait = if seconds_to_next == 0 {
                SSH_KEEPALIVE_INTERVAL_SECS
            } else {
                seconds_to_next
            };
            *next_keepalive = now + Duration::from_secs(wait as u64);
            Ok(())
        }
        Err(err) if is_ssh_eagain(&err) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn handshake(s: &Server) -> Result<(Session, TcpStream, String)> {
    let addresses: Vec<_> = (s.host.as_str(), s.port)
        .to_socket_addrs()?
        .take(8)
        .collect();
    let mut connected = None;
    for addr in addresses {
        if let Ok(socket) = TcpStream::connect_timeout(&addr, Duration::from_secs(10)) {
            connected = Some(socket);
            break;
        }
    }
    let socket = connected.ok_or_else(|| anyhow!("无法连接 {}:{}", s.host, s.port))?;
    configure_tcp_socket(&socket);
    let hs_timeout = Duration::from_secs(HANDSHAKE_TIMEOUT_SECS);
    socket.set_read_timeout(Some(hs_timeout))?;
    socket.set_write_timeout(Some(hs_timeout))?;
    let control = socket.try_clone()?;
    let mut session = Session::new()?;
    session.set_timeout((HANDSHAKE_TIMEOUT_SECS * 1000) as u32);
    session.set_tcp_stream(socket);
    session.handshake()?;
    // Keep libssh2 SSH-level keepalive disabled by default: in blocking mode (SFTP),
    // libssh2's `_libssh2_wait_socket()` uses `seconds_to_next` as the `select()` timeout
    // and returns LIBSSH2_ERROR_TIMEOUT when it expires, truncating our 120s api_timeout
    // to 1..15s; and `libssh2_keepalive_send()` on a full send buffer leaks a stack pointer
    // into `session->packet.odata` on EAGAIN. TCP keepalive is already enabled on the socket;
    // non-blocking `ssh_exec` and interactive terminal enable SSH keepalive locally.
    let (key, _) = session
        .host_key()
        .ok_or_else(|| anyhow!("服务器未返回主机密钥"))?;
    let fp = format!(
        "SHA256:{}",
        base64::engine::general_purpose::STANDARD_NO_PAD.encode(Sha256::digest(key))
    );
    Ok((session, control, fp))
}
// libssh2 opens filenames with narrow fopen on Windows. Read Unicode paths
// through Rust and pass the key to OpenSSL in memory.
fn authenticate_key(session: &Session, server: &Server, password: &str) -> Result<()> {
    use zeroize::Zeroizing;
    let mut key = Zeroizing::new(
        std::fs::read(&server.private_key).context("无法读取 SSH 私钥，请检查文件路径和访问权限")?,
    );
    if key.is_empty() || key.contains(&0) {
        bail!("SSH 私钥为空或不是文本格式，请选择私钥文件");
    }
    if !key.ends_with(b"\n") {
        key.push(b'\n');
    }
    let pem = std::str::from_utf8(&key).context("SSH 私钥不是有效的 UTF-8 文本")?;
    session
        .userauth_pubkey_memory(
            &server.username,
            None,
            pem.trim_start_matches('\u{feff}'),
            (!password.is_empty()).then_some(password),
        )
        .map_err(|err| anyhow!("SSH 密钥认证失败：{err}"))
}

fn authenticate(hub: &ServerHub, session: &Session, server: &Server, fp: &str) -> Result<()> {
    if !server.accepts_host_key(fp) {
        bail!("服务器指纹未信任或已变化：{fp}。请在拾光服务器页核对指纹后信任，尚未发送凭据。");
    }
    let password = {
        let _guard = hub.config.lock().unwrap();
        let mut current = hub.get(&server.id)?;
        // Concurrent first connects and reconnects can hold an unpinned snapshot.
        let mut snapshot = server.clone();
        if snapshot.fingerprint.is_none() {
            snapshot.fingerprint.clone_from(&current.fingerprint);
        }
        if serde_json::to_value(&current)? != serde_json::to_value(&snapshot)? {
            bail!("连接配置已变化，请重新操作");
        }
        if !current.accepts_host_key(fp) {
            bail!("服务器指纹已变化：{fp}，请重新测试连接，尚未发送凭据。");
        }
        if current.fingerprint.is_none() {
            current.fingerprint = Some(fp.to_owned());
            hub.save(&current)?;
        }
        hub.secret(&server.id)?
    };
    match server.auth.as_str() {
        "password" => session.userauth_password(&server.username, &password)?,
        "key" => authenticate_key(session, server, &password)?,
        "agent" => session.userauth_agent(&server.username)?,
        _ => bail!("无效认证方式"),
    }
    if !session.authenticated() {
        bail!("SSH 身份认证失败");
    }
    // Only successful authentication counts as use (terminal, SSH and SFTP).
    hub.touch_usage(&server.id);
    Ok(())
}
fn connect_with_socket(hub: &ServerHub, server: &Server) -> Result<(Session, TcpStream)> {
    let (session, socket, fp) = handshake(server)?;
    authenticate(hub, &session, server, &fp)?;
    Ok((session, socket))
}
fn connect(hub: &ServerHub, server: &Server) -> Result<Session> {
    let (session, _) = connect_with_socket(hub, server)?;
    Ok(session)
}

impl ServerHub {
    /// 供数据库管理等模块按 server_id 建立已认证的 SSH 会话（用于端口转发隧道）。
    pub fn connect_ssh_session(&self, server_id: &str) -> Result<Session> {
        let server = self.get_server_info(server_id)?;
        connect(self, &server)
    }
}
fn connect_for_task(
    hub: &ServerHub,
    id: &str,
    server: &Server,
    cancel: &CancellationToken,
) -> Result<(Session, TcpStream)> {
    let mut last_err = None;
    for attempt in 0..3 {
        if cancel.is_cancelled() {
            bail!("已取消");
        }
        match handshake(server) {
            Ok((session, socket, fp)) => {
                let control = socket.try_clone()?;
                {
                    let mut tasks = hub.tasks.lock().unwrap();
                    if let Some(entry) = tasks.get_mut(id) {
                        entry.socket = Some(control);
                    }
                }
                if cancel.is_cancelled() {
                    bail!("已取消");
                }
                match authenticate(hub, &session, server, &fp) {
                    Ok(()) => {
                        configure_long_operation_timeouts(&session, &socket);
                        return Ok((session, socket));
                    }
                    Err(e) => {
                        let transient = !cancel.is_cancelled() && is_transient_ssh_error(&e);
                        last_err = Some(e);
                        if transient && attempt < 2 {
                            sleep_with_cancel(Duration::from_millis(800 * (attempt as u64 + 1)), cancel)?;
                            continue;
                        }
                        break;
                    }
                }
            }
            Err(e) => {
                let transient = !cancel.is_cancelled() && is_transient_ssh_error(&e);
                last_err = Some(e);
                if transient && attempt < 2 {
                    sleep_with_cancel(Duration::from_millis(800 * (attempt as u64 + 1)), cancel)?;
                    continue;
                }
                break;
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("无法建立 SSH 会话")))
}
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

pub async fn dispatch(app: &tauri::AppHandle, name: &str, args: &Value) -> Result<Value> {
    dispatch_in_session(app, name, args, 0).await
}

pub async fn dispatch_in_session(
    app: &tauri::AppHandle,
    name: &str,
    args: &Value,
    session_id: i64,
) -> Result<Value> {
    dispatch_inner(app, name, args, session_id, false).await
}

async fn dispatch_inner(
    app: &tauri::AppHandle,
    name: &str,
    args: &Value,
    session_id: i64,
    desktop: bool,
) -> Result<Value> {
    let state = app.state::<crate::AppState>();
    let hub = &state.servers;
    match name {
        "list_servers" => Ok(json!(hub.list()?)),
        "get_server" => Ok(json!(hub.get(required(args, "server_id")?)?)),
        "create_server" | "update_server" => {
            let _guard = hub.config.lock().unwrap();
            let is_new = name == "create_server";
            let old = if is_new {
                Server {
                    id: uuid::Uuid::new_v4().to_string(),
                    port: 22,
                    ..Default::default()
                }
            } else {
                hub.get(required(args, "server_id")?)?
            };
            if hub.busy(&old.id) {
                bail!("该服务器有运行中任务，完成或取消后再修改连接");
            }
            let mut value = serde_json::to_value(&old)?;
            for key in [
                "name",
                "host",
                "port",
                "username",
                "group",
                "tags",
                "note",
                "auth",
                "private_key",
            ] {
                if let Some(v) = args.get(key) {
                    value[key] = v.clone();
                }
            }
            let mut updated: Server = serde_json::from_value(value)?;
            updated.tags = normalize_tags(updated.tags);
            validate(&updated)?;
            if updated.host != old.host || updated.port != old.port {
                // Auto-pinning must not let a tool redirect a saved password to another host.
                if !desktop && !is_new && updated.auth == "password" && old.auth == "password"
                    && args.get("secret").is_none() && !hub.secret(&old.id)?.is_empty()
                {
                    bail!("修改地址或端口时请提供新主机的 secret，不能自动沿用原主机密码");
                }
                updated.fingerprint = None;
                updated.allow_host_key_changes = false;
            }
            if desktop && (is_new || (updated.host == old.host && updated.port == old.port)) {
                if let Some(allow) = args.get("allow_host_key_changes").and_then(Value::as_bool) {
                    updated.allow_host_key_changes = allow;
                }
            }
            // Credentials and connection metadata commit together.
            let secret = if let Some(value) = args.get("secret") {
                Some(
                    value
                        .as_str()
                        .ok_or_else(|| anyhow!("secret 必须为字符串"))?,
                )
            } else if updated.auth != old.auth {
                Some("")
            } else {
                None
            };
            hub.save_with_secret(&updated, secret)?;
            if is_new {
                hub.touch_usage(&updated.id);
            }
            let _ = app.emit("servers-changed", ());
            crate::cloud::sync::enqueue_server_upsert(app, &updated.id);
            Ok(json!(updated))
        }
        "delete_server" => {
            let _guard = hub.config.lock().unwrap();
            let id = required(args, "server_id")?;
            hub.get(id)?;
            if hub.busy(id) {
                bail!("该服务器有运行中任务，不能删除");
            }
            hub.delete(id)?;
            let _ = app.emit("servers-changed", ());
            crate::cloud::sync::enqueue_mutation(
                app,
                shiguang_protocol::SyncNamespace::Servers,
                id,
                shiguang_protocol::SyncOp::Delete,
                None,
            );
            Ok(json!({"deleted":true}))
        }
        "test_server_connection" => {
            let s = hub.get(required(args, "server_id")?)?;
            let app = app.clone();
            tokio::task::spawn_blocking(move || {
                let state = app.state::<crate::AppState>();
                let (session, _, fp) = handshake(&s)?;
                if !s.accepts_host_key(&fp) {
                    return Ok(json!({"status":"needs_trust","fingerprint":fp,"previous_fingerprint":s.fingerprint}));
                }
                authenticate(&state.servers, &session, &s, &fp)?;
                Ok(json!({"status":"connected","fingerprint":fp,"fingerprint_changed":s.fingerprint.as_ref().is_some_and(|pin| pin != &fp)}))
            }).await?
        }
        "sftp_list" | "sftp_stat" => {
            let s = hub.get(required(args, "server_id")?)?;
            let path = required(args, "remote_path")?.to_string();
            let list = name == "sftp_list";
            let app = app.clone();
            tokio::task::spawn_blocking(move || {
                let state = app.state::<crate::AppState>();
                let session = connect(&state.servers, &s)?;
                let sftp = session.sftp()?;
                if !list {
                    return Ok(json!(sftp.stat(Path::new(&path)).map(stat_json)?));
                }
                let resolved = terminal_remote_path(&sftp.realpath(Path::new(&path))?)?;
                let mut dir = sftp.opendir(Path::new(&resolved))?;
                let mut entries = vec![];
                let mut truncated = false;
                loop {
                    match dir.readdir() {
                        Ok((p, st)) => {
                            let n = p.to_string_lossy();
                            if n == "." || n == ".." {
                                continue;
                            }
                            if entries.len() >= 2000 {
                                truncated = true;
                                break;
                            }
                            entries.push(json!({"name":n,"stat":stat_json(st)}));
                        }
                        Err(e) if e.code() == ssh2::ErrorCode::Session(-16) => break,
                        Err(e) => return Err(e.into()),
                    }
                }
                Ok(json!({"path":resolved,"entries":entries,"truncated":truncated}))
            })
            .await?
        }
        "ssh_exec" | "sftp_upload" | "sftp_download" => start(app, name, args, session_id),
        "list_remote_tasks" => {
            let mut tasks: Vec<_> = hub
                .tasks
                .lock()
                .unwrap()
                .values()
                .map(|t| t.info.clone())
                .collect();
            tasks.sort_by(|a, b| b.started_at.cmp(&a.started_at));
            Ok(json!(tasks))
        }
        "get_remote_task" | "wait_remote_task" => {
            let id = required(args, "task_id")?;
            let timeout = args
                .get("timeout_seconds")
                .and_then(Value::as_u64)
                .unwrap_or(30)
                .clamp(1, 300);
            if name == "wait_remote_task" {
                if args.get("mode").and_then(Value::as_str) == Some("notify") {
                    let still_running = {
                        let mut tasks = hub.tasks.lock().unwrap();
                        let entry = tasks.get_mut(id).ok_or_else(|| anyhow!("任务不存在"))?;
                        if entry.info.status == "running" {
                            if session_id > 0 {
                                entry.notify_session = Some(session_id);
                            }
                            true
                        } else {
                            false
                        }
                    };
                    if still_running {
                        if session_id > 0 {
                            return Ok(json!({
                                "ok": true,
                                "task_id": id,
                                "status": "running",
                                "notify": true,
                                "note": "远程任务已在后台异步运行，完成后系统会自动发来【后台通知】唤醒你。现在简短告知用户并结束本次回复，不要再 wait_remote_task 阻塞聊天。",
                            }));
                        }
                        return Ok(json!({
                            "ok": true,
                            "task_id": id,
                            "status": "running",
                            "notify": false,
                            "note": "当前为 MCP 调用，无桌面推送通道；远程任务仍在拾光后台持续运行，请继续用 wait_remote_task 或 get_remote_task 查询进度，如需主动停止请用 cancel_remote_task。",
                        }));
                    }
                    return hub.task(id, args.get("output_offset").and_then(Value::as_u64));
                }
                let detach_base = state.chat_queue.detach_seq(session_id);
                let guard = {
                    let tasks = hub.tasks.lock().unwrap();
                    let entry = tasks.get(id).ok_or_else(|| anyhow!("任务不存在"))?;
                    entry.awaiting.fetch_add(1, Ordering::SeqCst);
                    RemoteAwaitGuard(entry.awaiting.clone())
                };
                let until = Instant::now() + Duration::from_secs(timeout);
                let mut interrupted = None;
                loop {
                    let running = hub
                        .tasks
                        .lock()
                        .unwrap()
                        .get(id)
                        .ok_or_else(|| anyhow!("任务不存在"))?
                        .info
                        .status
                        == "running";
                    if !running || Instant::now() >= until {
                        break;
                    }
                    tokio::select! {
                        biased;
                        reason = state.chat_queue.wait_interrupted(session_id, detach_base) => {
                            if session_id > 0 {
                                if let Some(entry) = hub.tasks.lock().unwrap().get_mut(id) {
                                    entry.notify_session = Some(session_id);
                                }
                            }
                            interrupted = Some(reason);
                            break;
                        }
                        _ = tokio::time::sleep(Duration::from_millis(200)) => {}
                    }
                }
                drop(guard);
                if let Some(reason) = interrupted {
                    let still_running = hub
                        .tasks
                        .lock()
                        .unwrap()
                        .get(id)
                        .is_some_and(|e| e.info.status == "running");
                    if still_running {
                        let note = match reason {
                            crate::chat_queue::WaitInterrupt::Detached => "用户已将该远程任务切到后台异步运行，完成后系统会自动发来【后台通知】唤醒你。简短告知用户并结束本次回复。",
                            crate::chat_queue::WaitInterrupt::UserMessage => "用户发来了新消息，该远程任务已自动转入后台异步运行，完成后系统会自动发来【后台通知】唤醒你。先回应用户的新消息即可。",
                        };
                        return Ok(json!({
                            "ok": true,
                            "task_id": id,
                            "status": "running",
                            "backgrounded": true,
                            "notify": true,
                            "note": note,
                        }));
                    }
                }
            }
            hub.task(id, args.get("output_offset").and_then(Value::as_u64))
        }
        "cancel_remote_task" => {
            let id = required(args, "task_id")?;
            hub.cancel_task(app, id)?;
            let mut result = hub.task(id, None)?;
            if let Some(obj) = result.as_object_mut() {
                obj.insert("disconnected".into(), json!(true));
            }
            Ok(result)
        }
        _ => bail!("未知服务器工具 {name}"),
    }
}
fn stat_json(st: ssh2::FileStat) -> Value {
    json!({"size":st.size,"permissions":st.perm,"mtime":st.mtime,"is_dir":st.is_dir(),"is_file":st.is_file()})
}

fn start(app: &tauri::AppHandle, kind: &str, args: &Value, session_id: i64) -> Result<Value> {
    let state = app.state::<crate::AppState>();
    let hub = &state.servers;
    let _guard = hub.config.lock().unwrap();
    let server = hub.get(required(args, "server_id")?)?;
    if kind == "ssh_exec" {
        required(args, "command")?;
    } else {
        required(args, "remote_path")?;
        if !Path::new(required(args, "local_path")?).is_absolute() {
            bail!("本地路径必须为绝对路径");
        }
    }
    let notify = args
        .get("notify")
        .and_then(Value::as_bool)
        .unwrap_or(session_id > 0);
    let notify_session = if notify && session_id > 0 {
        Some(session_id)
    } else {
        None
    };
    let id = uuid::Uuid::new_v4().to_string();
    let log = hub.dir.join(format!("{id}.log"));
    std::fs::File::create(&log)?;
    let info = RemoteTask {
        id: id.clone(),
        server_id: server.id.clone(),
        server_name: server.name.clone(),
        kind: kind.into(),
        status: "running".into(),
        bytes: 0,
        total_bytes: None,
        exit_code: None,
        error: None,
        started_at: chrono::Utc::now().to_rfc3339(),
        finished_at: None,
        log_path: log.to_string_lossy().into_owned(),
    };
    let cancel = CancellationToken::new();
    {
        let mut tasks = hub.tasks.lock().unwrap();
        if tasks
            .values()
            .filter(|t| t.info.status == "running")
            .count()
            >= 8
        {
            bail!("远程任务最多同时运行 8 项");
        }
        tasks.insert(
            id.clone(),
            TaskEntry {
                info: info.clone(),
                cancel: cancel.clone(),
                socket: None,
                notify_session,
                awaiting: Arc::new(AtomicU32::new(0)),
            },
        );
    }
    hub.update_task(&id, |_| {})?;
    let _ = app.emit("remote-tasks-changed", ());
    let app = app.clone();
    let args = args.clone();
    let kind = kind.to_string();
    tokio::task::spawn_blocking(move || {
        let state = app.state::<crate::AppState>();
        let hub = &state.servers;
        let result = run(hub, &id, &server, &kind, &args, &cancel, &log);
        let _ = hub.update_task(&id, |t| {
            if cancel.is_cancelled() {
                t.status = "cancelled".into();
                if t.error.is_none() {
                    t.error = Some("已主动断开并取消任务；远程进程可能仍运行，请核实实际状态".into());
                }
                if t.finished_at.is_none() {
                    t.finished_at = Some(chrono::Utc::now().to_rfc3339());
                }
                return;
            }
            t.status = if result.is_ok() { "done" } else { "failed" }.into();
            if let Err(e) = &result {
                t.error = Some(format!("{e:#}；命令失败或断开后请核实远程状态，勿自动重试"));
            }
            t.finished_at = Some(chrono::Utc::now().to_rfc3339());
        });
        let notify_info = {
            let mut tasks = hub.tasks.lock().unwrap();
            if let Some(entry) = tasks.get_mut(&id) {
                entry.socket = None;
                let awaiting = entry.awaiting.load(Ordering::SeqCst);
                let sid = if awaiting == 0 && entry.info.status != "cancelled" {
                    entry.notify_session.take()
                } else {
                    None
                };
                sid.map(|s| (s, entry.info.clone()))
            } else {
                None
            }
        };
        let _ = app.emit("remote-tasks-changed", ());
        if let Some((sid, snapshot)) = notify_info {
            let tail = read_remote_log_tail(&snapshot.log_path, 1500);
            crate::chat_queue::post_event(&app, sid, &remote_finish_notice(&snapshot, &tail));
        }
    });
    if notify_session.is_some() {
        Ok(json!({
            "task_id": info.id,
            "task": info,
            "notify": true,
            "note": "远程任务已在后台异步启动，完成后系统会自动发来【后台通知】唤醒你。预计耗时较长时直接告诉用户并结束本次回复，不要反复 wait_remote_task 阻塞聊天；极短命令可短暂 wait_remote_task。",
        }))
    } else {
        Ok(json!({"task_id":info.id,"task":info}))
    }
}

fn read_remote_log_tail(path: &str, max_chars: usize) -> String {
    let Ok(mut file) = std::fs::File::open(path) else {
        return String::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub((max_chars * 4) as u64);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return String::new();
    }
    let mut bytes = Vec::new();
    if file.read_to_end(&mut bytes).is_err() {
        return String::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    let count = text.chars().count();
    if count <= max_chars {
        text.trim().to_string()
    } else {
        text.chars().skip(count - max_chars).collect::<String>().trim().to_string()
    }
}

fn remote_finish_notice(info: &RemoteTask, tail: &str) -> String {
    let kind_label = match info.kind.as_str() {
        "ssh_exec" => "远程命令",
        "sftp_upload" => "远程上传",
        "sftp_download" => "远程下载",
        other => other,
    };
    let status = match info.status.as_str() {
        "done" => "成功结束",
        "failed" => "失败",
        "cancelled" => "已取消",
        other => other,
    };
    let mut extra = Vec::new();
    if let Some(code) = info.exit_code {
        extra.push(format!("退出码 {code}"));
    }
    if info.bytes > 0 {
        extra.push(format!("传输 {} 字节", info.bytes));
    }
    if let Some(err) = info.error.as_deref().filter(|s| !s.trim().is_empty()) {
        extra.push(err.chars().take(240).collect());
    }
    let detail = if extra.is_empty() {
        String::new()
    } else {
        format!("（{}）", extra.join("，"))
    };
    let tail_block = if tail.is_empty() {
        String::new()
    } else {
        format!("\n输出末尾：\n```\n{tail}\n```")
    };
    format!(
        "{kind_label}「{}」（task_id={}）{status}{detail}。{tail_block}\n需要完整输出可用 get_remote_task(task_id={})。",
        info.server_name, info.id, info.id
    )
}
fn local_tree_bytes(path: &Path, depth: usize, files: &mut u64) -> Option<u64> {
    if depth > 64 || *files > 100_000 {
        return None;
    }
    let st = std::fs::symlink_metadata(path).ok()?;
    if is_link(&st) {
        return None;
    }
    if st.is_file() {
        *files += 1;
        return Some(st.len());
    }
    if st.is_dir() {
        let mut total = 0u64;
        for entry in std::fs::read_dir(path).ok()? {
            let entry = entry.ok()?;
            total = total.checked_add(local_tree_bytes(&entry.path(), depth + 1, files)?)?;
        }
        return Some(total);
    }
    Some(0)
}

fn run(
    hub: &ServerHub,
    id: &str,
    s: &Server,
    kind: &str,
    args: &Value,
    cancel: &CancellationToken,
    log: &Path,
) -> Result<()> {
    let (session, _socket) = connect_for_task(hub, id, s, cancel)?;
    if kind == "ssh_exec" {
        let mut channel = session.channel_session()?;
        channel.handle_extended_data(ExtendedData::Merge)?;
        let command = required(args, "command")?;
        let command = match args
            .get("workdir")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
        {
            Some(dir) => format!("cd -- {} && {}", quote(dir), command),
            None => command.into(),
        };
        channel.exec(&command)?;
        channel.send_eof()?;
        session.set_blocking(false);
        // Safe in non-blocking read-only mode after send_eof(): no concurrent channel writes.
        session.set_keepalive(false, SSH_KEEPALIVE_INTERVAL_SECS);
        let timeout = args
            .get("timeout_seconds")
            .and_then(Value::as_u64)
            .unwrap_or(600)
            .clamp(1, 86400);
        let start = Instant::now();
        let mut next_keepalive = start + Duration::from_secs(SSH_KEEPALIVE_INTERVAL_SECS as u64);
        let mut output = std::fs::OpenOptions::new().append(true).open(log)?;
        let mut bytes = [0u8; 16384];
        let mut total = 0u64;
        loop {
            if cancel.is_cancelled() {
                shutdown_session_socket(&session);
                session.set_keepalive(false, 0);
                session.set_timeout(1000);
                bail!("已取消；远程进程可能继续运行");
            }
            if start.elapsed() >= Duration::from_secs(timeout) {
                shutdown_session_socket(&session);
                session.set_keepalive(false, 0);
                session.set_timeout(1000);
                bail!("命令超时；远程进程可能继续运行");
            }
            match channel.read(&mut bytes) {
                Ok(0) if channel.eof() => break,
                Ok(0) => {
                    maybe_send_keepalive(&session, &mut next_keepalive)?;
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok(n) => {
                    total += n as u64;
                    if total > 64 * 1024 * 1024 {
                        shutdown_session_socket(&session);
                        session.set_keepalive(false, 0);
                        session.set_timeout(1000);
                        bail!("命令输出超过 64 MiB，已断开；请在远端重定向日志");
                    }
                    output.write_all(&bytes[..n])?;
                    maybe_send_keepalive(&session, &mut next_keepalive)?;
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                    ) =>
                {
                    maybe_send_keepalive(&session, &mut next_keepalive)?;
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => {
                    shutdown_session_socket(&session);
                    session.set_keepalive(false, 0);
                    session.set_timeout(1000);
                    return Err(e.into());
                }
            }
        }
        session.set_keepalive(false, 0);
        session.set_blocking(true);
        if cancel.is_cancelled() {
            shutdown_session_socket(&session);
            session.set_timeout(1000);
            bail!("已取消；远程进程可能继续运行");
        }
        let close_res = channel.wait_close();
        let code = match channel.exit_status() {
            Ok(code) => code,
            Err(exit_err) => {
                if let Err(close_err) = close_res {
                    return Err(close_err.into());
                }
                return Err(exit_err.into());
            }
        };
        hub.update_task(id, |t| t.exit_code = Some(code))?;
        if code != 0 {
            bail!("远程命令退出码 {code}");
        }
        return Ok(());
    }
    let sftp = session.sftp()?;
    let remote = Path::new(required(args, "remote_path")?);
    let local = Path::new(required(args, "local_path")?);
    let upload = kind == "sftp_upload";
    if upload {
        let mut file_count = 0u64;
        if let Some(total) = local_tree_bytes(local, 0, &mut file_count) {
            let _ = hub.update_task(id, |t| t.total_bytes = Some(total));
        }
    } else if let Ok(st) = sftp.lstat(remote) {
        if st.is_file() {
            if let Some(total) = st.size {
                let _ = hub.update_task(id, |t| t.total_bytes = Some(total));
            }
        }
    }
    let mut transfer = Transfer {
        hub,
        server: s,
        id,
        log,
        sftp,
        session,
        cancel,
        overwrite: args
            .get("overwrite")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        bytes: 0,
        files: 0,
        session_broken: false,
    };
    transfer.tree(local, remote, upload, 0)?;
    Ok(())
}
struct Transfer<'a> {
    hub: &'a ServerHub,
    server: &'a Server,
    id: &'a str,
    log: &'a Path,
    sftp: Sftp,
    session: Session,
    cancel: &'a CancellationToken,
    overwrite: bool,
    bytes: u64,
    files: u64,
    session_broken: bool,
}
impl Transfer<'_> {
    fn check(&self) -> Result<()> {
        if self.cancel.is_cancelled() {
            bail!("已取消传输");
        }
        Ok(())
    }
    fn append_log(&self, line: &str) {
        if let Ok(mut file) = std::fs::OpenOptions::new().append(true).open(self.log) {
            let _ = writeln!(file, "{line}");
        }
    }
    fn mark_session_broken(&mut self) {
        if !self.session_broken {
            shutdown_session_socket(&self.session);
            self.session.set_keepalive(false, 0);
            self.session.set_timeout(1000);
            self.session_broken = true;
        }
    }
    fn reconnect(&mut self) -> Result<()> {
        self.check()?;
        self.mark_session_broken();
        let (session, _socket) = connect_for_task(self.hub, self.id, self.server, self.cancel)?;
        let sftp = session.sftp()?;
        self.sftp = sftp;
        self.session = session;
        self.session_broken = false;
        Ok(())
    }
    fn tree(&mut self, local: &Path, remote: &Path, upload: bool, depth: usize) -> Result<()> {
        self.check()?;
        if depth > 64 || self.files > 100000 {
            bail!("目录超过传输深度或文件数量上限");
        }
        if upload {
            let st = std::fs::symlink_metadata(local)?;
            if is_link(&st) {
                bail!("不上传符号链接：{}", local.display());
            }
            if st.is_dir() {
                match self.sftp.lstat(remote) {
                    Ok(st) if st.is_dir() => (),
                    Ok(_) => bail!("远程目标不是普通目录"),
                    Err(e) if e.code() == ssh2::ErrorCode::SFTP(2) => {
                        self.sftp.mkdir(remote, 0o755)?
                    }
                    Err(e) => return Err(e.into()),
                }
                for child in std::fs::read_dir(local)? {
                    let child = child?;
                    self.tree(
                        &child.path(),
                        &remote_join(remote, &child.file_name().to_string_lossy()),
                        true,
                        depth + 1,
                    )?;
                }
                return Ok(());
            }
            if !st.is_file() {
                bail!("只支持普通文件和目录");
            }
        } else {
            let st = self.sftp.lstat(remote)?;
            if st.is_dir() {
                ensure_local_dir(local)?;
                let mut entries = Vec::new();
                {
                    let mut dir = self.sftp.opendir(remote)?;
                    loop {
                        match dir.readdir() {
                            Ok((path, _)) => {
                                let name = path.to_string_lossy().into_owned();
                                if name == "." || name == ".." {
                                    continue;
                                }
                                safe_local_name(&name)?;
                                entries.push(name);
                            }
                            Err(e) if e.code() == ssh2::ErrorCode::Session(-16) => break,
                            Err(e) => return Err(e.into()),
                        }
                    }
                }
                for name in entries {
                    self.tree(
                        &local.join(&name),
                        &remote_join(remote, &name),
                        false,
                        depth + 1,
                    )?;
                }
                return Ok(());
            }
            if !st.is_file() {
                bail!("不下载符号链接或特殊文件：{}", remote.display());
            }
        }
        self.files += 1;
        if upload {
            self.upload_file(local, remote)?;
        } else {
            self.download_file(local, remote)?;
        }
        Ok(())
    }
    fn upload_file(&mut self, local: &Path, remote: &Path) -> Result<()> {
        let permissions = match self.sftp.lstat(remote) {
            Ok(st) => {
                if !st.is_file() || !self.overwrite {
                    bail!(
                        "远程目标已存在，覆盖需 overwrite=true：{}",
                        remote.display()
                    );
                }
                st.perm.unwrap_or(0o644) & 0o777
            }
            Err(e) if e.code() == ssh2::ErrorCode::SFTP(2) => 0o644,
            Err(e) => return Err(e.into()),
        };
        let temp = remote_temp(remote);
        let base_bytes = self.bytes;
        let result = (|| -> Result<()> {
            for attempt in 0..=SFTP_RESUME_MAX_ATTEMPTS {
                self.check()?;
                let step = (|| -> Result<()> {
                    let mut input = std::fs::File::open(local)?;
                    let (mut output, offset) = if attempt == 0 {
                        let out = self.sftp.open_mode(
                            &temp,
                            OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUSIVE,
                            permissions as i32,
                            OpenType::File,
                        )?;
                        (out, 0u64)
                    } else {
                        let remote_offset = match self.sftp.lstat(&temp) {
                            Ok(st) => st.size.unwrap_or(0),
                            Err(e) if e.code() == ssh2::ErrorCode::SFTP(2) => 0,
                            Err(e) => return Err(e.into()),
                        };
                        input.seek(SeekFrom::Start(remote_offset))?;
                        let mut out = self.sftp.open_mode(
                            &temp,
                            OpenFlags::WRITE | OpenFlags::CREATE,
                            permissions as i32,
                            OpenType::File,
                        )?;
                        out.seek(SeekFrom::Start(remote_offset))?;
                        self.bytes = base_bytes + remote_offset;
                        self.hub.update_task(self.id, |t| t.bytes = self.bytes)?;
                        self.append_log(&format!(
                            "[sftp_upload] 连接已恢复，从 {remote_offset} 字节继续上传 {}",
                            remote.display()
                        ));
                        (out, remote_offset)
                    };
                    let _ = offset;
                    if let Err(err) = self.copy_stream(&mut input, &mut output) {
                        if !is_sftp_protocol_error(&err) {
                            abort_broken_sftp_file(&self.session, &mut output, true);
                            self.session_broken = true;
                        }
                        return Err(err);
                    }
                    if let Err(err) = output.close() {
                        let err: anyhow::Error = err.into();
                        if !is_sftp_protocol_error(&err) {
                            self.mark_session_broken();
                        }
                        return Err(err);
                    }
                    Ok(())
                })();
                match step {
                    Ok(()) => break,
                    Err(err)
                        if !self.cancel.is_cancelled()
                            && attempt < SFTP_RESUME_MAX_ATTEMPTS
                            && is_transient_ssh_error(&err) =>
                    {
                        self.mark_session_broken();
                        self.append_log(&format!(
                            "[sftp_upload] 传输中断（第 {}/{} 次重试）：{err:#}",
                            attempt + 1,
                            SFTP_RESUME_MAX_ATTEMPTS
                        ));
                        sleep_with_cancel(
                            Duration::from_millis(1500 * (attempt as u64 + 1)),
                            self.cancel,
                        )?;
                        self.reconnect()?;
                    }
                    Err(err) => {
                        if self.cancel.is_cancelled() || !is_sftp_protocol_error(&err) {
                            self.mark_session_broken();
                        }
                        return Err(err);
                    }
                }
            }
            self.check()?;
            let renamed = self.sftp.rename(
                &temp,
                remote,
                Some(if self.overwrite {
                    RenameFlags::OVERWRITE | RenameFlags::ATOMIC
                } else {
                    RenameFlags::empty()
                }),
            );
            if let Err(error) = renamed {
                // SFTP v3 servers often reject overwrite flags. Preserve the old
                // file under a unique name until the replacement is committed.
                if !self.overwrite || !matches!(error.code(), ssh2::ErrorCode::SFTP(4 | 8 | 11)) {
                    let err: anyhow::Error = error.into();
                    if !is_sftp_protocol_error(&err) {
                        self.mark_session_broken();
                    }
                    return Err(err);
                }
                if !self.sftp.lstat(remote)?.is_file() {
                    bail!("覆盖目标已变化，停止上传");
                }
                let backup = remote_temp(remote);
                self.sftp
                    .rename(remote, &backup, Some(RenameFlags::empty()))?;
                if let Err(commit) = self.sftp.rename(&temp, remote, Some(RenameFlags::empty())) {
                    if self
                        .sftp
                        .rename(&backup, remote, Some(RenameFlags::empty()))
                        .is_err()
                    {
                        bail!(
                            "替换失败：{commit}；原文件保留于 {}，请核实并恢复",
                            backup.display()
                        );
                    }
                    return Err(anyhow!("替换失败，原文件已恢复：{commit}"));
                }
                if self.sftp.unlink(&backup).is_err() {
                    self.append_log(&format!(
                        "上传完成；旧文件备份未能清理：{}",
                        backup.display()
                    ));
                }
            }
            Ok(())
        })();
        if result.is_err() && !self.session_broken && !self.cancel.is_cancelled() {
            let _ = self.sftp.unlink(&temp);
        }
        result
    }
    fn download_file(&mut self, local: &Path, remote: &Path) -> Result<()> {
        ensure_local_dir(local.parent().ok_or_else(|| anyhow!("无效本地路径"))?)?;
        if let Ok(st) = std::fs::symlink_metadata(local) {
            if !st.is_file() || is_link(&st) || !self.overwrite {
                bail!("本地目标已存在，覆盖需 overwrite=true：{}", local.display());
            }
        }
        let temp = local.with_file_name(format!(".shiguang-{}.part", uuid::Uuid::new_v4()));
        let base_bytes = self.bytes;
        let result = (|| -> Result<()> {
            for attempt in 0..=SFTP_RESUME_MAX_ATTEMPTS {
                self.check()?;
                let step = (|| -> Result<()> {
                    let mut input = self.sftp.open(remote)?;
                    let mut output = if attempt == 0 {
                        std::fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .open(&temp)?
                    } else {
                        let local_offset = std::fs::metadata(&temp).map(|m| m.len()).unwrap_or(0);
                        input.seek(SeekFrom::Start(local_offset))?;
                        let mut out = std::fs::OpenOptions::new()
                            .write(true)
                            .create(true)
                            .open(&temp)?;
                        out.seek(SeekFrom::Start(local_offset))?;
                        self.bytes = base_bytes + local_offset;
                        self.hub.update_task(self.id, |t| t.bytes = self.bytes)?;
                        self.append_log(&format!(
                            "[sftp_download] 连接已恢复，从 {local_offset} 字节继续下载 {}",
                            remote.display()
                        ));
                        out
                    };
                    if let Err(err) = self.copy_stream(&mut input, &mut output) {
                        if !is_sftp_protocol_error(&err) {
                            abort_broken_sftp_file(&self.session, &mut input, false);
                            self.session_broken = true;
                        }
                        return Err(err);
                    }
                    output.sync_all()?;
                    if let Err(err) = input.close() {
                        let err: anyhow::Error = err.into();
                        if !is_sftp_protocol_error(&err) {
                            self.mark_session_broken();
                        }
                        return Err(err);
                    }
                    Ok(())
                })();
                match step {
                    Ok(()) => break,
                    Err(err)
                        if !self.cancel.is_cancelled()
                            && attempt < SFTP_RESUME_MAX_ATTEMPTS
                            && is_transient_ssh_error(&err) =>
                    {
                        self.mark_session_broken();
                        self.append_log(&format!(
                            "[sftp_download] 传输中断（第 {}/{} 次重试）：{err:#}",
                            attempt + 1,
                            SFTP_RESUME_MAX_ATTEMPTS
                        ));
                        sleep_with_cancel(
                            Duration::from_millis(1500 * (attempt as u64 + 1)),
                            self.cancel,
                        )?;
                        self.reconnect()?;
                    }
                    Err(err) => {
                        if self.cancel.is_cancelled() || !is_sftp_protocol_error(&err) {
                            self.mark_session_broken();
                        }
                        return Err(err);
                    }
                }
            }
            self.check()?;
            if self.overwrite {
                std::fs::rename(&temp, local)?;
            } else {
                std::fs::hard_link(&temp, local)?;
                std::fs::remove_file(&temp)?;
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        result
    }
    fn copy_stream(&mut self, input: &mut impl Read, output: &mut impl Write) -> Result<()> {
        let mut buf = vec![0u8; 128 * 1024];
        let mut last = Instant::now();
        loop {
            self.check()?;
            let n = match input.read(&mut buf) {
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            };
            if n == 0 {
                break;
            }
            let mut written = 0;
            while written < n {
                self.check()?;
                match output.write(&buf[written..n]) {
                    Ok(0) => bail!("传输写入返回 0 字节，连接可能已断开"),
                    Ok(k) => written += k,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e.into()),
                }
            }
            self.bytes += n as u64;
            if last.elapsed() > Duration::from_millis(500) {
                self.hub.update_task(self.id, |t| t.bytes = self.bytes)?;
                last = Instant::now();
            }
        }
        self.hub.update_task(self.id, |t| t.bytes = self.bytes)?;
        Ok(())
    }
}
fn remote_join(path: &Path, name: &str) -> PathBuf {
    PathBuf::from(format!(
        "{}/{}",
        path.to_string_lossy().trim_end_matches('/'),
        name
    ))
}
fn remote_temp(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    let parent = text.rsplit_once('/').map(|(p, _)| p).unwrap_or(".");
    remote_join(
        Path::new(parent),
        &format!(".shiguang-{}.part", uuid::Uuid::new_v4()),
    )
}
fn is_link(st: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        st.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        st.file_type().is_symlink()
    }
}
fn ensure_local_dir(path: &Path) -> Result<()> {
    for ancestor in path.ancestors() {
        if let Ok(st) = std::fs::symlink_metadata(ancestor) {
            if is_link(&st) || !st.is_dir() {
                bail!("本地目录包含链接或非目录：{}", ancestor.display());
            }
        }
    }
    std::fs::create_dir_all(path)?;
    Ok(())
}
fn safe_local_name(name: &str) -> Result<()> {
    let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.ends_with(['.', ' '])
        || name.contains(|c: char| c.is_control() || "<>:\"/\\|?*".contains(c))
        || [
            "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
            "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
        ]
        .contains(&stem.as_str())
    {
        bail!("远程文件名无法安全保存到 Windows：{name}");
    }
    Ok(())
}

#[tauri::command]
pub async fn server_action(
    app: tauri::AppHandle,
    name: String,
    args: Value,
) -> std::result::Result<Value, String> {
    dispatch_inner(&app, &name, &args, 0, true)
        .await
        .map_err(|e| format!("{e:#}"))
}
// Only the desktop can replace an existing pin.
#[tauri::command]
pub async fn trust_server_host(
    app: tauri::AppHandle,
    server_id: String,
    fingerprint: String,
) -> std::result::Result<Value, String> {
    async fn trust(app: &tauri::AppHandle, id: &str, fp: &str) -> Result<Value> {
        let state = app.state::<crate::AppState>();
        let mut server = state.servers.get(id)?;
        let snapshot = server.clone();
        let observed =
            tokio::task::spawn_blocking(move || handshake(&snapshot).map(|(_, _, fp)| fp))
                .await??;
        let _guard = state.servers.config.lock().unwrap();
        let current = state.servers.get(id)?;
        if serde_json::to_value(&current)? != serde_json::to_value(&server)? {
            bail!("连接配置已变化，请重新测试连接");
        }
        if observed != fp {
            bail!("指纹已变化，请重新测试连接后核对");
        }
        server.fingerprint = Some(fp.into());
        state.servers.save(&server)?;
        let _ = app.emit("servers-changed", ());
        Ok(json!(server))
    }
    trust(&app, &server_id, &fingerprint)
        .await
        .map_err(|e| format!("{e:#}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn test_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("shiguang-ssh-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
    #[test]
    fn interactive_terminal_blocks_profile_changes_only_while_active() {
        let dir = test_dir();
        {
            let hub = ServerHub::new(&dir).unwrap();
            let (sender, _receiver) = std::sync::mpsc::channel();
            hub.terminals.lock().unwrap().insert("server".into(), TerminalEntry {
                generation: 1, sender, output: vec![], status: "connecting".into(), error: None, completion: "checking".into(),
            });
            assert!(hub.busy("server"));
            assert!(!hub.busy("other"));
            hub.terminals.lock().unwrap().get_mut("server").unwrap().status = "connected".into();
            assert!(hub.busy("server"));
            hub.terminals.lock().unwrap().get_mut("server").unwrap().status = "disconnected".into();
            assert!(!hub.busy("server"));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn sqlite_roundtrip_and_restart_do_not_expose_secret() {
        let dir = test_dir();
        {
            let hub = ServerHub::new(&dir).unwrap();
            let s = Server {
                id: "test".into(),
                name: "测试".into(),
                host: "localhost".into(),
                port: 22,
                username: "user".into(),
                auth: "password".into(),
                ..Default::default()
            };
            hub.save(&s).unwrap();
            hub.set_secret(&s.id, "saved-password").unwrap();
            assert!(!serde_json::to_string(&hub.list().unwrap())
                .unwrap()
                .contains("saved-password"));
        }
        {
            let hub = ServerHub::new(&dir).unwrap();
            assert_eq!(hub.secret("test").unwrap(), "saved-password");
            assert_eq!(hub.get("test").unwrap().name, "测试");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    #[ignore = "requires Python paramiko; starts a loopback-only SSH fixture"]
    fn loopback_ssh_sftp() {
        use std::io::BufRead;
        struct Fixture(std::process::Child);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let dir = test_dir();
        let remote = dir.join("remote");
        let mut child = std::process::Command::new("python")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/ssh-test-fixture.py"))
            .arg(&remote)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .spawn()
            .unwrap();
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let _fixture = Fixture(child);
        let fixture: Value = serde_json::from_str(&line).expect("SSH fixture must start");
        let hub = ServerHub::new(&dir).unwrap();
        let mut server = Server {
            id: "fixture".into(),
            name: "fixture".into(),
            host: "127.0.0.1".into(),
            port: fixture["port"].as_u64().unwrap() as u16,
            username: "fixture".into(),
            auth: "password".into(),
            fingerprint: None,
            ..Default::default()
        };
        hub.save(&server).unwrap();
        hub.set_secret("fixture", "fixture-password").unwrap();
        let (session, _, fp) = handshake(&server).unwrap();
        assert_eq!(fp, fixture["fingerprint"].as_str().unwrap());
        authenticate(&hub, &session, &server, &fp).unwrap();
        assert!(authenticate(&hub, &session, &server, "SHA256:other").is_err());
        server = hub.get(&server.id).unwrap();
        assert_eq!(server.fingerprint.as_deref(), Some(fp.as_str()));
        drop(session);
        let mut wrong = server.clone();
        wrong.fingerprint = Some("SHA256:wrong".into());
        let (session, _, fp) = handshake(&wrong).unwrap();
        assert!(authenticate(&hub, &session, &wrong, &fp).is_err());
        wrong.allow_host_key_changes = true;
        hub.save(&wrong).unwrap();
        authenticate(&hub, &session, &wrong, &fp).unwrap();
        drop(session);
        hub.save(&server).unwrap();
        fn job(
            hub: &ServerHub,
            s: &Server,
            kind: &str,
            args: Value,
            cancel: CancellationToken,
        ) -> Result<RemoteTask> {
            let id = uuid::Uuid::new_v4().to_string();
            let log = hub.dir.join(format!("{id}.log"));
            std::fs::File::create(&log)?;
            let info = RemoteTask {
                id: id.clone(),
                server_id: s.id.clone(),
                server_name: s.name.clone(),
                kind: kind.into(),
                status: "running".into(),
                bytes: 0,
                total_bytes: None,
                exit_code: None,
                error: None,
                started_at: "test".into(),
                finished_at: None,
                log_path: log.to_string_lossy().into_owned(),
            };
            hub.tasks.lock().unwrap().insert(
                id.clone(),
                TaskEntry {
                    info,
                    cancel: cancel.clone(),
                    socket: None,
                    notify_session: None,
                    awaiting: Arc::new(AtomicU32::new(0)),
                },
            );
            run(hub, &id, s, kind, &args, &cancel, &log)?;
            let info = hub.tasks.lock().unwrap().get(&id).unwrap().info.clone();
            Ok(info)
        }
        let info = job(
            &hub,
            &server,
            "ssh_exec",
            json!({"command":"fixture_large"}),
            CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(info.exit_code, Some(0));
        let output = std::fs::read(&info.log_path).unwrap();
        assert_eq!(output.len(), 262144);
        assert_eq!(output.iter().filter(|&&c| c == b'e').count(), 131072);
        assert!(job(
            &hub,
            &server,
            "ssh_exec",
            json!({"command":"fixture_fail"}),
            CancellationToken::new()
        )
        .is_err());
        assert!(job(
            &hub,
            &server,
            "ssh_exec",
            json!({"command":"fixture_slow","timeout_seconds":1}),
            CancellationToken::new()
        )
        .is_err());
        let cancel = CancellationToken::new();
        let signal = cancel.clone();
        let stopper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            signal.cancel();
        });
        assert!(job(
            &hub,
            &server,
            "ssh_exec",
            json!({"command":"fixture_slow"}),
            cancel
        )
        .is_err());
        stopper.join().unwrap();
        let source = dir.join("source");
        std::fs::create_dir_all(source.join("子目录")).unwrap();
        let content = vec![42u8; 200000];
        std::fs::write(source.join("子目录/data.bin"), &content).unwrap();
        let upload = json!({"local_path":source,"remote_path":"/uploaded"});
        let task = job(
            &hub,
            &server,
            "sftp_upload",
            upload.clone(),
            CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(task.bytes, 200000);
        assert_eq!(
            std::fs::read(remote.join("uploaded/子目录/data.bin")).unwrap(),
            content
        );
        assert!(job(
            &hub,
            &server,
            "sftp_upload",
            upload.clone(),
            CancellationToken::new()
        )
        .is_err());
        let session = connect(&hub, &server).unwrap();
        let sftp = session.sftp().unwrap();
        assert!(sftp
            .stat(Path::new("/uploaded/子目录/data.bin"))
            .unwrap()
            .is_file());
        let mut directory = sftp.opendir(Path::new("/uploaded")).unwrap();
        assert_eq!(directory.readdir().unwrap().0.to_string_lossy(), "子目录");
        drop(directory);
        // Exercise terminal file-panel canonical paths, overwrite detection and UTF-8 preview.
        assert_eq!(terminal_upload_destination(&sftp, "/uploaded/new.txt", false).unwrap(), ("/uploaded/new.txt".into(), false));
        assert_eq!(terminal_upload_destination(&sftp, "/uploaded/子目录/data.bin", false).unwrap().1, true);
        assert!(terminal_upload_destination(&sftp, "relative.txt", false).is_err());
        assert!(terminal_upload_destination(&sftp, "/uploaded/..", false).is_err());
        assert!(terminal_upload_destination(&sftp, "/uploaded/子目录", false).is_err());
        std::fs::write(remote.join("uploaded/note.txt"), "文件预览测试\n").unwrap();
        let mut preview_bytes = Vec::new();
        sftp.open(Path::new("/uploaded/note.txt")).unwrap().read_to_end(&mut preview_bytes).unwrap();
        assert_eq!(terminal_preview_text(preview_bytes).unwrap()["content"], "文件预览测试\n");
        drop(sftp);
        drop(session);
        let mut upload_overwrite = upload.clone();
        upload_overwrite["overwrite"] = json!(true);
        job(
            &hub,
            &server,
            "sftp_upload",
            upload_overwrite,
            CancellationToken::new(),
        )
        .unwrap();
        let destination = dir.join("download");
        let download = json!({"local_path":destination,"remote_path":"/uploaded"});
        job(
            &hub,
            &server,
            "sftp_download",
            download.clone(),
            CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(
            std::fs::read(destination.join("子目录/data.bin")).unwrap(),
            content
        );
        assert!(job(
            &hub,
            &server,
            "sftp_download",
            download.clone(),
            CancellationToken::new()
        )
        .is_err());
        let mut overwrite = download;
        overwrite["overwrite"] = json!(true);
        job(
            &hub,
            &server,
            "sftp_download",
            overwrite,
            CancellationToken::new(),
        )
        .unwrap();
        server.auth = "key".into();
        hub.set_secret(&server.id, "").unwrap();
        for filename in ["client.pem", "测试密钥"] {
            server.private_key = remote.join(filename).to_string_lossy().into_owned();
            hub.save(&server).unwrap();
            let session = connect(&hub, &server).unwrap();
            assert!(session.authenticated());
        }
        drop(hub);
        drop(_fixture);
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn rejects_windows_path_escape_and_devices() {
        for name in [
            "../x", "a/b", "a\\b", "x:stream", "NUL.txt", "COM1", "x.", "x ",
        ] {
            assert!(safe_local_name(name).is_err(), "{name}");
        }
        assert!(safe_local_name("应用.log").is_ok());
    }
    #[test]
    fn remote_paths_keep_unix_separators_on_windows() {
        assert_eq!(
            remote_join(Path::new("/var/www"), "app").to_string_lossy(),
            "/var/www/app"
        );
        assert!(remote_temp(Path::new("/var/www/file"))
            .to_string_lossy()
            .starts_with("/var/www/.shiguang-"));
    }
    #[test]
    fn shell_directory_is_quoted() {
        assert_eq!(quote("a'b"), "'a'\"'\"'b'");
    }
    #[test]
    fn profile_cannot_have_invalid_auth_or_relative_key() {
        let mut s = Server {
            name: "test".into(),
            host: "localhost".into(),
            port: 22,
            username: "root".into(),
            auth: "key".into(),
            private_key: "key.pem".into(),
            ..Default::default()
        };
        assert!(validate(&s).is_err());
        s.auth = "agent".into();
        assert!(validate(&s).is_ok());
    }
    #[test]
    fn tags_normalize_and_recent_usage_orders_newest_first() {
        assert_eq!(
            normalize_tags(vec![" #GPU ".into(), "生产".into(), "gpu".into(), "".into()]),
            vec!["GPU".to_string(), "生产".to_string()]
        );
        let dir = test_dir();
        let hub = ServerHub::new(&dir).unwrap();
        let s1 = Server { id: "s1".into(), name: "A".into(), host: "1.1.1.1".into(), port: 22, username: "root".into(), tags: vec!["生产".into()], auth: "agent".into(), ..Default::default() };
        let s2 = Server { id: "s2".into(), name: "B".into(), host: "2.2.2.2".into(), port: 22, username: "root".into(), tags: vec!["GPU".into()], auth: "agent".into(), ..Default::default() };
        hub.save(&s1).unwrap();
        hub.save(&s2).unwrap();
        hub.touch_usage("s1");
        std::thread::sleep(Duration::from_millis(5));
        hub.touch_usage("s2");
        let list = hub.list().unwrap();
        assert_eq!(list[0].id, "s2");
        assert!(list[0].last_used_at.unwrap() >= list[1].last_used_at.unwrap());
        assert_eq!(list[0].tags, vec!["GPU".to_string()]);
        // get() keeps persisted config clean without ephemeral last_used_at
        assert_eq!(hub.get("s2").unwrap().last_used_at, None);
        let _ = std::fs::remove_dir_all(dir);
    }
    #[test]
    fn tcp_keepalive_and_ssh_error_helpers_behave_safely() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).unwrap();
        configure_tcp_socket(&client);
        assert!(client.nodelay().unwrap());
        assert!(is_ssh_eagain(&ssh2::Error::from_errno(
            ssh2::ErrorCode::Session(LIBSSH2_ERROR_EAGAIN)
        )));
        assert!(is_ssh_transport_error(&ssh2::Error::from_errno(
            ssh2::ErrorCode::Session(-43)
        )));
        assert!(!is_ssh_transport_error(&ssh2::Error::from_errno(
            ssh2::ErrorCode::Session(LIBSSH2_ERROR_EAGAIN)
        )));
        assert!(is_transient_ssh_error(&anyhow!(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "timed out"
        ))));
        assert!(is_transient_ssh_error(&anyhow!(ssh2::Error::from_errno(
            ssh2::ErrorCode::Session(-8)
        ))));
        assert!(is_transient_ssh_error(&anyhow!(ssh2::Error::from_errno(
            ssh2::ErrorCode::Session(-9)
        ))));
        assert!(is_transient_ssh_error(&anyhow!("API timeout expired")));
        assert!(!is_transient_ssh_error(&anyhow!("远程目标已存在，覆盖需 overwrite=true")));
        assert!(is_sftp_protocol_error(&anyhow!(ssh2::Error::from_errno(
            ssh2::ErrorCode::SFTP(4)
        ))));
        assert!(is_sftp_protocol_error(&anyhow!(std::io::Error::new(
            std::io::ErrorKind::Other,
            ssh2::Error::from_errno(ssh2::ErrorCode::SFTP(3))
        ))));
        assert!(!is_sftp_protocol_error(&anyhow!(ssh2::Error::from_errno(
            ssh2::ErrorCode::Session(-9)
        ))));

        let mut sess = Session::new().unwrap();
        let client2 = TcpStream::connect(addr).unwrap();
        let (server_side, _) = listener.accept().unwrap();
        let (mut server_side2, _) = listener.accept().unwrap();
        sess.set_tcp_stream(client2);
        shutdown_session_socket(&sess);
        // After shutting down the session socket, peer read immediately observes EOF.
        let mut byte = [0u8; 1];
        let _ = server_side.set_read_timeout(Some(Duration::from_millis(200)));
        let _ = server_side2.set_read_timeout(Some(Duration::from_millis(200)));
        assert_eq!(server_side2.read(&mut byte).unwrap(), 0);
    }
    #[test]
    fn local_tree_bytes_counts_nested_files() {
        let dir = test_dir();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a.bin"), vec![1u8; 128]).unwrap();
        std::fs::write(dir.join("sub/b.bin"), vec![2u8; 256]).unwrap();
        let mut files = 0u64;
        assert_eq!(local_tree_bytes(&dir, 0, &mut files), Some(384));
        assert_eq!(files, 2);
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[tauri::command]
pub fn reveal_server_secret(
    app: tauri::AppHandle,
    server_id: String,
) -> std::result::Result<String, String> {
    app.state::<crate::AppState>()
        .servers
        .secret(&server_id)
        .map_err(|e| e.to_string())
}
