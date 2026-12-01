//! 拾光服务端模式（Server Mode）：
//! - 模式切换（local / server）与离线降级
//! - 全量配置与资产双向增量同步（聊天记录严格留本地）
//! - 复用 ServerHub 的一键自部署服务端
//! - 按需上下文快照继承的任务委托
//! - 外部 CLI 跨端同步安装与凭据同步
//! - 双端定时任务区分调度（server 7x24 vs local_device 本机绑定）

pub mod cli_sync;
pub mod delegation;
pub mod deploy;
pub mod scheduler;
pub mod sync;

use crate::db::Db;
use anyhow::{anyhow, Result};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use shiguang_protocol::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::Notify;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudModeConfig {
    /// "local" | "server"
    pub app_mode: String,
    pub server_url: String,
    pub device_id: String,
    pub device_name: String,
    pub device_token: String,
    pub server_id: String,
    pub auto_sync: bool,
    pub last_pulled_rev: i64,
    pub last_synced_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudStatusSnapshot {
    pub config: CloudModeConfig,
    pub connected: bool,
    pub pending_outbox: i64,
    pub last_error: Option<String>,
    pub server_health: Option<HealthResponse>,
}

pub struct CloudHub {
    pub http: reqwest::Client,
    pub connected: AtomicBool,
    pub last_error: Mutex<Option<String>>,
    pub last_health: Mutex<Option<HealthResponse>>,
    ws_cancel: Mutex<Option<CancellationToken>>,
    pub push_notify: Arc<Notify>,
}

impl Default for CloudHub {
    fn default() -> Self {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .expect("init cloud reqwest client");
        Self {
            http,
            connected: AtomicBool::new(false),
            last_error: Mutex::new(None),
            last_health: Mutex::new(None),
            ws_cancel: Mutex::new(None),
            push_notify: Arc::new(Notify::new()),
        }
    }
}

pub fn load_config(db: &Db) -> CloudModeConfig {
    let get = |k: &str, d: &str| -> String {
        db.get_setting(k)
            .ok()
            .flatten()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| d.to_string())
    };
    let device_id = match db.get_setting("cloud_device_id").ok().flatten() {
        Some(id) if !id.trim().is_empty() => id,
        _ => {
            let id = format!("win-{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
            let _ = db.set_setting("cloud_device_id", &id);
            id
        }
    };
    let default_name = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "Windows 桌面拾光".into());
    let app_mode = match get("app_mode", "local").as_str() {
        "server" => "server".to_string(),
        _ => "local".to_string(),
    };
    let last_pulled_rev = db
        .cloud_meta_get("last_pulled_rev")
        .ok()
        .flatten()
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);
    let last_synced_at = db
        .cloud_meta_get("last_synced_at")
        .ok()
        .flatten()
        .unwrap_or_default();
    let server_id = db
        .cloud_meta_get("server_id")
        .ok()
        .flatten()
        .unwrap_or_default();

    CloudModeConfig {
        app_mode,
        server_url: get("cloud_server_url", ""),
        device_id,
        device_name: get("cloud_device_name", &default_name),
        device_token: get("cloud_device_token", ""),
        server_id,
        auto_sync: get("cloud_auto_sync", "true") == "true",
        last_pulled_rev,
        last_synced_at,
    }
}

pub fn is_server_mode(db: &Db) -> bool {
    let cfg = load_config(db);
    cfg.app_mode == "server" && !cfg.server_url.trim().is_empty() && !cfg.device_token.trim().is_empty()
}

pub fn normalize_server_url(raw: &str) -> String {
    raw.trim().trim_end_matches('/').to_string()
}

impl CloudHub {
    pub fn set_error(&self, err: Option<String>) {
        *self.last_error.lock().unwrap() = err;
    }

    pub fn snapshot(&self, db: &Db) -> CloudStatusSnapshot {
        CloudStatusSnapshot {
            config: load_config(db),
            connected: self.connected.load(Ordering::SeqCst),
            pending_outbox: db.cloud_outbox_count().unwrap_or(0),
            last_error: self.last_error.lock().unwrap().clone(),
            server_health: self.last_health.lock().unwrap().clone(),
        }
    }

