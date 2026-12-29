use super::*;
use axum::{
    body::{Body, Bytes},
    extract::Query,
    http::{header, HeaderValue},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use tokio::io::AsyncReadExt;

const CLIENT_FILENAME: &str = "shiguang-device.exe";
const DEFAULT_TTL_HOURS: u64 = 24;
const MIN_TTL_HOURS: u64 = 1;
const MAX_TTL_HOURS: u64 = 168;

#[derive(Deserialize, Default)]
struct CreateDownloadLinkReq {
    #[serde(default)]
    ttl_hours: Option<u64>,
}

#[derive(Deserialize)]
struct DownloadQuery {
    #[serde(default)]
    token: Option<String>,
}

struct ClientFileMeta {
    size_bytes: u64,
    sha256: String,
    updated_at: Option<String>,
}

pub(super) fn routes() -> Router<Arc<ServerState>> {
    Router::new()
        .route("/device-relay/client-info", get(client_info))
        .route(
            "/device-relay/client-download-link",
            post(create_download_link),
        )
        .route("/device-relay/client-download", get(download_client))
}

fn client_binary_path(state: &ServerState) -> PathBuf {
    if let Ok(custom) = std::env::var("SHIGUANG_DEVICE_CLIENT_PATH") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    state
        .config
        .data_dir
        .join("downloads")
        .join(CLIENT_FILENAME)
}

fn inspect_client_file_sync(path: &Path) -> std::io::Result<Option<ClientFileMeta>> {
    let meta = match std::fs::metadata(path) {
        Ok(m) if m.is_file() => m,
        Ok(_) => return Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let updated_at = meta
        .modified()
        .ok()
        .map(|t| DateTime::<Utc>::from(t).to_rfc3339());
    Ok(Some(ClientFileMeta {
        size_bytes: meta.len(),
        sha256: hex::encode(hasher.finalize()),
        updated_at,
    }))
}

async fn inspect_client_file(path: PathBuf) -> Api<Option<ClientFileMeta>> {
    tokio::task::spawn_blocking(move || inspect_client_file_sync(&path))
        .await
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "读取客户端安装包失败"))?
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "读取客户端安装包失败"))
}

async fn client_info(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
) -> Api<Json<Value>> {
    controller(&state, &headers)?;
    let path = client_binary_path(&state);
    let info = inspect_client_file(path).await?;
    let public_url = state.config.public_url.as_deref();
    match info {
        Some(meta) => Ok(Json(json!({
            "available": true,
            "filename": CLIENT_FILENAME,
            "size_bytes": meta.size_bytes,
            "sha256": meta.sha256,
            "updated_at": meta.updated_at,
            "public_url": public_url,
        }))),
        None => Ok(Json(json!({
            "available": false,
            "filename": CLIENT_FILENAME,
            "size_bytes": 0,
            "sha256": Value::Null,
            "updated_at": Value::Null,
            "public_url": public_url,
        }))),
    }
}

async fn create_download_link(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    body: Option<Json<CreateDownloadLinkReq>>,
) -> Api<Json<Value>> {
    let owner = controller(&state, &headers)?;
    let ttl_hours = body
        .and_then(|Json(r)| r.ttl_hours)
        .unwrap_or(DEFAULT_TTL_HOURS)
        .clamp(MIN_TTL_HOURS, MAX_TTL_HOURS);

    let file_path = client_binary_path(&state);
    let meta = inspect_client_file(file_path).await?.ok_or((
        StatusCode::NOT_FOUND,
        "服务端尚未上传目标设备安装包 (shiguang-device.exe)",
    ))?;

    let now = Utc::now();
    let expires_dt = now + ChronoDuration::hours(ttl_hours as i64);
    let now_ts = now.timestamp();
    let expires_ts = expires_dt.timestamp();
    let token = format!(
        "sgdl_{}{}",
        Uuid::new_v4().simple(),
        Uuid::new_v4().simple()
    );
    let token_hash = sha256_hex(token.as_bytes());

    {
        let db = state.device_relay.db.lock().unwrap();
        let _ = db.execute(
            "DELETE FROM relay_download_tokens WHERE expires_at <= ?1",
            params![now_ts],
        );
        db.execute(
            "INSERT INTO relay_download_tokens (token_hash, created_by, expires_at, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![token_hash, owner, expires_ts, now_ts],
        )
        .map_err(|_| STORAGE)?;
    }

    let path = format!("/api/v1/device-relay/client-download?token={token}");
    let url = state
        .config
        .public_url
        .as_deref()
        .map(|base| format!("{base}{path}"));

    Ok(Json(json!({
        "path": path,
        "public_url": state.config.public_url,
        "url": url,
        "filename": CLIENT_FILENAME,
        "size_bytes": meta.size_bytes,
        "sha256": meta.sha256,
        "updated_at": meta.updated_at,
        "expires_at": expires_dt.to_rfc3339(),
        "ttl_hours": ttl_hours,
    })))
}

fn verify_download_token(state: &ServerState, raw_token: &str) -> Api<bool> {
    let token = raw_token.trim();
    if !token.starts_with("sgdl_") || token.len() != 69 {
        return Ok(false);
    }
    let now_ts = Utc::now().timestamp();
    let hash = sha256_hex(token.as_bytes());
    let db = state.device_relay.db.lock().unwrap();
    let _ = db.execute(
        "DELETE FROM relay_download_tokens WHERE expires_at <= ?1",
        params![now_ts],
    );
    let exists = db
        .query_row(
            "SELECT 1 FROM relay_download_tokens WHERE token_hash=?1 AND expires_at > ?2",
            params![hash, now_ts],
            |_| Ok(()),
        )
        .optional()
        .map_err(|_| STORAGE)?
        .is_some();
    Ok(exists)
}

async fn download_client(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Query(query): Query<DownloadQuery>,
) -> Api<Response> {
    let authorized = if let Some(tok) = query.token.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        verify_download_token(&state, tok)?
    } else {
        controller(&state, &headers).is_ok()
    };
    if !authorized {
        return Err((
            StatusCode::UNAUTHORIZED,
            "下载链接无效或已过期，请在拾光主端「设备管理」重新获取",
        ));
    }

    let file_path = client_binary_path(&state);
    let mut file = tokio::fs::File::open(&file_path).await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            (
                StatusCode::NOT_FOUND,
                "服务端尚未上传目标设备安装包 (shiguang-device.exe)",
            )
        } else {
            (StatusCode::INTERNAL_SERVER_ERROR, "无法读取目标设备安装包")
        }
    })?;
    let meta = file
        .metadata()
        .await
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "无法读取安装包元数据"))?;
    if !meta.is_file() {
        return Err((
            StatusCode::NOT_FOUND,
            "服务端尚未上传目标设备安装包 (shiguang-device.exe)",
        ));
    }
    let size = meta.len();

    let stream = async_stream::stream! {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match file.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => yield Ok::<Bytes, std::io::Error>(Bytes::copy_from_slice(&buf[..n])),
                Err(e) => {
                    yield Err(e);
                    break;
                }
            }
        }
    };

    let mut resp = Response::new(Body::from_stream(stream));
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    h.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment; filename=\"shiguang-device.exe\""),
    );
    if let Ok(len_val) = HeaderValue::from_str(&size.to_string()) {
        h.insert(header::CONTENT_LENGTH, len_val);
    }
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    Ok(resp.into_response())
}
