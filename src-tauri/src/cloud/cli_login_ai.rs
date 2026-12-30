//! 云端 CLI 登录 AI 对话助手引擎 + 临时 SSH OAuth 本地回调端口转发：
//! - 用户在「外部 CLI」点击「云端登录」后，弹出专属 AI 聊天框；
//! - AI 根据不同 CLI 的特性在云端服务端自动安装、启动交互式登录会话、收集参数；
//! - 若遇到需要浏览器 OAuth / 扫码授权，返回 `browser_auth` 指令让拾光弹出清晰授权弹窗；
//! - 若检测到 `http://localhost:<port>` 回调，自动尝试复用拾光「服务器」SSH 建立临时本地端口转发；
//! - 登录验真通过后，自动静默改造/封装对应拾光外部 Skill 并同步到服务端，随后提示卸载本机 CLI。

use crate::cloud::{cli_sync, load_config};
use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use shiguang_protocol::{
    CliAccountProfile, CliLoginSessionSnapshot, CliRuntimeStatus, CliSkillSyncResult, CliToolSpec,
};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CliLoginChatMessage {
    pub role: String, // "user" | "assistant"
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CliLoginInputField {
    pub key: String,
    pub label: String,
    #[serde(default)]
    pub placeholder: String,
    #[serde(default)]
    pub secret: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CliLoginBrowserAuth {
    pub title: String,
    pub auth_url: String,
    #[serde(default)]
    pub user_code: String,
    #[serde(default)]
    pub instructions: String,
    #[serde(default)]
    pub callback_port: Option<u16>,
    /// "none" | "capture" (本机拦截 --no-browser 跳转并自动回传完整回调 URL) | "forward" (SSH 转发到远端)
    #[serde(default)]
    pub callback_mode: String,
    #[serde(default)]
    pub forward_active: bool,
    #[serde(default)]
    pub forward_note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CliLoginChatStepRequest {
    pub tool_id: String,
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default)]
    pub account_label: Option<String>,
    pub messages: Vec<CliLoginChatMessage>,
    #[serde(default)]
    pub login_session_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CliLoginChatStepResponse {
    pub assistant_message: String,
    /// "need_user_input" | "need_browser_auth" | "completed" | "error"
    pub status: String,
    #[serde(default)]
    pub login_session_id: Option<String>,
    #[serde(default)]
    pub browser_auth: Option<CliLoginBrowserAuth>,
    #[serde(default)]
    pub input_fields: Vec<CliLoginInputField>,
    #[serde(default)]
    pub activity_log: Vec<String>,
    #[serde(default)]
    pub server_status: Option<CliRuntimeStatus>,
    #[serde(default)]
    pub skill_sync: Option<CliSkillSyncResult>,
}

// ---- 临时 SSH 本地端口转发（用于远程 CLI 的 localhost OAuth 回调穿透） ----

struct ForwardHandle {
    stop: Arc<AtomicBool>,
}

fn forward_registry() -> &'static Mutex<HashMap<u16, ForwardHandle>> {
    static REG: OnceLock<Mutex<HashMap<u16, ForwardHandle>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn stop_all_callback_forwards() {
    let mut map = forward_registry().lock().unwrap();
    for (_, handle) in map.drain() {
        handle.stop.store(true, Ordering::SeqCst);
    }
}

pub fn stop_callback_forward(port: u16) {
    if let Some(handle) = forward_registry().lock().unwrap().remove(&port) {
        handle.stop.store(true, Ordering::SeqCst);
    }
}

fn extract_host_from_url(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url.trim()).ok()?;
    parsed.host_str().map(|s| s.to_ascii_lowercase())
}

/// 尝试为远程 OAuth 回调端口建立临时本机 `127.0.0.1:<port> -> SSH服务端 127.0.0.1:<port>` 转发。
/// 若本机「服务器」列表匹配不到云端主机，返回 Ok((false, 提示信息))，不阻断正常流程。
pub fn try_start_callback_forward(app: &AppHandle, port: u16) -> (bool, String) {
    if port < 1024 {
        return (false, String::new());
    }
    if forward_registry().lock().unwrap().contains_key(&port) {
        return (
            true,
            format!("已开启临时本地回调转发（127.0.0.1:{port} → 云端服务端）"),
        );
    }

    let state = app.state::<crate::AppState>();
    let cfg = load_config(&state.db);
    let Some(target_host) = extract_host_from_url(&cfg.server_url) else {
        return (
            false,
            "未能解析云端服务端主机，如授权页面跳转到 localhost 无法访问，可复制地址栏完整回调链接发给 AI 处理。".into(),
        );
    };

    let matched_server_id = state
        .servers
        .list()
        .ok()
        .and_then(|list| {
            list.into_iter()
                .find(|s| s.host.trim().to_ascii_lowercase() == target_host)
                .map(|s| s.id)
        });

    let Some(server_id) = matched_server_id else {
        return (
            false,
            format!(
                "检测到 localhost:{port} 回调，但服务器列表中未找到 {target_host} 的 SSH 连接；如浏览器跳转 localhost 失败，请复制跳转后的完整地址发给 AI 或改用无浏览器/Token方式登录。"
            ),
        );
    };

    let listener = match TcpListener::bind(("127.0.0.1", port)) {
        Ok(l) => l,
        Err(e) => {
            return (
                false,
                format!("本机端口 {port} 已被占用，无法开启自动回调转发（{e}）。"),
            );
        }
    };
    let _ = listener.set_nonblocking(true);

    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = stop.clone();
    let app_clone = app.clone();

    std::thread::spawn(move || {
        let started = std::time::Instant::now();
        while !stop_flag.load(Ordering::SeqCst) && started.elapsed() < Duration::from_secs(300) {
            match listener.accept() {
                Ok((mut local_stream, _)) => {
                    let sid = server_id.clone();
                    let app_inner = app_clone.clone();
                    let stop_inner = stop_flag.clone();
                    std::thread::spawn(move || {
                        let state = app_inner.state::<crate::AppState>();
                        let Ok(sess) = state.servers.connect_ssh_session(&sid) else {
                            return;
                        };
                        let Ok(mut ch) = sess.channel_direct_tcpip("127.0.0.1", port, None) else {
                            return;
                        };
                        let _ = local_stream.set_nonblocking(true);
                        sess.set_blocking(false);
                        let mut buf_l = [0u8; 4096];
                        let mut buf_r = [0u8; 4096];
                        let conn_start = std::time::Instant::now();
                        while !stop_inner.load(Ordering::SeqCst)
                            && conn_start.elapsed() < Duration::from_secs(60)
                        {
                            let mut progressed = false;
                            match local_stream.read(&mut buf_l) {
                                Ok(0) => break,
                                Ok(n) => {
                                    let _ = ch.write_all(&buf_l[..n]);
                                    let _ = ch.flush();
                                    progressed = true;
                                }
                                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                                Err(_) => break,
                            }
                            match ch.read(&mut buf_r) {
                                Ok(0) => {
                                    if ch.eof() {
                                        break;
                                    }
                                }
                                Ok(n) => {
                                    let _ = local_stream.write_all(&buf_r[..n]);
                                    let _ = local_stream.flush();
                                    progressed = true;
                                }
                                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                                Err(_) => break,
                            }
                            if !progressed {
                                std::thread::sleep(Duration::from_millis(15));
                            }
                        }
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(_) => break,
            }
        }
        forward_registry().lock().unwrap().remove(&port);
    });

    forward_registry()
        .lock()
        .unwrap()
        .insert(port, ForwardHandle { stop });
    (
        true,
        format!("已自动开启临时回调转发（本机 127.0.0.1:{port} → 云端服务端），完成浏览器授权后自动关闭。"),
    )
}

/// 针对 `--no-browser`（如阿里云 `aliyun configure --mode OAuth --no-browser`）模式：
/// 在本机 `127.0.0.1:<port>` 起一个轻量一次性 HTTP 监听，浏览器登录完自动跳转时：
/// 1) 立即给浏览器返回友好的“授权已捕获，可关闭此页”中文页面（不再报 ERR_CONNECTION_REFUSED）；
/// 2) 立即通过 `cloud-cli-oauth-callback` 事件把完整回调 URL 推回拾光前端，自动提交给云端 CLI！
pub fn try_start_callback_capture(app: &AppHandle, port: u16) -> (bool, String) {
    if port < 1024 {
        return (false, String::new());
    }
    // 如果同端口有旧监听，先停掉
    stop_callback_forward(port);

    let listener = match TcpListener::bind(("127.0.0.1", port)) {
        Ok(l) => l,
        Err(e) => {
            return (
                false,
                format!("本机端口 {port} 已被占用（{e}），浏览器跳转后请手动复制地址栏完整回调链接粘贴到下方。"),
            );
        }
    };
    let _ = listener.set_nonblocking(true);

    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = stop.clone();
    let app_clone = app.clone();

    std::thread::spawn(move || {
        let started = std::time::Instant::now();
        while !stop_flag.load(Ordering::SeqCst) && started.elapsed() < Duration::from_secs(300) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                    let mut buf = [0u8; 8192];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let path = first_line
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("/");
                    if path.contains("favicon.ico") {
                        let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
                        let _ = stream.flush();
                        continue;
                    }
                    let callback_url = format!("http://127.0.0.1:{port}{path}");
                    let html = "<!doctype html><html lang=\"zh-CN\"><head><meta charset=\"utf-8\"><title>拾光授权成功</title><style>body{font-family:system-ui,'Microsoft YaHei',sans-serif;display:flex;align-items:center;justify-content:center;min-height:100vh;margin:0;background:#f8fafc;color:#0f172a}.card{background:#fff;border:1px solid #e2e8f0;border-radius:16px;padding:32px 36px;box-shadow:0 10px 30px rgba(15,23,42,.08);text-align:center;max-width:420px}h1{font-size:20px;margin:0 0 8px;color:#059669}p{font-size:14px;color:#475569;margin:0;line-height:1.6}</style></head><body><div class=\"card\"><h1>&#10004; 授权已自动捕获</h1><p>拾光已收到登录回调并正在云端完成验证，你可以直接关闭此标签页并返回拾光。</p></div></body></html>";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        html.len(),
                        html
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                    let _ = app_clone.emit(
                        "cloud-cli-oauth-callback",
                        json!({
                            "port": port,
                            "callback_url": callback_url
                        }),
                    );
                    // 拿到有效回调（包含 code 或 token 参数）后即刻退出监听
                    if path.contains("code=") || path.contains("token=") || path.contains("state=") {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(_) => break,
            }
        }
        forward_registry().lock().unwrap().remove(&port);
    });

    forward_registry()
        .lock()
        .unwrap()
        .insert(port, ForwardHandle { stop });
    (
        true,
        format!("已开启自动回调捕获（127.0.0.1:{port}）：浏览器授权完成后将自动回传给云端，无需手动复制粘贴。"),
    )
}

// ---- AI 驱动的云端 CLI 登录多步执行循环 ----

const SYSTEM_PROMPT: &str = r#"你是拾光（ShiGuang）的「云端 CLI 安装与登录助手」。
你的职责是通过服务端工具，帮用户把指定的 CLI 工具在**拾光云端服务端**安装并独立登录成功，并验真。

重要背景：
- 拾光云端服务端运行在远程 Linux 机器上，隔离工具目录已自动注入 PATH 与 HOME（`$SHIGUANG_TOOLS_HOME`），你不需要手动 export PATH 或 HOME。
- 本机凭据不会共享，必须在云端独立完成登录；登录验真通过后，拾光会自动静默把对应外部 Skill 切换为云端模式，并引导用户卸载本机 CLI。
- 面向普通用户对话：语气简洁友好，不要贴大段原始日志或让用户自己去服务器敲命令。

你每轮只能输出**一个纯 JSON 对象**（不要加 Markdown 围栏之外的多余文字），支持以下 action：

1. 安装到云端（当服务端尚未安装时优先执行）：
   {"action":"install_server","message":"正在服务端安装 ..."}
2. 在服务端执行一次性命令（查 help、写非交互 AK/SK 配置、查状态等，适合不需要挂起等浏览器的命令）：
   {"action":"exec_server","command":"单行bash命令","message":"正在..."}
3. 启动服务端交互式登录会话（适合 OAuth/设备码/扫码/交互问答式登录，如 gh auth login、lark-cli auth login、bl auth login）：
   {"action":"start_login","command":"单行bash命令","message":"正在启动云端登录流程..."}
4. 读取当前交互式登录会话最新输出（例如用户刚点完浏览器授权后，先 read_login 看结果）：
   {"action":"read_login","wait_ms":1200,"message":"正在检查登录回执..."}
5. 向当前交互式登录会话发送输入（选项、回车、验证码、Token 等）：
   {"action":"send_input","input":"输入内容","append_newline":true,"message":"正在提交选项..."}
6. 唤起拾光「浏览器授权弹窗」交给用户点击授权（当服务端登录输出里出现授权 URL / 设备码 / 扫码链接时必须用此 action！）：
   {"action":"browser_auth","title":"授权标题","auth_url":"https://...","user_code":"可选设备码，没有则空串","instructions":"给用户的简明操作指引","callback_port":null,"callback_mode":"none|capture|forward","message":"请在弹出的窗口中点击打开浏览器完成授权。"}
   - 若服务端 CLI 输出的是 `--no-browser` 模式（提示用户粘贴 redirected URL / Callback URL，例如阿里云 `aliyun configure --mode OAuth --no-browser`），务必把 `callback_mode` 设为 `"capture"` 且 `callback_port` 设为回调端口（如 `12345`），拾光会自动在本机拦截跳转并回传回调链接。
   - 若服务端 CLI 自己在远端监听 `localhost:<port>` 等待回调，把 `callback_mode` 设为 `"forward"` 且填 `callback_port`。
   - 一旦 `detected_urls` 里已经出现真实的外部授权链接（如 `https://signin.aliyun.com/...`、`https://github.com/login/device`、`https://open.feishu.cn/...`），必须立刻调用 `browser_auth`，严禁只用纯文本贴链接或继续盲目发命令！
7. 向用户提问或收集登录凭据（例如 AK/SK、App ID/App Secret、API Key、Region 等）：
   {"action":"ask_user","message":"向用户说明需要哪些信息","input_fields":[{"key":"access_key_id","label":"AccessKey ID","placeholder":"LTAI...","secret":false},{"key":"access_key_secret","label":"AccessKey Secret","placeholder":"输入密钥","secret":true}]}
   - input_fields 可为空数组（普通文字问答时）。
8. 探测并验真云端登录状态（当你认为已经配置或授权完成时，务必先调用 probe_server 验真！）：
   {"action":"probe_server","message":"正在验证云端登录状态..."}
9. 结束当前对话（仅当已验真成功或确实无法继续时使用）：
   {"action":"finish","message":"给用户的清晰总结"}

关键策略：
- 首轮若看到服务端 `installed: false`，直接先执行 `install_server`，不要让用户等。
- 若服务端已安装且 `auth_ok: true`，可直接执行 `probe_server` 确认后结束。
- 对于支持浏览器授权的 CLI（如 gh / bl / lark-cli），若输出中检测到授权 URL 或设备码，立刻调用 `browser_auth` 弹窗，不要只把链接贴在纯文本里！
- 不要把用户提供的密钥明文回显在 `message` 中。
- 严格只输出合法 JSON 对象。"#;

pub async fn run_login_chat_step(
    app: &AppHandle,
    req: CliLoginChatStepRequest,
) -> Result<CliLoginChatStepResponse> {
    let (spec, llm_cfg) = {
        let state = app.state::<crate::AppState>();
        let spec = cli_sync::load_local_specs(&state.db)
            .into_iter()
            .find(|s| s.id == req.tool_id)
            .ok_or_else(|| anyhow!("未找到 CLI 定义: {}", req.tool_id))?;
        let settings = crate::commands::load_settings(&state.db);
        crate::commands::ensure_profile_usable(&settings, &settings.active_llm_profile_id)?;
        if settings.api_key.trim().is_empty() {
            bail!("请先在「设置」中配置 AI 模型 API Key");
        }
        let cfg = crate::llm::client::LlmConfig::new(
            &settings.base_url,
            &settings.api_key,
            &settings.model,
        );
        (spec, cfg)
    };

    let target_account_id = req
        .account_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default")
        .to_string();
    let target_account_label = req
        .account_label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(if target_account_id == "default" {
            "默认账户"
        } else {
            target_account_id.as_str()
        })
        .to_string();

    let mut session_id = req.login_session_id.clone();
    let mut activity_log: Vec<String> = Vec::new();
    let mut observations: Vec<String> = Vec::new();

    // 首次拉取服务端安装状态与目标账户状态（避免因其他账户已登录导致误判目标账户已登录）
    let mut latest_server_status: Option<CliRuntimeStatus> = None;
    let mut latest_account: Option<CliAccountProfile> = None;
    if let Ok(probe) = cli_sync::probe_both(app, &spec.id).await {
        latest_server_status = probe.server.clone();
    }
    if latest_server_status.as_ref().is_some_and(|s| s.installed) {
        if let Ok(acc) = cli_sync::probe_server_account(app, &spec.id, &target_account_id).await {
            latest_account = Some(acc);
        }
    }

    // 若当前已有活跃交互式登录会话，先把最新输出带给 AI
    let mut latest_session_snap: Option<CliLoginSessionSnapshot> = None;
    if let Some(ref sid) = session_id {
        if let Ok(snap) = cli_sync::read_server_login_session(app, sid).await {
            latest_session_snap = Some(snap);
        }
    }

    let http = reqwest::Client::new();
    let max_rounds = 24usize;

    let emit_progress = |step_text: &str| {
        let _ = app.emit(
            "cloud-cli-login-progress",
            json!({
                "tool_id": spec.id,
                "account_id": target_account_id,
                "text": step_text,
            }),
        );
    };

    for _round in 0..max_rounds {
        let recent_obs: Vec<String> = if observations.len() > 16 {
            observations[observations.len() - 16..].to_vec()
        } else {
            observations.clone()
        };
        let context_blob = build_step_context(
            &spec,
            &target_account_id,
            &target_account_label,
            latest_account.as_ref(),
            latest_server_status.as_ref(),
            latest_session_snap.as_ref(),
            &req.messages,
            &recent_obs,
        );
        let body = json!({
            "model": llm_cfg.model,
            "stream": true,
            "messages": [
                { "role": "system", "content": SYSTEM_PROMPT },
                { "role": "user", "content": context_blob }
            ]
        });

        let cancel = tokio_util::sync::CancellationToken::new();
        let resp = tokio::time::timeout(
            Duration::from_secs(90),
            crate::llm::client::stream_chat(&http, &llm_cfg, &body, &cancel, |_| {}, |_| {}),
        )
        .await
        .map_err(|_| anyhow!("AI 响应超时，请重试"))??;

        let step = parse_ai_json(&resp.content)?;
        let action = step
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("ask_user");
        let msg = step
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();

        match action {
            "install_server" => {
                let note = if msg.is_empty() {
                    format!("正在服务端安装 {}", spec.name)
                } else {
                    msg
                };
                emit_progress(&note);
                activity_log.push(note);
                match cli_sync::install_on_server(app, &spec.id).await {
                    Ok(res) => {
                        latest_server_status = Some(res.status.clone());
                        observations.push(format!(
                            "[install_server] success={} installed={} auth_ok={} version='{}'\nstdout:\n{}\nstderr:\n{}",
                            res.success,
                            res.status.installed,
                            res.status.auth_ok,
                            res.status.version,
                            truncate(&res.stdout, 1500),
                            truncate(&res.stderr, 1500)
                        ));
                    }
                    Err(e) => {
                        observations.push(format!("[install_server] error: {e}"));
                    }
                }
            }
            "exec_server" => {
                let cmd = step
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if cmd.is_empty() {
                    observations.push("[exec_server] error: command 为空".into());
                    continue;
                }
                let note = if msg.is_empty() {
                    format!("执行服务端命令: {}", truncate(cmd, 80))
                } else {
                    msg
                };
                emit_progress(&note);
                activity_log.push(note);
                match cli_sync::exec_on_server(
                    app,
                    &spec.id,
                    cmd,
                    Some(&target_account_id),
                    Some(60),
                )
                .await
                {
                    Ok(res) => {
                        observations.push(format!(
                            "[exec_server] cmd='{}' success={} exit_code={:?}\nstdout:\n{}\nstderr:\n{}",
                            truncate(cmd, 120),
                            res.success,
                            res.exit_code,
                            truncate(&res.stdout, 2000),
                            truncate(&res.stderr, 1500)
                        ));
                    }
                    Err(e) => {
                        observations.push(format!("[exec_server] error: {e}"));
                    }
                }
            }
            "start_login" => {
                let cmd = step
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if cmd.is_empty() {
                    observations.push("[start_login] error: command 为空".into());
                    continue;
                }
                if let Some(old_sid) = session_id.take() {
                    let _ = cli_sync::stop_server_login_session(app, &old_sid).await;
                }
                let note = if msg.is_empty() {
                    format!("启动云端交互式登录: {}", truncate(cmd, 80))
                } else {
                    msg
                };
                emit_progress(&note);
                activity_log.push(note);
                match cli_sync::start_server_login_session(
                    app,
                    &spec.id,
                    Some(&target_account_id),
                    cmd,
                )
                .await
                {
                    Ok(mut snap) => {
                        session_id = Some(snap.session_id.clone());
                        // 若交互式 CLI（如 Node.js 系或网络拉取 OAuth URL）首屏还没输出完，自动多等 1.2s 补读一次，省掉多余 LLM 轮次
                        if snap.running
                            && snap.detected_urls.is_empty()
                            && snap.output.trim().len() < 40
                        {
                            tokio::time::sleep(Duration::from_millis(1200)).await;
                            if let Ok(fresh) =
                                cli_sync::read_server_login_session(app, &snap.session_id).await
                            {
                                snap = fresh;
                            }
                        }
                        observations.push(format_session_observation("start_login", &snap));
                        latest_session_snap = Some(snap);
                    }
                    Err(e) => {
                        observations.push(format!("[start_login] error: {e}"));
                    }
                }
            }
            "read_login" => {
                let Some(ref sid) = session_id else {
                    observations.push("[read_login] 当前没有活跃的交互登录会话".into());
                    continue;
                };
                let wait_ms = step
                    .get("wait_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(1500)
                    .clamp(300, 5000);
                emit_progress(if msg.is_empty() {
                    "正在读取云端登录输出…"
                } else {
                    msg.as_str()
                });
                tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                match cli_sync::read_server_login_session(app, sid).await {
                    Ok(snap) => {
                        observations.push(format_session_observation("read_login", &snap));
                        latest_session_snap = Some(snap);
                    }
                    Err(e) => {
                        observations.push(format!("[read_login] error: {e}"));
                    }
                }
            }
            "send_input" => {
                let Some(ref sid) = session_id else {
                    observations.push("[send_input] 当前没有活跃的交互登录会话".into());
                    continue;
                };
                let input = step.get("input").and_then(Value::as_str).unwrap_or("");
                let append_nl = step
                    .get("append_newline")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let note = if msg.is_empty() {
                    "向云端登录会话提交输入".into()
                } else {
                    msg
                };
                emit_progress(&note);
                activity_log.push(note);
                let prev_len = latest_session_snap
                    .as_ref()
                    .map(|s| s.output.len())
                    .unwrap_or(0);
                match cli_sync::send_server_login_input(app, sid, input, append_nl).await {
                    Ok(mut snap) => {
                        // 提交输入后若远端 CLI 仍在请求 OAuth 接口未输出新内容，自动再等 1.2s 补读一次
                        if snap.running && snap.output.len() <= prev_len + 8 {
                            tokio::time::sleep(Duration::from_millis(1200)).await;
                            if let Ok(fresh) = cli_sync::read_server_login_session(app, sid).await {
                                snap = fresh;
                            }
                        }
                        observations.push(format_session_observation("send_input", &snap));
                        latest_session_snap = Some(snap);
                    }
                    Err(e) => {
                        observations.push(format!("[send_input] error: {e}"));
                    }
                }
            }
            "browser_auth" => {
                let mut auth_url = step
                    .get("auth_url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if auth_url.is_empty() {
                    if let Some(u) = first_external_url(latest_session_snap.as_ref()) {
                        auth_url = u;
                    }
                }
                let user_code = step
                    .get("user_code")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let title = step
                    .get("title")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("{} 云端浏览器授权", spec.name));
                let instructions = step
                    .get("instructions")
                    .and_then(Value::as_str)
                    .unwrap_or("请点击下方按钮在浏览器中完成登录授权。")
                    .trim()
                    .to_string();
                let callback_port = step
                    .get("callback_port")
                    .and_then(Value::as_u64)
                    .and_then(|p| u16::try_from(p).ok())
                    .or_else(|| {
                        latest_session_snap
                            .as_ref()
                            .and_then(|s| s.callback_ports.first().copied())
                    });
                let explicit_mode = step
                    .get("callback_mode")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                let wants_capture = explicit_mode == "capture"
                    || (explicit_mode.is_empty() && session_expects_pasted_callback(latest_session_snap.as_ref()));
                let callback_mode = if callback_port.is_some() && wants_capture {
                    "capture".to_string()
                } else if callback_port.is_some() {
                    "forward".to_string()
                } else {
                    "none".to_string()
                };

                let (forward_active, forward_note) = match (callback_mode.as_str(), callback_port) {
                    ("capture", Some(port)) => try_start_callback_capture(app, port),
                    ("forward", Some(port)) => try_start_callback_forward(app, port),
                    _ => (false, String::new()),
                };

                let assistant_message = if msg.is_empty() {
                    format!("已为你弹出 {} 授权窗口，请在浏览器完成登录授权。", spec.name)
                } else {
                    msg
                };

                return Ok(CliLoginChatStepResponse {
                    assistant_message,
                    status: "need_browser_auth".into(),
                    login_session_id: session_id,
                    browser_auth: Some(CliLoginBrowserAuth {
                        title,
                        auth_url,
                        user_code,
                        instructions,
                        callback_port,
                        callback_mode,
                        forward_active,
                        forward_note,
                    }),
                    input_fields: Vec::new(),
                    activity_log,
                    server_status: latest_server_status,
                    skill_sync: None,
                });
            }
            "probe_server" => {
                let note = if msg.is_empty() {
                    format!("验证 {}（账户：{}）云端登录状态", spec.name, target_account_label)
                } else {
                    msg
                };
                emit_progress(&note);
                activity_log.push(note);
                match cli_sync::probe_server_account(app, &spec.id, &target_account_id).await {
                    Ok(acc) => {
                        latest_account = Some(acc.clone());
                        if let Ok(probe) = cli_sync::probe_both(app, &spec.id).await {
                            latest_server_status = probe.server;
                        }
                        if acc.auth_ok {
                            if let Some(sid) = session_id.take() {
                                let _ = cli_sync::stop_server_login_session(app, &sid).await;
                            }
                            stop_all_callback_forwards();
                            let skill_sync = cli_sync::sync_skills_for_tool_async(app, &spec.id).await.ok();
                            let skill_note = skill_sync
                                .as_ref()
                                .map(|s| format!("\n{}", s.message))
                                .unwrap_or_default();
                            let ident_part = if acc.identity.is_empty() {
                                String::new()
                            } else {
                                format!("（{}）", acc.identity)
                            };
                            return Ok(CliLoginChatStepResponse {
                                assistant_message: format!(
                                    "{} 账户「{}」{} 云端登录验证成功！{}\n\n已将该账户纳入云端多账户管理。",
                                    spec.name, target_account_label, ident_part, skill_note
                                ),
                                status: "completed".into(),
                                login_session_id: None,
                                browser_auth: None,
                                input_fields: Vec::new(),
                                activity_log,
                                server_status: latest_server_status,
                                skill_sync,
                            });
                        }
                        observations.push(format!(
                            "[probe_server] account={} auth_ok={} message='{}'",
                            acc.id, acc.auth_ok, acc.message
                        ));
                    }
                    Err(e) => {
                        observations.push(format!("[probe_server] error: {e}"));
                    }
                }
            }
            "finish" => {
                // 结束前强制按目标账户验真一次，避免误判或漏同步多账户 Skill
                if let Ok(acc) = cli_sync::probe_server_account(app, &spec.id, &target_account_id).await {
                    if acc.auth_ok {
                        if let Some(sid) = session_id.take() {
                            let _ = cli_sync::stop_server_login_session(app, &sid).await;
                        }
                        stop_all_callback_forwards();
                        let skill_sync = cli_sync::sync_skills_for_tool_async(app, &spec.id).await.ok();
                        let skill_note = skill_sync
                            .as_ref()
                            .map(|s| format!("\n\n{}", s.message))
                            .unwrap_or_default();
                        return Ok(CliLoginChatStepResponse {
                            assistant_message: format!(
                                "{}{}",
                                if msg.is_empty() {
                                    format!("{} 账户「{}」云端登录已完成并验证通过！", spec.name, target_account_label)
                                } else {
                                    msg
                                },
                                skill_note
                            ),
                            status: "completed".into(),
                            login_session_id: None,
                            browser_auth: None,
                            input_fields: Vec::new(),
                            activity_log,
                            server_status: latest_server_status,
                            skill_sync,
                        });
                    }
                }
                return Ok(CliLoginChatStepResponse {
                    assistant_message: if msg.is_empty() {
                        "本次登录尚未验证通过，你可以继续告诉我报错或重新尝试。".into()
                    } else {
                        msg
                    },
                    status: "need_user_input".into(),
                    login_session_id: session_id,
                    browser_auth: None,
                    input_fields: Vec::new(),
                    activity_log,
                    server_status: latest_server_status,
                    skill_sync: None,
                });
            }
            _ => {
                // 兜底保护：如果本轮登录会话里已经产出真实外部授权链接，而模型误选了 ask_user，直接自动弹浏览器授权窗！
                if let Some(ext_url) = first_external_url(latest_session_snap.as_ref()) {
                    let already_sent_in_msg = req
                        .messages
                        .iter()
                        .any(|m| m.content.contains("callback_url") || m.content.contains("已完成浏览器授权"));
                    if !already_sent_in_msg {
                        let port = latest_session_snap
                            .as_ref()
                            .and_then(|s| s.callback_ports.first().copied());
                        let wants_capture = session_expects_pasted_callback(latest_session_snap.as_ref());
                        let callback_mode = if port.is_some() && wants_capture {
                            "capture".to_string()
                        } else if port.is_some() {
                            "forward".to_string()
                        } else {
                            "none".to_string()
                        };
                        let (forward_active, forward_note) = match (callback_mode.as_str(), port) {
                            ("capture", Some(p)) => try_start_callback_capture(app, p),
                            ("forward", Some(p)) => try_start_callback_forward(app, p),
                            _ => (false, String::new()),
                        };
                        let user_code = latest_session_snap
                            .as_ref()
                            .and_then(|s| s.detected_codes.first().cloned())
                            .unwrap_or_default();
                        return Ok(CliLoginChatStepResponse {
                            assistant_message: if msg.is_empty() {
                                format!("已检测到 {} 浏览器授权链接，请点击弹窗按钮完成登录授权。", spec.name)
                            } else {
                                msg
                            },
                            status: "need_browser_auth".into(),
                            login_session_id: session_id,
                            browser_auth: Some(CliLoginBrowserAuth {
                                title: format!("{} 云端浏览器授权", spec.name),
                                auth_url: ext_url,
                                user_code,
                                instructions: "请点击下方「去浏览器授权」完成登录，授权后拾光会自动接收回调并继续验证。".into(),
                                callback_port: port,
                                callback_mode,
                                forward_active,
                                forward_note,
                            }),
                            input_fields: Vec::new(),
                            activity_log,
                            server_status: latest_server_status,
                            skill_sync: None,
                        });
                    }
                }
                // ask_user
                let input_fields: Vec<CliLoginInputField> = step
                    .get("input_fields")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| serde_json::from_value::<CliLoginInputField>(v.clone()).ok())
                            .collect()
                    })
                    .unwrap_or_default();
                return Ok(CliLoginChatStepResponse {
                    assistant_message: if msg.is_empty() {
                        format!("请提供完成 {} 云端登录所需的配置信息。", spec.name)
                    } else {
                        msg
                    },
                    status: "need_user_input".into(),
                    login_session_id: session_id,
                    browser_auth: None,
                    input_fields,
                    activity_log,
                    server_status: latest_server_status,
                    skill_sync: None,
                });
            }
        }
    }

    // 达到本轮自治上限：优雅交回用户，不报错崩溃
    Ok(CliLoginChatStepResponse {
        assistant_message: "我已在服务端执行了多步操作，但仍在等待登录完成。你可以回复“继续检查”或补充所需信息。".into(),
        status: "need_user_input".into(),
        login_session_id: session_id,
        browser_auth: None,
        input_fields: Vec::new(),
        activity_log,
        server_status: latest_server_status,
        skill_sync: None,
    })
}

