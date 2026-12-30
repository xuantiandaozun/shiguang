//! Loopback bridge used by the stdio MCP sidecar. The random token is stored in the user's app data.
#[path = "mcp_control.rs"]
mod control;
use serde_json::{json, Value};
use std::path::Path;
use tauri::{AppHandle, Manager};
use tokio::{io::{AsyncReadExt, AsyncWriteExt}, net::{TcpListener, TcpStream}};

pub fn spawn(app: AppHandle, app_dir: &Path) {
    let path = app_dir.join("mcp-bridge.json");
    tauri::async_runtime::spawn(async move {
        if let Err(e) = serve(app, path).await { log::warn!("MCP bridge: {e}"); }
    });
}

async fn serve(app: AppHandle, path: std::path::PathBuf) -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let token = uuid::Uuid::new_v4().to_string();
    std::fs::write(&path, json!({"port":port,"token":token}).to_string())?;
    loop {
        let (socket, _) = listener.accept().await?;
        let app = app.clone();
        let token = token.clone();
        tokio::spawn(async move { let _ = handle(socket, app, &token).await; });
    }
}

const MAX_BRIDGE_HEADER_BYTES: usize = 65536;
const MAX_BRIDGE_BODY_BYTES: usize = 4 * 1024 * 1024;

async fn write_http_json(socket: &mut TcpStream, status: &str, body: &Value) -> anyhow::Result<()> {
    let body_text = body.to_string();
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body_text.len()
    );
    socket.write_all(head.as_bytes()).await?;
    socket.write_all(body_text.as_bytes()).await?;
    Ok(())
}

async fn handle(mut socket: TcpStream, app: AppHandle, token: &str) -> anyhow::Result<()> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        let n = socket.read(&mut chunk).await?;
        if n == 0 { return Ok(()); }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") { break i + 4; }
        if buf.len() > MAX_BRIDGE_HEADER_BYTES {
            write_http_json(&mut socket, "431 Request Header Fields Too Large", &json!({"error":"request header too large"})).await?;
            return Ok(());
        }
    };
    let header = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let len: usize = header.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").and_then(|v| v.trim().parse().ok())).unwrap_or(0);
    if len > MAX_BRIDGE_BODY_BYTES {
        write_http_json(&mut socket, "413 Payload Too Large", &json!({"error":"request body exceeds 4 MiB limit"})).await?;
        return Ok(());
    }
    while buf.len() < header_end + len {
        let n = socket.read(&mut chunk).await?;
        if n == 0 { return Ok(()); }
        buf.extend_from_slice(&chunk[..n]);
    }
    let auth = header.lines().any(|l| l.split_once(':').map(|(name, value)| name.eq_ignore_ascii_case("x-shiguang-token") && value.trim() == token).unwrap_or(false));
    let response = if !auth { json!({"error":"unauthorized"}) } else {
        match serde_json::from_slice::<Value>(&buf[header_end..header_end+len]) {
            Ok(request) => match dispatch(&app, &request).await {
                Ok(v) => v,
                Err(e) => json!({"error":e.to_string()}),
            },
            Err(e) => json!({"error":e.to_string()}),
        }
    };
    let status = if auth { "200 OK" } else { "403 Forbidden" };
    write_http_json(&mut socket, status, &response).await?;
    Ok(())
}

fn control_tools(app: &AppHandle, requested: Option<&str>) -> anyhow::Result<Vec<Value>> {
    let state = app.state::<crate::AppState>();
    let snapshot = crate::plugins::snapshot();
    let mut tools = Vec::new();
    for entry in state.db.enabled_tool_registry()? {
        if requested.is_some_and(|name| name != entry.name) { continue; }
        let Some(owner) = control::plugin(&entry.name) else { continue };
        let Some(spec) = snapshot.tool(&entry.name) else { continue };
        if spec.plugin != owner || !snapshot.plugin(owner).is_some_and(|p| p.builtin)
            || spec.executor_kind() != "builtin" || entry.executor_kind != "builtin"
            || snapshot.retired_message(&entry.name).is_some()
            || !crate::llm::tools::tool_condition_met(&state.db, &entry.name) {
            continue;
        }
        let definition = if entry.revision <= 1 { &spec.definition } else { &entry.definition };
        if definition["function"]["name"] == entry.name {
            tools.extend(control::definition(&definition["function"]));
        }
    }
    Ok(tools)
}

