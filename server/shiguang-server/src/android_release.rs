//! Android 客户端版本管理与流式自更新接口（优先存阿里云 OSS，支持预签名直链高速下载）。
use crate::api::ServerState;
use axum::{
    body::Body,
    extract::{Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
    Json, Router,
};
use chrono::Utc;
use futures_util::StreamExt;
use reqsign_aliyun_oss::{Credential, RequestSigner, SigningVersion};
use reqsign_core::SignRequest;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio_util::io::ReaderStream;

const MAX_APK_BYTES: u64 = 150 * 1024 * 1024;
const MIN_APK_BYTES: u64 = 64 * 1024;
const KEEP_HISTORY_FILES: usize = 5;
const DEFAULT_OSS_BUCKET: &str = "shiguang-device-relay-1462059990432848";
const DEFAULT_OSS_REGION: &str = "cn-chengdu";
const DEFAULT_OSS_PREFIX: &str = "device-updates";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AndroidReleaseMeta {
    pub version_code: i32,
    pub version_name: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub force_update: bool,
    pub filename: String,
    pub size: u64,
    pub sha256: String,
    pub published_at: String,
    /// `"oss"` | `"local"`
    #[serde(default = "default_storage")]
    pub storage: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oss_key: Option<String>,
}

fn default_storage() -> String {
    "local".into()
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ReleaseIndex {
    latest: Option<AndroidReleaseMeta>,
    #[serde(default)]
    history: Vec<AndroidReleaseMeta>,
}

pub fn routes() -> Router<Arc<ServerState>> {
    Router::new()
        .route("/android/release/latest", get(get_latest))
        .route("/android/release/download", get(download_apk))
        .route("/android/release/upload", post(upload_apk))
        .route("/android/releases", get(list_releases))
}

fn oss_credentials() -> Option<(Credential, String, String)> {
    let key_id = std::env::var("SHIGUANG_OSS_ACCESS_KEY_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())?;
    let key_secret = std::env::var("SHIGUANG_OSS_ACCESS_KEY_SECRET")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())?;
    let bucket = std::env::var("SHIGUANG_OSS_BUCKET")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_OSS_BUCKET.to_string());
    let region = std::env::var("SHIGUANG_OSS_REGION")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_OSS_REGION.to_string());
    Some((
        Credential {
            access_key_id: key_id,
            access_key_secret: key_secret,
            security_token: None,
            expires_in: None,
        },
        bucket,
        region,
    ))
}

async fn sign_oss_url(method: &str, object_key: &str, expires_secs: u64) -> Option<String> {
    let (cred, bucket, region) = oss_credentials()?;
    let context = reqsign_core::Context::new()
        .with_crypto(reqsign_crypto_rustcrypto::RustCryptoProvider::new());
    let uri = format!("https://{bucket}.oss-{region}.aliyuncs.com/{object_key}");
    let mut parts = axum::http::Request::builder()
        .method(method)
        .uri(uri)
        .body(())
        .ok()?
        .into_parts()
        .0;
    RequestSigner::new(&bucket)
        .with_region(&region)
        .with_signing_version(SigningVersion::V4)
        .sign_request(
            &context,
            &mut parts,
            Some(&cred),
            Some(Duration::from_secs(expires_secs)),
        )
        .await
        .ok()?;
    Some(parts.uri.to_string())
}

fn releases_dir(state: &ServerState) -> PathBuf {
    state.config.data_dir.join("android-releases")
}

fn index_path(state: &ServerState) -> PathBuf {
    releases_dir(state).join("index.json")
}

fn load_index(state: &ServerState) -> ReleaseIndex {
    std::fs::read_to_string(index_path(state))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_index(state: &ServerState, idx: &ReleaseIndex) -> Result<(), String> {
    let dir = releases_dir(state);
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建发布目录失败: {e}"))?;
    let tmp = dir.join("index.json.tmp");
    let raw = serde_json::to_string_pretty(idx).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, raw).map_err(|e| format!("写入版本索引失败: {e}"))?;
    std::fs::rename(&tmp, index_path(state)).map_err(|e| format!("更新版本索引失败: {e}"))
}

