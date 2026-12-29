use super::*;
use axum::extract::Query;
use tokio::sync::Notify;

const CMD_TTL: Duration = Duration::from_secs(1800);
const MAX_ACTIVE_JOBS: usize = 32;
const MAX_SPEC_BYTES: usize = 512 * 1024;
const MAX_LIVE_TAIL_BYTES: usize = 32 * 1024;
const MAX_STREAM_BYTES: usize = 512 * 1024;
const INVALID_CMD: Failure = (StatusCode::BAD_REQUEST, "命令参数无效");

pub(super) struct CommandJob {
    owner: String,
    device: String,
    secret: String,
    started_at: Instant,
    expires: Instant,
    output_tail: String,
    cancel_requested: bool,
    result: Option<CommandReport>,
    notify: Arc<Notify>,
}

#[derive(Deserialize, Serialize, Clone)]
pub(super) struct CommandReport {
    pub status: String,
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub stdout: String,
    #[serde(default)]
    pub stderr: String,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Deserialize)]
struct OutputChunk {
    text: String,
}

#[derive(Deserialize, Default)]
struct WaitQuery {
    #[serde(default)]
    wait_ms: u64,
}

pub(super) fn routes() -> Router<Arc<ServerState>> {
    Router::new()
        .route("/device-relay/devices/:id/commands", post(create))
        .route("/device-relay/commands/:id", get(status).delete(finish))
        .route("/device-relay/commands/:id/output", post(append_output))
        .route("/device-relay/commands/:id/report", post(report))
        .route("/device-relay/commands/:id/cancel", post(cancel))
}

fn validate_spec(spec: &Value) -> Api<()> {
    let Some(obj) = spec.as_object() else {
        return Err(INVALID_CMD);
    };
    let serialized_len = serde_json::to_vec(spec)
        .map(|v| v.len())
        .unwrap_or(usize::MAX);
    if serialized_len > MAX_SPEC_BYTES {
        return Err((StatusCode::BAD_REQUEST, "命令请求过大"));
    }
    let has_command = obj
        .get("command")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    let has_argv = obj
        .get("argv")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    let has_python = obj
        .get("python_code")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    if !has_command && !has_argv && !has_python {
        return Err((
            StatusCode::BAD_REQUEST,
            "请提供 command、argv 或 python_code",
        ));
    }
    if let Some(secs) = obj.get("timeout_secs").and_then(Value::as_u64) {
        if secs == 0 || secs > 600 {
            return Err((StatusCode::BAD_REQUEST, "超时时间应在 1 至 600 秒之间"));
        }
    }
    Ok(())
}

fn trim_tail_utf8(buf: &mut String, max_bytes: usize) {
    if buf.len() <= max_bytes {
        return;
    }
    let mut start = buf.len() - max_bytes;
    while start < buf.len() && !buf.is_char_boundary(start) {
        start += 1;
    }
    buf.drain(..start);
}

fn authorized_cmd<'a>(
    jobs: &'a mut HashMap<String, CommandJob>,
    id: &str,
    headers: &HeaderMap,
) -> Api<&'a mut CommandJob> {
    jobs.get_mut(id)
        .filter(|j| j.expires > Instant::now() && bearer(headers) == Some(j.secret.as_str()))
        .ok_or(UNKNOWN)
}

