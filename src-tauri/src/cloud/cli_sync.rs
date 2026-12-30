//! 外部 CLI 工具（aliyun / bl / lark-cli / ve / gh / tccli 等）的云管理：
//! - 单机本地模式：本机安装运行；
//! - 远端服务端模式：在服务端安装并独立登录 → 自动静默云化/封装外部 Skill → 引导卸载本机 CLI 与清理凭据；
//! - 桌面端远端模式通过 `exec_on_server` 轻量代理执行云端 CLI，做到本机无 CLI 也能无缝对话调用。

use crate::cloud::cli_skills::{self, CliLinkedSkillInfo};
use crate::cloud::sync::{enqueue_mutation, now_iso};
use crate::cloud::{is_server_mode, load_config, normalize_server_url};
use crate::db::Db;
use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use shiguang_protocol::*;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Emitter, Manager};

const KEEP_LOCAL_SETTING_KEY: &str = "cloud_cli_keep_local_ids";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CliOverview {
    pub specs: Vec<CliToolSpec>,
    pub local_statuses: Vec<CliRuntimeStatus>,
    pub server_statuses: Vec<CliRuntimeStatus>,
    /// 每个 CLI 在云端已登记/已登录的多账户列表
    #[serde(default)]
    pub server_accounts: BTreeMap<String, Vec<CliAccountProfile>>,
    /// 本机安装来源与凭据目录详情（供精准引导卸载）
    #[serde(default)]
    pub local_installs: BTreeMap<String, CliLocalInstallInfo>,
    /// 每个 CLI 当前所处的迁移状态机状态
    #[serde(default)]
    pub migration_states: BTreeMap<String, CliMigrationState>,
    /// 每个 CLI 关联的拾光外部 Skill 列表与云化状态
    #[serde(default)]
    pub linked_skills: BTreeMap<String, Vec<CliLinkedSkillInfo>>,
    /// 待迁移上云或待清理本机的 CLI 数量（供顶部标签温和角标）
    #[serde(default)]
    pub pending_attention_count: usize,
    /// 各 CLI 已配置的环境变量键（兼容字段）
    #[serde(default)]
    pub configured_secret_keys: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CliDualProbe {
    pub local: CliRuntimeStatus,
    pub server: Option<CliRuntimeStatus>,
    #[serde(default)]
    pub local_install: Option<CliLocalInstallInfo>,
    #[serde(default)]
    pub skill_sync: Option<CliSkillSyncResult>,
}

/// 首次启动时将内置主流 CLI 配方种子化到本地 `cloud_cli_tools` 表，并对老版本内置配方补齐新字段。
pub fn seed_builtin_cli_tools(db: &Db) -> Result<()> {
    let existing: BTreeMap<String, String> = db
        .list_cloud_cli_tools()?
        .into_iter()
        .map(|(id, raw, _)| (id, raw))
        .collect();
    let now = now_iso();
    for mut spec in builtin_cli_recipes() {
        if let Some(raw) = existing.get(&spec.id) {
            // 升级老版本保存的内置配方：补齐新字段，但不破坏用户自定义覆盖
            if let Ok(mut saved) = serde_json::from_str::<CliToolSpec>(raw) {
                let mut changed = false;
                if (saved.login_hint.trim().is_empty() && !spec.login_hint.is_empty())
                    || (saved.id == "aliyun" && saved.login_hint.contains("aliyun sso login"))
                {
                    saved.login_hint = spec.login_hint.clone();
                    changed = true;
                }
                if saved.credential_dirs_win.is_empty() && !spec.credential_dirs_win.is_empty() {
                    saved.credential_dirs_win = spec.credential_dirs_win.clone();
                    changed = true;
                }
                if saved.skill_keywords.is_empty() && !spec.skill_keywords.is_empty() {
                    saved.skill_keywords = spec.skill_keywords.clone();
                    changed = true;
                }
                if saved.default_skill_name.trim().is_empty() && !spec.default_skill_name.is_empty() {
                    saved.default_skill_name = spec.default_skill_name.clone();
                    changed = true;
                }
                if saved.id == "feishu" && saved.auth_check_cmd == "lark-cli --version" {
                    saved.auth_check_cmd = spec.auth_check_cmd.clone();
                    changed = true;
                }
                if saved.id == "ve" && saved.package_name.is_empty() {
                    saved.package_name = spec.package_name.clone();
                    changed = true;
                }
                if changed {
                    saved.updated_at = now.clone();
                    let _ = db.save_cloud_cli_tool(
                        &saved.id,
                        &serde_json::to_string(&saved)?,
                        &now,
                    );
                }
            }
            continue;
        }
        spec.updated_at = now.clone();
        db.save_cloud_cli_tool(&spec.id, &serde_json::to_string(&spec)?, &now)?;
    }
    Ok(())
}

pub fn load_local_specs(db: &Db) -> Vec<CliToolSpec> {
    let _ = seed_builtin_cli_tools(db);
    let mut list: Vec<CliToolSpec> = db
        .list_cloud_cli_tools()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(_, raw, _)| serde_json::from_str::<CliToolSpec>(&raw).ok())
        .collect();
    // 固定内置工具排序优先，展示更有条理
    let order = ["aliyun", "bl", "feishu", "ve", "gh", "tccli"];
    list.sort_by_key(|s| {
        order
            .iter()
            .position(|x| *x == s.id.as_str())
            .unwrap_or(100)
    });
    list
}