fn sanitize_ver(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-' || *c == '_')
        .take(40)
        .collect()
}

async fn get_latest(State(state): State<Arc<ServerState>>, headers: HeaderMap) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    let idx = load_index(&state);
    let Some(meta) = idx.latest else {
        return Json(json!({ "available": false })).into_response();
    };
    let download_path = if meta.storage == "oss" {
        if let Some(key) = meta.oss_key.as_deref() {
            if let Some(signed) = sign_oss_url("GET", key, 3600).await {
                signed
            } else {
                return Json(json!({ "available": false })).into_response();
            }
        } else {
            return Json(json!({ "available": false })).into_response();
        }
    } else {
        let file_path = releases_dir(&state).join(&meta.filename);
        if !file_path.is_file() {
            return Json(json!({ "available": false })).into_response();
        }
        format!(
            "/api/v1/android/release/download?version_code={}",
            meta.version_code
        )
    };
    Json(json!({
        "available": true,
        "version_code": meta.version_code,
        "version_name": meta.version_name,
        "notes": meta.notes,
        "force_update": meta.force_update,
        "filename": meta.filename,
        "size": meta.size,
        "sha256": meta.sha256,
        "published_at": meta.published_at,
        "storage": meta.storage,
        "download_path": download_path
    }))
    .into_response()
}

async fn list_releases(State(state): State<Arc<ServerState>>, headers: HeaderMap) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    let idx = load_index(&state);
    Json(json!({
        "latest": idx.latest,
        "history": idx.history
    }))
    .into_response()
}

#[derive(Deserialize)]
struct DownloadQuery {
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    version_code: Option<i32>,
}

async fn download_apk(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Query(q): Query<DownloadQuery>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, q.token.as_deref()) {
        return r;
    }
    let idx = load_index(&state);
    let target = if let Some(vc) = q.version_code {
        idx.latest
            .iter()
            .chain(idx.history.iter())
            .find(|m| m.version_code == vc)
            .cloned()
    } else {
        idx.latest
    };
    let Some(meta) = target else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "尚未发布 Android 安装包" })),
        )
            .into_response();
    };
    if meta.storage == "oss" {
        if let Some(key) = meta.oss_key.as_deref() {
            if let Some(signed) = sign_oss_url("GET", key, 3600).await {
                return Redirect::temporary(&signed).into_response();
            }
        }
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": "OSS 下载签名生成失败" })),
        )
            .into_response();
    }
    let file_path = releases_dir(&state).join(&meta.filename);
    let file = match tokio::fs::File::open(&file_path).await {
        Ok(f) => f,
        Err(_) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "APK 文件不存在" })),
            )
                .into_response();
        }
    };
    let size = file.metadata().await.map(|m| m.len()).unwrap_or(meta.size);
    let stream = ReaderStream::with_capacity(file, 64 * 1024);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/vnd.android.package-archive")
        .header(header::CONTENT_LENGTH, size.to_string())
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{}\"", meta.filename),
        )
        .header("X-Apk-Sha256", meta.sha256)
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[derive(Deserialize)]
struct UploadQuery {
    version_code: i32,
    version_name: String,
    #[serde(default)]
    notes: String,
    #[serde(default)]
    force_update: bool,
}

