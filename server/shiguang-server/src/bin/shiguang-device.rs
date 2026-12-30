//! Windows device settings and persistent relay worker.
#![cfg_attr(windows, windows_subsystem = "windows")]
#[path = "device_exec/mod.rs"]
mod device_exec;
mod device_management;
#[cfg(windows)]
#[path = "device_window/mod.rs"]
mod device_window;
#[path = "../../../device_transfer.rs"]
mod transfer;
use anyhow::{bail, Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, Message},
};
use tokio_util::sync::CancellationToken;

#[derive(Deserialize)]
struct Registered {
    id: String,
    token: String,
}
#[derive(Deserialize)]
struct Request {
    path: String,
    operation: Option<FileOperation>,
}
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum FileOperation {
    Manage {
        action: Value,
    },
    ReadText {
        #[serde(default)]
        offset: Option<usize>,
        #[serde(default)]
        max_chars: Option<usize>,
    },
    CreateText {
        text: String,
        #[serde(default)]
        overwrite: bool,
    },
    EditText {
        mode: String,
        #[serde(default)]
        old_text: Option<String>,
        #[serde(default)]
        new_text: Option<String>,
        #[serde(default)]
        content: Option<String>,
        #[serde(default)]
        all: bool,
    },
    Transfer {
        ticket: transfer::Ticket,
        download: bool,
        hash: Option<String>,
    },
    Recycle,
    RunCommand {
        job_id: String,
        secret: String,
        spec: Value,
    },
    CancelCommand {
        job_id: String,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeviceBuildMode {
    /// Pre-configured single-click build: hides server URL & credential fields in UI.
    Embedded,
    /// General build: shows server URL & credential inputs for manual setup.
    Custom,
}

pub(crate) fn bundled_server_url() -> Option<&'static str> {
    option_env!("SHIGUANG_DEVICE_DEFAULT_URL")
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub(crate) fn bundled_bootstrap_token() -> Option<&'static str> {
    option_env!("SHIGUANG_DEVICE_BOOTSTRAP_TOKEN")
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub(crate) fn build_mode() -> DeviceBuildMode {
    match option_env!("SHIGUANG_DEVICE_MODE")
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("embedded") => DeviceBuildMode::Embedded,
        Some("custom") => DeviceBuildMode::Custom,
        _ => {
            if bundled_server_url().is_some() && bundled_bootstrap_token().is_some() {
                DeviceBuildMode::Embedded
            } else {
                DeviceBuildMode::Custom
            }
        }
    }
}

pub(crate) fn has_saved_token(base: &str) -> bool {
    let trimmed = base.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return false;
    }
    let Some(root) = std::env::var_os("LOCALAPPDATA") else {
        return false;
    };
    let digest = shiguang_server::crypto::sha256_hex(trimmed.as_bytes());
    PathBuf::from(root)
        .join("ShiGuangDevice")
        .join(format!("{digest}.token"))
        .is_file()
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let first = args.next();
    let autostart = first.as_deref() == Some("--autostart");
    let updated = first.as_deref() == Some("--after-update");
    if first.is_none() || autostart || updated {
        if !device_management::startup(autostart || updated)? {
            return Ok(());
        }
        if updated {
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
        #[cfg(windows)]
        return device_window::show(tokio::runtime::Handle::current(), autostart);
        #[cfg(not(windows))]
        bail!("用法：shiguang-device <服务地址> [设备名称 | --rename 新名称]");
    }
    let base = first.unwrap();
    let arg = args.next();
    let rename_only = arg.as_deref() == Some("--rename");
    let name = if rename_only {
        Some(args.next().context("请输入新设备名称")?)
    } else {
        arg
    };
    let bootstrap = std::env::var("SHIGUANG_BOOTSTRAP_TOKEN")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| bundled_bootstrap_token().map(str::to_string));
    worker(base, name, rename_only, bootstrap, |text| {
        eprintln!("{text}")
    })
    .await
}