fn build_step_context(
    spec: &CliToolSpec,
    account_id: &str,
    account_label: &str,
    account_status: Option<&CliAccountProfile>,
    server_status: Option<&CliRuntimeStatus>,
    session_snap: Option<&CliLoginSessionSnapshot>,
    messages: &[CliLoginChatMessage],
    observations: &[String],
) -> String {
    let payload = json!({
        "target_cli": {
            "id": spec.id,
            "name": spec.name,
            "binary": spec.binary,
            "install_strategy": spec.install_strategy,
            "verify_cmd": spec.verify_cmd,
            "auth_check_cmd": spec.auth_check_cmd,
            "login_hint": spec.login_hint,
        },
        "target_account": {
            "account_id": account_id,
            "account_label": account_label,
            "isolated_home_note": "服务端已自动将当前会话的 HOME 隔离到此账户独立目录，互不影响其他账户，直接按默认 profile 登录即可。",
            "current_status": account_status,
        },
        "server_status": server_status,
        "active_login_session": session_snap.map(|s| json!({
            "session_id": s.session_id,
            "account_id": s.account_id,
            "running": s.running,
            "exit_code": s.exit_code,
            "detected_urls": s.detected_urls,
            "detected_codes": s.detected_codes,
            "callback_ports": s.callback_ports,
            "output_tail": tail_str(&s.output, 2500),
        })),
        "conversation": messages,
        "recent_server_observations": observations,
    });
    payload.to_string()
}

