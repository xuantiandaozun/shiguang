use super::*;
use axum::body::Bytes;
use futures_util::{stream, StreamExt};
use reqsign_aliyun_oss::{Credential, RequestSigner, SigningVersion};
use reqsign_core::SignRequest;
use shiguang_protocol::{relay_object, RELAY_PART_SIZE};

const BUCKET: &str = "shiguang-device-relay-1462059990432848";
const DIRECT: u64 = 1024 * 1024;
const TTL: Duration = Duration::from_secs(7200);
const INVALID: Failure = (StatusCode::BAD_REQUEST, "文件传输任务无效");
const OSS: Failure = (StatusCode::BAD_GATEWAY, "OSS 中转未配置或签名失败");

pub(super) struct Job {
    owner: String,
    device: String,
    path: String,
    size: u64,
    download: bool,
    secret: String,
    blob: Option<Bytes>,
    started: bool,
    result: Option<Report>,
    expires: Instant,
    progress: u64,
}
#[derive(Deserialize)]
struct Create {
    path: String,
    size: u64,
    download: bool,
}
#[derive(Deserialize)]
struct Start {
    hash: Option<String>,
}
#[derive(Deserialize, Serialize, Clone)]
struct Report {
    hash: Option<String>,
    error: Option<String>,
}

pub(super) fn routes() -> Router<Arc<ServerState>> {
    Router::new()
        .route("/device-relay/devices/:id/transfers", post(create))
        .route("/device-relay/devices/:id/recycle", post(recycle))
        .route(
            "/device-relay/transfers/:id",
            get(status).post(start).delete(finish),
        )
        .route("/device-relay/transfers/:id/report", post(report))
        .route("/device-relay/transfers/:id/progress", put(progress))
        .route("/device-relay/blob/:id", get(get_blob).put(put_blob))
}

async fn signed(method: &str, id: &str) -> Api<String> {
    sign_object(method, "transfers", id).await
}

pub(super) async fn sign_object(method: &str, prefix: &str, id: &str) -> Api<String> {
    let env = |key| {
        std::env::var(key)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .ok_or(OSS)
    };
    let cred = Credential {
        access_key_id: env("SHIGUANG_OSS_ACCESS_KEY_ID")?,
        access_key_secret: env("SHIGUANG_OSS_ACCESS_KEY_SECRET")?,
        security_token: None,
        expires_in: None,
    };
    let context = reqsign_core::Context::new()
        .with_crypto(reqsign_crypto_rustcrypto::RustCryptoProvider::new());
    let mut parts = axum::http::Request::builder()
        .method(method)
        .uri(format!(
            "https://{BUCKET}.oss-cn-chengdu.aliyuncs.com/{prefix}/{id}"
        ))
        .body(())
        .map_err(|_| OSS)?
        .into_parts()
        .0;
    RequestSigner::new(BUCKET)
        .with_region("cn-chengdu")
        .with_signing_version(SigningVersion::V4)
        .sign_request(
            &context,
            &mut parts,
            Some(&cred),
            Some(Duration::from_secs(3900)),
        )
        .await
        .map_err(|_| OSS)?;
    Ok(parts.uri.to_string())
}

async fn ticket(id: &str, size: u64, secret: &str, method: &str) -> Api<Value> {
    let mut urls = Vec::new();
    if size >= DIRECT {
        for part in 0..size.div_ceil(RELAY_PART_SIZE) {
            urls.push(signed(method, &relay_object(id, part)).await?);
        }
    }
    // Older builds must reject multi-object jobs instead of accepting only the first part.
    let url = if urls.len() == 1 { urls.pop() } else { None };
    Ok(json!({"id":id,"size":size,"secret":secret,"url":url,"parts":urls}))
}

async fn create(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(device): Path<String>,
    Json(req): Json<Create>,
) -> Api<Json<Value>> {
    let owner = controller(&state, &headers)?;
    if req.size > 5 * 1024 * 1024 * 1024 || req.path.is_empty() || req.path.len() > 8192 {
        return Err(INVALID);
    }
    if !state
        .device_relay
        .peers
        .lock()
        .unwrap()
        .contains_key(&device)
    {
        return Err(OFFLINE);
    }
    let id = Uuid::new_v4().simple().to_string();
    let secret = Uuid::new_v4().simple().to_string();
    let data = ticket(
        &id,
        req.size,
        &secret,
        if req.download { "GET" } else { "PUT" },
    )
    .await?;
    let mut jobs = state.device_relay.transfers.lock().unwrap();
    jobs.retain(|_, job| job.expires > Instant::now());
    if jobs.len() >= 32 {
        return Err((StatusCode::TOO_MANY_REQUESTS, "传输任务过多"));
    }
    jobs.insert(
        id.clone(),
        Job {
            owner,
            device,
            path: req.path,
            size: req.size,
            download: req.download,
            secret: secret.clone(),
            blob: None,
            started: false,
            result: None,
            expires: Instant::now() + TTL,
            progress: 0,
        },
    );
    Ok(Json(data))
}