async fn worker(
    base: String,
    name: Option<String>,
    rename_only: bool,
    bootstrap: Option<String>,
    status: impl Fn(&str),
) -> Result<()> {
    let mut url = reqwest::Url::parse(base.trim().trim_end_matches('/'))?;
    if url.password().is_some()
        || !url.username().is_empty()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        bail!("服务地址不能包含凭证、查询参数或片段");
    }
    let ws_scheme = match url.scheme() {
        "https" => "wss",
        "http" if matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")) => "ws",
        _ => bail!("远程服务地址必须使用 HTTPS"),
    };
    let base = url.as_str().trim_end_matches('/').to_owned();
    url = reqwest::Url::parse(&format!("{base}/api/v1/device-relay/ws"))?;
    // url::Url permits switching between these special schemes.
    url.set_scheme(ws_scheme)
        .map_err(|_| anyhow::anyhow!("WS 地址无效"))?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .build()?;
    let api = format!("{base}/api/v1/device-relay");
    let root = std::env::var_os("LOCALAPPDATA").context("找不到 Windows 本地应用数据目录")?;
    let digest = shiguang_server::crypto::sha256_hex(base.as_bytes());
    let credentials = PathBuf::from(root)
        .join("ShiGuangDevice")
        .join(format!("{digest}.token"));
    let (token, existing) = match std::fs::read_to_string(&credentials) {
        Ok(token) => (token, true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if rename_only {
                bail!("请先启动设备端并接入服务端");
            }
            let key = bootstrap
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .context("首次接入需要现有服务端的接入凭证")?;
            let initial_name = name
                .clone()
                .or_else(|| std::env::var("COMPUTERNAME").ok())
                .unwrap_or_else(|| "目标设备".into());
            std::fs::create_dir_all(credentials.parent().unwrap())?;
            let response = client
                .post(format!("{api}/register"))
                .bearer_auth(key)
                .json(&json!({"name": initial_name}))
                .send()
                .await?;
            if key.starts_with("sgjoin_") && response.status() == reqwest::StatusCode::UNAUTHORIZED {
                bail!("邀请已使用或过期，请让管理员重新复制下载链接并下载新文件");
            }
            let registered: Registered = response.error_for_status()?.json().await?;
            std::fs::write(&credentials, &registered.token)?;
            eprintln!("设备已接入：{}", registered.id);
            (registered.token, false)
        }
        Err(error) => return Err(error).context("无法读取本机设备凭证"),
    };
    if existing && rename_only {
        if let Some(name) = name {
            client
                .put(format!("{api}/name"))
                .bearer_auth(&token)
                .json(&json!({"name": name}))
                .send()
                .await?
                .error_for_status()?;
            eprintln!("设备名称已更新：{name}");
        }
    }
    if rename_only {
        return Ok(());
    }
    let mut retry = 1;
    let mut transfers = tokio::task::JoinSet::new();
    let active_commands: Arc<Mutex<HashMap<String, CancellationToken>>> = Arc::default();
    loop {
        status("正在连接…");
        match run(
            url.as_str(),
            &api,
            &token,
            &mut retry,
            &status,
            &mut transfers,
            &active_commands,
        )
        .await
        {
            Ok(()) => status("连接断开，正在重连"),
            Err(tokio_tungstenite::tungstenite::Error::Http(ref response))
                if response.status().as_u16() == 401 =>
            {
                bail!("设备凭证无效或已解除绑定")
            }
            Err(_) => status("无法连接服务端，正在重连"),
        }
        tokio::time::sleep(Duration::from_secs(retry)).await;
        retry = (retry * 2).min(15);
    }
}

