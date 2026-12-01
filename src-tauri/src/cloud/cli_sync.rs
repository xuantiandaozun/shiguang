//! 外部 CLI 工具（如 aliyun / 飞书 lark-cli / ve / gh / tccli）的本地探测、凭据抓取与跨端同步安装。

use crate::cloud::sync::{enqueue_mutation, now_iso};
use crate::cloud::{is_server_mode, load_config, normalize_server_url};
use crate::db::Db;
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use shiguang_protocol::*;
use std::collections::BTreeMap;
use std::path::PathBuf;
use tauri::{AppHandle, Emitter, Manager};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CliOverview {
    pub specs: Vec<CliToolSpec>,
    pub local_statuses: Vec<CliRuntimeStatus>,
    pub server_statuses: Vec<CliRuntimeStatus>,
    /// 各 CLI 已配置的环境变量键（脱敏，只返回键名不返回明文值）与已同步的配置文件键
    pub configured_secret_keys: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CliDualProbe {
    pub local: CliRuntimeStatus,
    pub server: Option<CliRuntimeStatus>,
}

/// 首次启动时将内置主流 CLI 配方种子化到本地 `cloud_cli_tools` 表（已有则不覆盖用户修改）。
pub fn seed_builtin_cli_tools(db: &Db) -> Result<()> {
    let existing: std::collections::HashSet<String> = db
        .list_cloud_cli_tools()?
        .into_iter()
        .map(|(id, _, _)| id)
        .collect();
    let now = now_iso();
    for mut spec in builtin_cli_recipes() {
        if existing.contains(&spec.id) {
            continue;
        }
        spec.updated_at = now.clone();
        db.save_cloud_cli_tool(&spec.id, &serde_json::to_string(&spec)?, &now)?;
    }
    Ok(())
}

pub fn load_local_specs(db: &Db) -> Vec<CliToolSpec> {
    let _ = seed_builtin_cli_tools(db);
    db.list_cloud_cli_tools()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(_, raw, _)| serde_json::from_str::<CliToolSpec>(&raw).ok())
        .collect()
}

pub async fn get_cli_overview(app: &AppHandle) -> Result<CliOverview> {
    let (specs, configured_secret_keys, server_cfg, client) = {
        let state = app.state::<crate::AppState>();
        let specs = load_local_specs(&state.db);
        let mut keys_map = BTreeMap::new();
        for (tid, raw, _) in state.db.list_cloud_cli_secrets().unwrap_or_default() {
            if let Ok(sec) = serde_json::from_str::<CliToolSecrets>(&raw) {
                let mut keys: Vec<String> = sec.env_values.keys().cloned().collect();
                for f in sec.config_files.keys() {
                    keys.push(format!("file:{f}"));
                }
                keys_map.insert(tid, keys);
            }
        }
        let cfg = load_config(&state.db);
        (specs, keys_map, cfg, state.cloud.http.clone())
    };

    let mut local_statuses = Vec::with_capacity(specs.len());
    for s in &specs {
        local_statuses.push(probe_local_cli(s).await);
    }

    let mut server_statuses = Vec::new();
    if server_cfg.app_mode == "server"
        && !server_cfg.server_url.is_empty()
        && !server_cfg.device_token.is_empty()
    {
        let url = normalize_server_url(&server_cfg.server_url);
        if let Ok(resp) = client
            .get(format!("{url}/api/v1/cli/tools"))
            .bearer_auth(&server_cfg.device_token)
            .send()
            .await
        {
            if let Ok(val) = resp.json::<serde_json::Value>().await {
                if let Some(arr) = val.get("statuses").and_then(|v| v.as_array()) {
                    for item in arr {
                        if let Ok(st) = serde_json::from_value::<CliRuntimeStatus>(item.clone()) {
                            if st.host_kind == "server" {
                                server_statuses.push(st);
                            }
                        }
                    }
                }
            }
        }
    }

    Ok(CliOverview {
        specs,
        local_statuses,
        server_statuses,
        configured_secret_keys,
    })
}

pub async fn save_cli_tool(app: &AppHandle, mut spec: CliToolSpec) -> Result<CliToolSpec> {
    if spec.id.trim().is_empty() || spec.binary.trim().is_empty() {
        anyhow::bail!("CLI id 与 binary 不能为空");
    }
    spec.updated_at = now_iso();
    let val = serde_json::to_value(&spec)?;
    {
        let state = app.state::<crate::AppState>();
        state
            .db
            .save_cloud_cli_tool(&spec.id, &val.to_string(), &spec.updated_at)?;
    }
    enqueue_mutation(app, SyncNamespace::CliTools, &spec.id, SyncOp::Upsert, Some(&val));
    let _ = app.emit("cloud-cli-changed", ());
    Ok(spec)
}