    /// 根据当前 `app_mode` 启动或停止后台 WebSocket + 自动同步循环。
    pub fn restart_runtime(&self, app: &AppHandle) {
        if let Some(prev) = self.ws_cancel.lock().unwrap().take() {
            prev.cancel();
        }
        self.connected.store(false, Ordering::SeqCst);
        let state = app.state::<crate::AppState>();
        let cfg = load_config(&state.db);
        if cfg.app_mode != "server"
            || cfg.server_url.trim().is_empty()
            || cfg.device_token.trim().is_empty()
        {
            self.set_error(None);
            let _ = app.emit("cloud-status-changed", self.snapshot(&state.db));
            return;
        }
        let cancel = CancellationToken::new();
        *self.ws_cancel.lock().unwrap() = Some(cancel.clone());
        let app_ws = app.clone();
        let cancel_ws = cancel.clone();
        tauri::async_runtime::spawn(async move {
            ws_loop(app_ws, cancel_ws).await;
        });

        let app_push = app.clone();
        let notify = self.push_notify.clone();
        tauri::async_runtime::spawn(async move {
            outbox_loop(app_push, notify, cancel).await;
        });
    }
}

/// 启动时初始化内置 CLI 配方、启动本地定时任务调度器，并在服务端模式下建立 WS 连接。
pub fn spawn_background(app: AppHandle) {
    let state = app.state::<crate::AppState>();
    let _ = cli_sync::seed_builtin_cli_tools(&state.db);
    scheduler::spawn_local_scheduler(app.clone());
    state.cloud.restart_runtime(&app);
}

async fn outbox_loop(app: AppHandle, notify: Arc<Notify>, cancel: CancellationToken) {
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = notify.notified() => {
                // 800ms 防抖合并同一实体的连续修改
                tokio::time::sleep(std::time::Duration::from_millis(800)).await;
            }
            _ = tokio::time::sleep(std::time::Duration::from_secs(45)) => {}
        }
        if cancel.is_cancelled() {
            break;
        }
        let _ = sync::flush_outbox(&app).await;
    }
}

async fn ws_loop(app: AppHandle, cancel: CancellationToken) {
    let mut backoff_secs = 2u64;
    loop {
        if cancel.is_cancelled() {
            break;
        }
        let cfg = {
            let state = app.state::<crate::AppState>();
            load_config(&state.db)
        };
        if cfg.app_mode != "server" || cfg.server_url.is_empty() || cfg.device_token.is_empty() {
            break;
        }

        // 先尝试拉取健康检查 + 增量同步 + flush outbox
        let _ = refresh_health(&app).await;
        let _ = sync::flush_outbox(&app).await;
        let _ = sync::pull_remote(&app).await;

        let ws_url = build_ws_url(&cfg.server_url, &cfg.device_token);
        match tokio_tungstenite::connect_async(&ws_url).await {
            Ok((ws_stream, _)) => {
                backoff_secs = 2;
                {
                    let state = app.state::<crate::AppState>();
                    state.cloud.connected.store(true, Ordering::SeqCst);
                    state.cloud.set_error(None);
                    let _ = app.emit("cloud-status-changed", state.cloud.snapshot(&state.db));
                }
                let (mut sink, mut stream) = ws_stream.split();
                let mut ping_interval = tokio::time::interval(std::time::Duration::from_secs(25));
                loop {
                    tokio::select! {
                        _ = cancel.cancelled() => {
                            let _ = sink.close().await;
                            break;
                        }
                        _ = ping_interval.tick() => {
                            let ping = serde_json::to_string(&WsClientEvent::Ping).unwrap_or_default();
                            if sink.send(Message::Text(ping.into())).await.is_err() {
                                break;
                            }
                        }
                        msg = stream.next() => {
                            match msg {
                                Some(Ok(Message::Text(txt))) => {
                                    if let Ok(ev) = serde_json::from_str::<WsServerEvent>(&txt) {
                                        handle_ws_event(&app, ev).await;
                                    }
                                }
                                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                                _ => {}
                            }
                        }
                    }
                }
                {
                    let state = app.state::<crate::AppState>();
                    state.cloud.connected.store(false, Ordering::SeqCst);
                    let _ = app.emit("cloud-status-changed", state.cloud.snapshot(&state.db));
                }
            }
            Err(e) => {
                let state = app.state::<crate::AppState>();
                state.cloud.connected.store(false, Ordering::SeqCst);
                state.cloud.set_error(Some(format!("服务端离线（已降级本地缓存）: {e}")));
                let _ = app.emit("cloud-status-changed", state.cloud.snapshot(&state.db));
            }
        }

        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(std::time::Duration::from_secs(backoff_secs)) => {}
        }
        backoff_secs = (backoff_secs * 2).min(30);
    }
}