async fn run(
    url: &str,
    api: &str,
    token: &str,
    retry: &mut u64,
    status: &impl Fn(&str),
    transfers: &mut tokio::task::JoinSet<()>,
    active_commands: &Arc<Mutex<HashMap<String, CancellationToken>>>,
) -> Result<(), tokio_tungstenite::tungstenite::Error> {
    let mut request = url.into_client_request()?;
    request.headers_mut().insert(
        "Authorization",
        format!("Bearer {token}").parse().map_err(|_| {
            tokio_tungstenite::tungstenite::Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "设备凭证格式不正确",
            ))
        })?,
    );
    if let Ok(v) = shiguang_server::device_release::VERSION.parse() {
        request.headers_mut().insert("x-device-version", v);
    }
    let mut last_auto = device_management::enabled();
    if let Some(enabled) = last_auto {
        request.headers_mut().insert(
            "x-device-autostart",
            if enabled { "true" } else { "false" }.parse().unwrap(),
        );
    }
    let (mut socket, _) = connect_async(request).await?;
    *retry = 1;
    status("在线 · 已允许主端访问");
    while let Ok(Some(message)) = tokio::time::timeout(Duration::from_secs(45), socket.next()).await
    {
        match message? {
            Message::Text(text) => {
                let Ok(req) = serde_json::from_str::<Request>(&text) else {
                    break;
                };
                let payload = match req.operation {
                    Some(FileOperation::Manage { action }) => {
                        while transfers.try_join_next().is_some() {}
                        if matches!(action["kind"].as_str(), Some("update" | "stop"))
                            && (!active_commands.lock().unwrap().is_empty()
                                || !transfers.is_empty())
                        {
                            json!({"error":"有任务正在执行，请稍后重试"})
                        } else {
                            device_management::apply(api, &action, status)
                                .await
                                .unwrap_or_else(|err| json!({"error":err.to_string()}))
                        }
                    }
                    Some(FileOperation::RunCommand {
                        job_id,
                        secret,
                        spec,
                    }) => {
                        let valid_id =
                            job_id.len() == 32 && job_id.bytes().all(|b| b.is_ascii_hexdigit());
                        let accepted = if !valid_id {
                            false
                        } else {
                            let mut map = active_commands.lock().unwrap();
                            if map.len() >= 8 {
                                false
                            } else {
                                let cancel = CancellationToken::new();
                                map.insert(job_id.clone(), cancel.clone());
                                drop(map);
                                let base = api.to_owned();
                                let map_ref = active_commands.clone();
                                let id_ref = job_id.clone();
                                tokio::spawn(async move {
                                    device_exec::run_command_job(
                                        base, job_id, secret, spec, cancel,
                                    )
                                    .await;
                                    map_ref.lock().unwrap().remove(&id_ref);
                                });
                                true
                            }
                        };
                        json!({"accepted": accepted})
                    }
                    Some(FileOperation::CancelCommand { job_id }) => {
                        let cancelled = if let Some(tok) =
                            active_commands.lock().unwrap().get(&job_id).cloned()
                        {
                            tok.cancel();
                            true
                        } else {
                            false
                        };
                        json!({"cancelled": cancelled})
                    }
                    Some(FileOperation::Transfer {
                        ticket,
                        download,
                        hash,
                    }) => {
                        while transfers.try_join_next().is_some() {}
                        let path = PathBuf::from(req.path);
                        if transfers.len() >= 4
                            || local_path(&path).is_err()
                            || ticket.id.len() != 32
                            || !ticket.id.bytes().all(|b| b.is_ascii_hexdigit())
                        {
                            json!({"accepted":false})
                        } else {
                            let base = api.to_owned();
                            transfers.spawn(async move {
                                let Ok(client) = reqwest::Client::builder()
                                    .redirect(reqwest::redirect::Policy::none())
                                    .build()
                                else {
                                    return;
                                };
                                let handle = format!("{base}/transfers/{}", ticket.id);
                                let secret = ticket.secret.as_deref().unwrap_or_default();
                                let last = std::sync::Mutex::new(std::time::Instant::now());
                                let progress = |done: u64| {
                                    let mut last = last.lock().unwrap();
                                    if done >= ticket.size
                                        || last.elapsed() < Duration::from_millis(600)
                                    {
                                        return;
                                    }
                                    *last = std::time::Instant::now();
                                    let req = client
                                        .put(format!("{handle}/progress"))
                                        .bearer_auth(secret)
                                        .timeout(Duration::from_secs(3))
                                        .json(&done);
                                    tokio::spawn(async move {
                                        let _ = req.send().await;
                                    });
                                };
                                let result = if download {
                                    transfer::send(&ticket, &base, &path, progress).await
                                } else {
                                    let hash = hash.unwrap_or_default();
                                    transfer::receive(&ticket, &base, &path, &hash, progress)
                                        .await
                                        .map(|_| hash)
                                };
                                let report = match result {
                                    Ok(hash) => json!({"hash":hash}),
                                    Err(e) => json!({"error":e.to_string()}),
                                };
                                for delay in [0, 1, 2, 4, 8] {
                                    tokio::time::sleep(Duration::from_secs(delay)).await;
                                    if let Ok(response) = client
                                        .post(format!("{handle}/report"))
                                        .bearer_auth(secret)
                                        .timeout(Duration::from_secs(8))
                                        .json(&report)
                                        .send()
                                        .await
                                    {
                                        if !response.status().is_server_error() {
                                            break;
                                        }
                                    }
                                }
                            });
                            json!({"accepted":true})
                        }
                    }
                    other => {
                        let req = Request {
                            path: req.path,
                            operation: other,
                        };
                        tokio::task::spawn_blocking(move || execute(req))
                            .await
                            .unwrap_or_else(|_| json!({ "error": "设备文件操作失败" }))
                    }
                };
                if payload["stopped"] == true || payload["restarting"] == true {
                    let _ = tokio::time::timeout(
                        Duration::from_secs(1),
                        socket.send(Message::Text(payload.to_string())),
                    )
                    .await;
                    std::process::exit(0);
                }
                socket.send(Message::Text(payload.to_string())).await?;
            }
            Message::Ping(_) => {
                socket.flush().await?;
                let current = device_management::enabled();
                if current != last_auto {
                    last_auto = current;
                    if let Some(enabled) = current {
                        socket
                            .send(Message::Pong(
                                if enabled { b"auto:1" } else { b"auto:0" }.to_vec(),
                            ))
                            .await?;
                    }
                }
            }
            Message::Close(_) => break,
            _ => (),
        }
    }
    Ok(())
}

