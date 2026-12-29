use crate::agent::AgentRuntime;
use crate::cli_mgr::CliManager;
use crate::config::{current_rss_kb, ServerConfig};
use crate::db_mgr::DbManager;
use crate::scheduler::trigger_server_job_now;
use crate::ssh_mgr::SshManager;
use crate::store::Store;
use crate::web_assets::serve_web_asset;
use axum::{
    body::Bytes,
    extract::{
        ws::{Message, WebSocket},
        Path, Query, State, WebSocketUpgrade,
    },
    http::{header, HeaderMap, StatusCode},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::{delete, get, post, put},
    Json, Router,
};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use shiguang_protocol::*;
use std::collections::HashSet;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::broadcast;
use tower_http::cors::{Any, CorsLayer};

pub struct ServerState {
    pub config: ServerConfig,
    pub store: Arc<Store>,
    pub cli: Arc<CliManager>,
    pub ssh: Arc<SshManager>,
    pub db: Arc<DbManager>,
    pub agent: Arc<AgentRuntime>,
    pub ws_tx: broadcast::Sender<WsServerEvent>,
    pub online_devices: Mutex<HashSet<String>>,
    pub started_at: Instant,
    pub(crate) device_relay: crate::device_relay::DeviceRelay,
}

impl ServerState {
    pub(crate) fn authenticate(&self, headers: &HeaderMap, query_token: Option<&str>) -> Result<String, Response> {
        let token = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.strip_prefix("Bearer ").or_else(|| s.strip_prefix("bearer ")))
            .or(query_token)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let Some(token) = token else {
            return Err((StatusCode::UNAUTHORIZED, Json(json!({ "error": "缺少访问凭证" }))).into_response());
        };
        if token == self.config.bootstrap_token {
            return Ok("web-admin".into());
        }
        if let Ok(Some((created_by, _))) = self.store.verify_web_link_token(token) {
            return Ok(format!("web:{created_by}"));
        }
        match self.store.verify_device_token(token) {
            Ok(Some(dev_id)) => Ok(dev_id),
            _ => Err((StatusCode::UNAUTHORIZED, Json(json!({ "error": "访问凭证无效、已吊销或已过期" }))).into_response()),
        }
    }
}

pub fn build_router(state: Arc<ServerState>) -> Router {
    let api = Router::new()
        .route("/health", get(health))
        .route("/auth/register", post(register_device))
        .route("/auth/web-login", post(web_login))
        .route("/auth/web-link-token", post(create_web_link_token))
        .route("/auth/device-invite", post(create_device_invite))
        .route("/devices", get(list_devices))
        .route("/devices/:id", delete(revoke_device))
        // Sync
        .route("/sync/summary", get(sync_summary))
        .route("/sync/push", post(sync_push))
        .route("/sync/pull", get(sync_pull))
        .route("/sync/blobs/check", post(blob_check))
        .route("/sync/blobs/:sha256", put(blob_put).get(blob_get))
        // Delegated tasks
        .route("/tasks", get(list_tasks).post(create_task))
        .route("/tasks/:id", get(get_task))
        .route("/tasks/:id/reply", post(reply_task))
        .route("/tasks/:id/cancel", post(cancel_task))
        // Server direct chat (for Web console & Android)
        .route("/chat/sessions", get(list_chat_sessions).post(create_chat_session))
        .route("/chat/sessions/:id", delete(delete_chat_session))
        .route("/chat/sessions/:id/messages", get(load_chat_messages))
        .route("/chat/sessions/:id/send", post(send_chat_message))
        .route("/chat/sessions/:id/submit", post(submit_chat_message))
        .route("/chat/sessions/:id/state", get(get_chat_session_state))
        .route("/chat/sessions/:id/events", get(stream_chat_session_events))
        .route("/chat/sessions/:id/stop", post(stop_chat_session))
        .route("/chat/sessions/:id/detach", post(detach_chat_session))
        .route("/chat/bg-tasks", get(list_chat_bg_tasks))
        .route("/chat/bg-tasks/:id", get(get_chat_bg_task_detail))
        .route("/chat/bg-tasks/:id/cancel", post(cancel_chat_bg_task))
        // CLI tools
        .route("/cli/tools", get(list_cli_tools))
        .route("/cli/tools/:id/install", post(install_cli_tool))
        .route("/cli/tools/:id/probe", post(probe_cli_tool))
        .route("/cli/status/report", post(report_cli_status))
        // Scheduled jobs
        .route("/schedules", get(list_schedules))
        .route("/schedules/:id/run", post(run_schedule_now))
        .route("/schedules/runs", get(list_job_runs).post(report_job_run))
        // Workspaces overview (enriched with linked servers & databases)
        .route("/workspaces", get(list_workspaces))
        // WebSocket
        .route("/ws", get(ws_handler))
        .merge(crate::ssh_api::routes())
        .merge(crate::db_api::routes())
        .merge(crate::device_relay::routes())
        .merge(crate::android_release::routes())
        .with_state(state);

    Router::new()
        .nest("/api/v1", api)
        .fallback(serve_web_asset)
        .layer(
            CorsLayer::new()
                .allow_origin(Any)
                .allow_methods(Any)
                .allow_headers(Any),
        )
}

