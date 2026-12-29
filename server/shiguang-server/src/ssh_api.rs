use crate::api::ServerState;
use axum::{
    body::Body,
    extract::{
        ws::{Message, WebSocket},
        Path, Query, State, WebSocketUpgrade,
    },
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use russh::{ChannelMsg, Disconnect};
use serde::Deserialize;
use serde_json::json;
use shiguang_protocol::*;
use std::sync::Arc;

pub fn routes() -> Router<Arc<ServerState>> {
    Router::new()
        .route("/servers", get(list_servers).post(create_server))
        .route("/servers/tasks", get(list_tasks))
        .route("/servers/tasks/:task_id", get(get_task_output))
        .route("/servers/tasks/:task_id/cancel", post(cancel_task))
        .route(
            "/servers/:id",
            get(get_server).put(update_server).delete(delete_server),
        )
        .route("/servers/:id/test", post(test_server))
        .route("/servers/:id/trust-host-key", post(trust_host_key))
        .route("/servers/:id/exec", post(exec_command))
        .route("/servers/:id/terminal", get(terminal_ws))
        .route("/servers/:id/sftp/list", get(sftp_list))
        .route("/servers/:id/sftp/read", get(sftp_read_text))
        .route("/servers/:id/sftp/download", get(sftp_download))
        .route("/servers/:id/sftp/upload", post(sftp_upload))
}

fn bad_req(msg: impl ToString) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": msg.to_string() }))).into_response()
}

fn not_found(msg: impl ToString) -> Response {
    (StatusCode::NOT_FOUND, Json(json!({ "error": msg.to_string() }))).into_response()
}

async fn list_servers(State(state): State<Arc<ServerState>>, headers: HeaderMap) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state.ssh.list_servers() {
        Ok(list) => Json(list).into_response(),
        Err(e) => bad_req(e),
    }
}

async fn get_server(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state.ssh.get_server(&id) {
        Ok(Some(srv)) => Json(srv).into_response(),
        Ok(None) => not_found("未找到指定服务器"),
        Err(e) => bad_req(e),
    }
}

async fn create_server(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(req): Json<UpsertServerRequest>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state.ssh.create_server(req) {
        Ok(srv) => Json(srv).into_response(),
        Err(e) => bad_req(e),
    }
}

async fn update_server(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<UpsertServerRequest>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state.ssh.update_server(&id, req) {
        Ok(srv) => Json(srv).into_response(),
        Err(e) => bad_req(e),
    }
}

async fn delete_server(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state.ssh.delete_server(&id) {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => bad_req(e),
    }
}

async fn test_server(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    let res = state.ssh.test_connection(&id).await;
    Json(res).into_response()
}

async fn trust_host_key(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<TrustHostKeyRequest>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state.ssh.trust_host_key(&id, &req.fingerprint) {
        Ok(srv) => Json(srv).into_response(),
        Err(e) => bad_req(e),
    }
}

async fn exec_command(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<SshExecRequest>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state.ssh.start_exec(&id, req).await {
        Ok(res) => Json(res).into_response(),
        Err(e) => bad_req(e),
    }
}

async fn list_tasks(State(state): State<Arc<ServerState>>, headers: HeaderMap) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    Json(state.ssh.list_tasks()).into_response()
}

#[derive(Deserialize)]
struct TaskOutputQuery {
    #[serde(default)]
    offset: Option<u64>,
    #[serde(default)]
    max_bytes: Option<usize>,
}

async fn get_task_output(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(task_id): Path<String>,
    Query(q): Query<TaskOutputQuery>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state
        .ssh
        .get_task_output(&task_id, q.offset, q.max_bytes.unwrap_or(64 * 1024))
    {
        Ok(res) => Json(res).into_response(),
        Err(e) => not_found(e),
    }
}

async fn cancel_task(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(task_id): Path<String>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state.ssh.cancel_task(&task_id) {
        Ok(cancelled) => Json(json!({ "cancelled": cancelled })).into_response(),
        Err(e) => bad_req(e),
    }
}

#[derive(Deserialize)]
struct TerminalQuery {
    #[serde(default)]
    token: Option<String>,
    #[serde(default = "default_cols")]
    cols: u32,
    #[serde(default = "default_rows")]
    rows: u32,
}

fn default_cols() -> u32 {
    80
}
fn default_rows() -> u32 {
    24
}

async fn terminal_ws(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TerminalQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    if let Err(r) = state.authenticate(&headers, q.token.as_deref()) {
        return r;
    }
    let cols = q.cols;
    let rows = q.rows;
    ws.on_upgrade(move |socket| handle_terminal_socket(state, id, cols, rows, socket))
}