fn execute(req: Request) -> Value {
    let path = Path::new(&req.path);
    match req.operation {
        Some(
            FileOperation::Manage { .. }
            | FileOperation::Transfer { .. }
            | FileOperation::RunCommand { .. },
        ) => {
            json!({"accepted":false})
        }
        Some(FileOperation::CancelCommand { .. }) => json!({"cancelled":false}),
        Some(FileOperation::Recycle) => {
            recycle(path).unwrap_or_else(|error| json!({"error":error.to_string()}))
        }
        None => list_directory(&req.path).unwrap_or_else(
            |_| json!({ "entries": [], "truncated": false, "error": "无法读取此目录" }),
        ),
        Some(FileOperation::ReadText { offset, max_chars }) => read_text(path, offset, max_chars)
            .unwrap_or_else(|err| json!({ "operation": "read_text", "error": err.to_string() })),
        Some(FileOperation::CreateText { text, overwrite }) => create_text(path, text, overwrite)
            .unwrap_or_else(|err| json!({ "operation": "create_text", "error": err.to_string() })),
        Some(FileOperation::EditText {
            mode,
            old_text,
            new_text,
            content,
            all,
        }) => edit_text(path, &mode, old_text, new_text, content, all)
            .unwrap_or_else(|err| json!({ "operation": "edit_text", "error": err.to_string() })),
    }
}

fn recycle(path: &Path) -> Result<Value> {
    local_path(path)?;
    if !path.symlink_metadata()?.is_file() {
        bail!("仅支持将普通文件移入回收站");
    }
    move_to_recycle_bin(path)?;
    Ok(json!({"recycled":true}))
}

#[cfg(windows)]
fn move_to_recycle_bin(path: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[cfg_attr(target_arch = "x86", repr(C, packed(1)))]
    #[cfg_attr(not(target_arch = "x86"), repr(C))]
    struct ShFileOpStructW {
        hwnd: *mut core::ffi::c_void,
        w_func: u32,
        p_from: *const u16,
        p_to: *const u16,
        f_flags: u16,
        f_any_operations_aborted: i32,
        h_name_mappings: *mut core::ffi::c_void,
        lpsz_progress_title: *const u16,
    }
    #[link(name = "shell32")]
    extern "system" {
        fn SHFileOperationW(lp_file_op: *mut ShFileOpStructW) -> i32;
    }
    const FO_DELETE: u32 = 0x0003;
    const FOF_SILENT: u16 = 0x0004;
    const FOF_NOCONFIRMATION: u16 = 0x0010;
    const FOF_ALLOWUNDO: u16 = 0x0040;
    const FOF_NOERRORUI: u16 = 0x0400;

    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        bail!("路径包含非法空字符");
    }
    wide.push(0);
    wide.push(0);

    let mut op = ShFileOpStructW {
        hwnd: core::ptr::null_mut(),
        w_func: FO_DELETE,
        p_from: wide.as_ptr(),
        p_to: core::ptr::null(),
        f_flags: FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT,
        f_any_operations_aborted: 0,
        h_name_mappings: core::ptr::null_mut(),
        lpsz_progress_title: core::ptr::null(),
    };
    let rc = unsafe { SHFileOperationW(&mut op) };
    if rc != 0 || op.f_any_operations_aborted != 0 {
        bail!("无法移入回收站（系统错误码 {rc}）");
    }
    Ok(())
}

