//! 拾光服务端模式（Server Mode）：
//! - 模式切换（local / server）与离线降级
//! - 全量配置与资产双向增量同步（聊天记录严格留本地）
//! - 复用 ServerHub 的一键自部署服务端
//! - 按需上下文快照继承的任务委托
//! - 外部 CLI 跨端同步安装与凭据同步
//! - 双端定时任务区分调度（server 7x24 vs local_device 本机绑定）

pub mod cli_login_ai;
pub mod cli_skills;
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
    pub(crate) relay_chat_cancels: Mutex<std::collections::HashMap<String, Arc<CancellationToken>>>,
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
            relay_chat_cancels: Mutex::new(std::collections::HashMap::new()),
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
        invite_token: None,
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
    // 切回单机本地模式时，自动无损还原曾被云化的外部 Skill（从 .cloud-backup 恢复）
    let _ = cli_skills::restore_local_cli_skills(app, None);
    cli_login_ai::stop_all_callback_forwards();
    state.cloud.restart_runtime(app);
    Ok(state.cloud.snapshot(&state.db))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebLoginLink {
    pub url: String,
    pub expires_at: String,
    pub ttl_hours: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceInviteLink {
    pub url: String,
    pub expires_at: String,
    pub ttl_minutes: u64,
    pub synced_items: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceImportResult {
    pub status: CloudStatusSnapshot,
    pub pulled: usize,
    pub pushed: usize,
}

/// 解析一次性设备导入链接（形如 `http(s)://host:port/#invite=sginv_...`）。
pub fn parse_device_import_link(raw: &str) -> Result<(String, String)> {
    let trimmed = raw
        .trim()
        .trim_matches(|c| matches!(c, '"' | '\'' | '<' | '>'));
    if trimmed.is_empty() {
        anyhow::bail!("请粘贴一次性设备导入链接");
    }
    let (before_hash, hash_part) = match trimmed.split_once('#') {
        Some((a, b)) => (a, Some(b)),
        None => (trimmed, None),
    };
    let (base_part, query_part) = match before_hash.split_once('?') {
        Some((a, b)) => (a, Some(b)),
        None => (before_hash, None),
    };

    let mut invite: Option<String> = None;
    let mut saw_web_token = false;
    for segment in [hash_part, query_part].into_iter().flatten() {
        for pair in segment.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                let key = k.trim();
                let val = v.trim();
                if key == "invite" && !val.is_empty() {
                    invite = Some(val.to_string());
                } else if key == "token" && val.starts_with("sgweb_") {
                    saw_web_token = true;
                }
            }
        }
    }

    if let Some(tok) = invite {
        if tok.starts_with("sgweb_") {
            anyhow::bail!(
                "这是 Web 控制台免密链接，仅限浏览器访问，不能用于导入新设备。请在原电脑「云端模式」点击「生成设备导入链接（一次性）」。"
            );
        }
        if !tok.starts_with("sginv_") {
            anyhow::bail!("导入链接中的一次性令牌格式无效（应以 sginv_ 开头）");
        }
        let server_url = normalize_server_url(base_part);
        if !server_url.starts_with("http://") && !server_url.starts_with("https://") {
            anyhow::bail!("导入链接中的服务端地址必须以 http:// 或 https:// 开头");
        }
        return Ok((server_url, tok));
    }

    if saw_web_token {
        anyhow::bail!(
            "这是 Web 控制台免密链接，仅限浏览器访问，不能用于导入新设备。请在原电脑「云端模式」点击「生成设备导入链接（一次性）」。"
        );
    }

    anyhow::bail!("无法识别导入链接，请粘贴原电脑生成的完整链接（形如 http://IP:18790/#invite=sginv_...）");
}