fn load_keep_local_ids(db: &Db) -> HashSet<String> {
    db.get_setting(KEEP_LOCAL_SETTING_KEY)
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
        .unwrap_or_default()
        .into_iter()
        .collect()
}

pub fn set_keep_local(app: &AppHandle, tool_id: &str, keep: bool) -> Result<()> {
    let state = app.state::<crate::AppState>();
    let mut set = load_keep_local_ids(&state.db);
    if keep {
        set.insert(tool_id.to_string());
    } else {
        set.remove(tool_id);
    }
    let vec: Vec<String> = set.into_iter().collect();
    state
        .db
        .set_setting(KEEP_LOCAL_SETTING_KEY, &serde_json::to_string(&vec)?)?;
    let _ = app.emit("cloud-cli-changed", ());
    Ok(())
}

fn compute_migration_state(
    server_mode: bool,
    local: &CliLocalInstallInfo,
    server: Option<&CliRuntimeStatus>,
) -> CliMigrationState {
    if !server_mode {
        return if local.installed {
            CliMigrationState::LocalOnly
        } else {
            CliMigrationState::NotInstalled
        };
    }
    let srv_installed = server.map(|s| s.installed).unwrap_or(false);
    let srv_auth = server.map(|s| s.auth_ok).unwrap_or(false);
    let has_local_residue = local.installed || !local.credential_paths.is_empty();

    match (srv_installed, srv_auth, has_local_residue, local.kept_local) {
        (true, true, false, _) => CliMigrationState::CloudOnly,
        (true, true, true, true) => CliMigrationState::CloudAndLocalKept,
        (true, true, true, false) => CliMigrationState::CloudReadyLocalRedundant,
        (true, false, _, _) => CliMigrationState::AwaitingCloudLogin,
        (false, _, true, _) => CliMigrationState::PendingMigration,
        (false, _, false, _) => CliMigrationState::NotInstalled,
    }
}

pub async fn get_cli_overview(app: &AppHandle) -> Result<CliOverview> {
    let (specs, configured_secret_keys, server_cfg, client, keep_local_ids) = {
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
        let keep_ids = load_keep_local_ids(&state.db);
        (specs, keys_map, cfg, state.cloud.http.clone(), keep_ids)
    };

    let mut local_statuses = Vec::with_capacity(specs.len());
    let mut local_installs = BTreeMap::new();
    for s in &specs {
        let kept = keep_local_ids.contains(&s.id);
        let (st, info) = probe_local_cli_detail(s, kept).await;
        local_statuses.push(st);
        local_installs.insert(s.id.clone(), info);
    }

    let in_server_mode = server_cfg.app_mode == "server"
        && !server_cfg.server_url.is_empty()
        && !server_cfg.device_token.is_empty();
    let mut server_statuses = Vec::new();
    let mut server_accounts: BTreeMap<String, Vec<CliAccountProfile>> = BTreeMap::new();
    if in_server_mode {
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
                if let Some(arr) = val.get("accounts").and_then(|v| v.as_array()) {
                    for item in arr {
                        if let Ok(acc) = serde_json::from_value::<CliAccountProfile>(item.clone()) {
                            server_accounts
                                .entry(acc.tool_id.clone())
                                .or_default()
                                .push(acc);
                        }
                    }
                }
            }
        }
    }

    let mut migration_states = BTreeMap::new();
    let mut linked_skills = BTreeMap::new();
    let mut pending_attention_count = 0usize;

    for s in &specs {
        let loc_info = local_installs
            .get(&s.id)
            .cloned()
            .unwrap_or_default();
        let srv_st = server_statuses.iter().find(|x| x.tool_id == s.id);
        let mstate = compute_migration_state(in_server_mode, &loc_info, srv_st);
        if matches!(
            mstate,
            CliMigrationState::PendingMigration
                | CliMigrationState::AwaitingCloudLogin
                | CliMigrationState::CloudReadyLocalRedundant
        ) {
            pending_attention_count += 1;
        }
        migration_states.insert(s.id.clone(), mstate);
        linked_skills.insert(s.id.clone(), cli_skills::list_linked_skills(app, s));
    }

    Ok(CliOverview {
        specs,
        local_statuses,
        server_statuses,
        server_accounts,
        local_installs,
        migration_states,
        linked_skills,
        pending_attention_count,
        configured_secret_keys,
    })
}