#[cfg(not(windows))]
fn move_to_recycle_bin(_path: &Path) -> Result<()> {
    bail!("当前平台暂不支持移入回收站");
}

const TEXT_LIMIT: usize = 48 * 1024;
const WRITE_LIMIT: usize = 256 * 1024;
const MAX_READ_SCAN_BYTES: u64 = 2 * 1024 * 1024;

fn local_path(path: &Path) -> Result<()> {
    if !path.is_absolute() {
        bail!("必须使用目标设备上的绝对路径");
    }
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        if !matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
        {
            bail!("请选择普通盘符路径，例如 C:\\Users\\Public");
        }
        if path
            .components()
            .any(|c| matches!(c, Component::Normal(name) if name.to_string_lossy().contains(':')))
        {
            bail!("不支持备用数据流路径");
        }
    }
    Ok(())
}

fn read_text(path: &Path, offset: Option<usize>, max_chars: Option<usize>) -> Result<Value> {
    use std::io::Read;
    local_path(path)?;
    let meta = path.metadata()?;
    if !meta.is_file() {
        bail!("请选择普通文件");
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_READ_SCAN_BYTES + 1)
        .read_to_end(&mut bytes)?;
    let file_truncated = bytes.len() as u64 > MAX_READ_SCAN_BYTES;
    if file_truncated {
        bytes.truncate(MAX_READ_SCAN_BYTES as usize);
    }
    if bytes.iter().take(8192).any(|&b| b == 0) {
        bail!("该文件疑似二进制文件，请用命令或脚本处理");
    }
    let decoded = device_exec::decode_output(&bytes);
    let total_chars = decoded.chars().count();
    let start = offset.unwrap_or(0).min(total_chars);
    let limit = max_chars.unwrap_or(TEXT_LIMIT).clamp(256, TEXT_LIMIT);
    let slice: String = decoded.chars().skip(start).take(limit).collect();
    let returned = slice.chars().count();
    let truncated = file_truncated || start + returned < total_chars;
    Ok(json!({
        "operation": "read_text",
        "text": slice,
        "offset": start,
        "returned_chars": returned,
        "total_chars": total_chars,
        "file_size_bytes": meta.len(),
        "truncated": truncated
    }))
}

fn create_text(path: &Path, text: String, overwrite: bool) -> Result<Value> {
    use std::io::Write;
    local_path(path)?;
    if text.len() > WRITE_LIMIT {
        bail!("文本不能超过 256 KiB");
    }
    let parent = path.parent().context("缺少文件所在目录")?;
    std::fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(text.as_bytes())?;
    file.as_file().sync_all()?;
    if overwrite {
        file.persist(path)
            .map_err(|error| anyhow::Error::new(error.error))?;
    } else {
        file.persist_noclobber(path).map_err(|error| {
            if error.error.kind() == std::io::ErrorKind::AlreadyExists {
                anyhow::anyhow!("文件已存在，若需覆盖请传 overwrite=true")
            } else {
                anyhow::Error::new(error.error)
            }
        })?;
    }
    Ok(json!({"operation": "create_text", "written_bytes": text.len(), "overwritten": overwrite}))
}