/// 生成一次性新设备导入链接：先将本机最新配置与插件同步到服务端，再签发用完即废的 `sginv_` 令牌。
pub async fn create_device_invite_link(
    app: &AppHandle,
    ttl_minutes: u64,
) -> Result<DeviceInviteLink> {
    let (cfg, client) = {
        let state = app.state::<crate::AppState>();
        let cfg = load_config(&state.db);
        if cfg.app_mode != "server"
            || cfg.server_url.trim().is_empty()
            || cfg.device_token.trim().is_empty()
        {
            anyhow::bail!("当前未处于服务端模式或未连接服务端，无法生成设备导入链接");
        }
        (cfg, state.cloud.http.clone())
    };

    // 生成导入链接前先把本机最新配置、服务器与用户插件推到服务端，避免新电脑导入缺项
    let mut synced_items = sync::flush_outbox(app).await.unwrap_or(0);
    let (pushed, _, _) = sync::push_all_local(app, false).await?;
    synced_items += pushed;

    let mins = ttl_minutes.clamp(5, 1440);
    let url = normalize_server_url(&cfg.server_url);
    let resp = client
        .post(format!("{url}/api/v1/auth/device-invite"))
        .bearer_auth(&cfg.device_token)
        .json(&CreateDeviceInviteRequest { ttl_minutes: mins })
        .send()
        .await
        .map_err(|e| anyhow!("请求服务端签发设备导入链接失败: {e}"))?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        anyhow::bail!(
            "当前部署的服务端版本较旧，尚未支持一次性设备导入链接，请升级服务器上的 shiguang-server 二进制后重试"
        );
    }
    if !resp.status().is_success() {
        let text = resp.text().await.unwrap_or_default();
        anyhow::bail!("签发设备导入链接失败: {text}");
    }
    let res: CreateDeviceInviteResponse = resp.json().await?;
    Ok(DeviceInviteLink {
        url: format!("{url}/#invite={}", res.invite_token),
        expires_at: res.expires_at,
        ttl_minutes: res.ttl_minutes,
        synced_items,
    })
}

/// 在新电脑或重装后的电脑上通过一次性导入链接自动注册设备并拉取全部配置与插件。
pub async fn import_from_device_invite_link(
    app: &AppHandle,
    link: &str,
    device_name: Option<&str>,
    initial_strategy: &str,
) -> Result<DeviceImportResult> {
    let (url, invite_token) = parse_device_import_link(link)?;
    let (client, mut cfg) = {
        let state = app.state::<crate::AppState>();
        (state.cloud.http.clone(), load_config(&state.db))
    };
    if let Some(name) = device_name.map(str::trim).filter(|s| !s.is_empty()) {
        cfg.device_name = name.to_string();
    }
    let req = RegisterDeviceRequest {
        bootstrap_token: String::new(),
        invite_token: Some(invite_token),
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
        .map_err(|e| anyhow!("连接服务端导入失败: {e}"))?;
    if !resp.status().is_success() {
        let text = resp.text().await.unwrap_or_default();
        let msg = serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string))
            .unwrap_or(text);
        anyhow::bail!("导入失败: {msg}");
    }
    let reg: RegisterDeviceResponse = resp.json().await?;
    {
        let state = app.state::<crate::AppState>();
        state.db.set_setting("cloud_server_url", &url)?;
        state.db.set_setting("cloud_device_name", &cfg.device_name)?;
        state.db.set_setting("cloud_device_token", &reg.device_token)?;
        state.db.set_setting("app_mode", "server")?;
        state.db.cloud_meta_set("server_id", &reg.server_id)?;
        // 新设备导入始终从 rev 0 全量拉取服务端配置与插件
        state.db.cloud_meta_set("last_pulled_rev", "0")?;
    }

    let pulled = sync::pull_remote(app).await?;
    let pushed = if initial_strategy == "merge" {
        let (p, _, _) = sync::push_all_local(app, false).await?;
        p
    } else {
        0
    };

    let _ = refresh_health(app).await;
    let state = app.state::<crate::AppState>();
    state.cloud.restart_runtime(app);
    Ok(DeviceImportResult {
        status: state.cloud.snapshot(&state.db),
        pulled,
        pushed,
    })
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

pub(crate) mod device_chat;
pub(crate) mod device_files;
pub(crate) mod device_mcp;

struct DeviceRelayClient {
    http: reqwest::Client,
    base: String,
    token: String,
}

impl DeviceRelayClient {
    fn from_app(app: &AppHandle) -> Result<Self, String> {
        let state = app.state::<crate::AppState>();
        let cfg = load_config(&state.db);
        if cfg.app_mode != "server" || cfg.server_url.trim().is_empty() || cfg.device_token.trim().is_empty() {
            return Err("请先在「云端模式」连接拾光服务端。".into());
        }
        Ok(Self { http: state.cloud.http.clone(), base: normalize_server_url(&cfg.server_url), token: cfg.device_token })
    }

    async fn request(&self, route: &str, body: Option<serde_json::Value>) -> Result<serde_json::Value, String> {
        self.request_with_timeout(route, body, std::time::Duration::from_secs(15)).await
    }