async fn create(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(device): Path<String>,
    Json(spec): Json<Value>,
) -> Api<Json<Value>> {
    let owner = controller(&state, &headers)?;
    validate_spec(&spec)?;
    if !state
        .device_relay
        .peers
        .lock()
        .unwrap()
        .contains_key(&device)
    {
        return Err(OFFLINE);
    }
    let job_id = Uuid::new_v4().simple().to_string();
    let secret = Uuid::new_v4().simple().to_string();
    {
        let mut jobs = state.device_relay.commands.lock().unwrap();
        jobs.retain(|_, job| job.expires > Instant::now());
        if jobs.len() >= MAX_ACTIVE_JOBS {
            return Err((StatusCode::TOO_MANY_REQUESTS, "命令任务过多"));
        }
        jobs.insert(
            job_id.clone(),
            CommandJob {
                owner,
                device: device.clone(),
                secret: secret.clone(),
                started_at: Instant::now(),
                expires: Instant::now() + CMD_TTL,
                output_tail: String::new(),
                cancel_requested: false,
                result: None,
                notify: Arc::new(Notify::new()),
            },
        );
    }

    let dispatched = dispatch(
        &state,
        &headers,
        &device,
        DirectoryRequest {
            path: String::new(),
            operation: Some(FileOperation::RunCommand {
                job_id: job_id.clone(),
                secret,
                spec,
            }),
        },
    )
    .await;

    match dispatched {
        Ok(response) if response["accepted"] == true => Ok(Json(json!({
            "job_id": job_id,
            "accepted": true
        }))),
        Ok(response) => {
            state.device_relay.commands.lock().unwrap().remove(&job_id);
            if response.get("accepted").is_none() {
                Err((
                    StatusCode::BAD_GATEWAY,
                    "设备端版本过旧，不支持命令执行，请更新设备端",
                ))
            } else {
                Err((
                    StatusCode::TOO_MANY_REQUESTS,
                    "设备当前并行命令过多或拒绝执行",
                ))
            }
        }
        Err(err) => {
            state.device_relay.commands.lock().unwrap().remove(&job_id);
            Err(err)
        }
    }
}

async fn append_output(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(chunk): Json<OutputChunk>,
) -> Api<StatusCode> {
    if chunk.text.len() > 64 * 1024 {
        return Err(INVALID_CMD);
    }
    let notify = {
        let mut jobs = state.device_relay.commands.lock().unwrap();
        let job = authorized_cmd(&mut jobs, &id, &headers)?;
        if job.result.is_some() {
            return Ok(StatusCode::NO_CONTENT);
        }
        job.output_tail.push_str(&chunk.text);
        trim_tail_utf8(&mut job.output_tail, MAX_LIVE_TAIL_BYTES);
        job.notify.clone()
    };
    notify.notify_waiters();
    Ok(StatusCode::NO_CONTENT)
}

async fn report(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(data): Json<CommandReport>,
) -> Api<StatusCode> {
    if data.stdout.len() > MAX_STREAM_BYTES
        || data.stderr.len() > MAX_STREAM_BYTES
        || data.error.as_ref().is_some_and(|e| e.len() > 8192)
    {
        return Err(INVALID_CMD);
    }
    let notify = {
        let mut jobs = state.device_relay.commands.lock().unwrap();
        let job = authorized_cmd(&mut jobs, &id, &headers)?;
        if job.result.is_some() {
            return Ok(StatusCode::NO_CONTENT);
        }
        job.result = Some(data);
        job.notify.clone()
    };
    notify.notify_waiters();
    Ok(StatusCode::NO_CONTENT)
}