async fn health(State(state): State<Arc<ServerState>>) -> Json<HealthResponse> {
    let connected = state.online_devices.lock().unwrap().len();
    Json(HealthResponse {
        status: "ok".into(),
        server_id: state.store.server_id().to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        uptime_secs: state.started_at.elapsed().as_secs(),
        memory_rss_kb: current_rss_kb(),
        active_tasks: state.agent.active_task_count(),
        connected_devices: connected,
    })
}

pub(crate) fn build_workspace_overviews(
    store: &Store,
    ssh: &SshManager,
    db: &DbManager,
) -> Vec<WorkspaceOverview> {
    let Ok(rows) = store.list_namespace_active(SyncNamespace::Workspaces) else {
        return Vec::new();
    };
    let servers_map: std::collections::HashMap<String, RemoteServerSummary> = ssh
        .list_servers()
        .unwrap_or_default()
        .into_iter()
        .map(|s| (s.id.clone(), s))
        .collect();
    let dbs_map: std::collections::HashMap<String, DatabaseProfileSummary> = db
        .list_databases()
        .unwrap_or_default()
        .into_iter()
        .map(|d| (d.id.clone(), d))
        .collect();

    let mut out = Vec::new();
    for (entity_id, val, _) in rows {
        let Ok(mut ws) = serde_json::from_value::<SyncedWorkspace>(val) else {
            continue;
        };
        if ws.name.trim().is_empty() {
            ws.name = entity_id;
        }
        let servers = ws
            .servers
            .into_iter()
            .map(|link| {
                if let Some(s) = servers_map.get(&link.server_id) {
                    WorkspaceServerView {
                        link,
                        server_name: s.name.clone(),
                        host: s.host.clone(),
                        port: s.port,
                        group: s.group.clone(),
                    }
                } else {
                    WorkspaceServerView {
                        server_name: link.server_id.clone(),
                        host: String::new(),
                        port: 22,
                        group: String::new(),
                        link,
                    }
                }
            })
            .collect();
        let databases = ws
            .databases
            .into_iter()
            .map(|link| {
                if let Some(d) = dbs_map.get(&link.database_id) {
                    WorkspaceDatabaseView {
                        link,
                        database_name: d.name.clone(),
                        db_type: d.db_type.clone(),
                        env: d.env.clone(),
                        read_only: d.read_only,
                    }
                } else {
                    WorkspaceDatabaseView {
                        database_name: link.database_id.clone(),
                        db_type: String::new(),
                        env: String::new(),
                        read_only: false,
                        link,
                    }
                }
            })
            .collect();
        out.push(WorkspaceOverview {
            name: ws.name,
            aliases: ws.aliases,
            summary: ws.summary,
            deploy: ws.deploy,
            rules: ws.rules,
            notes: ws.notes,
            servers,
            databases,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

async fn list_workspaces(State(state): State<Arc<ServerState>>, headers: HeaderMap) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    let list = build_workspace_overviews(&state.store, &state.ssh, &state.db);
    Json(list).into_response()
}

async fn register_device(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<RegisterDeviceRequest>,
) -> Response {
    if req.device_id.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "device_id 不能为空" })),
        )
            .into_response();
    }
    if let Some(invite) = req
        .invite_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if invite.starts_with("sgweb_") {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({
                    "error": "Web 免密链接仅限浏览器访问，不能用于导入新设备，请在原电脑生成「一次性设备导入链接」"
                })),
            )
                .into_response();
        }
        return match state.store.register_device_with_invite(&req, invite) {
            Ok(Some(resp)) => (StatusCode::OK, Json(resp)).into_response(),
            Ok(None) => (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "设备导入链接无效、已过期或已被使用，请在原电脑重新生成" })),
            )
                .into_response(),
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response(),
        };
    }
    if req.bootstrap_token.trim() != state.config.bootstrap_token {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "Bootstrap Token 不正确" })),
        )
            .into_response();
    }
    match state.store.register_device(&req) {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))).into_response(),
    }
}

