//! Desktop-side execution bridge for exposing the Device Relay channel to MCP clients.
use super::{device_files, DeviceRelayClient};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};
use tauri::AppHandle;
use tokio_util::sync::CancellationToken;

struct TransferState {
    status: String,
    phase: String,
    done: u64,
    total: u64,
    text: String,
    result: Option<Value>,
    error: Option<String>,
    cancel: CancellationToken,
    updated_at: Instant,
}

fn transfers() -> &'static Mutex<HashMap<String, TransferState>> {
    static MAP: OnceLock<Mutex<HashMap<String, TransferState>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn valid_hex32(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn require_device_id(args: &Value) -> Result<String> {
    let id = args
        .get("device_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| valid_hex32(s))
        .ok_or_else(|| anyhow!("缺少有效的 device_id（32 位十六进制设备编号，请先调用 list_devices 查询）"))?;
    Ok(id.to_string())
}

fn require_job_id(raw: &str) -> Result<String> {
    let id = raw.trim();
    if !valid_hex32(id) {
        bail!("命令任务编号无效");
    }
    Ok(id.to_string())
}

fn split_windows_parent_and_name(remote_path: &str) -> Option<(String, String)> {
    let trimmed = remote_path.trim().trim_end_matches(['\\', '/']);
    let idx = trimmed.rfind(['\\', '/'])?;
    let name = &trimmed[idx + 1..];
    if name.is_empty() {
        return None;
    }
    let parent_raw = &trimmed[..idx];
    let parent = if parent_raw.len() == 2 && parent_raw.ends_with(':') {
        format!("{parent_raw}\\")
    } else if parent_raw.is_empty() {
        "\\".to_string()
    } else {
        parent_raw.to_string()
    };
    Some((parent, name.to_string()))
}

fn format_mcp_command_result(data: Value) -> Value {
    let clip = |s: &str, max_chars: usize| -> (String, bool) {
        let count = s.chars().count();
        if count <= max_chars {
            (s.to_string(), false)
        } else {
            let tail: String = s.chars().skip(count - max_chars).collect();
            (
                format!("…（前部已省略，仅保留末尾 {max_chars} 字符）…\n{tail}"),
                true,
            )
        }
    };
    let (stdout, out_cut) = clip(data["stdout"].as_str().unwrap_or_default(), 32_000);
    let (stderr, err_cut) = clip(data["stderr"].as_str().unwrap_or_default(), 16_000);
    json!({
        "finished": true,
        "status": data["status"],
        "exit_code": data["exit_code"],
        "stdout": stdout,
        "stderr": stderr,
        "truncated": data["truncated"].as_bool().unwrap_or(false) || out_cut || err_cut,
        "duration_ms": data["duration_ms"],
        "error": data["error"]
    })
}

async fn resolve_remote_file_size(
    relay: &DeviceRelayClient,
    device_id: &str,
    remote_path: &str,
) -> Result<u64> {
    let (parent, filename) = split_windows_parent_and_name(remote_path)
        .ok_or_else(|| anyhow!("远程文件路径无效：{remote_path}"))?;
    let listed = relay
        .request(
            &format!("devices/{device_id}/directory"),
            Some(json!({"path": parent})),
        )
        .await
        .map_err(|e| anyhow!(e))?;
    if let Some(err) = listed.get("error").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        bail!("查询目标设备目录失败：{err}");
    }
    if let Some(entries) = listed.get("entries").and_then(Value::as_array) {
        if let Some(entry) = entries.iter().find(|e| {
            e.get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| n.eq_ignore_ascii_case(&filename))
        }) {
            if entry.get("directory").and_then(Value::as_bool) == Some(true) {
                bail!("不支持下载整个目录，请指定单个普通文件：{remote_path}");
            }
            if let Some(size) = entry.get("size").and_then(Value::as_u64) {
                return Ok(size);
            }
        }
        if listed.get("truncated").and_then(Value::as_bool) != Some(true) {
            bail!("目标设备上不存在该文件：{remote_path}");
        }
    }

    // Fallback when directory has >500 entries and was truncated: stat via a quick PowerShell check.
    let spec = json!({
        "shell": "powershell",
        "command": "$p = $DHArgs.path; if (-not (Test-Path -LiteralPath $p -PathType Leaf)) { throw 'NOT_FILE' }; (Get-Item -LiteralPath $p).Length",
        "script_args": { "path": remote_path },
        "timeout_secs": 15
    });
    let created = relay
        .request(&format!("devices/{device_id}/commands"), Some(spec))
        .await
        .map_err(|e| anyhow!(e))?;
    let job_id = created
        .get("job_id")
        .and_then(Value::as_str)
        .filter(|s| valid_hex32(s))
        .ok_or_else(|| anyhow!("无法获取远程文件大小（目录项超过 500 且设备不支持命令探测）"))?
        .to_string();
    let route = format!("commands/{job_id}");
    let poll_route = format!("commands/{job_id}?wait_ms=15000");
    let reply = relay
        .request_with_timeout(&poll_route, None, Duration::from_secs(20))
        .await;
    relay.delete(&route).await;
    let data = reply.map_err(|e| anyhow!(e))?;
    if data.get("finished").and_then(Value::as_bool) != Some(true)
        || data.get("exit_code").and_then(Value::as_i64) != Some(0)
    {
        bail!("目标设备上不存在该普通文件：{remote_path}");
    }
    let size = data["stdout"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .parse::<u64>()
        .map_err(|_| anyhow!("无法解析目标文件大小"))?;
    Ok(size)
}

/// Dispatch short synchronous device tools (`list_devices`, directory/text/recycle).
pub async fn dispatch(app: &AppHandle, name: &str, args: &Value) -> Result<Value> {
    let relay = DeviceRelayClient::from_app(app).map_err(|e| anyhow!(e))?;
    match name {
        "list_devices" => relay.request("devices", None).await.map_err(|e| anyhow!(e)),
        "device_list_directory" => {
            let id = require_device_id(args)?;
            let path = args.get("path").and_then(Value::as_str).unwrap_or("");
            if path.len() > 8192 {
                bail!("路径过长");
            }
            relay
                .request(&format!("devices/{id}/directory"), Some(json!({"path": path})))
                .await
                .map_err(|e| anyhow!(e))
        }
        "device_read_text" => {
            let id = require_device_id(args)?;
            let path = args
                .get("path")
                .and_then(Value::as_str)
                .filter(|p| !p.is_empty() && p.len() <= 8192)
                .ok_or_else(|| anyhow!("缺少有效路径 path"))?;
            let mut op = json!({"kind": "read_text"});
            if let Some(offset) = args.get("offset").and_then(Value::as_u64) {
                op["offset"] = json!(offset);
            }
            if let Some(max_chars) = args.get("max_chars").and_then(Value::as_u64) {
                op["max_chars"] = json!(max_chars);
            }
            relay
                .request(
                    &format!("devices/{id}/text"),
                    Some(json!({"path": path, "operation": op})),
                )
                .await
                .map_err(|e| anyhow!(e))
        }
        "device_write_text" => {
            let id = require_device_id(args)?;
            let path = args
                .get("path")
                .and_then(Value::as_str)
                .filter(|p| !p.is_empty() && p.len() <= 8192)
                .ok_or_else(|| anyhow!("缺少有效路径 path"))?;
            let text = args
                .get("text")
                .and_then(Value::as_str)
                .filter(|t| t.len() <= 256 * 1024)
                .ok_or_else(|| anyhow!("缺少文本或文本超过 256 KiB"))?;
            let overwrite = args
                .get("overwrite")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            relay
                .request(
                    &format!("devices/{id}/text"),
                    Some(json!({
                        "path": path,
                        "operation": {
                            "kind": "create_text",
                            "text": text,
                            "overwrite": overwrite
                        }
                    })),
                )
                .await
                .map_err(|e| anyhow!(e))
        }
        "device_edit_text" => {
            let id = require_device_id(args)?;
            let path = args
                .get("path")
                .and_then(Value::as_str)
                .filter(|p| !p.is_empty() && p.len() <= 8192)
                .ok_or_else(|| anyhow!("缺少有效路径 path"))?;
            let mode = args.get("mode").and_then(Value::as_str).unwrap_or("replace");
            relay
                .request(
                    &format!("devices/{id}/text"),
                    Some(json!({
                        "path": path,
                        "operation": {
                            "kind": "edit_text",
                            "mode": mode,
                            "old_text": args.get("old_text"),
                            "new_text": args.get("new_text"),
                            "content": args.get("content"),
                            "all": args.get("all").and_then(Value::as_bool).unwrap_or(false)
                        }
                    })),
                )
                .await
                .map_err(|e| anyhow!(e))
        }
        "device_recycle_file" => {
            let id = require_device_id(args)?;
            let path = args
                .get("path")
                .and_then(Value::as_str)
                .filter(|p| !p.is_empty() && p.len() <= 8192)
                .ok_or_else(|| anyhow!("缺少有效路径 path"))?;
            device_files::recycle_file(&relay, &id, path)
                .await
                .map_err(|e| anyhow!(e))?;
            Ok(json!({"recycled": true, "device_id": id, "path": path}))
        }
        _ => bail!("未知设备工具：{name}"),
    }
}

pub async fn command_start(app: &AppHandle, name: &str, args: &Value) -> Result<Value> {
    let relay = DeviceRelayClient::from_app(app).map_err(|e| anyhow!(e))?;
    let id = require_device_id(args)?;
    let mut spec = args
        .as_object()
        .cloned()
        .ok_or_else(|| anyhow!("工具参数必须是对象"))?;
    spec.remove("device_id");
    if name == "device_run_python" {
        let code = spec
            .remove("code")
            .and_then(|v| v.as_str().map(str::to_string))
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| anyhow!("缺少 Python 脚本源码 code"))?;
        spec.insert("python_code".into(), json!(code));
    } else if name != "device_run_command" {
        bail!("未知设备命令工具：{name}");
    }
    let timeout_secs = spec
        .get("timeout_secs")
        .and_then(Value::as_u64)
        .unwrap_or(60)
        .clamp(1, 600);
    spec.insert("timeout_secs".into(), json!(timeout_secs));
    let created = relay
        .request(&format!("devices/{id}/commands"), Some(Value::Object(spec)))
        .await
        .map_err(|e| anyhow!(e))?;
    let job_id = created
        .get("job_id")
        .and_then(Value::as_str)
        .filter(|s| valid_hex32(s))
        .ok_or_else(|| anyhow!("服务端未返回有效的命令任务编号"))?;
    Ok(json!({
        "job_id": job_id,
        "device_id": id,
        "timeout_secs": timeout_secs
    }))
}