async fn status(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<WaitQuery>,
) -> Api<Json<Value>> {
    let owner = controller(&state, &headers)?;
    let wait_ms = query.wait_ms.min(25_000);
    let deadline = Instant::now() + Duration::from_millis(wait_ms);

    loop {
        let (notify, snapshot, device_id) = {
            let jobs = state.device_relay.commands.lock().unwrap();
            let job = jobs
                .get(&id)
                .filter(|j| j.owner == owner && j.expires > Instant::now())
                .ok_or(UNKNOWN)?;
            let elapsed_ms = job.started_at.elapsed().as_millis() as u64;
            if let Some(ref result) = job.result {
                return Ok(Json(json!({
                    "finished": true,
                    "status": result.status,
                    "exit_code": result.exit_code,
                    "stdout": result.stdout,
                    "stderr": result.stderr,
                    "truncated": result.truncated,
                    "duration_ms": result.duration_ms,
                    "error": result.error,
                    "elapsed_ms": elapsed_ms,
                    "output_tail": job.output_tail
                })));
            }
            (
                job.notify.clone(),
                json!({
                    "finished": false,
                    "status": if job.cancel_requested { "cancelling" } else { "running" },
                    "elapsed_ms": elapsed_ms,
                    "output_tail": job.output_tail
                }),
                job.device.clone(),
            )
        };

        let online = state
            .device_relay
            .peers
            .lock()
            .unwrap()
            .contains_key(&device_id);
        if !online {
            return Err(OFFLINE);
        }

        let now = Instant::now();
        if now >= deadline {
            return Ok(Json(snapshot));
        }
        let step = (deadline - now).min(Duration::from_secs(1));
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        // Re-check right after registering waiter to avoid missed wakeups.
        let finished_now = {
            let jobs = state.device_relay.commands.lock().unwrap();
            jobs.get(&id).is_some_and(|j| j.result.is_some())
        };
        if finished_now {
            continue;
        }
        let _ = timeout(step, notified).await;
    }
}