async fn web_login(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<WebLoginRequest>,
) -> Response {
    let tok = req.token.trim();
    if let Ok(Some((_, expires_at))) = state.store.verify_web_link_token(tok) {
        return Json(WebLoginResponse {
            session_token: tok.to_string(),
            server_id: state.store.server_id().to_string(),
            server_version: env!("CARGO_PKG_VERSION").to_string(),
            expires_at: Some(expires_at),
        })
        .into_response();
    }
    let valid = tok == state.config.bootstrap_token
        || state
            .store
            .verify_device_token(tok)
            .ok()
            .flatten()
            .is_some();
    if !valid {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "访问凭证无效或已过期（免密链接默认 24 小时有效，请重新生成）" })),
        )
            .into_response();
    }
    Json(WebLoginResponse {
        session_token: tok.to_string(),
        server_id: state.store.server_id().to_string(),
        server_version: env!("CARGO_PKG_VERSION").to_string(),
        expires_at: None,
    })
    .into_response()
}

async fn create_web_link_token(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(req): Json<CreateWebLinkTokenRequest>,
) -> Response {
    let creator = match state.authenticate(&headers, None) {
        Ok(id) => id,
        Err(r) => return r,
    };
    match state.store.create_web_link_token(&creator, req.ttl_hours) {
        Ok(resp) => Json(resp).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// 签发一次性新设备导入令牌（`sginv_...`），仅允许已绑定桌面设备或管理员签发，禁止 Web 免密会话提权签发。
async fn create_device_invite(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(req): Json<CreateDeviceInviteRequest>,
) -> Response {
    let creator = match state.authenticate(&headers, None) {
        Ok(id) => id,
        Err(r) => return r,
    };
    if creator.starts_with("web:") {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "Web 免密会话不能签发新设备导入链接，请在已绑定的桌面端拾光中生成" })),
        )
            .into_response();
    }
    match state.store.create_device_invite(&creator, req.ttl_minutes) {
        Ok(resp) => Json(resp).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn list_devices(State(state): State<Arc<ServerState>>, headers: HeaderMap) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    let online = state.online_devices.lock().unwrap().clone();
    match state.store.list_devices(&online) {
        Ok(list) => Json(list).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))).into_response(),
    }
}

async fn revoke_device(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state.store.revoke_device(&id) {
        Ok(ok) => Json(json!({ "revoked": ok })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))).into_response(),
    }
}

// ---- Sync ----

async fn sync_summary(State(state): State<Arc<ServerState>>, headers: HeaderMap) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state.store.sync_summary() {
        Ok(s) => Json(s).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))).into_response(),
    }
}