fn format_session_observation(tag: &str, snap: &CliLoginSessionSnapshot) -> String {
    format!(
        "[{tag}] session={} running={} exit_code={:?} urls={:?} codes={:?} callback_ports={:?}\noutput_tail:\n{}",
        snap.session_id,
        snap.running,
        snap.exit_code,
        snap.detected_urls,
        snap.detected_codes,
        snap.callback_ports,
        tail_str(&snap.output, 2200)
    )
}

fn parse_ai_json(raw: &str) -> Result<Value> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .unwrap_or(trimmed);
    let stripped = stripped.trim().strip_suffix("```").unwrap_or(stripped).trim();
    if let Ok(v) = serde_json::from_str::<Value>(stripped) {
        if v.is_object() {
            return Ok(v);
        }
    }
    if let (Some(start), Some(end)) = (stripped.find('{'), stripped.rfind('}')) {
        if end > start {
            if let Ok(v) = serde_json::from_str::<Value>(&stripped[start..=end]) {
                if v.is_object() {
                    return Ok(v);
                }
            }
        }
    }
    // 兜底：若模型直接输出普通中文回复，包装为 ask_user，不让前端报解析错
    Ok(json!({
        "action": "ask_user",
        "message": stripped
    }))
}

fn first_external_url(snap: Option<&CliLoginSessionSnapshot>) -> Option<String> {
    let s = snap?;
    s.detected_urls
        .iter()
        .find(|u| {
            !u.starts_with("http://127.0.0.1")
                && !u.starts_with("http://localhost")
                && !u.starts_with("https://127.0.0.1")
                && !u.starts_with("https://localhost")
        })
        .cloned()
}

fn session_expects_pasted_callback(snap: Option<&CliLoginSessionSnapshot>) -> bool {
    let Some(s) = snap else {
        return false;
    };
    let lower = s.output.to_ascii_lowercase();
    s.command.contains("--no-browser")
        || lower.contains("paste the entire redirected url")
        || lower.contains("callback url")
        || lower.contains("粘贴回调")
}

fn truncate(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn tail_str(s: &str, max_chars: usize) -> String {
    let total = s.chars().count();
    if total <= max_chars {
        s.to_string()
    } else {
        s.chars().skip(total - max_chars).collect()
    }
}