    async fn request_with_timeout(
        &self,
        route: &str,
        body: Option<serde_json::Value>,
        timeout: std::time::Duration,
    ) -> Result<serde_json::Value, String> {
        let url = format!("{}/api/v1/device-relay/{route}", self.base);
        let request = match body {
            Some(body) => self.http.post(url).json(&body),
            None => self.http.get(url),
        };
        let response = request
            .bearer_auth(&self.token)
            .timeout(timeout)
            .send()
            .await
            .map_err(|_| "无法连接拾光服务端".to_string())?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let server_text = response.text().await.unwrap_or_default();
            let trimmed = server_text.trim();
            return Err(match status {
                401 | 403 => "服务端登录已失效，请重新连接".into(),
                404 if route == "devices" => "当前服务端不支持设备管理，请升级服务端".into(),
                404 if route == "client-info" || route == "client-download-link" => {
                    if !trimmed.is_empty() && trimmed.len() <= 200 && !trimmed.starts_with('<') {
                        trimmed.into()
                    } else {
                        "服务端尚未支持或未上传目标设备安装包 (shiguang-device.exe)".into()
                    }
                }
                404 => "设备或任务不存在".into(),
                429 => "设备正忙，请稍后重试".into(),
                502 if route.ends_with("/transfers") => "OSS 中转未配置或签名失败，请检查服务端凭证".into(),
                502 if !trimmed.is_empty() && trimmed.len() <= 200 => trimmed.into(),
                502 => "设备响应无效或设备端需要更新".into(),
                503 => "设备已离线".into(),
                504 => "设备响应超时；操作结果未知，请先刷新核对".into(),
                _ if !trimmed.is_empty() && trimmed.len() <= 200 => trimmed.into(),
                _ => "设备请求失败，请重试".into(),
            });
        }
        response.json().await.map_err(|_| "服务端未返回设备数据，请检查服务端版本".into())
    }

    async fn delete(&self, route: &str) {
        let url = format!("{}/api/v1/device-relay/{route}", self.base);
        let _ = self
            .http
            .delete(url)
            .bearer_auth(&self.token)
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await;
    }
}

#[tauri::command]
pub async fn cloud_relay_devices(app: AppHandle) -> Result<serde_json::Value, String> {
    DeviceRelayClient::from_app(&app)?.request("devices", None).await
}

#[allow(dead_code)]
#[path = "../../../server/shiguang-server/src/device_release.rs"]
mod device_release;

#[tauri::command]
pub async fn cloud_relay_manage(app: AppHandle, action: serde_json::Value) -> Result<serde_json::Value,String> {
    DeviceRelayClient::from_app(&app)?.request("manage",Some(action)).await
}

#[tauri::command]
pub async fn cloud_relay_upload_update(app: AppHandle, path: String, expected_hash: Option<String>) -> Result<serde_json::Value,String> {
    use sha2::{Digest,Sha256};
    let relay=DeviceRelayClient::from_app(&app)?;
    let manifest=tokio::fs::read_to_string(format!("{path}.json")).await.map_err(|_|"缺少同目录的 EXE.json 更新清单")?;
    let signature=tokio::fs::read_to_string(format!("{path}.json.sig")).await.map_err(|_|"缺少同目录的 EXE.json.sig 签名")?;
    let meta=device_release::verify(&manifest,&signature).map_err(|_|"设备端更新清单签名无效")?;
    let Some(expected_hash) = expected_hash else {
        return Ok(serde_json::json!({"version":meta.version,"hash":meta.sha256}));
    };
    if expected_hash != meta.sha256 {return Err("更新清单已变更，请重新选择".into());}
    if tokio::fs::metadata(&path).await.map_err(|_|"无法读取更新包")?.len()!=meta.size {return Err("更新包大小与清单不符".into());}
    let bytes=tokio::fs::read(path).await.map_err(|_|"无法读取更新包")?;
    if format!("{:x}",Sha256::digest(&bytes))!=meta.sha256 {return Err("更新包内容与签名不一致".into());}
    let ticket=relay.request("manage",Some(serde_json::json!({"kind":"upload"}))).await?;
    let url=reqwest::Url::parse(ticket["url"].as_str().ok_or("未返回上传地址")?).map_err(|_|"上传地址无效")?;
    if url.scheme()!="https" || url.host_str()!=Some("shiguang-device-relay-1462059990432848.oss-cn-chengdu.aliyuncs.com") || !url.path().starts_with("/device-updates/") {return Err("不是设备升级存储地址".into());}
    reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).timeout(std::time::Duration::from_secs(180)).build().map_err(|_|"无法创建上传请求")?.put(url).body(bytes).send().await.map_err(|_|"上传设备更新包失败")?.error_for_status().map_err(|_|"OSS 拒绝上传，请检查 device-updates 目录权限")?;
    Ok(serde_json::json!({"manifest":manifest,"signature":signature,"object":ticket["object"],"version":meta.version}))
}