fn build_ws_url(server_url: &str, token: &str) -> String {
    let base = normalize_server_url(server_url);
    let ws_base = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        format!("ws://{base}")
    };
    format!("{ws_base}/api/v1/ws?token={}", urlencoding_simple(token))
}

fn urlencoding_simple(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

async fn handle_ws_event(app: &AppHandle, ev: WsServerEvent) {
    let my_device_id = {
        let state = app.state::<crate::AppState>();
        load_config(&state.db).device_id
    };
    match ev {
        WsServerEvent::Hello { latest_rev, .. } => {
            let local_rev = {
                let state = app.state::<crate::AppState>();
                load_config(&state.db).last_pulled_rev
            };
            if latest_rev > local_rev {
                let _ = sync::pull_remote(app).await;
            }
        }
        WsServerEvent::SyncDirty { source_device_id, .. } => {
            if source_device_id != my_device_id {
                let _ = sync::pull_remote(app).await;
            }
        }
        WsServerEvent::TaskUpdated {
            task_id,
            origin_device_id,
            origin_session_id,
            status,
            summary,
        } => {
            let _ = app.emit(
                "cloud-task-updated",
                serde_json::json!({
                    "task_id": task_id,
                    "status": status,
                    "summary": summary
                }),
            );
            // 仅将归属本机且已结束/受阻的委托任务自动通过 chat_queue 回流原会话
            if origin_device_id == my_device_id && origin_session_id > 0 {
                let preview: String = summary.trim().chars().take(400).collect();
                let line = match status.as_str() {
                    "complete" => format!(
                        "服务端委托任务 {task_id} 已完成：{preview}（可用 await_server_task(task_id=\"{task_id}\") 读取完整结果）"
                    ),
                    "blocked" => format!(
                        "服务端委托任务 {task_id} 受阻：{preview}（可用 reply_server_task(task_id=\"{task_id}\") 补充指令继续）"
                    ),
                    "error" => format!(
                        "服务端委托任务 {task_id} 出错：{preview}"
                    ),
                    _ => String::new(),
                };
                if !line.is_empty() {
                    crate::chat_queue::post_event(app, origin_session_id, &line);
                }
            }
        }
        WsServerEvent::TaskNeedsPeer {
            task_id,
            origin_device_id,
            origin_session_id,
            question,
            ..
        } => {
            let _ = app.emit(
                "cloud-task-updated",
                serde_json::json!({
                    "task_id": task_id,
                    "status": "waiting_peer",
                    "summary": question
                }),
            );
            if origin_device_id == my_device_id && origin_session_id > 0 {
                let line = format!(
                    "服务端委托任务 {task_id} 暂停并请求确认/补充信息：{question}（确认后用 reply_server_task(task_id=\"{task_id}\") 回复）"
                );
                crate::chat_queue::post_event(app, origin_session_id, &line);
            }
        }
        WsServerEvent::JobRunReported { run } => {
            let state = app.state::<crate::AppState>();
            if let Ok(raw) = serde_json::to_string(&run) {
                let _ = state.db.save_cloud_job_run(&run.id, &run.job_id, &raw, &run.started_at);
            }
            let _ = app.emit("cloud-schedules-changed", ());
        }
        WsServerEvent::CliStatusUpdated { status } => {
            let _ = app.emit("cloud-cli-changed", status);
        }
        _ => {}
    }
}

pub async fn refresh_health(app: &AppHandle) -> Result<HealthResponse> {
    let (client, url) = {
        let state = app.state::<crate::AppState>();
        let cfg = load_config(&state.db);
        if cfg.server_url.trim().is_empty() {
            anyhow::bail!("尚未配置服务端地址");
        }
        (state.cloud.http.clone(), normalize_server_url(&cfg.server_url))
    };
    let resp = client
        .get(format!("{url}/api/v1/health"))
        .send()
        .await
        .map_err(|e| anyhow!("无法连接服务端: {e}"))?;
    if !resp.status().is_success() {
        anyhow::bail!("服务端健康检查返回 {}", resp.status());
    }
    let health: HealthResponse = resp.json().await?;
    let state = app.state::<crate::AppState>();
    *state.cloud.last_health.lock().unwrap() = Some(health.clone());
    let _ = state.db.cloud_meta_set("server_id", &health.server_id);
    let _ = app.emit("cloud-status-changed", state.cloud.snapshot(&state.db));
    Ok(health)
}

/// 连接并注册到已有服务端，可按策略执行首次同步（merge / push_local / pull_server）并切换为服务端模式。
pub async fn connect_and_switch_mode(
    app: &AppHandle,
    server_url: &str,
    bootstrap_token: &str,
    device_name: Option<&str>,
    initial_strategy: &str,
) -> Result<CloudStatusSnapshot> {
    let url = normalize_server_url(server_url);
    if !url.starts_with("http://") && !url.starts_with("https://") {
        anyhow::bail!("服务端地址必须以 http:// 或 https:// 开头");
    }
    let (client, mut cfg) = {
        let state = app.state::<crate::AppState>();
        (state.cloud.http.clone(), load_config(&state.db))
    };
    if let Some(name) = device_name.map(str::trim).filter(|s| !s.is_empty()) {
        cfg.device_name = name.to_string();
    }
    let req = RegisterDeviceRequest {
        bootstrap_token: bootstrap_token.trim().to_string(),
        device_id: cfg.device_id.clone(),
        device_name: cfg.device_name.clone(),
        platform: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
    };
    let resp = client
        .post(format!("{url}/api/v1/auth/register"))
        .json(&req)
        .send()
        .await
        .map_err(|e| anyhow!("连接服务端注册失败: {e}"))?;
    if !resp.status().is_success() {
        let text = resp.text().await.unwrap_or_default();
        anyhow::bail!("设备注册失败: {text}");
    }
    let reg: RegisterDeviceResponse = resp.json().await?;
    {
        let state = app.state::<crate::AppState>();
        state.db.set_setting("cloud_server_url", &url)?;
        state.db.set_setting("cloud_device_name", &cfg.device_name)?;
        state.db.set_setting("cloud_device_token", &reg.device_token)?;
        state.db.set_setting("app_mode", "server")?;
        state.db.cloud_meta_set("server_id", &reg.server_id)?;
        if initial_strategy == "pull_server" {
            state.db.cloud_meta_set("last_pulled_rev", "0")?;
        }
    }

    match initial_strategy {
        "push_local" => {
            sync::push_all_local(app, true).await?;
        }
        "pull_server" => {
            sync::pull_remote(app).await?;
        }
        _ => {
            // merge: 先拉远端最新，再推本地剩余
            sync::pull_remote(app).await?;
            sync::push_all_local(app, false).await?;
        }
    }

    let _ = refresh_health(app).await;
    let state = app.state::<crate::AppState>();
    state.cloud.restart_runtime(app);
    Ok(state.cloud.snapshot(&state.db))
}

pub fn switch_to_local_mode(app: &AppHandle, clear_token: bool) -> Result<CloudStatusSnapshot> {
    let state = app.state::<crate::AppState>();
    state.db.set_setting("app_mode", "local")?;
    if clear_token {
        state.db.set_setting("cloud_device_token", "")?;
    }
    state.cloud.restart_runtime(app);
    Ok(state.cloud.snapshot(&state.db))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebLoginLink {
    pub url: String,
    pub expires_at: String,
    pub ttl_hours: u64,
}

/// 向服务端签发短期 Web 登录 Token（默认 24 小时），组装一键免密直达链接（使用 `#token=...` 避免泄露给反代日志）。
pub async fn create_web_login_link(app: &AppHandle, ttl_hours: u64) -> Result<WebLoginLink> {
    let (cfg, client) = {
        let state = app.state::<crate::AppState>();
        let cfg = load_config(&state.db);
        if cfg.app_mode != "server" || cfg.server_url.trim().is_empty() || cfg.device_token.trim().is_empty() {
            anyhow::bail!("当前未处于服务端模式或未连接服务端，无法生成 Web 免密链接");
        }
        (cfg, state.cloud.http.clone())
    };
    let hours = ttl_hours.clamp(1, 168);
    let url = normalize_server_url(&cfg.server_url);
    let resp = client
        .post(format!("{url}/api/v1/auth/web-link-token"))
        .bearer_auth(&cfg.device_token)
        .json(&CreateWebLinkTokenRequest { ttl_hours: hours })
        .send()
        .await
        .map_err(|e| anyhow!("请求服务端签发免密链接失败: {e}"))?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        anyhow::bail!("当前部署的服务端版本较旧，尚未支持 24h 免密链接接口，请升级服务器上的 shiguang-server 二进制后重试");
    }
    if !resp.status().is_success() {
        let text = resp.text().await.unwrap_or_default();
        anyhow::bail!("签发免密链接失败: {text}");
    }
    let tok: CreateWebLinkTokenResponse = resp.json().await?;
    Ok(WebLoginLink {
        url: format!("{url}/#token={}", tok.token),
        expires_at: tok.expires_at,
        ttl_hours: tok.ttl_hours,
    })
}

// ---- Tauri IPC Commands ----

#[tauri::command]
pub async fn cloud_create_web_login_link(
    app: AppHandle,
    ttl_hours: Option<u64>,
) -> Result<WebLoginLink, String> {
    create_web_login_link(&app, ttl_hours.unwrap_or(24))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn cloud_get_status(app: AppHandle) -> CloudStatusSnapshot {
    let state = app.state::<crate::AppState>();
    state.cloud.snapshot(&state.db)
}

#[tauri::command]
pub async fn cloud_connect_server(
    app: AppHandle,
    server_url: String,
    bootstrap_token: String,
    device_name: Option<String>,
    initial_strategy: Option<String>,
) -> Result<CloudStatusSnapshot, String> {
    connect_and_switch_mode(
        &app,
        &server_url,
        &bootstrap_token,
        device_name.as_deref(),
        initial_strategy.as_deref().unwrap_or("merge"),
    )
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn cloud_switch_local(app: AppHandle, clear_token: Option<bool>) -> Result<CloudStatusSnapshot, String> {
    switch_to_local_mode(&app, clear_token.unwrap_or(false)).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cloud_sync_now(app: AppHandle, force_push: Option<bool>) -> Result<sync::SyncReport, String> {
    sync::sync_now(&app, force_push.unwrap_or(false))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cloud_probe_deploy_target(
    app: AppHandle,
    server_id: String,
) -> Result<deploy::DeployProbeResult, String> {
    deploy::probe_deploy_target(&app, &server_id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cloud_deploy_server(
    app: AppHandle,
    req: deploy::DeployServerRequest,
) -> Result<deploy::DeployServerResult, String> {
    deploy::deploy_server_to_host(&app, req)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cloud_list_server_tasks(app: AppHandle) -> Result<Vec<ServerTaskSummary>, String> {
    delegation::list_server_tasks(&app)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cloud_get_server_task(app: AppHandle, task_id: String) -> Result<ServerTaskDetail, String> {
    delegation::get_server_task(&app, &task_id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cloud_delegate_session_task(
    app: AppHandle,
    session_id: i64,
    title: String,
    goal: String,
) -> Result<ServerTaskSummary, String> {
    delegation::delegate_to_server(&app, session_id, &title, &goal, None, None)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cloud_reply_server_task(
    app: AppHandle,
    task_id: String,
    message: String,
    session_id: Option<i64>,
    approve_checkpoint: Option<bool>,
) -> Result<(), String> {
    delegation::reply_server_task(&app, &task_id, &message, session_id, approve_checkpoint)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cloud_cancel_server_task(app: AppHandle, task_id: String) -> Result<bool, String> {
    delegation::cancel_server_task(&app, &task_id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cloud_list_cli_tools(app: AppHandle) -> Result<cli_sync::CliOverview, String> {
    cli_sync::get_cli_overview(&app)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cloud_save_cli_tool(app: AppHandle, spec: CliToolSpec) -> Result<CliToolSpec, String> {
    cli_sync::save_cli_tool(&app, spec)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cloud_sync_cli_secrets(
    app: AppHandle,
    tool_id: String,
    env_values: std::collections::BTreeMap<String, String>,
    capture_local_files: Option<bool>,
) -> Result<CliToolSecrets, String> {
    cli_sync::save_and_sync_cli_secrets(&app, &tool_id, env_values, capture_local_files.unwrap_or(true))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cloud_install_server_cli(app: AppHandle, tool_id: String) -> Result<CliInstallResult, String> {
    cli_sync::install_on_server(&app, &tool_id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cloud_probe_cli(app: AppHandle, tool_id: String) -> Result<cli_sync::CliDualProbe, String> {
    cli_sync::probe_both(&app, &tool_id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cloud_list_scheduled_jobs(app: AppHandle) -> Result<scheduler::ScheduledJobsView, String> {
    scheduler::list_jobs_and_runs(&app)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cloud_save_scheduled_job(app: AppHandle, job: ScheduledJob) -> Result<ScheduledJob, String> {
    scheduler::save_scheduled_job(&app, job)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cloud_delete_scheduled_job(app: AppHandle, job_id: String) -> Result<(), String> {
    scheduler::delete_scheduled_job(&app, &job_id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cloud_run_scheduled_job_now(app: AppHandle, job_id: String) -> Result<String, String> {
    scheduler::run_job_now(&app, &job_id)
        .await
        .map_err(|e| e.to_string())
}