async fn sync_push(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(mut req): Json<SyncPushRequest>,
) -> Response {
    let dev_id = match state.authenticate(&headers, None) {
        Ok(id) => id,
        Err(r) => return r,
    };
    if req.device_id.trim().is_empty() {
        req.device_id = dev_id;
    }
    match state.store.push_mutations(&req) {
        Ok((resp, dirty)) => {
            if dirty.contains(&SyncNamespace::Skills) {
                let _ = state.store.materialize_skills();
            }
            if dirty.contains(&SyncNamespace::CliSecrets) || dirty.contains(&SyncNamespace::CliTools) {
                let _ = state.cli.materialize_secrets(&state.store);
            }
            if !dirty.is_empty() {
                let _ = state.ws_tx.send(WsServerEvent::SyncDirty {
                    latest_rev: resp.latest_rev,
                    namespaces: dirty,
                    source_device_id: req.device_id,
                });
            }
            Json(resp).into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))).into_response(),
    }
}

#[derive(Deserialize)]
struct PullQuery {
    since_rev: Option<i64>,
    limit: Option<usize>,
    namespace: Option<String>,
}

async fn sync_pull(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Query(q): Query<PullQuery>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    let ns = q
        .namespace
        .as_deref()
        .and_then(SyncNamespace::from_str_opt);
    match state
        .store
        .pull_since(q.since_rev.unwrap_or(0), q.limit.unwrap_or(200), ns)
    {
        Ok(resp) => Json(resp).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))).into_response(),
    }
}

async fn blob_check(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(req): Json<BlobCheckRequest>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    let missing = state.store.check_missing_blobs(&req.hashes);
    Json(BlobCheckResponse { missing }).into_response()
}

async fn blob_put(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(sha256): Path<String>,
    body: Bytes,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state.store.put_blob(&sha256, &body) {
        Ok(()) => Json(json!({ "ok": true, "sha256": sha256 })).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e.to_string() }))).into_response(),
    }
}

async fn blob_get(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(sha256): Path<String>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state.store.get_blob(&sha256) {
        Ok(Some(bytes)) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/octet-stream")],
            bytes,
        )
            .into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e.to_string() }))).into_response(),
    }
}

// ---- Delegated Tasks ----

async fn list_tasks(State(state): State<Arc<ServerState>>, headers: HeaderMap) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state.store.list_tasks(50) {
        Ok(tasks) => Json(tasks).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))).into_response(),
    }
}

async fn create_task(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(req): Json<CreateServerTaskRequest>,
) -> Response {
    let dev_id = match state.authenticate(&headers, None) {
        Ok(id) => id,
        Err(r) => return r,
    };
    let origin = req
        .context_snapshot
        .as_ref()
        .map(|s| s.origin_device_id.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or(dev_id);
    match state.store.create_task(&req, &origin) {
        Ok(task) => {
            state.agent.spawn_delegated_task(task.id.clone());
            (StatusCode::CREATED, Json(task)).into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))).into_response(),
    }
}

async fn get_task(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state.store.get_task_detail(&id) {
        Ok(Some(detail)) => Json(detail).into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, Json(json!({ "error": "任务不存在" }))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))).into_response(),
    }
}

async fn reply_task(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<ReplyServerTaskRequest>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state.agent.resume_delegated_task(&id, &req) {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e.to_string() }))).into_response(),
    }
}

async fn cancel_task(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    let cancelled = state.agent.cancel_task(&id);
    Json(json!({ "cancelled": cancelled })).into_response()
}

// ---- Server Direct Chat ----

async fn list_chat_sessions(State(state): State<Arc<ServerState>>, headers: HeaderMap) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state.store.list_chat_sessions() {
        Ok(list) => Json(list).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))).into_response(),
    }
}

async fn create_chat_session(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(req): Json<CreateServerChatRequest>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state.store.create_chat_session(req.title.as_deref()) {
        Ok(s) => (StatusCode::CREATED, Json(s)).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))).into_response(),
    }
}

async fn delete_chat_session(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state.store.delete_chat_session(&id) {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))).into_response(),
    }
}

async fn load_chat_messages(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state.store.load_chat_messages(&id, 100) {
        Ok(list) => Json(list).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))).into_response(),
    }
}

