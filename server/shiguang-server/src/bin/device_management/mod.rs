use super::*;
use shiguang_server::device_release::{verify, VERSION};

fn data() -> Result<PathBuf> {
    Ok(
        PathBuf::from(std::env::var_os("LOCALAPPDATA").context("找不到应用目录")?)
            .join("ShiGuangDevice"),
    )
}

pub fn enabled() -> Option<bool> {
    #[cfg(windows)]
    {
        Some(device_window::load_autostart_pref(Some(
            &data().ok()?.join("autostart.txt"),
        )))
    }
    #[cfg(not(windows))]
    {
        None
    }
}

pub fn startup(auto: bool) -> Result<bool> {
    let marker = data()?.join("manual-only");
    if marker.try_exists()? {
        if auto {
            return Ok(false);
        }
        std::fs::remove_file(marker)?;
    }
    Ok(true)
}

#[cfg(windows)]
fn configure(enabled: bool) -> Result<()> {
    let pref = data()?.join("autostart.txt");
    let previous = self::enabled().unwrap_or(false);
    device_window::set_windows_autostart(enabled)?;
    if let Err(e) = std::fs::write(pref, if enabled { "1" } else { "0" }) {
        let _ = device_window::set_windows_autostart(previous);
        return Err(e.into());
    }
    Ok(())
}
#[cfg(not(windows))]
fn configure(_: bool) -> Result<()> {
    bail!("仅支持 Windows")
}

pub async fn apply(api: &str, action: &Value, status: &impl Fn(&str)) -> Result<Value> {
    match action["kind"].as_str() {
        Some("rename") => {
            let name = action["name"].as_str().context("名称无效")?;
            anyhow::ensure!(
                !name.is_empty()
                    && !name.chars().any(char::is_control)
                    && name.chars().count() <= 80,
                "名称无效"
            );
            let base = api
                .strip_suffix("/api/v1/device-relay")
                .context("服务地址无效")?;
            std::fs::write(data()?.join("server.txt"), format!("{base}\n{name}"))?;
            status(&format!("管理名称:{name}"));
        }
        Some("autostart") => {
            let value = action["enabled"].as_bool().context("缺少自启设置")?;
            configure(value)?;
            status(&format!("管理自启:{value}"));
        }
        Some("stop") => {
            configure(false)?;
            std::fs::write(data()?.join("manual-only"), "1")?;
            return Ok(json!({"managed":true,"stopped":true,"autostart":false}));
        }
        Some("update") => {
            let meta = verify(
                action["manifest"].as_str().unwrap_or_default(),
                action["signature"].as_str().unwrap_or_default(),
            )
            .context("更新签名无效")?;
            anyhow::ensure!(
                semver::Version::parse(&meta.version)? > semver::Version::parse(VERSION)?,
                "设备已是相同或更高版本"
            );
            let url = reqwest::Url::parse(action["url"].as_str().context("缺少更新地址")?)?;
            anyhow::ensure!(
                url.scheme() == "https"
                    && url.host_str()
                        == Some(
                            "shiguang-device-relay-1462059990432848.oss-cn-chengdu.aliyuncs.com"
                        )
                    && url.path().starts_with("/device-updates/"),
                "更新地址无效"
            );
            status("正在下载设备更新…");
            let mut response = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(150))
                .build()?
                .get(url)
                .send()
                .await
                .context("下载更新失败")?
                .error_for_status()
                .context("更新包不存在或已过期")?;
            let mut bytes = Vec::new();
            while let Some(chunk) = response.chunk().await.context("下载更新中断")? {
                anyhow::ensure!(
                    bytes.len() + chunk.len() <= meta.size as usize,
                    "更新包过大"
                );
                bytes.extend_from_slice(&chunk);
            }
            anyhow::ensure!(
                bytes.len() == meta.size as usize
                    && shiguang_server::crypto::sha256_hex(&bytes) == meta.sha256,
                "更新包校验失败"
            );
            install(&bytes).context("无法替换设备端，请检查目录权限")?;
            return Ok(json!({"managed":true,"restarting":true}));
        }
        _ => bail!("不支持该管理操作"),
    }
    Ok(json!({"managed":true,"autostart":enabled()}))
}

fn install(bytes: &[u8]) -> Result<()> {
    use std::{fs, io::Write};
    let exe = std::env::current_exe()?;
    let next = exe.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let backup = exe.with_extension("exe.previous");
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&next)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    if let Err(e) = fs::rename(&exe, &backup) {
        let _ = fs::remove_file(next);
        return Err(e.into());
    }
    if let Err(e) = fs::rename(&next, &exe).and_then(|_| {
        std::process::Command::new(&exe)
            .arg("--after-update")
            .spawn()
    }) {
        fs::rename(&backup, &exe)?;
        return Err(e.into());
    }
    Ok(())
}