#[tauri::command]
pub async fn cloud_relay_client_info(app: AppHandle) -> Result<serde_json::Value, String> {
    DeviceRelayClient::from_app(&app)?.request("client-info", None).await
}

#[tauri::command]
pub async fn cloud_relay_create_client_download_link(
    app: AppHandle,
    ttl_hours: Option<u64>,
) -> Result<serde_json::Value, String> {
    let relay = DeviceRelayClient::from_app(&app)?;
    if !relay.base.starts_with("https://") {
        return Err("请先在主端将服务地址切换为 HTTPS，再生成接入链接".into());
    }
    let data = relay
        .request(
            "client-download-link",
            Some(serde_json::json!({ "ttl_hours": ttl_hours.unwrap_or(24), "invite": true })),
        )
        .await?;
    if data.get("invite").and_then(|v| v.as_bool()) != Some(true) {
        return Err("请先升级服务端和设备端安装包，再生成专用下载链接".into());
    }
    if !data.get("url").and_then(|v| v.as_str()).is_some_and(|url| url.starts_with("https://")) {
        return Err("请检查服务端的 HTTPS 公网地址配置".into());
    }
    Ok(data)
}

#[tauri::command]
pub async fn cloud_relay_directory(app: AppHandle, id: String, path: String) -> Result<serde_json::Value, String> {
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("设备编号无效".into());
    }
    DeviceRelayClient::from_app(&app)?.request(&format!("devices/{id}/directory"), Some(serde_json::json!({"path": path}))).await
}

#[tauri::command]
pub async fn cloud_relay_read_text(
    app: AppHandle,
    id: String,
    path: String,
    offset: Option<usize>,
    max_chars: Option<usize>,
) -> Result<serde_json::Value, String> {
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("设备编号无效".into());
    }
    let mut op = serde_json::json!({"kind": "read_text"});
    if let Some(o) = offset {
        op["offset"] = serde_json::json!(o);
    }
    if let Some(m) = max_chars {
        op["max_chars"] = serde_json::json!(m);
    }
    DeviceRelayClient::from_app(&app)?
        .request(&format!("devices/{id}/text"), Some(serde_json::json!({"path": path, "operation": op})))
        .await
}

#[tauri::command]
pub async fn cloud_relay_write_text(
    app: AppHandle,
    id: String,
    path: String,
    text: String,
    overwrite: Option<bool>,
) -> Result<serde_json::Value, String> {
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("设备编号无效".into());
    }
    DeviceRelayClient::from_app(&app)?
        .request(
            &format!("devices/{id}/text"),
            Some(serde_json::json!({
                "path": path,
                "operation": {
                    "kind": "create_text",
                    "text": text,
                    "overwrite": overwrite.unwrap_or(true)
                }
            })),
        )
        .await
}

#[tauri::command]
pub async fn cloud_relay_revoke(app: AppHandle, id: String) -> Result<(), String> {
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("设备编号无效".into());
    }
    let relay = DeviceRelayClient::from_app(&app)?;
    let url = format!("{}/api/v1/device-relay/devices/{id}", relay.base);
    let resp = relay
        .http
        .delete(url)
        .bearer_auth(&relay.token)
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await
        .map_err(|_| "无法连接拾光服务端".to_string())?;
    if !resp.status().is_success() {
        return Err("移除设备失败，请重试".into());
    }
    Ok(())
}