pub async fn command_poll(app: &AppHandle, job_id: &str, wait_ms: u64) -> Result<Value> {
    let relay = DeviceRelayClient::from_app(app).map_err(|e| anyhow!(e))?;
    let job_id = require_job_id(job_id)?;
    let wait_ms = wait_ms.min(15_000);
    let data = relay
        .request_with_timeout(
            &format!("commands/{job_id}?wait_ms={wait_ms}"),
            None,
            Duration::from_millis(wait_ms + 15_000),
        )
        .await
        .map_err(|e| anyhow!(e))?;
    if data.get("finished").and_then(Value::as_bool) == Some(true) {
        return Ok(format_mcp_command_result(data));
    }
    Ok(json!({
        "finished": false,
        "status": data["status"],
        "elapsed_ms": data["elapsed_ms"],
        "output_tail_bytes": data["output_tail"].as_str().map_or(0, str::len)
    }))
}

pub async fn command_cancel(app: &AppHandle, job_id: &str) -> Result<Value> {
    let relay = DeviceRelayClient::from_app(app).map_err(|e| anyhow!(e))?;
    let job_id = require_job_id(job_id)?;
    let _ = relay
        .request(&format!("commands/{job_id}/cancel"), Some(json!({})))
        .await;
    Ok(json!({"cancelled": true}))
}