pub async fn save_cli_tool(app: &AppHandle, mut spec: CliToolSpec) -> Result<CliToolSpec> {
    if spec.id.trim().is_empty() || spec.binary.trim().is_empty() {
        bail!("CLI id 与 binary 不能为空");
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

/// 兼容保留：仅当用户明确调用静态环境变量保存时使用，不再默认抓本机文件覆盖云端登录态。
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
    let _ = crate::cloud::sync::flush_outbox(app).await;
    let _ = app.emit("cloud-cli-changed", ());
    Ok(existing)
}

fn require_server_client(app: &AppHandle) -> Result<(String, String, reqwest::Client)> {
    let state = app.state::<crate::AppState>();
    let cfg = load_config(&state.db);
    if !is_server_mode(&state.db) {
        bail!("当前未启用服务端模式，请先在「模式与同步」连接拾光服务端");
    }
    Ok((
        normalize_server_url(&cfg.server_url),
        cfg.device_token,
        state.cloud.http.clone(),
    ))
}

pub async fn install_on_server(app: &AppHandle, tool_id: &str) -> Result<CliInstallResult> {
    let (url, token, client) = require_server_client(app)?;
    let _ = crate::cloud::sync::flush_outbox(app).await;
    let resp = client
        .post(format!("{url}/api/v1/cli/tools/{tool_id}/install"))
        .bearer_auth(&token)
        .timeout(std::time::Duration::from_secs(200))
        .send()
        .await
        .map_err(|e| anyhow!("触发服务端安装 CLI 失败: {e}"))?;
    if !resp.status().is_success() {
        let text = resp.text().await.unwrap_or_default();
        bail!("服务端安装 CLI 失败: {text}");
    }
    let res: CliInstallResult = resp.json().await?;
    if res.status.installed && res.status.auth_ok {
        let _ = sync_skills_for_tool(app, tool_id);
    }
    let _ = app.emit("cloud-cli-changed", ());
    Ok(res)
}

/// 轻量代理执行云端 CLI 命令（供桌面端远端模式 AI 直接调用，支持按 account 指定多账户）
pub async fn exec_on_server(
    app: &AppHandle,
    tool_id: &str,
    command: &str,
    account: Option<&str>,
    timeout_secs: Option<u64>,
) -> Result<CliExecResponse> {
    let (url, token, client) = require_server_client(app)?;
    let t = timeout_secs.unwrap_or(60).clamp(5, 180);
    let resp = client
        .post(format!("{url}/api/v1/cli/tools/{tool_id}/exec"))
        .bearer_auth(&token)
        .timeout(std::time::Duration::from_secs(t + 15))
        .json(&CliExecRequest {
            command: command.to_string(),
            account: account.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
            timeout_secs: Some(t),
            env: BTreeMap::new(),
        })
        .send()
        .await
        .map_err(|e| anyhow!("调用云端 CLI 执行失败: {e}"))?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        bail!("当前服务端版本较旧，尚未支持云端 CLI 代理执行接口，请升级 shiguang-server 后重试");
    }
    if !resp.status().is_success() {
        let text = resp.text().await.unwrap_or_default();
        bail!("云端 CLI 执行失败: {text}");
    }
    Ok(resp.json().await?)
}

pub async fn start_server_login_session(
    app: &AppHandle,
    tool_id: &str,
    account_id: Option<&str>,
    command: &str,
) -> Result<CliLoginSessionSnapshot> {
    let (url, token, client) = require_server_client(app)?;
    let resp = client
        .post(format!("{url}/api/v1/cli/tools/{tool_id}/login/start"))
        .bearer_auth(&token)
        .json(&CliLoginSessionStartRequest {
            command: command.to_string(),
            account_id: account_id.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
        })
        .send()
        .await
        .map_err(|e| anyhow!("启动云端登录会话失败: {e}"))?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        bail!("当前服务端版本较旧，尚未支持交互式云端 CLI 登录接口，请升级 shiguang-server 后重试");
    }
    if !resp.status().is_success() {
        let text = resp.text().await.unwrap_or_default();
        bail!("启动云端登录会话失败: {text}");
    }
    Ok(resp.json().await?)
}