#[tauri::command]
pub async fn cloud_relay_open_window(app: AppHandle, id: String, name: String) -> Result<String, String> {
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("设备编号无效".into());
    }
    let label = format!("device-{id}");
    if let Some(w) = app.get_webview_window(&label) {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
        return Ok(label);
    }
    let display_name = if name.trim().is_empty() {
        "目标设备".to_string()
    } else {
        name.trim().to_string()
    };
    let mut encoded = String::new();
    for b in display_name.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            encoded.push(*b as char);
        } else {
            encoded.push_str(&format!("%{:02X}", b));
        }
    }
    let url = tauri::WebviewUrl::App(format!("index.html#/device?id={id}&name={encoded}").into());
    let w = tauri::WebviewWindowBuilder::new(&app, &label, url)
        .title(format!("{display_name} — 拾光设备管理"))
        .inner_size(1360.0, 840.0)
        .min_inner_size(940.0, 580.0)
        .resizable(true)
        .maximizable(true)
        .maximized(true)
        .build()
        .map_err(|e| format!("打开设备窗口失败: {e}"))?;
    let _ = w.set_focus();
    Ok(label)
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
pub async fn cloud_create_device_invite_link(
    app: AppHandle,
    ttl_minutes: Option<u64>,
) -> Result<DeviceInviteLink, String> {
    create_device_invite_link(&app, ttl_minutes.unwrap_or(60))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cloud_import_from_link(
    app: AppHandle,
    link: String,
    device_name: Option<String>,
    initial_strategy: Option<String>,
) -> Result<DeviceImportResult, String> {
    import_from_device_invite_link(
        &app,
        &link,
        device_name.as_deref(),
        initial_strategy.as_deref().unwrap_or("pull_server"),
    )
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
pub async fn cloud_exec_server_cli(
    app: AppHandle,
    tool_id: String,
    command: String,
    account: Option<String>,
    timeout_secs: Option<u64>,
) -> Result<CliExecResponse, String> {
    cli_sync::exec_on_server(&app, &tool_id, &command, account.as_deref(), timeout_secs)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cloud_upsert_cli_account(
    app: AppHandle,
    tool_id: String,
    id: Option<String>,
    label: String,
    set_default: Option<bool>,
) -> Result<CliAccountProfile, String> {
    cli_sync::upsert_server_account(
        &app,
        &tool_id,
        CliAccountUpsertRequest {
            id,
            label,
            set_default: set_default.unwrap_or(false),
        },
    )
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cloud_set_default_cli_account(
    app: AppHandle,
    tool_id: String,
    account_id: String,
) -> Result<(), String> {
    cli_sync::set_default_server_account(&app, &tool_id, &account_id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cloud_delete_cli_account(
    app: AppHandle,
    tool_id: String,
    account_id: String,
) -> Result<(), String> {
    cli_sync::delete_server_account(&app, &tool_id, &account_id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cloud_probe_cli_account(
    app: AppHandle,
    tool_id: String,
    account_id: String,
) -> Result<CliAccountProfile, String> {
    cli_sync::probe_server_account(&app, &tool_id, &account_id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cloud_uninstall_local_cli(
    app: AppHandle,
    tool_id: String,
    remove_binary: Option<bool>,
    remove_credentials: Option<bool>,
    force: Option<bool>,
) -> Result<CliUninstallResult, String> {
    cli_sync::uninstall_local_cli(
        &app,
        &tool_id,
        remove_binary.unwrap_or(true),
        remove_credentials.unwrap_or(true),
        force.unwrap_or(false),
    )
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn cloud_set_cli_keep_local(
    app: AppHandle,
    tool_id: String,
    keep: bool,
) -> Result<(), String> {
    cli_sync::set_keep_local(&app, &tool_id, keep).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn cloud_sync_cli_skills(
    app: AppHandle,
    tool_id: String,
) -> Result<CliSkillSyncResult, String> {
    cli_sync::sync_skills_for_tool(&app, &tool_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn cloud_restore_local_cli_skills(
    app: AppHandle,
    tool_id: Option<String>,
) -> Result<CliSkillSyncResult, String> {
    cli_skills::restore_local_cli_skills(&app, tool_id.as_deref()).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cloud_cli_login_chat_step(
    app: AppHandle,
    req: cli_login_ai::CliLoginChatStepRequest,
) -> Result<cli_login_ai::CliLoginChatStepResponse, String> {
    cli_login_ai::run_login_chat_step(&app, req)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cloud_cli_login_stop(
    app: AppHandle,
    session_id: Option<String>,
) -> Result<(), String> {
    if let Some(sid) = session_id.filter(|s| !s.trim().is_empty()) {
        let _ = cli_sync::stop_server_login_session(&app, &sid).await;
    }
    cli_login_ai::stop_all_callback_forwards();
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_valid_device_invite_links() {
        let (url, tok) =
            parse_device_import_link("https://sg.example.com/#invite=sginv_abc123").unwrap();
        assert_eq!(url, "https://sg.example.com");
        assert_eq!(tok, "sginv_abc123");

        let (url2, tok2) =
            parse_device_import_link("  \"http://192.168.1.10:18790/?invite=sginv_xyz789\"  ")
                .unwrap();
        assert_eq!(url2, "http://192.168.1.10:18790");
        assert_eq!(tok2, "sginv_xyz789");
    }

    #[test]
    fn reject_web_login_link_for_device_import() {
        let err = parse_device_import_link("https://sg.example.com/#token=sgweb_secret123")
            .unwrap_err()
            .to_string();
        assert!(err.contains("Web 控制台免密链接"), "unexpected err: {err}");

        assert!(parse_device_import_link("https://sg.example.com/#invite=sgweb_bad").is_err());
        assert!(parse_device_import_link("https://sg.example.com/").is_err());
    }
}