async fn send_chat_message(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<SendServerChatRequest>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Value>(64);
    let agent = state.agent.clone();
    let content = req.content.clone();
    let model_override = req.model_override.clone();
    tokio::spawn(async move {
        if let Err(e) = agent
            .run_direct_chat(&id, &content, model_override.as_deref(), tx.clone())
            .await
        {
            tracing::error!("send_chat_message 失败({id}): {e:#}");
            let _ = tx
                .send(json!({ "type": "error", "message": e.to_string() }))
                .await;
        }
    });

    let stream = async_stream::stream! {
        while let Some(ev) = rx.recv().await {
            yield Ok::<Event, Infallible>(Event::default().data(ev.to_string()));
        }
    };
    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

async fn submit_chat_message(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<SendServerChatRequest>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    let content = req.content.trim();
    if content.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "消息内容不能为空" })),
        )
            .into_response();
    }
    match state
        .agent
        .submit_direct_chat(&id, content, req.model_override.as_deref())
    {
        Ok(val) => Json(val).into_response(),
        Err(e) => {
            tracing::error!("submit_chat_message 失败({id}): {e:#}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response()
        }
    }
}

async fn get_chat_session_state(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    let snap = state.agent.chat_queue.snapshot(&id, &state.ssh);
    Json(snap).into_response()
}

#[derive(Deserialize)]
struct ChatEventsQuery {
    after_seq: Option<u64>,
    token: Option<String>,
}

async fn stream_chat_session_events(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<ChatEventsQuery>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, q.token.as_deref()) {
        return r;
    }
    let after_seq = q.after_seq.unwrap_or(0);
    let (backlog, mut rx) = state.agent.chat_queue.subscribe(&id, after_seq);
    let stream = async_stream::stream! {
        let mut last_sent = after_seq;
        for env in backlog {
            if env.seq > last_sent {
                last_sent = env.seq;
                if let Ok(s) = serde_json::to_string(&env) {
                    yield Ok::<Event, Infallible>(Event::default().id(env.seq.to_string()).data(s));
                }
            }
        }
        loop {
            match rx.recv().await {
                Ok(env) => {
                    if env.seq > last_sent {
                        last_sent = env.seq;
                        if let Ok(s) = serde_json::to_string(&env) {
                            yield Ok::<Event, Infallible>(Event::default().id(env.seq.to_string()).data(s));
                        }
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    };
    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

async fn stop_chat_session(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    let stopped = state.agent.chat_queue.stop_session(&id);
    Json(json!({ "stopped": stopped })).into_response()
}

async fn detach_chat_session(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    let detached = state.agent.chat_queue.request_detach(&id);
    Json(json!({ "detached": detached })).into_response()
}

#[derive(Deserialize)]
struct BgTasksQuery {
    session_id: Option<String>,
}

async fn list_chat_bg_tasks(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Query(q): Query<BgTasksQuery>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    let list = state
        .agent
        .chat_queue
        .list_bg_tasks(&state.ssh, q.session_id.as_deref());
    Json(list).into_response()
}

async fn get_chat_bg_task_detail(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state.agent.chat_queue.get_bg_task_detail(&id, &state.ssh) {
        Some(detail) => Json(detail).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "后台任务不存在或已过期" })),
        )
            .into_response(),
    }
}

async fn cancel_chat_bg_task(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    let cancelled = state.agent.chat_queue.cancel_bg_task(&id, &state.ssh);
    Json(json!({ "cancelled": cancelled })).into_response()
}

// ---- CLI Tools ----

async fn list_cli_tools(State(state): State<Arc<ServerState>>, headers: HeaderMap) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    let specs = state.cli.load_specs(&state.store);
    let statuses = state.store.list_cli_status().unwrap_or_default();
    Json(json!({ "specs": specs, "statuses": statuses })).into_response()
}

async fn install_cli_tool(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state.cli.install_tool(&state.store, &id).await {
        Ok(res) => {
            let _ = state.ws_tx.send(WsServerEvent::CliStatusUpdated {
                status: res.status.clone(),
            });
            Json(res).into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e.to_string() }))).into_response(),
    }
}