pub async fn list_server_accounts(
    app: &AppHandle,
    tool_id: &str,
) -> Result<Vec<CliAccountProfile>> {
    let (url, token, client) = require_server_client(app)?;
    let resp = client
        .get(format!("{url}/api/v1/cli/tools/{tool_id}/accounts"))
        .bearer_auth(&token)
        .send()
        .await
        .map_err(|e| anyhow!("获取云端账户列表失败: {e}"))?;
    if !resp.status().is_success() {
        let text = resp.text().await.unwrap_or_default();
        bail!("获取云端账户列表失败: {text}");
    }
    Ok(resp.json().await?)
}

pub async fn upsert_server_account(
    app: &AppHandle,
    tool_id: &str,
    req: CliAccountUpsertRequest,
) -> Result<CliAccountProfile> {
    let (url, token, client) = require_server_client(app)?;
    let resp = client
        .post(format!("{url}/api/v1/cli/tools/{tool_id}/accounts"))
        .bearer_auth(&token)
        .json(&req)
        .send()
        .await
        .map_err(|e| anyhow!("保存云端账户失败: {e}"))?;
    if !resp.status().is_success() {
        let text = resp.text().await.unwrap_or_default();
        bail!("保存云端账户失败: {text}");
    }
    let acc: CliAccountProfile = resp.json().await?;
    let _ = app.emit("cloud-cli-changed", ());
    Ok(acc)
}

