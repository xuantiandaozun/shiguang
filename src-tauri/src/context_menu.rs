//! Windows 资源管理器右键菜单集成（一键上传到「我的云盘」）。
//!
//! - 仅在拾光运行时向当前用户注册表（HKCU，无需管理员权限）注册文件与文件夹右键菜单；
//!   拾光退出时自动清理，保持系统干净。
//! - 支持在「云盘」插件设置里随时开关（`context_menu_enabled`，默认开启）。
//! - 多选文件右键时 Windows 会逐个触发命令行，模块内做短时防抖合并后一次性交给云盘窗口确认上传目录。

use anyhow::Result;
use serde_json::json;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use tauri::{AppHandle, Emitter};

pub const PLUGIN_ID: &str = "oss-drive";
pub const SETTING_KEY: &str = "context_menu_enabled";

#[cfg(windows)]
const MENU_LABEL: &str = "上传到我的云盘";
#[cfg(windows)]
const REG_KEY_FILES: &str = r"Software\Classes\*\shell\ShiguangCloudUpload";
#[cfg(windows)]
const REG_KEY_DIRS: &str = r"Software\Classes\Directory\shell\ShiguangCloudUpload";

#[derive(Default)]
struct BatchState {
    paths: Vec<String>,
    generation: u64,
}

static BATCH: OnceLock<Mutex<BatchState>> = OnceLock::new();

fn batch_lock() -> &'static Mutex<BatchState> {
    BATCH.get_or_init(|| Mutex::new(BatchState::default()))
}

fn pending_file_path() -> PathBuf {
    std::env::temp_dir()
        .join("shiguang-oss-drive")
        .join("pending-upload.json")
}

/// 从命令行参数中提取 `--cloud-upload <path>` 或 `--cloud-upload=<path>`（跳过 argv[0]）。
pub fn parse_cloud_upload_args<I, S>(args: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let list: Vec<String> = args.into_iter().map(|s| s.as_ref().to_string()).collect();
    let mut out = Vec::new();
    let mut i = 1;
    while i < list.len() {
        let arg = list[i].as_str();
        if let Some(rest) = arg.strip_prefix("--cloud-upload=") {
            let trimmed = rest.trim().trim_matches('"');
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
        } else if arg == "--cloud-upload" {
            if let Some(next) = list.get(i + 1) {
                let trimmed = next.trim().trim_matches('"');
                if !trimmed.is_empty() {
                    out.push(trimmed.to_string());
                }
                i += 1;
            }
        }
        i += 1;
    }
    out
}

/// 检查当前插件状态与设置，决定注册或移除右键菜单。
pub fn sync(app: &AppHandle) {
    let plugin_enabled = crate::plugins::snapshot()
        .plugin(PLUGIN_ID)
        .is_some_and(|p| p.enabled);
    if !plugin_enabled {
        unregister();
        return;
    }
    let vals = crate::plugins::settings::values(app, PLUGIN_ID);
    let enabled = vals
        .get(SETTING_KEY)
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    if enabled {
        if let Err(e) = register() {
            log::warn!("注册云盘右键菜单失败: {e:#}");
        }
    } else {
        unregister();
    }
}

/// 处理传入的 `--cloud-upload` 命令行参数；返回 true 表示已接管。
pub fn handle_cli_args(app: &AppHandle, args: &[String], cold_start: bool) -> bool {
    let incoming = parse_cloud_upload_args(args);
    if incoming.is_empty() {
        return false;
    }
    let my_gen = {
        let mut guard = match batch_lock().lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        for p in incoming {
            if !guard.paths.iter().any(|x| x.eq_ignore_ascii_case(&p)) {
                guard.paths.push(p);
            }
        }
        guard.generation = guard.generation.wrapping_add(1);
        guard.generation
    };

    let app_handle = app.clone();
    let delay_ms = if cold_start { 420 } else { 220 };
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
        let paths = {
            let mut guard = match batch_lock().lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            if guard.generation != my_gen || guard.paths.is_empty() {
                return;
            }
            std::mem::take(&mut guard.paths)
        };
        if let Err(e) = dispatch_pending_upload(&app_handle, paths).await {
            log::warn!("派发右键云盘上传失败: {e:#}");
            crate::notify_user(&app_handle, "云盘上传失败", &format!("{e:#}"));
        }
    });
    true
}