async fn cancel(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Api<Json<Value>> {
    let owner = controller(&state, &headers)?;
    let (device, notify, already_done) = {
        let mut jobs = state.device_relay.commands.lock().unwrap();
        let job = jobs
            .get_mut(&id)
            .filter(|j| j.owner == owner && j.expires > Instant::now())
            .ok_or(UNKNOWN)?;
        job.cancel_requested = true;
        (job.device.clone(), job.notify.clone(), job.result.is_some())
    };
    if !already_done {
        let _ = dispatch(
            &state,
            &headers,
            &device,
            DirectoryRequest {
                path: String::new(),
                operation: Some(FileOperation::CancelCommand { job_id: id }),
            },
        )
        .await;
    }
    notify.notify_waiters();
    Ok(Json(json!({ "cancelled": true })))
}

async fn finish(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Api<StatusCode> {
    let owner = controller(&state, &headers)?;
    let mut jobs = state.device_relay.commands.lock().unwrap();
    if !jobs.get(&id).is_some_and(|j| j.owner == owner) {
        return Err(UNKNOWN);
    }
    jobs.remove(&id);
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use crate::{build_app, config::ServerConfig};
    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use futures_util::{SinkExt, StreamExt};
    use http_body_util::BodyExt;
    use serde_json::{json, Value};
    use shiguang_protocol::{RegisterDeviceRequest, RegisterDeviceResponse};
    use std::time::{Duration, Instant};
    use tokio_tungstenite::{
        connect_async,
        tungstenite::{client::IntoClientRequest, Message},
    };
    use tower::ServiceExt;

    #[tokio::test]
    async fn relay_command_long_poll_and_cancel_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = ServerConfig::for_test(dir.path().to_path_buf(), "boot_cmd_secret".into());
        let (app, _state) = build_app(cfg, false).unwrap();

        // Register a desktop controller
        let reg_body = serde_json::to_vec(&RegisterDeviceRequest {
            bootstrap_token: "boot_cmd_secret".into(),
            invite_token: None,
            device_id: "ctrl-01".into(),
            device_name: "主端".into(),
            platform: "windows".into(),
            arch: "x86_64".into(),
        })
        .unwrap();
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/register")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(reg_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let ctrl: RegisterDeviceResponse =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();

        // Start real TCP listener so WS + HTTP work end-to-end
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let http = reqwest::Client::new();
        let base = format!("http://{addr}/api/v1/device-relay");

        // Register target device
        let dev: Value = http
            .post(format!("{base}/register"))
            .bearer_auth("boot_cmd_secret")
            .json(&json!({ "name": "目标电脑" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let dev_id = dev["id"].as_str().unwrap().to_string();
        let dev_token = dev["token"].as_str().unwrap().to_string();

        // Connect simulated device WS
        let mut ws_req = format!("ws://{addr}/api/v1/device-relay/ws")
            .into_client_request()
            .unwrap();
        ws_req.headers_mut().insert(
            "Authorization",
            format!("Bearer {dev_token}").parse().unwrap(),
        );
        let (mut ws, _) = connect_async(ws_req).await.unwrap();

        // Spawn simulated device worker that handles run_command & cancel_command
        let base_dev = base.clone();
        let http_dev = http.clone();
        let cancelled_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancelled_ref = cancelled_flag.clone();
        let dev_task = tokio::spawn(async move {
            while let Some(Ok(msg)) = ws.next().await {
                let text = match msg {
                    Message::Text(t) => t,
                    Message::Ping(_) | Message::Pong(_) => {
                        let _ = ws.flush().await;
                        continue;
                    }
                    _ => break,
                };
                let req: Value = serde_json::from_str(&text).unwrap();
                match req["operation"]["kind"].as_str() {
                    Some("run_command") => {
                        let job_id = req["operation"]["job_id"].as_str().unwrap().to_string();
                        let secret = req["operation"]["secret"].as_str().unwrap().to_string();
                        let mode = req["operation"]["spec"]["command"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        ws.send(Message::Text(json!({"accepted": true}).to_string()))
                            .await
                            .unwrap();
                        if mode == "quick" {
                            let h = http_dev.clone();
                            let b = base_dev.clone();
                            tokio::spawn(async move {
                                tokio::time::sleep(Duration::from_millis(80)).await;
                                let _ = h
                                    .post(format!("{b}/commands/{job_id}/output"))
                                    .bearer_auth(&secret)
                                    .json(&json!({"text": "partial\n"}))
                                    .send()
                                    .await;
                                let _ = h
                                    .post(format!("{b}/commands/{job_id}/report"))
                                    .bearer_auth(&secret)
                                    .json(&json!({
                                        "status": "done",
                                        "exit_code": 0,
                                        "stdout": "hello from target\n",
                                        "stderr": "",
                                        "truncated": false,
                                        "duration_ms": 80,
                                        "error": null
                                    }))
                                    .send()
                                    .await;
                            });
                        }
                    }
                    Some("cancel_command") => {
                        cancelled_ref.store(true, std::sync::atomic::Ordering::SeqCst);
                        ws.send(Message::Text(json!({"cancelled": true}).to_string()))
                            .await
                            .unwrap();
                    }
                    _ => {
                        ws.send(Message::Text(json!({"error": "unexpected"}).to_string()))
                            .await
                            .unwrap();
                    }
                }
            }
        });

        // Wait until the server's on_upgrade task registers the peer as online
        for _ in 0..40 {
            let list: Value = http
                .get(format!("{base}/devices"))
                .bearer_auth(&ctrl.device_token)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if list["devices"][0]["online"] == true {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        // 1. Dispatch quick command and verify Notify long-poll wakes up immediately
        let created_resp = http
            .post(format!("{base}/devices/{dev_id}/commands"))
            .bearer_auth(&ctrl.device_token)
            .json(&json!({ "command": "quick" }))
            .send()
            .await
            .unwrap();
        let created_status = created_resp.status();
        let created_text = created_resp.text().await.unwrap();
        assert_eq!(
            created_status,
            StatusCode::OK,
            "create failed: {created_status} {created_text}"
        );
        let created: Value = serde_json::from_str(&created_text).unwrap();
        let job_id = created["job_id"].as_str().unwrap().to_string();

        let t0 = Instant::now();
        let poll_resp = http
            .get(format!("{base}/commands/{job_id}?wait_ms=10000"))
            .bearer_auth(&ctrl.device_token)
            .send()
            .await
            .unwrap();
        let poll_status = poll_resp.status();
        let poll_text = poll_resp.text().await.unwrap();
        assert_eq!(
            poll_status,
            StatusCode::OK,
            "poll failed: {poll_status} {poll_text}"
        );
        let poll: Value = serde_json::from_str(&poll_text).unwrap();
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "long-poll should wake immediately"
        );
        assert_eq!(poll["finished"], true);
        assert_eq!(poll["status"], "done");
        assert_eq!(poll["exit_code"], 0);
        assert_eq!(poll["stdout"], "hello from target\n");

        let del = http
            .delete(format!("{base}/commands/{job_id}"))
            .bearer_auth(&ctrl.device_token)
            .send()
            .await
            .unwrap();
        assert_eq!(del.status(), StatusCode::NO_CONTENT);

        // 2. Dispatch long command and verify cancel reaches device
        let created2: Value = http
            .post(format!("{base}/devices/{dev_id}/commands"))
            .bearer_auth(&ctrl.device_token)
            .json(&json!({ "command": "hang" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let job2 = created2["job_id"].as_str().unwrap();
        let cancel_resp: Value = http
            .post(format!("{base}/commands/{job2}/cancel"))
            .bearer_auth(&ctrl.device_token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(cancel_resp["cancelled"], true);
        assert!(cancelled_flag.load(std::sync::atomic::Ordering::SeqCst));

        dev_task.abort();
        // A queued setting must not reach a legacy peer, and only the latest value
        // may be delivered when the same device reconnects with management support.
        let manage = |value: Value| {
            http.post(format!("{base}/manage"))
                .bearer_auth(&ctrl.device_token)
                .json(&value)
        };
        let rename = manage(json!({"kind":"rename","id":dev_id,"name":"新名称"}))
            .send()
            .await
            .unwrap();
        assert_eq!(rename.status(), StatusCode::OK);
        // Simulate an old auto-start client submitting a stale local name.
        let old = http
            .put(format!("{base}/name"))
            .bearer_auth(&dev_token)
            .json(&json!({"name":"旧名称"}))
            .send()
            .await
            .unwrap();
        assert_eq!(old.status(), StatusCode::NO_CONTENT);
        let unsigned = manage(json!({"kind":"update","id":dev_id,"object":"a".repeat(32),"manifest":"{}","signature":"invalid"})).send().await.unwrap();
        assert_eq!(unsigned.status(), StatusCode::BAD_REQUEST);
        for enabled in [true, false] {
            let response = manage(json!({"kind":"autostart","enabled":enabled,"id":dev_id}))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }
        let mut req = format!("ws://{addr}/api/v1/device-relay/ws")
            .into_client_request()
            .unwrap();
        req.headers_mut().insert(
            "Authorization",
            format!("Bearer {dev_token}").parse().unwrap(),
        );
        req.headers_mut()
            .insert("x-device-version", "0.1.0".parse().unwrap());
        let (mut upgraded, _) = connect_async(req).await.unwrap();
        tokio::time::timeout(Duration::from_secs(4), async {
            for expected in ["autostart", "rename"] {
                loop {
                    if let Message::Text(text) = upgraded.next().await.unwrap().unwrap() {
                        let v: Value = serde_json::from_str(&text).unwrap();
                        let a = &v["operation"]["action"];
                        assert_eq!(a["kind"], expected);
                        if expected == "autostart" {
                            assert_eq!(a["enabled"], false);
                        } else {
                            assert_eq!(a["name"], "新名称");
                        }
                        upgraded
                            .send(Message::Text(
                                json!({"managed":true,"autostart":false}).to_string(),
                            ))
                            .await
                            .unwrap();
                        break;
                    }
                }
            }
            loop {
                let list: Value = http
                    .get(format!("{base}/devices"))
                    .bearer_auth(&ctrl.device_token)
                    .send()
                    .await
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                let d = &list["devices"][0];
                if d["tasks"][1]["status"] == "已完成" {
                    assert_eq!(d["autostart"], false);
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        server_task.abort();
    }
}