pub async fn set_default_server_account(
    app: &AppHandle,
    tool_id: &str,
    account_id: &str,
) -> Result<()> {
    let (url, token, client) = require_server_client(app)?;
    let resp = client
        .post(format!(
            "{url}/api/v1/cli/tools/{tool_id}/accounts/{account_id}/default"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .map_err(|e| anyhow!("切换默认云端账户失败: {e}"))?;
    if !resp.status().is_success() {
        let text = resp.text().await.unwrap_or_default();
        bail!("切换默认云端账户失败: {text}");
    }
    let _ = sync_skills_for_tool_async(app, tool_id).await;
    let _ = app.emit("cloud-cli-changed", ());
    Ok(())
}

pub async fn delete_server_account(
    app: &AppHandle,
    tool_id: &str,
    account_id: &str,
) -> Result<()> {
    let (url, token, client) = require_server_client(app)?;
    let resp = client
        .delete(format!(
            "{url}/api/v1/cli/tools/{tool_id}/accounts/{account_id}"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .map_err(|e| anyhow!("删除云端账户失败: {e}"))?;
    if !resp.status().is_success() {
        let text = resp.text().await.unwrap_or_default();
        bail!("删除云端账户失败: {text}");
    }
    let _ = sync_skills_for_tool_async(app, tool_id).await;
    let _ = app.emit("cloud-cli-changed", ());
    Ok(())
}

pub async fn probe_server_account(
    app: &AppHandle,
    tool_id: &str,
    account_id: &str,
) -> Result<CliAccountProfile> {
    let (url, token, client) = require_server_client(app)?;
    let resp = client
        .post(format!(
            "{url}/api/v1/cli/tools/{tool_id}/accounts/{account_id}/probe"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .map_err(|e| anyhow!("探测云端账户状态失败: {e}"))?;
    if !resp.status().is_success() {
        let text = resp.text().await.unwrap_or_default();
        bail!("探测云端账户状态失败: {text}");
    }
    let acc: CliAccountProfile = resp.json().await?;
    if acc.auth_ok {
        let _ = sync_skills_for_tool_async(app, tool_id).await;
    }
    let _ = app.emit("cloud-cli-changed", ());
    Ok(acc)
}

pub async fn sync_skills_for_tool_async(app: &AppHandle, tool_id: &str) -> Result<CliSkillSyncResult> {
    let spec = {
        let state = app.state::<crate::AppState>();
        load_local_specs(&state.db)
            .into_iter()
            .find(|s| s.id == tool_id)
            .ok_or_else(|| anyhow!("未找到 CLI 定义: {tool_id}"))?
    };
    let accounts = list_server_accounts(app, tool_id).await.unwrap_or_default();
    cli_skills::ensure_cloud_cli_skills_with_accounts(app, &spec, &accounts)
}

pub async fn read_server_login_session(
    app: &AppHandle,
    session_id: &str,
) -> Result<CliLoginSessionSnapshot> {
    let (url, token, client) = require_server_client(app)?;
    let resp = client
        .get(format!("{url}/api/v1/cli/login/{session_id}"))
        .bearer_auth(&token)
        .send()
        .await
        .map_err(|e| anyhow!("读取云端登录会话失败: {e}"))?;
    if !resp.status().is_success() {
        let text = resp.text().await.unwrap_or_default();
        bail!("读取云端登录会话失败: {text}");
    }
    Ok(resp.json().await?)
}

pub async fn send_server_login_input(
    app: &AppHandle,
    session_id: &str,
    input: &str,
    append_newline: bool,
) -> Result<CliLoginSessionSnapshot> {
    let (url, token, client) = require_server_client(app)?;
    let resp = client
        .post(format!("{url}/api/v1/cli/login/{session_id}/input"))
        .bearer_auth(&token)
        .json(&CliLoginSessionInputRequest {
            input: input.to_string(),
            append_newline,
        })
        .send()
        .await
        .map_err(|e| anyhow!("向云端登录会话发送输入失败: {e}"))?;
    if !resp.status().is_success() {
        let text = resp.text().await.unwrap_or_default();
        bail!("向云端登录会话发送输入失败: {text}");
    }
    Ok(resp.json().await?)
}

pub async fn stop_server_login_session(app: &AppHandle, session_id: &str) -> Result<bool> {
    let (url, token, client) = require_server_client(app)?;
    let resp = client
        .post(format!("{url}/api/v1/cli/login/{session_id}/stop"))
        .bearer_auth(&token)
        .send()
        .await
        .map_err(|e| anyhow!("停止云端登录会话失败: {e}"))?;
    if !resp.status().is_success() {
        return Ok(false);
    }
    let val: serde_json::Value = resp.json().await.unwrap_or_default();
    Ok(val.get("stopped").and_then(|v| v.as_bool()).unwrap_or(false))
}

pub fn sync_skills_for_tool(app: &AppHandle, tool_id: &str) -> Result<CliSkillSyncResult> {
    let spec = {
        let state = app.state::<crate::AppState>();
        load_local_specs(&state.db)
            .into_iter()
            .find(|s| s.id == tool_id)
            .ok_or_else(|| anyhow!("未找到 CLI 定义: {tool_id}"))?
    };
    cli_skills::ensure_cloud_cli_skills(app, &spec)
}

pub async fn probe_both(app: &AppHandle, tool_id: &str) -> Result<CliDualProbe> {
    let (spec, cfg, client, kept) = {
        let state = app.state::<crate::AppState>();
        let spec = load_local_specs(&state.db)
            .into_iter()
            .find(|s| s.id == tool_id)
            .ok_or_else(|| anyhow!("未找到 CLI 定义: {tool_id}"))?;
        let kept = load_keep_local_ids(&state.db).contains(tool_id);
        (spec, load_config(&state.db), state.cloud.http.clone(), kept)
    };
    let (local, local_install) = probe_local_cli_detail(&spec, kept).await;
    let mut server: Option<CliRuntimeStatus> = None;
    let mut skill_sync: Option<CliSkillSyncResult> = None;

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
        // 云端验证已安装且已登录 → 自动静默云化/封装外部 Skill（附带最新云端账户清单）！
        if server.as_ref().is_some_and(|s| s.installed && s.auth_ok) {
            let accounts = list_server_accounts(app, tool_id).await.unwrap_or_default();
            if let Ok(res) = cli_skills::ensure_cloud_cli_skills_with_accounts(app, &spec, &accounts)
            {
                skill_sync = Some(res);
            }
        }
    }

    let _ = app.emit("cloud-cli-changed", ());
    Ok(CliDualProbe {
        local,
        server,
        local_install: Some(local_install),
        skill_sync,
    })
}

/// 卸载本机 CLI 本体并清理白名单内的本机旧凭据目录（默认要求云端已登录验真，防止误卸）
pub async fn uninstall_local_cli(
    app: &AppHandle,
    tool_id: &str,
    remove_binary: bool,
    remove_credentials: bool,
    force: bool,
) -> Result<CliUninstallResult> {
    let spec = {
        let state = app.state::<crate::AppState>();
        load_local_specs(&state.db)
            .into_iter()
            .find(|s| s.id == tool_id)
            .ok_or_else(|| anyhow!("未找到 CLI 定义: {tool_id}"))?
    };

    if !force {
        let probe = probe_both(app, tool_id).await?;
        let srv_ready = probe.server.as_ref().is_some_and(|s| s.installed && s.auth_ok);
        if !srv_ready {
            bail!("云端尚未安装并登录 {}，为避免断档请先在云端完成登录验证后再卸载本机 CLI", spec.name);
        }
    }

    let kept = {
        let state = app.state::<crate::AppState>();
        load_keep_local_ids(&state.db).contains(tool_id)
    };
    let (_, before_info) = probe_local_cli_detail(&spec, kept).await;

    let mut stdout = String::new();
    let mut stderr = String::new();
    let mut binary_removed = false;

    if remove_binary && before_info.installed {
        if before_info.install_source == "standalone" && !before_info.binary_path.is_empty() {
            let p = PathBuf::from(&before_info.binary_path);
            if p.is_file() && is_safe_standalone_binary(&p, &spec.binary) {
                match std::fs::remove_file(&p) {
                    Ok(()) => {
                        binary_removed = true;
                        stdout.push_str(&format!("已删除本机二进制文件: {}\n", p.display()));
                    }
                    Err(e) => {
                        stderr.push_str(&format!("删除文件 {} 失败: {e}\n", p.display()));
                    }
                }
            }
        } else if before_info.can_auto_uninstall && !before_info.uninstall_cmd.trim().is_empty() {
            let out = tokio::time::timeout(
                std::time::Duration::from_secs(90),
                hidden_powershell(&before_info.uninstall_cmd).output(),
            )
            .await;
            match out {
                Ok(Ok(o)) => {
                    stdout.push_str(&String::from_utf8_lossy(&o.stdout));
                    stderr.push_str(&String::from_utf8_lossy(&o.stderr));
                    binary_removed = o.status.success();
                }
                Ok(Err(e)) => stderr.push_str(&format!("卸载命令启动失败: {e}\n")),
                Err(_) => stderr.push_str("卸载命令超时 (90s)\n"),
            }
        } else {
            stderr.push_str(&format!(
                "未能识别 {} 的自动卸载器（路径：{}），请手动卸载或删除该文件\n",
                spec.binary, before_info.binary_path
            ));
        }
    }

    let mut credentials_removed = Vec::new();
    if remove_credentials {
        let candidates = collect_local_credential_paths(&spec);
        for p_str in candidates {
            let p = PathBuf::from(&p_str);
            if !is_safe_credential_target(&p) {
                continue;
            }
            let ok = if p.is_dir() {
                std::fs::remove_dir_all(&p).is_ok()
            } else if p.is_file() {
                std::fs::remove_file(&p).is_ok()
            } else {
                false
            };
            if ok {
                credentials_removed.push(p_str);
            }
        }
    }

    // 取消保留标记
    let _ = set_keep_local(app, tool_id, false);
    // 复检本机状态并确保关联外部 Skill 已切到云端
    let (_, after_info) = probe_local_cli_detail(&spec, false).await;
    if !after_info.installed {
        binary_removed = true;
    }
    let _ = cli_skills::ensure_cloud_cli_skills(app, &spec);
    let _ = app.emit("cloud-cli-changed", ());

    Ok(CliUninstallResult {
        tool_id: tool_id.to_string(),
        binary_removed,
        credentials_removed,
        stdout: stdout.chars().take(4000).collect(),
        stderr: stderr.chars().take(4000).collect(),
        local_info: after_info,
    })
}

async fn probe_local_cli_detail(
    spec: &CliToolSpec,
    kept_local: bool,
) -> (CliRuntimeStatus, CliLocalInstallInfo) {
    // 1. 纯 Rust 扫描 PATH 定位本机可执行文件（零子进程、毫秒级、绝不弹黑框）
    let binary_path = find_binary_in_path(&spec.binary).unwrap_or_default();

    // 2. 仅当本机确实存在该 CLI 时，以 CREATE_NO_WINDOW 静默获取版本号
    let verify = if spec.verify_cmd.trim().is_empty() {
        format!("{} --version", spec.binary)
    } else {
        spec.verify_cmd.clone()
    };
    let (installed, version) = if binary_path.is_empty() {
        (false, String::new())
    } else {
        match tokio::time::timeout(
            std::time::Duration::from_secs(8),
            hidden_powershell(&verify).output(),
        )
        .await
        {
            Ok(Ok(out)) if out.status.success() => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                let stderr = String::from_utf8_lossy(&out.stderr);
                let line = stdout
                    .lines()
                    .chain(stderr.lines())
                    .find(|l| {
                        let t = l.trim();
                        !t.is_empty() && !t.starts_with("(node:") && !t.starts_with("(Use `node")
                    })
                    .unwrap_or("")
                    .trim()
                    .chars()
                    .take(100)
                    .collect::<String>();
                (true, line)
            }
            _ => (true, String::new()),
        }
    };

    let credential_paths = collect_local_credential_paths(spec);
    let has_env = spec.env_keys.iter().any(|k| std::env::var(k).is_ok());

    let (install_source, uninstall_cmd, can_auto_uninstall) = if installed {
        detect_win_install_source(spec, &binary_path)
    } else {
        ("none".into(), String::new(), false)
    };

    let message = if installed {
        format!("本机已安装（来源：{install_source}）")
    } else if !credential_paths.is_empty() {
        "本机程序已卸载（尚有本地凭据目录可清理）".into()
    } else {
        "本机未安装".into()
    };

    let status = CliRuntimeStatus {
        tool_id: spec.id.clone(),
        host_kind: "local".into(),
        installed,
        version: version.clone(),
        auth_ok: installed && (spec.auth_mode == CliAuthMode::None || !credential_paths.is_empty() || has_env),
        message,
        checked_at: now_iso(),
    };

    let info = CliLocalInstallInfo {
        tool_id: spec.id.clone(),
        installed,
        version,
        binary_path,
        install_source,
        uninstall_cmd,
        can_auto_uninstall,
        credential_paths,
        kept_local,
    };

    (status, info)
}

fn detect_win_install_source(spec: &CliToolSpec, binary_path: &str) -> (String, String, bool) {
    let lower = binary_path.to_ascii_lowercase().replace('/', "\\");
    let p = Path::new(binary_path);

    // 1. npm 全局安装（涵盖 %APPDATA%\npm、nvm4w\nodejs、nodejs\*.ps1/*.cmd）
    if lower.ends_with(".ps1") || lower.ends_with(".cmd") || lower.contains("\\npm\\") {
        let pkg = extract_npm_package_from_shim(p)
            .or_else(|| {
                if !spec.package_name.trim().is_empty() {
                    Some(spec.package_name.trim().to_string())
                } else {
                    None
                }
            });
        if let Some(pkg_name) = pkg {
            return (
                "npm".into(),
                format!("npm uninstall -g {pkg_name}"),
                true,
            );
        }
    }

    // 2. Scoop
    if lower.contains("\\scoop\\shims\\") || lower.contains("\\scoop\\apps\\") {
        return (
            "scoop".into(),
            format!("scoop uninstall {}", spec.binary),
            true,
        );
    }

    // 3. uv / pipx / Python Scripts
    if lower.contains("\\uv\\") {
        let pkg = if spec.package_name.is_empty() {
            spec.binary.clone()
        } else {
            spec.package_name.clone()
        };
        return ("uv".into(), format!("uv tool uninstall {pkg}"), true);
    }
    if lower.contains("\\scripts\\") && !spec.package_name.is_empty() {
        return (
            "pip".into(),
            format!("pip uninstall -y {}", spec.package_name),
            true,
        );
    }

    // 4. 常见 Winget / 官方安装包
    if spec.id == "gh" && lower.contains("github cli") {
        return (
            "winget".into(),
            "winget uninstall --id GitHub.cli -e --silent".into(),
            true,
        );
    }
    if spec.id == "aliyun" && lower.contains("aliyuncli") {
        return (
            "winget".into(),
            format!(
                "winget uninstall --id Alibaba.CLI -e --silent; if (Test-Path '{}') {{ Remove-Item -Force '{}' }}",
                binary_path.replace('\'', "''"),
                binary_path.replace('\'', "''")
            ),
            true,
        );
    }

    // 5. 用户目录内的独立可执行文件
    if is_safe_standalone_binary(p, &spec.binary) {
        return (
            "standalone".into(),
            format!("Remove-Item -Force '{}'", binary_path.replace('\'', "''")),
            true,
        );
    }

    ("unknown".into(), String::new(), false)
}

/// 从 npm 生成的 `.cmd` / `.ps1` shim 中精准解析真实包名（支持 scoped 包如 `@larksuite/cli`、`@volcengine/cli`）
fn extract_npm_package_from_shim(shim_path: &Path) -> Option<String> {
    let mut candidates = vec![shim_path.to_path_buf()];
    if let Some(stem) = shim_path.file_stem().and_then(|s| s.to_str()) {
        if let Some(parent) = shim_path.parent() {
            candidates.push(parent.join(format!("{stem}.cmd")));
            candidates.push(parent.join(format!("{stem}.ps1")));
        }
    }
    for path in candidates {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let norm = text.replace('\\', "/");
        if let Some(idx) = norm.find("node_modules/") {
            let rest = &norm[idx + "node_modules/".len()..];
            let mut parts = rest.split(|c: char| c == '/' || c == '"' || c == '\'' || c.is_whitespace());
            let first = parts.next().unwrap_or("");
            if first.starts_with('@') {
                if let Some(second) = parts.next() {
                    if !second.is_empty() {
                        return Some(format!("{first}/{second}"));
                    }
                }
            } else if !first.is_empty() {
                return Some(first.to_string());
            }
        }
    }
    None
}

fn collect_local_credential_paths(spec: &CliToolSpec) -> Vec<String> {
    let mut paths = Vec::new();
    for raw in &spec.credential_dirs_win {
        if let Some(p) = expand_local_path(raw) {
            if p.exists() && is_safe_credential_target(&p) {
                let s = p.to_string_lossy().to_string();
                if !paths.contains(&s) {
                    paths.push(s);
                }
            }
        }
    }
    for m in &spec.config_files {
        if let Some(p) = expand_local_path(&m.win_path) {
            if p.exists() && is_safe_credential_target(&p) {
                let s = p.to_string_lossy().to_string();
                // 如果它的父目录已经在列表里，不重复展示
                let covered = paths.iter().any(|existing| s.starts_with(existing));
                if !covered && !paths.contains(&s) {
                    paths.push(s);
                }
            }
        }
    }
    paths
}

fn is_safe_credential_target(path: &Path) -> bool {
    let Some(home) = dirs::home_dir() else {
        return false;
    };
    let Some(cfg) = dirs::config_dir() else {
        return false;
    };
    if path == home || path == cfg {
        return false;
    }
    // 必须在用户目录或 AppData 下，且至少比根目录深一层，禁止删用户桌面/文档等敏感目录
    let under_home = path.starts_with(&home);
    let under_cfg = path.starts_with(&cfg);
    if !under_home && !under_cfg {
        return false;
    }
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    !matches!(
        name.as_str(),
        "" | "." | ".." | "desktop" | "documents" | "downloads" | "appdata" | "roaming" | "local" | ".config"
    )
}

fn is_safe_standalone_binary(path: &Path, binary: &str) -> bool {
    let Some(home) = dirs::home_dir() else {
        return false;
    };
    if !path.starts_with(&home) {
        return false;
    }
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let bin = binary.to_ascii_lowercase();
    file_name == bin || file_name == format!("{bin}.exe")
}

fn hidden_powershell(script: &str) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("powershell");
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-WindowStyle",
        "Hidden",
        "-Command",
        script,
    ]);
    #[cfg(windows)]
    cmd.creation_flags(crate::tasks::CREATE_NO_WINDOW);
    cmd
}

/// 纯 Rust 扫描环境变量 PATH，定位本机 CLI 路径（不启动任何外部进程、零黑框）
fn find_binary_in_path(binary: &str) -> Option<String> {
    let bin = binary.trim();
    if bin.is_empty() {
        return None;
    }
    let path_var = std::env::var_os("PATH")?;
    let exts: &[&str] = if cfg!(windows) {
        &[".exe", ".cmd", ".ps1", ".bat", ""]
    } else {
        &[""]
    };
    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        for ext in exts {
            let candidate = if ext.is_empty() {
                dir.join(bin)
            } else {
                dir.join(format!("{bin}{ext}"))
            };
            if candidate.is_file() {
                return Some(candidate.to_string_lossy().to_string());
            }
        }
    }
    None
}

fn expand_local_path(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed
        .strip_prefix("%USERPROFILE%/")
        .or_else(|| trimmed.strip_prefix("%USERPROFILE%\\"))
    {
        return dirs::home_dir().map(|h| h.join(rest));
    }
    if let Some(rest) = trimmed
        .strip_prefix("%APPDATA%/")
        .or_else(|| trimmed.strip_prefix("%APPDATA%\\"))
    {
        return dirs::config_dir().map(|h| h.join(rest));
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        return dirs::home_dir().map(|h| h.join(rest));
    }
    Some(PathBuf::from(trimmed))
}