async fn dispatch_pending_upload(app: &AppHandle, new_paths: Vec<String>) -> Result<()> {
    let pending_path = pending_file_path();
    if let Some(parent) = pending_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let now_ms = chrono::Utc::now().timestamp_millis();
    let mut merged: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    // 若 30 秒内有尚未消费的批次，合并路径避免丢失
    if let Ok(raw) = std::fs::read_to_string(&pending_path) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
            let ts = v.get("ts").and_then(|x| x.as_i64()).unwrap_or(0);
            if now_ms - ts < 30_000 {
                if let Some(arr) = v.get("paths").and_then(|x| x.as_array()) {
                    for item in arr {
                        if let Some(s) = item.as_str() {
                            let key = s.to_ascii_lowercase();
                            if seen.insert(key) {
                                merged.push(s.to_string());
                            }
                        }
                    }
                }
            }
        }
    }
    for p in new_paths {
        let key = p.to_ascii_lowercase();
        if seen.insert(key) {
            merged.push(p);
        }
    }

    let batch_id = uuid::Uuid::new_v4().to_string();
    let payload = json!({
        "batchId": batch_id,
        "paths": merged,
        "ts": now_ms,
    });
    let tmp = pending_path.with_extension("json.tmp");
    std::fs::write(&tmp, payload.to_string())?;
    let _ = std::fs::rename(&tmp, &pending_path).or_else(|_| {
        std::fs::write(&pending_path, payload.to_string())?;
        let _ = std::fs::remove_file(&tmp);
        Ok::<(), std::io::Error>(())
    })?;

    crate::applets::open_applet_impl(app, PLUGIN_ID, PLUGIN_ID, Some("applet"), None, false)
        .await?;
    let _ = app.emit("plugin:oss-drive:pending-upload", payload);
    Ok(())
}

#[cfg(windows)]
fn to_wide(s: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[cfg(windows)]
fn set_reg_sz(subkey: &str, name: Option<&str>, value: &str) -> Result<()> {
    use anyhow::bail;
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_WRITE,
        REG_OPTION_NON_VOLATILE, REG_SZ,
    };

    let subkey_w = to_wide(subkey);
    let mut hkey: HKEY = std::ptr::null_mut();
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey_w.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            std::ptr::null(),
            &mut hkey,
            std::ptr::null_mut(),
        )
    };
    if status != ERROR_SUCCESS {
        bail!("创建注册表项 {subkey} 失败（错误码 {status}）");
    }

    let name_w = name.map(to_wide);
    let val_w = to_wide(value);
    let set_status = unsafe {
        RegSetValueExW(
            hkey,
            name_w.as_ref().map_or(std::ptr::null(), |v| v.as_ptr()),
            0,
            REG_SZ,
            val_w.as_ptr() as *const u8,
            (val_w.len() * std::mem::size_of::<u16>()) as u32,
        )
    };
    unsafe {
        RegCloseKey(hkey);
    }
    if set_status != ERROR_SUCCESS {
        bail!("写入注册表值 {subkey} 失败（错误码 {set_status}）");
    }
    Ok(())
}

#[cfg(windows)]
fn delete_reg_tree(subkey: &str) {
    use windows_sys::Win32::System::Registry::{RegDeleteTreeW, HKEY_CURRENT_USER};
    let subkey_w = to_wide(subkey);
    unsafe {
        RegDeleteTreeW(HKEY_CURRENT_USER, subkey_w.as_ptr());
    }
}

#[cfg(windows)]
pub fn register() -> Result<()> {
    let exe = std::env::current_exe()?;
    let exe_str = exe.to_string_lossy().to_string();
    let icon = format!("{exe_str},0");
    let cmd = format!("\"{exe_str}\" --cloud-upload \"%1\"");

    for base in [REG_KEY_FILES, REG_KEY_DIRS] {
        set_reg_sz(base, None, MENU_LABEL)?;
        set_reg_sz(base, Some("Icon"), &icon)?;
        let cmd_key = format!(r"{base}\command");
        set_reg_sz(&cmd_key, None, &cmd)?;
    }
    log::info!("已注册 Windows 右键菜单：{}", MENU_LABEL);
    Ok(())
}

#[cfg(windows)]
pub fn unregister() {
    delete_reg_tree(REG_KEY_FILES);
    delete_reg_tree(REG_KEY_DIRS);
}

#[cfg(not(windows))]
pub fn register() -> Result<()> {
    Ok(())
}

#[cfg(not(windows))]
pub fn unregister() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cloud_upload_args_both_forms() {
        let args = vec![
            "shiguang.exe",
            "--cloud-upload",
            r"C:\Users\user\Desktop\demo.png",
            r"--cloud-upload=D:\docs\report.pdf",
        ];
        assert_eq!(
            parse_cloud_upload_args(args),
            vec![
                r"C:\Users\user\Desktop\demo.png".to_string(),
                r"D:\docs\report.pdf".to_string(),
            ]
        );
    }

    #[test]
    fn ignores_unrelated_args() {
        let args = vec!["shiguang.exe", "--open", "applet:oss-drive:oss-drive"];
        assert!(parse_cloud_upload_args(args).is_empty());
    }
}