fn screenshot_png(app: &AppHandle, name: &str, data: &Value) -> anyhow::Result<String> {
    use base64::Engine as _;
    let (dir, path) = match name {
        "browser_screenshot" => (app.path().app_data_dir()?.join("screenshots"), &data["saved"]),
        "desktop_screenshot" => (crate::tempfs::ensure_temp_dir(app)?.join("desktop"), &data["path"]),
        _ => anyhow::bail!("不是截图工具"),
    };
    // Never turn an arbitrary path in a tool/hook result into an MCP attachment.
    let path = Path::new(path.as_str().unwrap_or_default()).canonicalize()?;
    anyhow::ensure!(path.parent() == Some(dir.canonicalize()?.as_path()) && path.extension().is_some_and(|e| e == "png"), "截图路径无效");
    let bytes = std::fs::read(path)?;
    anyhow::ensure!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"), "截图格式无效");
    Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
}

async fn dispatch(app: &AppHandle, r: &Value) -> anyhow::Result<Value> {
    match r["action"].as_str() {
        Some("control_tool_definitions") => return Ok(json!({"tools": control_tools(app, None)?})),
        Some("control_tool") => {
            let name = r["name"].as_str().unwrap_or_default();
            anyhow::ensure!(!control_tools(app, Some(name))?.is_empty(), "直接操控工具未启用或不在允许范围：{name}");
            anyhow::ensure!(r["arguments"].is_object(), "工具参数必须是对象");
            let cancel = tokio_util::sync::CancellationToken::new();
            let mut data = crate::llm::tools::execute(app, name, &r["arguments"], &cancel, 0).await?;
            let mut image = None;
            if matches!(name, "browser_screenshot" | "desktop_screenshot") {
                let png = screenshot_png(app, name, &data);
                if let Some(obj) = data.as_object_mut() {
                    obj.remove("hint");
                    obj.remove("native_image");
                    match png {
                        Ok(value) => image = Some(value),
                        Err(e) => { obj.insert("image_error".into(), json!(e.to_string())); }
                    }
                }
            }
            return Ok(json!({"data":data,"png":image}));
        }
        _ => {}
    }
    if r.get("action").and_then(Value::as_str) == Some("server_tool_definitions") {
        // 以 MCP 格式返回 servers 插件当前的工具定义，并对仅桌面聊天有效的参数文案做适配。
        let snapshot = crate::plugins::snapshot();
        let tools: Vec<Value> = snapshot
            .tools
            .iter()
            .filter(|t| t.plugin == "servers")
            .map(|t| {
                let mut schema = t.definition["function"]["parameters"].clone();
                let mut description = t.definition["function"]["description"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                if t.name == "wait_remote_task" {
                    description = "等待远程命令或传输任务，默认 25 秒（最长 300 秒），期间定期上报进度，支持长任务续等。若仍为 running，复用原 task_id 继续等待即可，勿重复执行命令或传输；如需主动中止并断开 SSH/SFTP，调用 cancel_remote_task。".into();
                    if let Some(props) = schema.get_mut("properties").and_then(Value::as_object_mut) {
                        if let Some(ts) = props.get_mut("timeout_seconds").and_then(Value::as_object_mut) {
                            ts.insert("maximum".into(), json!(300));
                        }
                        props.remove("mode");
                    }
                } else if matches!(t.name.as_str(), "ssh_exec" | "sftp_upload" | "sftp_download") {
                    if let Some(props) = schema.get_mut("properties").and_then(Value::as_object_mut) {
                        props.remove("notify");
                    }
                }
                json!({
                    "name": t.name,
                    "description": description,
                    "inputSchema": schema,
                })
            })
            .collect();
        return Ok(json!({ "tools": tools }));
    }
    if r.get("action").and_then(Value::as_str) == Some("server_tool") {
        let name = r.get("name").and_then(Value::as_str).unwrap_or("");
        return crate::servers::dispatch(app, name, &r.get("arguments").cloned().unwrap_or_else(|| json!({}))).await;
    }
    match r.get("action").and_then(Value::as_str).unwrap_or("") {
        "device_tool_definitions" => {
            return Ok(json!({ "tools": crate::device_tools::definitions() }));
        }
        "device_tool" => {
            let name = r.get("name").and_then(Value::as_str).unwrap_or("");
            let args = r.get("arguments").cloned().unwrap_or_else(|| json!({}));
            return crate::cloud::device_mcp::dispatch(app, name, &args).await;
        }
        "device_command_start" => {
            let name = r.get("name").and_then(Value::as_str).unwrap_or("");
            let args = r.get("arguments").cloned().unwrap_or_else(|| json!({}));
            return crate::cloud::device_mcp::command_start(app, name, &args).await;
        }
        "device_command_poll" => {
            let job_id = r.get("job_id").and_then(Value::as_str).unwrap_or("");
            let wait_ms = r.get("wait_ms").and_then(Value::as_u64).unwrap_or(3000);
            return crate::cloud::device_mcp::command_poll(app, job_id, wait_ms).await;
        }
        "device_command_cancel" => {
            let job_id = r.get("job_id").and_then(Value::as_str).unwrap_or("");
            return crate::cloud::device_mcp::command_cancel(app, job_id).await;
        }
        "device_command_finish" => {
            let job_id = r.get("job_id").and_then(Value::as_str).unwrap_or("");
            return crate::cloud::device_mcp::command_finish(app, job_id).await;
        }
        "device_transfer_start" => {
            let name = r.get("name").and_then(Value::as_str).unwrap_or("");
            let args = r.get("arguments").cloned().unwrap_or_else(|| json!({}));
            return crate::cloud::device_mcp::transfer_start(app, name, &args).await;
        }
        "device_transfer_poll" => {
            let transfer_id = r.get("transfer_id").and_then(Value::as_str).unwrap_or("");
            return crate::cloud::device_mcp::transfer_poll(transfer_id);
        }
        "device_transfer_cancel" => {
            let transfer_id = r.get("transfer_id").and_then(Value::as_str).unwrap_or("");
            return crate::cloud::device_mcp::transfer_cancel(transfer_id);
        }
        _ => {}
    }
    match r.get("action").and_then(Value::as_str).unwrap_or("") {
        "list_skills" => {
            let query = r.get("query").and_then(Value::as_str);
            let include_disabled = r.get("include_disabled").and_then(Value::as_bool).unwrap_or(false);
            return Ok(app.state::<crate::AppState>().skills.search_for_mcp(query, include_disabled));
        }
        "get_skill" => {
            let name = r.get("name").and_then(Value::as_str).unwrap_or("");
            let resource_path = r.get("resource_path").and_then(Value::as_str);
            return app.state::<crate::AppState>().skills.get_for_mcp(name, resource_path);
        }
        "run_skill_program" => {
            let args = r.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let cancel = tokio_util::sync::CancellationToken::new();
            return crate::llm::tools::execute_skill_program(app, &args, &cancel, 0).await;
        }
        "run_cloud_cli" => {
            let args = r.get("arguments").cloned().unwrap_or_else(|| json!({}));
            anyhow::ensure!(args.is_object(), "工具参数必须是对象");
            let tool_id = args
                .get("tool_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| {
                    !s.is_empty()
                        && s.len() <= 64
                        && s.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                })
                .ok_or_else(|| anyhow::anyhow!("缺少有效的 tool_id"))?;
            let command = args
                .get("command")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow::anyhow!("缺少 command"))?;
            let account = args.get("account").and_then(Value::as_str);
            let timeout_secs = args.get("timeout_secs").and_then(Value::as_u64);
            let res = crate::cloud::cli_sync::exec_on_server(
                app,
                tool_id,
                command,
                account,
                timeout_secs,
            )
            .await?;
            return Ok(serde_json::to_value(res)?);
        }
        _ => {}
    }
    let id = r.get("id").and_then(Value::as_str).unwrap_or("");
    match r.get("action").and_then(Value::as_str).unwrap_or("") {
        "agent_ask" => {
            let kind = r.get("kind").and_then(Value::as_str).unwrap_or("ask");
            return crate::agents::mcp_ask(app, id, kind, r.get("payload").unwrap_or(&Value::Null));
        }
        "agent_poll" => return crate::agents::mcp_poll(app, id, r.get("qid").and_then(Value::as_str).unwrap_or("")),
        // 仅调试构建：脚本驱动外派全流程（scripts/test-agent-runs.mjs），发布版不存在。
        #[cfg(debug_assertions)]
        "debug_agent_tool" => {
            let name = r.get("name").and_then(Value::as_str).unwrap_or("");
            let args = r.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let cancel = tokio_util::sync::CancellationToken::new();
            return crate::agents::execute(app, name, &args, &cancel, 0).await;
        }
        _ => {}
    }
    let value = match r.get("action").and_then(Value::as_str).unwrap_or("") {
        "create" => json!(crate::delegation::create(app,
            r.get("title").and_then(Value::as_str).unwrap_or(""),
            r.get("goal").and_then(Value::as_str).unwrap_or(""),
            r.get("origin").and_then(Value::as_str).unwrap_or("Codex/Cursor"))?),
        "list" => json!(crate::delegation::list(app)?),
        "get" => json!(crate::delegation::get(app, id)?),
        "reply" => json!(crate::delegation::reply(app, id, "external", r.get("content").and_then(Value::as_str).unwrap_or("")).await?),
        "resume" => json!(crate::delegation::resume(app, id, r.get("content").and_then(Value::as_str).unwrap_or("")).await?),
        "cancel" => json!(crate::delegation::cancel(app, id).await?),
        _ => json!({"error":"unknown action"}),
    };
    Ok(value)
}