async fn handle_terminal_socket(
    state: Arc<ServerState>,
    server_id: String,
    cols: u32,
    rows: u32,
    socket: WebSocket,
) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let send_msg = |msg: &TerminalWsServerMsg| {
        serde_json::to_string(msg)
            .ok()
            .map(Message::Text)
    };

    let (summary, handle, mut channel) = match state.ssh.open_terminal(&server_id, cols, rows).await
    {
        Ok(v) => v,
        Err(e) => {
            if let Some(frame) = send_msg(&TerminalWsServerMsg::Error {
                message: e.to_string(),
            }) {
                let _ = ws_tx.send(frame).await;
            }
            let _ = ws_tx.close().await;
            return;
        }
    };

    if let Some(frame) = send_msg(&TerminalWsServerMsg::Connected {
        server_id: summary.id,
        server_name: summary.name,
    }) {
        if ws_tx.send(frame).await.is_err() {
            let _ = handle
                .disconnect(Disconnect::ByApplication, "ws closed", "en")
                .await;
            return;
        }
    }

    let mut exit_code: Option<i32> = None;
    let mut exit_reason = String::from("closed");

    loop {
        tokio::select! {
            ssh_msg = channel.wait() => {
                match ssh_msg {
                    Some(ChannelMsg::Data { data }) | Some(ChannelMsg::ExtendedData { data, .. }) => {
                        let text = String::from_utf8_lossy(&data).into_owned();
                        if let Some(frame) = send_msg(&TerminalWsServerMsg::Output { data: text }) {
                            if ws_tx.send(frame).await.is_err() {
                                break;
                            }
                        }
                    }
                    Some(ChannelMsg::ExitStatus { exit_status }) => {
                        exit_code = Some(exit_status as i32);
                    }
                    Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => {
                        exit_reason = "remote_closed".into();
                        break;
                    }
                    _ => {}
                }
            }
            ws_msg = ws_rx.next() => {
                match ws_msg {
                    Some(Ok(Message::Text(txt))) => {
                        if let Ok(parsed) = serde_json::from_str::<TerminalWsClientMsg>(&txt) {
                            match parsed {
                                TerminalWsClientMsg::Input { data, encoding } => {
                                    let bytes = if encoding.as_deref() == Some("base64") {
                                        base64::engine::general_purpose::STANDARD
                                            .decode(data.as_bytes())
                                            .unwrap_or_default()
                                    } else {
                                        data.into_bytes()
                                    };
                                    if !bytes.is_empty() && channel.data(&bytes[..]).await.is_err() {
                                        exit_reason = "write_failed".into();
                                        break;
                                    }
                                }
                                TerminalWsClientMsg::Resize { cols, rows } => {
                                    let _ = channel
                                        .window_change(cols.clamp(20, 500), rows.clamp(5, 200), 0, 0)
                                        .await;
                                }
                                TerminalWsClientMsg::Ping => {
                                    if let Some(frame) = send_msg(&TerminalWsServerMsg::Pong) {
                                        let _ = ws_tx.send(frame).await;
                                    }
                                }
                            }
                        } else if !txt.is_empty() {
                            // 兼容直接发纯文本输入
                            if channel.data(txt.as_bytes()).await.is_err() {
                                break;
                            }
                        }
                    }
                    Some(Ok(Message::Binary(bin))) => {
                        if !bin.is_empty() && channel.data(&bin[..]).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => {
                        exit_reason = "client_disconnected".into();
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    if let Some(frame) = send_msg(&TerminalWsServerMsg::Exit {
        code: exit_code,
        reason: exit_reason,
    }) {
        let _ = ws_tx.send(frame).await;
    }
    let _ = channel.close().await;
    let _ = handle
        .disconnect(Disconnect::ByApplication, "terminal closed", "en")
        .await;
}

// ---- SFTP 路由 ----

#[derive(Deserialize)]
struct SftpListQuery {
    #[serde(default)]
    path: String,
}

async fn sftp_list(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<SftpListQuery>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state.ssh.sftp_list(&id, &q.path).await {
        Ok(res) => Json(res).into_response(),
        Err(e) => bad_req(e),
    }
}

#[derive(Deserialize)]
struct SftpReadQuery {
    path: String,
    #[serde(default)]
    max_bytes: Option<usize>,
    #[serde(default)]
    from_tail: bool,
}

async fn sftp_read_text(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<SftpReadQuery>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state
        .ssh
        .sftp_read_text(&id, &q.path, q.max_bytes, q.from_tail)
        .await
    {
        Ok(res) => Json(res).into_response(),
        Err(e) => bad_req(e),
    }
}

#[derive(Deserialize)]
struct SftpDownloadQuery {
    path: String,
}

async fn sftp_download(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<SftpDownloadQuery>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let file_size = match state.ssh.sftp_download_bytes(&id, &q.path, tx).await {
        Ok(sz) => sz,
        Err(e) => return bad_req(e),
    };
    let filename = q
        .path
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("download.bin")
        .replace('"', "_");
    let stream = async_stream::stream! {
        while let Some(item) = rx.recv().await {
            yield item;
        }
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, file_size.to_string())
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{filename}\""),
        )
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[derive(Deserialize)]
struct SftpUploadQuery {
    path: String,
    #[serde(default)]
    overwrite: bool,
}

async fn sftp_upload(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<SftpUploadQuery>,
    body: Body,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    let stream = body.into_data_stream();
    match state
        .ssh
        .sftp_upload_stream(&id, &q.path, q.overwrite, stream)
        .await
    {
        Ok(bytes) => Json(json!({ "ok": true, "path": q.path, "bytes": bytes })).into_response(),
        Err(e) => bad_req(e),
    }
}