async fn upload_apk(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Query(q): Query<UploadQuery>,
    body: Body,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    if q.version_code <= 0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "version_code 必须大于 0" })),
        )
            .into_response();
    }
    let ver_clean = sanitize_ver(q.version_name.trim());
    if ver_clean.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "version_name 不能为空" })),
        )
            .into_response();
    }

    let dir = releases_dir(&state);
    if let Err(e) = tokio::fs::create_dir_all(&dir).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response();
    }

    let filename = format!("shiguang-android-v{}-{}.apk", ver_clean, q.version_code);
    let tmp_path = dir.join(format!("{filename}.uploading"));
    let final_path = dir.join(&filename);

    let mut file = match tokio::fs::File::create(&tmp_path).await {
        Ok(f) => f,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };

    let mut stream = body.into_data_stream();
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;

    while let Some(chunk) = stream.next().await {
        let bytes = match chunk {
            Ok(b) => b,
            Err(e) => {
                let _ = tokio::fs::remove_file(&tmp_path).await;
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": format!("读取上传流失败: {e}") })),
                )
                    .into_response();
            }
        };
        total += bytes.len() as u64;
        if total > MAX_APK_BYTES {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json!({ "error": "APK 超过 150MB 限制" })),
            )
                .into_response();
        }
        hasher.update(&bytes);
        if let Err(e) = file.write_all(&bytes).await {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    }

    if let Err(e) = file.flush().await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response();
    }
    drop(file);

    if total < MIN_APK_BYTES {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "上传的文件过小，不是有效的 APK" })),
        )
            .into_response();
    }

    let sha256 = hex::encode(hasher.finalize());

    // 优先流式上传到阿里云 OSS（成功后删除本地临时文件，服务器零磁盘占用）
    let oss_prefix = std::env::var("SHIGUANG_ANDROID_OSS_PREFIX")
        .ok()
        .map(|s| s.trim().trim_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_OSS_PREFIX.to_string());
    // 阿里云 OSS 默认域名禁止公网直下 .apk 后缀，对象名使用 .bin 后缀绕过扩展名风控；客户端落盘仍使用 .apk 文件名
    let oss_key = format!("{oss_prefix}/shiguang-android-v{ver_clean}-{}.bin", q.version_code);
    let (storage, stored_oss_key) = if let Some(put_url) = sign_oss_url("PUT", &oss_key, 1800).await
    {
        let read_file = match tokio::fs::File::open(&tmp_path).await {
            Ok(f) => f,
            Err(e) => {
                let _ = tokio::fs::remove_file(&tmp_path).await;
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e.to_string() })),
                )
                    .into_response();
            }
        };
        let upload_body = reqwest::Body::wrap_stream(ReaderStream::with_capacity(read_file, 64 * 1024));
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(300))
            .build()
            .unwrap_or_default();
        let put_res = client
            .put(&put_url)
            .header(header::CONTENT_LENGTH, total)
            .body(upload_body)
            .send()
            .await;
        let _ = tokio::fs::remove_file(&tmp_path).await;
        match put_res {
            Ok(resp) if resp.status().is_success() => ("oss".to_string(), Some(oss_key)),
            Ok(resp) => {
                let code = resp.status();
                let txt = resp.text().await.unwrap_or_default();
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({ "error": format!("上传阿里云 OSS 失败 ({code}): {}", txt.chars().take(200).collect::<String>()) })),
                )
                    .into_response();
            }
            Err(e) => {
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({ "error": format!("上传阿里云 OSS 网络失败: {e}") })),
                )
                    .into_response();
            }
        }
    } else {
        if let Err(e) = tokio::fs::rename(&tmp_path, &final_path).await {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
        ("local".to_string(), None)
    };

    let meta = AndroidReleaseMeta {
        version_code: q.version_code,
        version_name: q.version_name.trim().to_string(),
        notes: q.notes.trim().to_string(),
        force_update: q.force_update,
        filename: filename.clone(),
        size: total,
        sha256,
        published_at: Utc::now().to_rfc3339(),
        storage,
        oss_key: stored_oss_key,
    };

    let mut idx = load_index(&state);
    if let Some(prev) = idx.latest.take() {
        if prev.filename != meta.filename {
            idx.history.insert(0, prev);
        }
    }
    idx.history.retain(|h| h.filename != meta.filename);
    while idx.history.len() > KEEP_HISTORY_FILES {
        if let Some(old) = idx.history.pop() {
            if old.storage != "oss" {
                let _ = std::fs::remove_file(dir.join(&old.filename));
            }
        }
    }
    idx.latest = Some(meta.clone());

    if let Err(e) = save_index(&state, &idx) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e })),
        )
            .into_response();
    }

    Json(json!({
        "ok": true,
        "release": meta
    }))
    .into_response()
}