fn authorized<'a>(
    jobs: &'a mut HashMap<String, Job>,
    id: &str,
    headers: &HeaderMap,
) -> Api<&'a mut Job> {
    jobs.get_mut(id)
        .filter(|j| j.expires > Instant::now() && bearer(headers) == Some(j.secret.as_str()))
        .ok_or(UNKNOWN)
}
async fn put_blob(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Api<StatusCode> {
    let mut jobs = state.device_relay.transfers.lock().unwrap();
    let job = authorized(&mut jobs, &id, &headers)?;
    if job.size >= DIRECT || job.size != bytes.len() as u64 || job.blob.is_some() {
        return Err(INVALID);
    }
    job.blob = Some(bytes);
    Ok(StatusCode::NO_CONTENT)
}
async fn get_blob(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Api<Bytes> {
    let mut jobs = state.device_relay.transfers.lock().unwrap();
    authorized(&mut jobs, &id, &headers)?
        .blob
        .clone()
        .ok_or(UNKNOWN)
}
async fn start(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<Start>,
) -> Api<Json<Value>> {
    let owner = controller(&state, &headers)?;
    let (device, path, size, download, secret) = {
        let mut jobs = state.device_relay.transfers.lock().unwrap();
        let job = jobs
            .get_mut(&id)
            .filter(|j| j.owner == owner && !j.started && j.expires > Instant::now())
            .ok_or(UNKNOWN)?;
        if !job.download && req.hash.as_ref().is_none_or(|s| s.len() != 64) {
            return Err(INVALID);
        }
        job.started = true;
        (
            job.device.clone(),
            job.path.clone(),
            job.size,
            job.download,
            job.secret.clone(),
        )
    };
    let ticket = ticket(&id, size, &secret, if download { "PUT" } else { "GET" }).await?;
    let response = dispatch(
        &state,
        &headers,
        &device,
        DirectoryRequest {
            path,
            operation: Some(FileOperation::Transfer {
                ticket,
                download,
                hash: req.hash,
            }),
        },
    )
    .await?;
    if response["accepted"] != true {
        return Err((StatusCode::BAD_GATEWAY, "设备未接受传输"));
    }
    Ok(Json(response))
}
async fn progress(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(done): Json<u64>,
) -> Api<StatusCode> {
    let mut jobs = state.device_relay.transfers.lock().unwrap();
    let job = authorized(&mut jobs, &id, &headers)?;
    if !job.started || done > job.size {
        return Err(INVALID);
    }
    job.progress = job.progress.max(done);
    Ok(StatusCode::NO_CONTENT)
}
async fn report(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(data): Json<Report>,
) -> Api<StatusCode> {
    let mut jobs = state.device_relay.transfers.lock().unwrap();
    let job = authorized(&mut jobs, &id, &headers)?;
    if !job.started
        || job.result.is_some()
        || data.error.as_ref().is_some_and(|s| s.len() > 4096)
        || data.hash.as_ref().is_some_and(|s| s.len() != 64)
    {
        return Err(INVALID);
    }
    job.result = Some(data);
    Ok(StatusCode::NO_CONTENT)
}
async fn status(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Api<Json<Value>> {
    let owner = controller(&state, &headers)?;
    let jobs = state.device_relay.transfers.lock().unwrap();
    let job = jobs
        .get(&id)
        .filter(|j| j.owner == owner && j.expires > Instant::now())
        .ok_or(UNKNOWN)?;
    if job.result.is_none()
        && !state
            .device_relay
            .peers
            .lock()
            .unwrap()
            .contains_key(&job.device)
    {
        return Err(OFFLINE);
    }
    Ok(Json(json!({"result":job.result,"progress":job.progress})))
}
async fn finish(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Api<StatusCode> {
    let owner = controller(&state, &headers)?;
    let job = {
        let mut jobs = state.device_relay.transfers.lock().unwrap();
        if !jobs.get(&id).is_some_and(|j| j.owner == owner) {
            return Err(UNKNOWN);
        }
        jobs.remove(&id).ok_or(UNKNOWN)?
    };
    if job.size >= DIRECT {
        let client = reqwest::Client::new();
        let results = stream::iter(0..job.size.div_ceil(RELAY_PART_SIZE))
            .map(|part| {
                let client = client.clone();
                let object = relay_object(&id, part);
                async move {
                    let url = signed("DELETE", &object).await?;
                    let response = client
                        .delete(url)
                        .timeout(Duration::from_secs(8))
                        .send()
                        .await
                        .map_err(|_| OSS)?;
                    if !response.status().is_success() {
                        return Err(OSS);
                    }
                    Ok(())
                }
            })
            .buffer_unordered(12)
            .collect::<Vec<Api<()>>>()
            .await;
        if results.iter().any(Result::is_err) {
            return Err(OSS);
        }
    }
    Ok(StatusCode::NO_CONTENT)
}
async fn recycle(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<DirectoryRequest>,
) -> Api<Json<Value>> {
    let result = dispatch(
        &state,
        &headers,
        &id,
        DirectoryRequest {
            path: req.path,
            operation: Some(FileOperation::Recycle),
        },
    )
    .await?;
    Ok(Json(result))
}