/// 保存用户提供的环境变量密钥并自动捕获本机白名单配置文件（如 `~/.aliyun/config.json`），随后加密同步到服务端。
pub async fn save_and_sync_cli_secrets(
    app: &AppHandle,
    tool_id: &str,
    env_values: BTreeMap<String, String>,
    capture_local_files: bool,
) -> Result<CliToolSecrets> {
    let spec = {
        let state = app.state::<crate::AppState>();
        load_local_specs(&state.db)
            .into_iter()
            .find(|s| s.id == tool_id)
            .ok_or_else(|| anyhow!("未找到 CLI 定义: {tool_id}"))?
    };

    let mut existing = {
        let state = app.state::<crate::AppState>();
        state
            .db
            .get_cloud_cli_secret(tool_id)?
            .and_then(|raw| serde_json::from_str::<CliToolSecrets>(&raw).ok())
            .unwrap_or_else(|| CliToolSecrets {
                tool_id: tool_id.to_string(),
                ..Default::default()
            })
    };

    for (k, v) in env_values {
        if v.trim().is_empty() {
            existing.env_values.remove(&k);
        } else {
            existing.env_values.insert(k, v);
        }
    }

    if capture_local_files {
        for mapping in &spec.config_files {
            if let Some(path) = expand_local_path(&mapping.win_path) {
                if path.is_file() {
                    if let Ok(content) = std::fs::read_to_string(&path) {
                        existing.config_files.insert(mapping.key.clone(), content);
                    }
                }
            }
        }
    }
    existing.updated_at = now_iso();

    let val = serde_json::to_value(&existing)?;
    {
        let state = app.state::<crate::AppState>();
        state
            .db
            .save_cloud_cli_secret(tool_id, &val.to_string(), &existing.updated_at)?;
    }
    enqueue_mutation(app, SyncNamespace::CliSecrets, tool_id, SyncOp::Upsert, Some(&val));
    // 立即推送，保证紧接着在服务端安装/探测时凭据已到位
    let _ = crate::cloud::sync::flush_outbox(app).await;
    let _ = app.emit("cloud-cli-changed", ());
    Ok(existing)
}

pub async fn install_on_server(app: &AppHandle, tool_id: &str) -> Result<CliInstallResult> {
    let (cfg, client) = {
        let state = app.state::<crate::AppState>();
        let cfg = load_config(&state.db);
        if !is_server_mode(&state.db) {
            anyhow::bail!("当前未启用服务端模式");
        }
        (cfg, state.cloud.http.clone())
    };
    // 安装前先确保最新配方与凭据已经推送到服务端
    let _ = crate::cloud::sync::flush_outbox(app).await;
    let url = normalize_server_url(&cfg.server_url);
    let resp = client
        .post(format!("{url}/api/v1/cli/tools/{tool_id}/install"))
        .bearer_auth(&cfg.device_token)
        .send()
        .await
        .map_err(|e| anyhow!("触发服务端安装 CLI 失败: {e}"))?;
    if !resp.status().is_success() {
        let text = resp.text().await.unwrap_or_default();
        anyhow::bail!("服务端安装 CLI 失败: {text}");
    }
    let res: CliInstallResult = resp.json().await?;
    let _ = app.emit("cloud-cli-changed", ());
    Ok(res)
}

pub async fn probe_both(app: &AppHandle, tool_id: &str) -> Result<CliDualProbe> {
    let (spec, cfg, client) = {
        let state = app.state::<crate::AppState>();
        let spec = load_local_specs(&state.db)
            .into_iter()
            .find(|s| s.id == tool_id)
            .ok_or_else(|| anyhow!("未找到 CLI 定义: {tool_id}"))?;
        (spec, load_config(&state.db), state.cloud.http.clone())
    };
    let local = probe_local_cli(&spec).await;
    let mut server = None;

    if cfg.app_mode == "server" && !cfg.server_url.is_empty() && !cfg.device_token.is_empty() {
        let url = normalize_server_url(&cfg.server_url);
        let _ = client
            .post(format!("{url}/api/v1/cli/status/report"))
            .bearer_auth(&cfg.device_token)
            .json(&local)
            .send()
            .await;
        if let Ok(resp) = client
            .post(format!("{url}/api/v1/cli/tools/{tool_id}/probe"))
            .bearer_auth(&cfg.device_token)
            .send()
            .await
        {
            if resp.status().is_success() {
                server = resp.json().await.ok();
            }
        }
    }

    Ok(CliDualProbe { local, server })
}

async fn probe_local_cli(spec: &CliToolSpec) -> CliRuntimeStatus {
    let verify = if spec.verify_cmd.trim().is_empty() {
        format!("{} --version", spec.binary)
    } else {
        spec.verify_cmd.clone()
    };
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(8),
        tokio::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", &verify])
            .output(),
    )
    .await;

    let (installed, version, message) = match output {
        Ok(Ok(out)) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let line = stdout
                .lines()
                .chain(stderr.lines())
                .find(|l| !l.trim().is_empty())
                .unwrap_or("")
                .trim()
                .chars()
                .take(100)
                .collect::<String>();
            (true, line, "本机已安装".to_string())
        }
        _ => (false, String::new(), "本机未安装或不在 PATH 中".to_string()),
    };

    let has_config = spec
        .config_files
        .iter()
        .any(|m| expand_local_path(&m.win_path).map(|p| p.exists()).unwrap_or(false));
    let has_env = spec.env_keys.iter().any(|k| std::env::var(k).is_ok());

    CliRuntimeStatus {
        tool_id: spec.id.clone(),
        host_kind: "local".into(),
        installed,
        version,
        auth_ok: installed && (spec.auth_mode == CliAuthMode::None || has_config || has_env),
        message,
        checked_at: now_iso(),
    }
}

fn expand_local_path(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("%USERPROFILE%/").or_else(|| trimmed.strip_prefix("%USERPROFILE%\\")) {
        return dirs::home_dir().map(|h| h.join(rest));
    }
    if let Some(rest) = trimmed.strip_prefix("%APPDATA%/").or_else(|| trimmed.strip_prefix("%APPDATA%\\")) {
        return dirs::config_dir().map(|h| h.join(rest));
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        return dirs::home_dir().map(|h| h.join(rest));
    }
    Some(PathBuf::from(trimmed))
}