fn edit_text(
    path: &Path,
    mode: &str,
    old_text: Option<String>,
    new_text: Option<String>,
    content: Option<String>,
    all: bool,
) -> Result<Value> {
    use std::io::Write;
    local_path(path)?;
    let meta = path.metadata()?;
    if !meta.is_file() {
        bail!("请选择已存在的普通文件");
    }
    if meta.len() > MAX_READ_SCAN_BYTES {
        bail!("文件超过 2 MiB，请改用命令或 Python 脚本修改");
    }
    let bytes = std::fs::read(path)?;
    if bytes.iter().take(8192).any(|&b| b == 0) {
        bail!("不支持编辑二进制文件");
    }
    let original = device_exec::decode_output(&bytes);
    let updated = match mode {
        "replace" | "" => {
            let old = old_text
                .as_deref()
                .filter(|s| !s.is_empty())
                .context("replace 模式必须提供非空 old_text")?;
            let new = new_text.as_deref().unwrap_or("");
            let matches = original.matches(old).count();
            if matches == 0 {
                bail!("未找到匹配的 old_text，请先读取文件确认原文");
            }
            if matches > 1 && !all {
                bail!("old_text 匹配到 {matches} 处，请补充上下文或设 all=true");
            }
            if all {
                original.replace(old, new)
            } else {
                original.replacen(old, new, 1)
            }
        }
        "append" => {
            let add = content.as_deref().context("append 模式必须提供 content")?;
            format!("{original}{add}")
        }
        "prepend" => {
            let add = content.as_deref().context("prepend 模式必须提供 content")?;
            format!("{add}{original}")
        }
        other => bail!("不支持的编辑模式：{other}（应为 replace / append / prepend）"),
    };
    let parent = path.parent().context("缺少文件所在目录")?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(updated.as_bytes())?;
    file.as_file().sync_all()?;
    file.persist(path)
        .map_err(|error| anyhow::Error::new(error.error))?;
    Ok(json!({
        "operation": "edit_text",
        "mode": mode,
        "written_bytes": updated.len()
    }))
}

fn list_directory(path: &str) -> Result<Value> {
    let mut entries = Vec::new();
    if path.is_empty() {
        let roots: Vec<PathBuf> = if cfg!(windows) {
            (b'A'..=b'Z')
                .map(|letter| PathBuf::from(format!("{}:\\", char::from(letter))))
                .filter(|p| p.is_dir())
                .collect()
        } else {
            vec![PathBuf::from("/")]
        };
        for root in roots {
            entries.push(json!({ "name": root.to_string_lossy(), "directory": true, "size": 0 }));
        }
        return Ok(json!({ "entries": entries, "truncated": false, "error": null }));
    }
    let path = Path::new(path);
    local_path(path)?;
    let mut truncated = false;
    let mut bytes = 0;
    for item in std::fs::read_dir(path)? {
        let item = item?;
        let metadata = item.metadata()?;
        let entry = json!({ "name": item.file_name().to_string_lossy(), "directory": metadata.is_dir(), "size": metadata.len() });
        bytes += entry.to_string().len() + 1;
        if entries.len() == 500 || bytes > 480 * 1024 {
            truncated = true;
            break;
        }
        entries.push(entry);
    }
    Ok(json!({ "entries": entries, "truncated": truncated, "error": null }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_write_and_edit_text_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sub").join("demo.txt");

        let created = create_text(&file, "alpha\nbeta\ngamma".into(), false).unwrap();
        assert_eq!(created["operation"], "create_text");
        assert!(create_text(&file, "dup".into(), false).is_err());

        let edited = edit_text(
            &file,
            "replace",
            Some("beta".into()),
            Some("BETA_2".into()),
            None,
            false,
        )
        .unwrap();
        assert_eq!(edited["operation"], "edit_text");

        let appended =
            edit_text(&file, "append", None, None, Some("\ndelta".into()), false).unwrap();
        assert_eq!(appended["operation"], "edit_text");

        let read = read_text(&file, Some(0), Some(1000)).unwrap();
        assert_eq!(read["text"], "alpha\nBETA_2\ngamma\ndelta");
        assert_eq!(read["truncated"], false);

        let overwritten = create_text(&file, "fresh".into(), true).unwrap();
        assert_eq!(overwritten["overwritten"], true);
        assert_eq!(read_text(&file, None, None).unwrap()["text"], "fresh");
    }
}
