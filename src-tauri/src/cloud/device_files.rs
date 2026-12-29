use super::DeviceRelayClient;
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tauri::{ipc::Channel, AppHandle};
use tokio_util::sync::CancellationToken;
#[path = "../../../server/device_transfer.rs"]
mod transfer;

pub(super) struct TransferProgress {
    pub phase: String,
    pub done: u64,
    pub total: u64,
    pub text: String,
}

pub(super) fn device_route(id: &str, action: &str) -> Result<String, String> {
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("设备编号无效".into());
    }
    Ok(format!("devices/{id}/{action}"))
}

pub(super) async fn recycle_file(
    relay: &DeviceRelayClient,
    id: &str,
    path: &str,
) -> Result<(), String> {
    let result = relay
        .request(&device_route(id, "recycle")?, Some(json!({"path": path})))
        .await?;
    if result["recycled"] != true {
        return Err(result["error"]
            .as_str()
            .unwrap_or("未收到回收站操作结果，请刷新核对")
            .to_string());
    }
    Ok(())
}

#[tauri::command]
pub async fn cloud_relay_recycle(app: AppHandle, id: String, path: String) -> Result<(), String> {
    let relay = DeviceRelayClient::from_app(&app)?;
    recycle_file(&relay, &id, &path).await
}

pub(super) async fn run_transfer<F>(
    relay: &DeviceRelayClient,
    id: &str,
    local: &Path,
    remote_file_path: String,
    size: u64,
    download: bool,
    cancel: Option<&CancellationToken>,
    on_progress: F,
) -> Result<String, String>
where
    F: Fn(TransferProgress) + Send + Sync,
{
    if !local.is_absolute() {
        return Err("请选择本机绝对文件路径".into());
    }
    if download {
        if local.try_exists().map_err(|e| e.to_string())? {
            return Err("本机文件已存在，请选择其他名称".into());
        }
    }
    if size > transfer::LIMIT {
        return Err("暂只支持不超过 5 GiB 的单个文件".into());
    }
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err("已取消文件传输".into());
    }
    let result = relay
        .request(
            &device_route(id, "transfers")?,
            Some(json!({"path": remote_file_path, "size": size, "download": download})),
        )
        .await?;
    let ticket: transfer::Ticket =
        serde_json::from_value(result).map_err(|_| "服务端返回的任务无效")?;
    if ticket.id.len() != 32
        || !ticket.id.bytes().all(|b| b.is_ascii_hexdigit())
        || ticket.size != size
    {
        return Err("中转任务不匹配".into());
    }
    let route = format!("transfers/{}", ticket.id);
    let base = format!("{}/api/v1/device-relay", relay.base);
    let result: Result<(), String> = async {
        let medium = if ticket.oss() { "OSS" } else { "服务端" };
        let emit_progress = |phase: String, done: u64, text: String| {
            on_progress(TransferProgress {
                phase,
                done,
                total: size,
                text,
            });
        };
        let progress = |done: u64| {
            let phase = if download {
                format!("{medium} → 本机")
            } else {
                format!("本机 → {medium}")
            };
            let text = format!("{phase} · {}%", done * 100 / size.max(1));
            emit_progress(phase, done, text);
        };
        let hash = if !download {
            let phase = format!("本机 → {medium}");
            emit_progress(phase.clone(), 0, format!("{phase}，正在上传…"));
            let send_fut = transfer::send(&ticket, &base, local, &progress);
            let digest = if let Some(tok) = cancel {
                tokio::select! {
                    biased;
                    _ = tok.cancelled() => return Err("已取消文件传输".into()),
                    res = send_fut => res.map_err(|e| e.to_string())?,
                }
            } else {
                send_fut.await.map_err(|e| e.to_string())?
            };
            Some(digest)
        } else {
            None
        };
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Err("已取消文件传输".into());
        }
        let remote_phase = if download {
            format!("目标设备 → {medium}")
        } else {
            format!("{medium} → 目标设备")
        };
        emit_progress(
            remote_phase.clone(),
            0,
            if download {
                format!("{remote_phase}，正在上传…")
            } else {
                format!("{remote_phase}，正在下载并校验…")
            },
        );
        relay.request(&route, Some(json!({"hash": hash}))).await?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3650);
        let mut delay = 100;
        let mut disconnected = None;
        let report = loop {
            if cancel.is_some_and(|c| c.is_cancelled()) {
                return Err("已取消文件传输".into());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err("传输超时，请核对目标文件".into());
            }
            if let Some(tok) = cancel {
                tokio::select! {
                    biased;
                    _ = tok.cancelled() => return Err("已取消文件传输".into()),
                    _ = tokio::time::sleep(Duration::from_millis(delay)) => {}
                }
            } else {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            delay = (delay * 2).min(2000);
            let reply = match relay.request(&route, None).await {
                Ok(value) => {
                    disconnected = None;
                    value
                }
                Err(error) if matches!(error.as_str(), "设备已离线" | "无法连接拾光服务端") =>
                {
                    let since = disconnected.get_or_insert_with(tokio::time::Instant::now);
                    if since.elapsed() > Duration::from_secs(60) {
                        return Err(format!("{error}，请核对目标文件"));
                    }
                    emit_progress(remote_phase.clone(), 0, "连接中断，等待恢复…".into());
                    continue;
                }
                Err(error) => return Err(error),
            };
            if let Some(done) = reply["progress"].as_u64().filter(|v| *v > 0 && *v <= size) {
                let text = format!("{remote_phase} · {}%", done * 100 / size.max(1));
                emit_progress(remote_phase.clone(), done, text);
            }
            if !reply["result"].is_null() {
                break reply["result"].clone();
            }
        };
        if let Some(error) = report["error"].as_str() {
            return Err(error.into());
        }
        let digest = report["hash"].as_str().ok_or("设备未返回校验信息")?;
        if download {
            let phase = format!("{medium} → 本机");
            emit_progress(phase.clone(), 0, format!("{phase}，正在下载并校验…"));
            let recv_fut = transfer::receive(&ticket, &base, local, digest, &progress);
            if let Some(tok) = cancel {
                tokio::select! {
                    biased;
                    _ = tok.cancelled() => return Err("已取消文件传输".into()),
                    res = recv_fut => res.map_err(|e| e.to_string())?,
                }
            } else {
                recv_fut.await.map_err(|e| e.to_string())?;
            }
        } else if hash.as_deref() != Some(digest) {
            return Err("目标设备校验结果不匹配".into());
        }
        Ok(())
    }
    .await;
    let cleanup = relay
        .http
        .delete(format!("{base}/{route}"))
        .bearer_auth(&relay.token)
        .timeout(Duration::from_secs(60))
        .send()
        .await;
    result?;
    let message = if download {
        format!("已下载：{}", local.display())
    } else {
        format!("已上传：{remote_file_path}")
    };
    if !cleanup.is_ok_and(|r| r.status().is_success()) {
        return Ok(format!("{message}；中转清理未确认"));
    }
    Ok(message)
}

#[tauri::command]
pub async fn cloud_relay_transfer(
    app: AppHandle,
    id: String,
    local: PathBuf,
    remote: String,
    download_size: Option<u64>,
    status: Channel<String>,
) -> Result<String, String> {
    let relay = DeviceRelayClient::from_app(&app)?;
    if !local.is_absolute() {
        return Err("请选择本机文件路径".into());
    }
    let download = download_size.is_some();
    let (path, size) = if let Some(size) = download_size {
        (remote, size)
    } else {
        let meta = tokio::fs::metadata(&local)
            .await
            .map_err(|e| e.to_string())?;
        if !meta.is_file() {
            return Err("请选择普通文件".into());
        }
        let name = local
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or("文件名无效")?;
        (
            format!("{}\\{name}", remote.trim_end_matches('\\')),
            meta.len(),
        )
    };
    run_transfer(&relay, &id, &local, path, size, download, None, |p| {
        let _ = status.send(p.text);
    })
    .await
}