async fn probe_cli_tool(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    let specs = state.cli.load_specs(&state.store);
    let Some(spec) = specs.into_iter().find(|s| s.id == id) else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "CLI 配方不存在" }))).into_response();
    };
    let status = state.cli.probe_tool(&state.store, &spec).await;
    let _ = state.ws_tx.send(WsServerEvent::CliStatusUpdated {
        status: status.clone(),
    });
    Json(status).into_response()
}

async fn report_cli_status(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(status): Json<CliRuntimeStatus>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state.store.save_cli_status(&status) {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))).into_response(),
    }
}

// ---- Scheduled Jobs ----

async fn list_schedules(State(state): State<Arc<ServerState>>, headers: HeaderMap) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    let jobs: Vec<ScheduledJob> = state
        .store
        .list_namespace_active(SyncNamespace::ScheduledJobs)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(_, v, _)| serde_json::from_value(v).ok())
        .collect();
    Json(jobs).into_response()
}

async fn run_schedule_now(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    let Ok(Some(val)) = state.store.get_sync_item(SyncNamespace::ScheduledJobs, &id) else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "定时任务不存在" }))).into_response();
    };
    let Ok(job) = serde_json::from_value::<ScheduledJob>(val) else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "任务格式异常" }))).into_response();
    };
    if job.execution_target != ExecutionTarget::Server {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "该定时任务归属指定本机设备，无法在服务端直接触发" })),
        )
            .into_response();
    }
    let run_id = trigger_server_job_now(state.agent.clone(), job);
    Json(json!({ "run_id": run_id })).into_response()
}

#[derive(Deserialize)]
struct RunsQuery {
    job_id: Option<String>,
    limit: Option<usize>,
}

async fn list_job_runs(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Query(q): Query<RunsQuery>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state
        .store
        .list_job_runs(q.job_id.as_deref(), q.limit.unwrap_or(50))
    {
        Ok(runs) => Json(runs).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))).into_response(),
    }
}

async fn report_job_run(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(run): Json<JobRunRecord>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state.store.record_job_run(&run) {
        Ok(()) => {
            let _ = state
                .ws_tx
                .send(WsServerEvent::JobRunReported { run });
            Json(json!({ "ok": true })).into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))).into_response(),
    }
}

// ---- WebSocket ----

#[derive(Deserialize)]
struct WsQuery {
    token: Option<String>,
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Query(q): Query<WsQuery>,
) -> Response {
    let dev_id = match state.authenticate(&headers, q.token.as_deref()) {
        Ok(id) => id,
        Err(r) => return r,
    };
    ws.on_upgrade(move |socket| handle_ws(socket, state, dev_id))
}

async fn handle_ws(socket: WebSocket, state: Arc<ServerState>, device_id: String) {
    state.online_devices.lock().unwrap().insert(device_id.clone());
    let (mut sender, mut receiver) = socket.split();
    let mut rx = state.ws_tx.subscribe();

    let hello = WsServerEvent::Hello {
        server_id: state.store.server_id().to_string(),
        latest_rev: state.store.latest_rev().unwrap_or(0),
    };
    if let Ok(txt) = serde_json::to_string(&hello) {
        let _ = sender.send(Message::Text(txt)).await;
    }

    let send_task = tokio::spawn(async move {
        while let Ok(ev) = rx.recv().await {
            if let Ok(txt) = serde_json::to_string(&ev) {
                if sender.send(Message::Text(txt)).await.is_err() {
                    break;
                }
            }
        }
    });

    while let Some(Ok(msg)) = receiver.next().await {
        if let Message::Text(txt) = msg {
            if let Ok(WsClientEvent::Ping) = serde_json::from_str(&txt) {
                let _ = state.ws_tx.send(WsServerEvent::Pong);
            }
        } else if let Message::Close(_) = msg {
            break;
        }
    }

    send_task.abort();
    state.online_devices.lock().unwrap().remove(&device_id);
}