pub async fn command_finish(app: &AppHandle, job_id: &str) -> Result<Value> {
    let relay = DeviceRelayClient::from_app(app).map_err(|e| anyhow!(e))?;
    let job_id = require_job_id(job_id)?;
    relay.delete(&format!("commands/{job_id}")).await;
    Ok(json!({"cleaned": true}))
}

fn prune_finished_transfers(map: &mut HashMap<String, TransferState>) {
    let cutoff = Duration::from_secs(600);
    map.retain(|_, v| v.status == "running" || v.updated_at.elapsed() < cutoff);
}

pub async fn transfer_start(app: &AppHandle, name: &str, args: &Value) -> Result<Value> {
    let relay = DeviceRelayClient::from_app(app).map_err(|e| anyhow!(e))?;
    let device_id = require_device_id(args)?;
    let local_str = args
        .get("local_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("缺少参数 local_path"))?;
    let remote_raw = args
        .get("remote_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 8192)
        .ok_or_else(|| anyhow!("缺少有效的参数 remote_path"))?;
    let local_path = PathBuf::from(local_str);
    if !local_path.is_absolute() {
        bail!("local_path 必须为本机绝对路径");
    }

    let download = match name {
        "device_upload_file" => false,
        "device_download_file" => true,
        _ => bail!("未知设备传输工具：{name}"),
    };

    let (remote_file_path, size) = if download {
        if local_path.try_exists()? {
            bail!("本机目标文件已存在，为防覆盖请先更换路径或删除旧文件：{local_str}");
        }
        let size = resolve_remote_file_size(&relay, &device_id, remote_raw).await?;
        (remote_raw.to_string(), size)
    } else {
        let meta = tokio::fs::metadata(&local_path)
            .await
            .map_err(|e| anyhow!("无法读取本机文件 {local_str}：{e}"))?;
        if !meta.is_file() {
            bail!("local_path 必须是普通文件：{local_str}");
        }
        let remote_path = if remote_raw.ends_with('\\') || remote_raw.ends_with('/') {
            let fname = local_path
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or_else(|| anyhow!("本机文件名无效"))?;
            format!("{}\\{fname}", remote_raw.trim_end_matches(['\\', '/']))
        } else {
            remote_raw.to_string()
        };
        (remote_path, meta.len())
    };

    let transfer_id = uuid::Uuid::new_v4().simple().to_string();
    let cancel = CancellationToken::new();
    {
        let mut map = transfers().lock().unwrap_or_else(|e| e.into_inner());
        prune_finished_transfers(&mut map);
        let active = map.values().filter(|v| v.status == "running").count();
        if active >= 8 {
            bail!("设备文件传输并发任务过多（上限 8 个），请等待已有任务完成");
        }
        map.insert(
            transfer_id.clone(),
            TransferState {
                status: "running".into(),
                phase: if download {
                    "准备下载".into()
                } else {
                    "准备上传".into()
                },
                done: 0,
                total: size,
                text: "正在初始化中转任务…".into(),
                result: None,
                error: None,
                cancel: cancel.clone(),
                updated_at: Instant::now(),
            },
        );
    }

    let tid = transfer_id.clone();
    let device_id_bg = device_id.clone();
    let local_bg = local_path.clone();
    let remote_bg = remote_file_path.clone();
    tokio::spawn(async move {
        let outcome = device_files::run_transfer(
            &relay,
            &device_id_bg,
            &local_bg,
            remote_bg.clone(),
            size,
            download,
            Some(&cancel),
            |p| {
                if let Some(entry) = transfers().lock().unwrap_or_else(|e| e.into_inner()).get_mut(&tid) {
                    entry.phase = p.phase;
                    entry.done = p.done;
                    entry.total = p.total;
                    entry.text = p.text;
                    entry.updated_at = Instant::now();
                }
            },
        )
        .await;
        let mut map = transfers().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(&tid) {
            entry.updated_at = Instant::now();
            match outcome {
                Ok(message) => {
                    entry.status = "done".into();
                    entry.done = size;
                    entry.result = Some(json!({
                        "ok": true,
                        "device_id": device_id_bg,
                        "local_path": local_bg.to_string_lossy(),
                        "remote_path": remote_bg,
                        "size": size,
                        "message": message
                    }));
                }
                Err(err) => {
                    entry.status = if cancel.is_cancelled() {
                        "cancelled".into()
                    } else {
                        "failed".into()
                    };
                    entry.error = Some(err);
                }
            }
        }
    });

    Ok(json!({
        "transfer_id": transfer_id,
        "device_id": device_id,
        "local_path": local_path.to_string_lossy(),
        "remote_path": remote_file_path,
        "size": size
    }))
}

pub fn transfer_poll(transfer_id: &str) -> Result<Value> {
    let mut map = transfers().lock().unwrap_or_else(|e| e.into_inner());
    let entry = map
        .get(transfer_id)
        .ok_or_else(|| anyhow!("传输任务不存在或已过期"))?;
    let snapshot = json!({
        "status": entry.status,
        "phase": entry.phase,
        "done": entry.done,
        "total": entry.total,
        "text": entry.text,
        "result": entry.result,
        "error": entry.error
    });
    if entry.status != "running" {
        map.remove(transfer_id);
    }
    Ok(snapshot)
}

pub fn transfer_cancel(transfer_id: &str) -> Result<Value> {
    let map = transfers().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = map.get(transfer_id) {
        entry.cancel.cancel();
    }
    Ok(json!({"cancelled": true}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_windows_remote_paths_properly() {
        assert_eq!(
            split_windows_parent_and_name(r"C:\Users\Admin\Desktop\report.pdf"),
            Some((r"C:\Users\Admin\Desktop".into(), "report.pdf".into()))
        );
        assert_eq!(
            split_windows_parent_and_name(r"D:\data.bin"),
            Some((r"D:\".into(), "data.bin".into()))
        );
        assert_eq!(split_windows_parent_and_name("relative.txt"), None);
    }

    #[test]
    fn validates_hex32_ids() {
        assert!(valid_hex32("0123456789abcdef0123456789ABCDEF"));
        assert!(!valid_hex32("short"));
        assert!(!valid_hex32("0123456789abcdef0123456789abcdeg"));
    }
}
