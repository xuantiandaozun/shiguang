//! Dedicated channel for Windows workers enrolled with the existing server.
use crate::{api::ServerState, crypto::sha256_hex};
mod commands;
mod transfers;
use axum::{
    extract::{
        ws::{Message, WebSocket},
        Path, State, WebSocketUpgrade,
    },
    http::{HeaderMap, StatusCode},
    routing::{delete, get, post, put},
    Json, Router,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot},
    time::{timeout, Instant},
};
use uuid::Uuid;

const WAIT: Duration = Duration::from_secs(10);
type Failure = (StatusCode, &'static str);
type Api<T> = Result<T, Failure>;
const STORAGE: Failure = (StatusCode::INTERNAL_SERVER_ERROR, "设备存储不可用");
const OFFLINE: Failure = (StatusCode::SERVICE_UNAVAILABLE, "设备离线");
const UNKNOWN: Failure = (StatusCode::NOT_FOUND, "设备不存在");

pub(crate) struct DeviceRelay {
    db: Mutex<Connection>,
    peers: Mutex<HashMap<String, Peer>>,
    transfers: Mutex<HashMap<String, transfers::Job>>,
    commands: Mutex<HashMap<String, commands::CommandJob>>,
}
struct Peer {
    generation: Uuid,
    sender: mpsc::Sender<Work>,
}
struct Work {
    request: DirectoryRequest,
    result: oneshot::Sender<Value>,
}
#[derive(Deserialize, Serialize)]
struct DirectoryRequest {
    path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    operation: Option<FileOperation>,
}
#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum FileOperation {
    ReadText {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offset: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_chars: Option<usize>,
    },
    CreateText {
        text: String,
        #[serde(default)]
        overwrite: bool,
    },
    EditText {
        mode: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        old_text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        new_text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<String>,
        #[serde(default)]
        all: bool,
    },
    Transfer {
        ticket: Value,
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
#[derive(Deserialize, Serialize)]
struct DirectoryResult {
    entries: Vec<DirectoryEntry>,
    truncated: bool,
    error: Option<String>,
}
#[derive(Deserialize, Serialize)]
struct DirectoryEntry {
    name: String,
    directory: bool,
    size: u64,
}
#[derive(Deserialize)]
struct DeviceName {
    name: String,
}

impl DeviceRelay {
    pub(crate) fn open(data_dir: &std::path::Path) -> anyhow::Result<Self> {
        let db = Connection::open(data_dir.join("device-relay.db"))?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS relay_devices (
            id TEXT PRIMARY KEY, owner TEXT NOT NULL, name TEXT NOT NULL,
            token_hash TEXT NOT NULL UNIQUE
        ); CREATE INDEX IF NOT EXISTS relay_owner ON relay_devices(owner);",
        )?;
        Ok(Self {
            db: Mutex::new(db),
            peers: Mutex::default(),
            transfers: Mutex::default(),
            commands: Mutex::default(),
        })
    }
}

pub(crate) fn routes() -> Router<Arc<ServerState>> {
    Router::new()
        .merge(transfers::routes())
        .merge(commands::routes())
        .route("/device-relay/register", post(register))
        .route("/device-relay/name", put(rename))
        .route("/device-relay/devices", get(list))
        .route("/device-relay/devices/:id", delete(revoke))
        .route("/device-relay/devices/:id/directory", post(directory))
        .route("/device-relay/devices/:id/text", post(text_operation))
        .route("/device-relay/ws", get(connect))
}

fn controller(state: &ServerState, headers: &HeaderMap) -> Api<String> {
    let owner = state
        .authenticate(headers, None)
        .map_err(|_| (StatusCode::UNAUTHORIZED, "请使用主端设备凭证"))?;
    if owner == "web-admin" || owner.starts_with("web:") {
        return Err((StatusCode::FORBIDDEN, "只允许已登录的主端设备管理目标设备"));
    }
    Ok(owner)
}

fn valid_name(req: &DeviceName) -> Api<&str> {
    let name = req.name.trim();
    if name.is_empty() || name.chars().count() > 80 || name.chars().any(char::is_control) {
        return Err((StatusCode::BAD_REQUEST, "设备名称应为 1 至 80 个字符"));
    }
    Ok(name)
}

async fn register(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(req): Json<DeviceName>,
) -> Api<Json<Value>> {
    if bearer(&headers) != Some(state.config.bootstrap_token.as_str()) {
        return Err((StatusCode::UNAUTHORIZED, "请使用当前服务端的接入凭证"));
    }
    let name = valid_name(&req)?;
    let id = Uuid::new_v4().simple().to_string();
    let token = format!("sgr_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    state
        .device_relay
        .db
        .lock()
        .unwrap()
        .execute(
            "INSERT INTO relay_devices (id, owner, name, token_hash) VALUES (?1, ?2, ?3, ?4)",
            params![id, "", name, sha256_hex(token.as_bytes())],
        )
        .map_err(|_| STORAGE)?;
    Ok(Json(json!({ "id": id, "token": token })))
}

async fn list(State(state): State<Arc<ServerState>>, headers: HeaderMap) -> Api<Json<Value>> {
    controller(&state, &headers)?;
    let db = state.device_relay.db.lock().unwrap();
    let mut stmt = db
        .prepare("SELECT id, name FROM relay_devices WHERE owner=?1 ORDER BY name, id")
        .map_err(|_| STORAGE)?;
    let peers = state.device_relay.peers.lock().unwrap();
    let items = stmt.query_map([""], |row| {
        let id: String = row.get(0)?;
        let name: String = row.get(1)?;
        Ok(json!({ "id": id, "name": name, "online": peers.get(&id).is_some_and(|p| !p.sender.is_closed()) }))
    }).map_err(|_| STORAGE)?.collect::<rusqlite::Result<Vec<_>>>().map_err(|_| STORAGE)?;
    Ok(Json(json!({ "devices": items })))
}

async fn revoke(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Api<StatusCode> {
    controller(&state, &headers)?;
    let db = state.device_relay.db.lock().unwrap();
    if db
        .execute(
            "DELETE FROM relay_devices WHERE id=?1 AND owner=?2",
            params![id, ""],
        )
        .map_err(|_| STORAGE)?
        == 0
    {
        return Err(UNKNOWN);
    }
    state.device_relay.peers.lock().unwrap().remove(&id);
    Ok(StatusCode::NO_CONTENT)
}

async fn directory(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<DirectoryRequest>,
) -> Api<Json<DirectoryResult>> {
    let result = dispatch(
        &state,
        &headers,
        &id,
        DirectoryRequest {
            path: req.path,
            operation: None,
        },
    )
    .await?;
    serde_json::from_value(result)
        .map(Json)
        .map_err(|_| (StatusCode::BAD_GATEWAY, "设备返回了无效目录"))
}

async fn text_operation(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<DirectoryRequest>,
) -> Api<Json<Value>> {
    const MAX_WRITE_BYTES: usize = 256 * 1024;
    match req.operation.as_ref() {
        Some(FileOperation::CreateText { text, .. }) if text.len() > MAX_WRITE_BYTES => {
            return Err((StatusCode::BAD_REQUEST, "文本不能超过 256 KiB"));
        }
        Some(FileOperation::EditText {
            old_text,
            new_text,
            content,
            ..
        }) if old_text.as_deref().map_or(0, str::len)
            + new_text.as_deref().map_or(0, str::len)
            + content.as_deref().map_or(0, str::len)
            > MAX_WRITE_BYTES =>
        {
            return Err((StatusCode::BAD_REQUEST, "编辑内容不能超过 256 KiB"));
        }
        Some(
            FileOperation::ReadText { .. }
            | FileOperation::CreateText { .. }
            | FileOperation::EditText { .. },
        ) if !req.path.is_empty() => {}
        _ => return Err((StatusCode::BAD_REQUEST, "缺少文件操作或路径")),
    }
    let result = dispatch(&state, &headers, &id, req).await?;
    if result.get("operation").is_none() {
        return Err((StatusCode::BAD_GATEWAY, "设备端版本过旧，请更新后重试"));
    }
    Ok(Json(result))
}

async fn dispatch(
    state: &ServerState,
    headers: &HeaderMap,
    id: &str,
    req: DirectoryRequest,
) -> Api<Value> {
    controller(state, headers)?;
    if req.path.len() > 8192 || req.path.contains('\0') {
        return Err((StatusCode::BAD_REQUEST, "路径不正确"));
    }
    let (tx, rx) = oneshot::channel();
    {
        let db = state.device_relay.db.lock().unwrap();
        db.query_row(
            "SELECT 1 FROM relay_devices WHERE id=?1 AND owner=?2",
            params![id, ""],
            |_| Ok(()),
        )
        .optional()
        .map_err(|_| STORAGE)?
        .ok_or(UNKNOWN)?;
        let peers = state.device_relay.peers.lock().unwrap();
        let peer = peers.get(id).ok_or(OFFLINE)?;
        peer.sender
            .try_send(Work {
                request: req,
                result: tx,
            })
            .map_err(|e| match e {
                mpsc::error::TrySendError::Closed(_) => OFFLINE,
                mpsc::error::TrySendError::Full(_) => {
                    (StatusCode::TOO_MANY_REQUESTS, "设备正在处理其他请求")
                }
            })?;
    }
    timeout(WAIT, rx)
        .await
        .map_err(|_| (StatusCode::GATEWAY_TIMEOUT, "等待设备响应超时"))?
        .map_err(|_| OFFLINE)
}

async fn connect(
    ws: WebSocketUpgrade,
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
) -> Api<axum::response::Response> {
    let hash = worker_hash(&headers)?;
    if find_device(&state.device_relay.db.lock().unwrap(), &hash)?.is_none() {
        return Err((StatusCode::UNAUTHORIZED, "设备凭证无效"));
    }
    Ok(ws
        .max_message_size(2 * 1024 * 1024)
        .max_frame_size(2 * 1024 * 1024)
        .on_upgrade(move |socket| serve(socket, state, hash)))
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
}

fn worker_hash(headers: &HeaderMap) -> Api<String> {
    let token = bearer(headers)
        .filter(|v| v.starts_with("sgr_") && v.len() == 68)
        .ok_or((StatusCode::UNAUTHORIZED, "缺少设备凭证"))?;
    Ok(sha256_hex(token.as_bytes()))
}

async fn rename(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(req): Json<DeviceName>,
) -> Api<StatusCode> {
    let hash = worker_hash(&headers)?;
    let name = valid_name(&req)?;
    if state
        .device_relay
        .db
        .lock()
        .unwrap()
        .execute(
            "UPDATE relay_devices SET name=?1 WHERE token_hash=?2 AND owner=''",
            params![name, hash],
        )
        .map_err(|_| STORAGE)?
        == 0
    {
        return Err((StatusCode::UNAUTHORIZED, "设备凭证无效"));
    }
    Ok(StatusCode::NO_CONTENT)
}

fn find_device(db: &Connection, hash: &str) -> Api<Option<String>> {
    db.query_row(
        "SELECT id FROM relay_devices WHERE token_hash=?1 AND owner=''",
        [hash],
        |row| row.get(0),
    )
    .optional()
    .map_err(|_| STORAGE)
}

async fn serve(mut socket: WebSocket, state: Arc<ServerState>, hash: String) {
    let (sender, mut incoming) = mpsc::channel::<Work>(4);
    let generation = Uuid::new_v4();
    let id = {
        let db = state.device_relay.db.lock().unwrap();
        let Ok(Some(id)) = find_device(&db, &hash) else {
            return;
        };
        state
            .device_relay
            .peers
            .lock()
            .unwrap()
            .insert(id.clone(), Peer { generation, sender });
        id
    };
    let mut heartbeats = tokio::time::interval(Duration::from_secs(15));
    let mut last_seen = Instant::now();
    loop {
        tokio::select! {
            _ = heartbeats.tick() => {
                if last_seen.elapsed() >= Duration::from_secs(40) ||
                    !matches!(timeout(WAIT, socket.send(Message::Ping(Vec::new()))).await, Ok(Ok(()))) { break; }
            }
            event = socket.recv() => match event {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => last_seen = Instant::now(),
                _ => break,
            },
            work = incoming.recv() => {
                let Some(work) = work else { break; };
                if work.result.is_closed() { continue; }
                if !state.device_relay.peers.lock().unwrap().get(&id).is_some_and(|p| p.generation == generation) { break; }
                match timeout(WAIT, exchange(&mut socket, &work.request)).await {
                    Ok(Some(response)) => {
                        last_seen = Instant::now();
                        let _ = work.result.send(response);
                    }
                    _ => break,
                }
            }
        }
    }
    let mut peers = state.device_relay.peers.lock().unwrap();
    if peers.get(&id).is_some_and(|p| p.generation == generation) {
        peers.remove(&id);
    }
}

async fn exchange(socket: &mut WebSocket, request: &DirectoryRequest) -> Option<Value> {
    socket
        .send(Message::Text(serde_json::to_string(request).ok()?))
        .await
        .ok()?;
    while let Some(Ok(msg)) = socket.recv().await {
        match msg {
            Message::Text(text) => return serde_json::from_str(&text).ok(),
            Message::Ping(_) | Message::Pong(_) => (),
            _ => break,
        }
    }
    None
}
