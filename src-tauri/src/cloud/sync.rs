use crate::cloud::{is_server_mode, load_config, normalize_server_url};
use crate::db::{BrowserRecipe, Todo};
use crate::servers::Server;
use anyhow::{anyhow, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use shiguang_protocol::*;
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use tauri::{AppHandle, Emitter, Manager};

const MAX_PLUGIN_FILE_BYTES: u64 = 5 * 1024 * 1024;
const MAX_PLUGIN_DATA_BYTES: usize = 1024 * 1024;

/// 允许同步的 `settings` 键白名单（显式排除本机路径、开机自启、`app_mode`、`cloud_*` 及 `current_session_id`）。
pub fn is_syncable_setting_key(key: &str) -> bool {
    if key.starts_with("plugin.") || key == "plugins.enabled" {
        return true;
    }
    matches!(
        key,
        "base_url"
            | "api_key"
            | "model"
            | "llm_profiles"
            | "active_llm_profile_id"
            | "thinking_enabled"
            | "reasoning_effort"
            | "read_image_enabled"
            | "subagent_thinking_enabled"
            | "subagent_reasoning_effort"
            | "subagent_model"
            | "subagent_roles"
            | "compact_model"
            | "context_window"
            | "system_one_enabled"
            | "system_one_base_url"
            | "system_one_api_key"
            | "system_one_model"
            | "system_one_min_confidence"
            | "system_one_browser_assist"
            | "system_one_context_assist"
            | "command_tools_enabled"
            | "permission_level"
            | "profile_name"
            | "profile_alias"
            | "profile_gender"
            | "profile_birth"
            | "profile_phone"
            | "profile_email"
            | "profile_city"
            | "deepseek_safety_check"
            | "deepseek_search_for_agent"
            | "deepseek_tts_voice"
            | "deepseek_tts_filter_markdown"
    )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncReport {
    pub pushed: usize,
    pub pulled: usize,
    pub conflicts: usize,
    pub latest_rev: i64,
}

pub fn now_iso() -> String {
    Utc::now().to_rfc3339()
}

/// 将单条本地变更放入 `cloud_sync_outbox`，服务端模式下自动唤醒异步防抖推送。
pub fn enqueue_mutation(
    app: &AppHandle,
    namespace: SyncNamespace,
    entity_id: &str,
    op: SyncOp,
    payload: Option<&Value>,
) {
    let state = app.state::<crate::AppState>();
    if !is_server_mode(&state.db) {
        return;
    }
    let op_str = match op {
        SyncOp::Upsert => "upsert",
        SyncOp::Delete => "delete",
    };
    let payload_json = payload.map(|v| v.to_string()).unwrap_or_default();
    let _ = state
        .db
        .cloud_outbox_put(namespace.as_str(), entity_id, op_str, &payload_json, &now_iso());
    state.cloud.push_notify.notify_one();
}

/// 将单台服务器的最新配置（含凭据与私钥原文）放入增量同步队列。
pub fn enqueue_server_upsert(app: &AppHandle, server_id: &str) {
    let state = app.state::<crate::AppState>();
    if !is_server_mode(&state.db) {
        return;
    }
    let Ok((srv, secret)) = state.servers.export_one_for_sync(server_id) else {
        return;
    };
    let pk_content = if !srv.private_key.trim().is_empty() {
        std::fs::read_to_string(srv.private_key.trim()).ok()
    } else {
        None
    };
    let Ok(server_val) = serde_json::to_value(&srv) else {
        return;
    };
    let bundle = ServerSyncBundle {
        server: server_val,
        secret: if secret.is_empty() { None } else { Some(secret) },
        private_key_content: pk_content,
    };
    if let Ok(val) = serde_json::to_value(&bundle) {
        enqueue_mutation(app, SyncNamespace::Servers, &srv.id, SyncOp::Upsert, Some(&val));
    }
}

/// 将单个数据库连接配置（含加密密码）放入增量同步队列。
pub fn enqueue_database_upsert(app: &AppHandle, db_id: &str) {
    let state = app.state::<crate::AppState>();
    if !is_server_mode(&state.db) {
        return;
    }
    let Ok((profile, password)) = state.databases.get_with_secret(db_id) else {
        return;
    };
    let Ok(profile_val) = serde_json::to_value(&profile) else {
        return;
    };
    let bundle = DatabaseSyncBundle {
        profile: profile_val,
        password,
    };
    if let Ok(val) = serde_json::to_value(&bundle) {
        enqueue_mutation(app, SyncNamespace::Databases, &profile.id, SyncOp::Upsert, Some(&val));
    }
}

pub fn enqueue_database_delete(app: &AppHandle, db_id: &str) {
    enqueue_mutation(app, SyncNamespace::Databases, db_id, SyncOp::Delete, None);
}

/// 将单个工作区的跨端运维元数据（剥离本机路径 root）放入增量同步队列。
pub fn enqueue_workspace_upsert(app: &AppHandle, ws: &crate::db::WorkspaceRow) {
    let synced = crate::workspaces::to_synced_workspace(ws);
    if let Ok(val) = serde_json::to_value(&synced) {
        enqueue_mutation(app, SyncNamespace::Workspaces, &ws.name, SyncOp::Upsert, Some(&val));
    }
}

pub fn enqueue_workspace_delete(app: &AppHandle, workspace_name: &str) {
    enqueue_mutation(app, SyncNamespace::Workspaces, workspace_name, SyncOp::Delete, None);
}

/// 将插件设置或启停覆盖值放入增量同步队列。
pub fn enqueue_plugin_setting_upsert(app: &AppHandle, key: &str, value: &Value) {
    if !is_syncable_setting_key(key) {
        return;
    }
    enqueue_mutation(app, SyncNamespace::PluginSettings, key, SyncOp::Upsert, Some(value));
}

/// 将用户插件的私有 `store.json` 放入增量同步队列（超过 1MB 自动跳过）。
pub fn enqueue_plugin_data_upsert(app: &AppHandle, plugin_id: &str, store: &Value) {
    if !crate::plugins::valid_plugin_id(plugin_id) {
        return;
    }
    let state = app.state::<crate::AppState>();
    if !is_server_mode(&state.db) {
        return;
    }
    let Ok(serialized) = serde_json::to_string(store) else {
        return;
    };
    if serialized.len() > MAX_PLUGIN_DATA_BYTES {
        log::warn!(
            "插件 {plugin_id} 的 store.json 超过 {} 字节，跳过云端同步",
            MAX_PLUGIN_DATA_BYTES
        );
        return;
    }
    enqueue_mutation(app, SyncNamespace::PluginData, plugin_id, SyncOp::Upsert, Some(store));
}

/// 当本地设置、Skill、待办或服务器修改后调用，触发一次轻量同步通知。
pub fn notify_local_change(app: &AppHandle) {
    let state = app.state::<crate::AppState>();
    if !is_server_mode(&state.db) {
        return;
    }
    let cfg = load_config(&state.db);
    if !cfg.auto_sync {
        return;
    }
    let app_clone = app.clone();
    tauri::async_runtime::spawn(async move {
        let _ = push_all_local(&app_clone, false).await;
    });
}

pub async fn sync_now(app: &AppHandle, force_push: bool) -> Result<SyncReport> {
    let mut pushed = flush_outbox(app).await?;
    let pulled = pull_remote(app).await?;
    let (p2, conflicts, latest_rev) = push_all_local(app, force_push).await?;
    pushed += p2;
    let state = app.state::<crate::AppState>();
    let _ = app.emit("cloud-status-changed", state.cloud.snapshot(&state.db));
    Ok(SyncReport {
        pushed,
        pulled,
        conflicts,
        latest_rev,
    })
}

pub async fn flush_outbox(app: &AppHandle) -> Result<usize> {
    let (cfg, client, rows) = {
        let state = app.state::<crate::AppState>();
        let cfg = load_config(&state.db);
        if cfg.app_mode != "server" || cfg.server_url.is_empty() || cfg.device_token.is_empty() {
            return Ok(0);
        }
        let rows = state.db.cloud_outbox_list(200)?;
        (cfg, state.cloud.http.clone(), rows)
    };
    if rows.is_empty() {
        return Ok(0);
    }
    let mut ids = Vec::with_capacity(rows.len());
    let mut mutations = Vec::with_capacity(rows.len());
    for (id, ns_s, entity_id, op_s, payload_s, updated_at) in rows {
        ids.push(id);
        let Some(namespace) = SyncNamespace::from_str_opt(&ns_s) else {
            continue;
        };
        let op = if op_s == "delete" {
            SyncOp::Delete
        } else {
            SyncOp::Upsert
        };
        let payload = if op == SyncOp::Upsert && !payload_s.is_empty() {
            serde_json::from_str(&payload_s).ok()
        } else {
            None
        };
        mutations.push(SyncMutation {
            namespace,
            entity_id,
            op,
            payload,
            updated_at,
        });
    }
    let url = normalize_server_url(&cfg.server_url);
    let resp = client
        .post(format!("{url}/api/v1/sync/push"))
        .bearer_auth(&cfg.device_token)
        .json(&SyncPushRequest {
            device_id: cfg.device_id,
            force_overwrite: false,
            mutations,
        })
        .send()
        .await?;
    if !resp.status().is_success() {
        anyhow::bail!("推送增量变更失败: HTTP {}", resp.status());
    }
    let res: SyncPushResponse = resp.json().await?;
    let state = app.state::<crate::AppState>();
    state.db.cloud_outbox_delete(&ids)?;
    let _ = state.db.cloud_meta_set("last_synced_at", &now_iso());
    Ok(res.applied)
}

/// 采集除聊天记录和本机强绑定设置外的全部可同步资产并推送到服务端。
pub async fn push_all_local(app: &AppHandle, force_overwrite: bool) -> Result<(usize, usize, i64)> {
    let (cfg, client) = {
        let state = app.state::<crate::AppState>();
        let cfg = load_config(&state.db);
        if cfg.app_mode != "server" || cfg.server_url.is_empty() || cfg.device_token.is_empty() {
            anyhow::bail!("当前未启用服务端模式或未连接服务端");
        }
        (cfg, state.cloud.http.clone())
    };
    let url = normalize_server_url(&cfg.server_url);
    let now = now_iso();
    let mut mutations: Vec<SyncMutation> = Vec::new();
    let mut skill_blobs: Vec<(String, PathBuf)> = Vec::new();

    {
        let state = app.state::<crate::AppState>();
        // 1. Settings & Plugin Settings
        for (k, v) in state.db.list_all_settings()? {
            if !is_syncable_setting_key(&k) {
                continue;
            }
            let ns = if k.starts_with("plugin.") || k == "plugins.enabled" {
                SyncNamespace::PluginSettings
            } else {
                SyncNamespace::Settings
            };
            let val = serde_json::from_str::<Value>(&v).unwrap_or_else(|_| Value::String(v));
            mutations.push(SyncMutation {
                namespace: ns,
                entity_id: k,
                op: SyncOp::Upsert,
                payload: Some(val),
                updated_at: now.clone(),
            });
        }

        // 2. Profile entries
        if let Ok(entries) = state.db.pf_list() {
            for e in entries {
                mutations.push(SyncMutation {
                    namespace: SyncNamespace::ProfileEntries,
                    entity_id: e.label.clone(),
                    op: SyncOp::Upsert,
                    payload: Some(json!({ "label": e.label, "content": e.content, "updated_at": e.updated_at })),
                    updated_at: if e.updated_at.is_empty() { now.clone() } else { e.updated_at },
                });
            }
        }

        // 3. Skills (外部全目录清单 + 内部仅启停)
        let skills_root = state.skills.root().to_path_buf();
        for skill in state.skills.list() {
            let internal_only = skill.scope == "internal";
            let mut files = Vec::new();
            if !internal_only {
                let dir = skills_root.join(&skill.name);
                if dir.is_dir() {
                    collect_skill_files(&dir, &dir, &mut files, &mut skill_blobs);
                }
            }
            let manifest = SkillSyncManifest {
                name: skill.name.clone(),
                enabled: skill.enabled,
                synced_from: skill.synced_from.clone(),
                internal_only,
                files,
                updated_at: now.clone(),
            };
            mutations.push(SyncMutation {
                namespace: SyncNamespace::Skills,
                entity_id: skill.name,
                op: SyncOp::Upsert,
                payload: serde_json::to_value(&manifest).ok(),
                updated_at: now.clone(),
            });
        }

        // 4. Servers + Secrets + 私钥原文
        if let Ok(srvs) = state.servers.export_for_sync() {
            for (srv, secret) in srvs {
                let pk_content = if !srv.private_key.trim().is_empty() {
                    std::fs::read_to_string(srv.private_key.trim()).ok()
                } else {
                    None
                };
                let bundle = ServerSyncBundle {
                    server: serde_json::to_value(&srv)?,
                    secret: if secret.is_empty() { None } else { Some(secret) },
                    private_key_content: pk_content,
                };
                mutations.push(SyncMutation {
                    namespace: SyncNamespace::Servers,
                    entity_id: srv.id,
                    op: SyncOp::Upsert,
                    payload: serde_json::to_value(&bundle).ok(),
                    updated_at: now.clone(),
                });
            }
        }

        // 4.5 Databases + Secrets
        if let Ok(dbs) = state.databases.export_for_sync() {
            for (profile, password) in dbs {
                let bundle = DatabaseSyncBundle {
                    profile: serde_json::to_value(&profile)?,
                    password,
                };
                mutations.push(SyncMutation {
                    namespace: SyncNamespace::Databases,
                    entity_id: profile.id,
                    op: SyncOp::Upsert,
                    payload: serde_json::to_value(&bundle).ok(),
                    updated_at: now.clone(),
                });
            }
        }

        // 4.6 Workspaces（剥离本机路径 root，同步跨端运维关联与规则）
        if let Ok(ws_list) = state.db.workspace_list() {
            for ws in ws_list {
                let synced = crate::workspaces::to_synced_workspace(&ws);
                mutations.push(SyncMutation {
                    namespace: SyncNamespace::Workspaces,
                    entity_id: ws.name,
                    op: SyncOp::Upsert,
                    payload: serde_json::to_value(&synced).ok(),
                    updated_at: now.clone(),
                });
            }
        }

        // 5. Todos (使用稳定 sync_id)
        if let Ok(todos) = state.db.list_todos_with_sync_id() {
            for (sid, todo) in todos {
                if sid.is_empty() {
                    continue;
                }
                mutations.push(SyncMutation {
                    namespace: SyncNamespace::Todos,
                    entity_id: sid,
                    op: SyncOp::Upsert,
                    payload: serde_json::to_value(&todo).ok(),
                    updated_at: now.clone(),
                });
            }
        }

        // 6. Browser Recipes
        if let Ok(recipes) = state.db.list_all_browser_recipes() {
            for r in recipes {
                mutations.push(SyncMutation {
                    namespace: SyncNamespace::BrowserRecipes,
                    entity_id: r.name.clone(),
                    op: SyncOp::Upsert,
                    payload: serde_json::to_value(&r).ok(),
                    updated_at: if r.updated_at.is_empty() { now.clone() } else { r.updated_at },
                });
            }
        }

        // 7. CLI Tools & Secrets
        for (id, spec_json, ts) in state.db.list_cloud_cli_tools()? {
            if let Ok(val) = serde_json::from_str::<Value>(&spec_json) {
                mutations.push(SyncMutation {
                    namespace: SyncNamespace::CliTools,
                    entity_id: id,
                    op: SyncOp::Upsert,
                    payload: Some(val),
                    updated_at: ts,
                });
            }
        }
        for (id, sec_json, ts) in state.db.list_cloud_cli_secrets()? {
            if let Ok(val) = serde_json::from_str::<Value>(&sec_json) {
                mutations.push(SyncMutation {
                    namespace: SyncNamespace::CliSecrets,
                    entity_id: id,
                    op: SyncOp::Upsert,
                    payload: Some(val),
                    updated_at: ts,
                });
            }
        }

        // 8. Scheduled Jobs
        for (id, job_json, ts) in state.db.list_cloud_scheduled_jobs()? {
            if let Ok(val) = serde_json::from_str::<Value>(&job_json) {
                mutations.push(SyncMutation {
                    namespace: SyncNamespace::ScheduledJobs,
                    entity_id: id,
                    op: SyncOp::Upsert,
                    payload: Some(val),
                    updated_at: ts,
                });
            }
        }

        // 9. User Plugins（用户插件本体目录，跳过 .history 等隐藏目录，复用内容寻址 Blob）
        let user_plugins_root = crate::plugins::host()
            .dirs()
            .user
            .or_else(|| app.path().app_data_dir().ok().map(|d| d.join("plugins")));
        if let Some(root) = user_plugins_root.filter(|p| p.is_dir()) {
            if let Ok(entries) = std::fs::read_dir(&root) {
                let mut dirs: Vec<PathBuf> = entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.is_dir() && p.join(crate::plugins::PLUGIN_FILE).is_file())
                    .collect();
                dirs.sort();
                for dir in dirs {
                    let Some(id) = dir.file_name().and_then(|n| n.to_str()).map(str::to_string) else {
                        continue;
                    };
                    if !crate::plugins::valid_plugin_id(&id)
                        || crate::plugins::host().is_builtin_id(&id)
                    {
                        continue;
                    }
                    let mut files = Vec::new();
                    collect_plugin_files(&dir, &dir, &mut files, &mut skill_blobs);
                    files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
                    let meta_json: Option<Value> = std::fs::read_to_string(dir.join(crate::plugins::PLUGIN_FILE))
                        .ok()
                        .and_then(|t| serde_json::from_str(&t).ok());
                    let name = meta_json
                        .as_ref()
                        .and_then(|v| v.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or(&id)
                        .to_string();
                    let version = meta_json
                        .as_ref()
                        .and_then(|v| v.get("version"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let manifest = PluginSyncManifest {
                        id: id.clone(),
                        name,
                        version,
                        files,
                        updated_at: now.clone(),
                    };
                    mutations.push(SyncMutation {
                        namespace: SyncNamespace::UserPlugins,
                        entity_id: id,
                        op: SyncOp::Upsert,
                        payload: serde_json::to_value(&manifest).ok(),
                        updated_at: now.clone(),
                    });
                }
            }
        }

        // 10. Plugin Private Data（plugin-data/<id>/store.json，单文件上限 1MB，服务端加密落库）
        if let Ok(app_dir) = app.path().app_data_dir() {
            let data_root = app_dir.join("plugin-data");
            if data_root.is_dir() {
                if let Ok(entries) = std::fs::read_dir(&data_root) {
                    let mut dirs: Vec<PathBuf> = entries
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| p.is_dir())
                        .collect();
                    dirs.sort();
                    for dir in dirs {
                        let Some(id) = dir.file_name().and_then(|n| n.to_str()).map(str::to_string) else {
                            continue;
                        };
                        if !crate::plugins::valid_plugin_id(&id) {
                            continue;
                        }
                        let store_path = dir.join("store.json");
                        let Ok(meta) = std::fs::metadata(&store_path) else {
                            continue;
                        };
                        if !meta.is_file() || meta.len() as usize > MAX_PLUGIN_DATA_BYTES {
                            continue;
                        }
                        let Ok(raw) = std::fs::read_to_string(&store_path) else {
                            continue;
                        };
                        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
                            continue;
                        };
                        mutations.push(SyncMutation {
                            namespace: SyncNamespace::PluginData,
                            entity_id: id,
                            op: SyncOp::Upsert,
                            payload: Some(val),
                            updated_at: now.clone(),
                        });
                    }
                }
            }
        }
    }

    // 先按内容哈希去重上传缺失的 Skill / 用户插件文件 Blob
    if !skill_blobs.is_empty() {
        let hashes: Vec<String> = skill_blobs.iter().map(|(h, _)| h.clone()).collect();
        let check_resp = client
            .post(format!("{url}/api/v1/sync/blobs/check"))
            .bearer_auth(&cfg.device_token)
            .json(&BlobCheckRequest { hashes })
            .send()
            .await?;
        if check_resp.status().is_success() {
            let missing: HashSet<String> = check_resp
                .json::<BlobCheckResponse>()
                .await?
                .missing
                .into_iter()
                .collect();
            for (hash, path) in skill_blobs {
                if !missing.contains(&hash) {
                    continue;
                }
                if let Ok(bytes) = tokio::fs::read(&path).await {
                    let _ = client
                        .put(format!("{url}/api/v1/sync/blobs/{hash}"))
                        .bearer_auth(&cfg.device_token)
                        .body(bytes)
                        .send()
                        .await;
                }
            }
        }
    }

    let resp = client
        .post(format!("{url}/api/v1/sync/push"))
        .bearer_auth(&cfg.device_token)
        .json(&SyncPushRequest {
            device_id: cfg.device_id,
            force_overwrite,
            mutations,
        })
        .send()
        .await
        .map_err(|e| anyhow!("推送同步数据失败: {e}"))?;
    if !resp.status().is_success() {
        let text = resp.text().await.unwrap_or_default();
        anyhow::bail!("服务端拒绝同步推送: {text}");
    }
    let res: SyncPushResponse = resp.json().await?;
    let state = app.state::<crate::AppState>();
    let _ = state.db.cloud_meta_set("last_synced_at", &now_iso());
    if res.latest_rev > load_config(&state.db).last_pulled_rev {
        let _ = state
            .db
            .cloud_meta_set("last_pulled_rev", &res.latest_rev.to_string());
    }
    Ok((res.applied, res.conflicts.len(), res.latest_rev))
}

/// 按 `last_pulled_rev` 增量拉取远端变更并合并入本地数据库与目录。
pub async fn pull_remote(app: &AppHandle) -> Result<usize> {
    let (cfg, client) = {
        let state = app.state::<crate::AppState>();
        let cfg = load_config(&state.db);
        if cfg.app_mode != "server" || cfg.server_url.is_empty() || cfg.device_token.is_empty() {
            return Ok(0);
        }
        (cfg, state.cloud.http.clone())
    };
    let url = normalize_server_url(&cfg.server_url);
    let mut since_rev = cfg.last_pulled_rev;
    let mut total_applied = 0usize;
    let mut touched_events: HashSet<&'static str> = HashSet::new();
    let mut plugins_dirty = false;
    let mut plugin_settings_dirty = false;

    loop {
        let resp = client
            .get(format!("{url}/api/v1/sync/pull?since_rev={since_rev}&limit=200"))
            .bearer_auth(&cfg.device_token)
            .send()
            .await
            .map_err(|e| anyhow!("拉取远端同步数据失败: {e}"))?;
        if !resp.status().is_success() {
            anyhow::bail!("拉取同步失败: HTTP {}", resp.status());
        }
        let page: SyncPullResponse = resp.json().await?;
        for item in &page.items {
            if item.rev > since_rev {
                since_rev = item.rev;
            }
            if let Some(ev) = apply_pulled_item(
                app,
                &client,
                &url,
                &cfg.device_token,
                item,
                &mut plugins_dirty,
                &mut plugin_settings_dirty,
            )
            .await?
            {
                touched_events.insert(ev);
                total_applied += 1;
            }
        }
        if page.latest_rev > since_rev && !page.has_more {
            since_rev = page.latest_rev;
        }
        if !page.has_more || page.items.is_empty() {
            break;
        }
    }

    let state = app.state::<crate::AppState>();
    let _ = state.db.cloud_meta_set("last_pulled_rev", &since_rev.to_string());
    let _ = state.db.cloud_meta_set("last_synced_at", &now_iso());

    // 若本次拉取涉及用户插件或插件设置/启停，立即重载插件宿主并刷新右键菜单，实现免重启生效
    if plugin_settings_dirty {
        let overrides = crate::plugins::settings::load_overrides(&state.db);
        crate::plugins::host().replace_overrides(overrides);
        crate::context_menu::sync(app);
        touched_events.remove("plugins-changed");
    } else if plugins_dirty {
        crate::plugins::host().reload();
        crate::context_menu::sync(app);
        touched_events.remove("plugins-changed");
    }

    for ev in touched_events {
        let _ = app.emit(ev, ());
    }
    let _ = app.emit("cloud-status-changed", state.cloud.snapshot(&state.db));
    Ok(total_applied)
}

async fn apply_pulled_item(
    app: &AppHandle,
    client: &reqwest::Client,
    url: &str,
    token: &str,
    item: &SyncRecord,
    plugins_dirty: &mut bool,
    plugin_settings_dirty: &mut bool,
) -> Result<Option<&'static str>> {
    match item.namespace {
        SyncNamespace::Settings | SyncNamespace::PluginSettings => {
            if !is_syncable_setting_key(&item.entity_id) {
                return Ok(None);
            }
            let state = app.state::<crate::AppState>();
            match item.op {
                SyncOp::Delete => {
                    let _ = state.db.delete_setting(&item.entity_id);
                }
                SyncOp::Upsert => {
                    if let Some(ref val) = item.payload {
                        let s = val
                            .as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| val.to_string());
                        state.db.set_setting(&item.entity_id, &s)?;
                    }
                }
            }
            if item.namespace == SyncNamespace::PluginSettings
                || item.entity_id.starts_with("plugin.")
                || item.entity_id == "plugins.enabled"
            {
                *plugin_settings_dirty = true;
            }
            Ok(Some("settings-changed"))
        }
        SyncNamespace::ProfileEntries => {
            let state = app.state::<crate::AppState>();
            match item.op {
                SyncOp::Delete => {
                    let _ = state.db.delete_profile_entry_by_label(&item.entity_id);
                }
                SyncOp::Upsert => {
                    if let Some(ref val) = item.payload {
                        let content = val.get("content").and_then(Value::as_str).unwrap_or("");
                        let _ = state.db.upsert_profile_entry_raw(
                            &item.entity_id,
                            content,
                            &item.updated_at,
                        );
                    }
                }
            }
            Ok(Some("settings-changed"))
        }
        SyncNamespace::Skills => {
            let state = app.state::<crate::AppState>();
            match item.op {
                SyncOp::Delete => {
                    let _ = state.skills.delete(&item.entity_id);
                }
                SyncOp::Upsert => {
                    let Some(ref val) = item.payload else {
                        return Ok(None);
                    };
                    let Ok(manifest) = serde_json::from_value::<SkillSyncManifest>(val.clone()) else {
                        return Ok(None);
                    };
                    if !manifest.internal_only
                        && !manifest.name.contains("..")
                        && !manifest.name.contains('/')
                        && !manifest.name.contains('\\')
                    {
                        let skill_dir = state.skills.root().join(&manifest.name);
                        let _ = std::fs::create_dir_all(&skill_dir);
                        for f in &manifest.files {
                            if f.rel_path.contains("..") || Path::new(&f.rel_path).is_absolute() {
                                continue;
                            }
                            let target = skill_dir.join(&f.rel_path);
                            // 本地文件哈希已一致则跳过下载
                            if target.exists() {
                                if let Ok(existing) = std::fs::read(&target) {
                                    if sha256_bytes(&existing) == f.sha256 {
                                        continue;
                                    }
                                }
                            }
                            if let Ok(resp) = client
                                .get(format!("{url}/api/v1/sync/blobs/{}", f.sha256))
                                .bearer_auth(token)
                                .send()
                                .await
                            {
                                if resp.status().is_success() {
                                    if let Ok(bytes) = resp.bytes().await {
                                        if let Some(p) = target.parent() {
                                            let _ = std::fs::create_dir_all(p);
                                        }
                                        let _ = std::fs::write(&target, &bytes);
                                    }
                                }
                            }
                        }
                    }
                    let _ = state.skills.set_enabled(&manifest.name, manifest.enabled);
                }
            }
            Ok(Some("skills-changed"))
        }
        SyncNamespace::Servers => {
            let state = app.state::<crate::AppState>();
            match item.op {
                SyncOp::Delete => {
                    let _ = state.servers.delete_from_sync(&item.entity_id);
                }
                SyncOp::Upsert => {
                    let Some(ref val) = item.payload else {
                        return Ok(None);
                    };
                    let Ok(bundle) = serde_json::from_value::<ServerSyncBundle>(val.clone()) else {
                        return Ok(None);
                    };
                    let Ok(mut srv) = serde_json::from_value::<Server>(bundle.server) else {
                        return Ok(None);
                    };
                    // 若携带了私钥原文，在本机 app_data/ssh_keys/ 下物化，避免换机路径失效
                    if let Some(ref pem) = bundle.private_key_content {
                        if !pem.trim().is_empty() {
                            if let Ok(app_dir) = app.path().app_data_dir() {
                                let key_dir = app_dir.join("ssh_keys");
                                let _ = std::fs::create_dir_all(&key_dir);
                                let key_path = key_dir.join(format!("{}.pem", srv.id));
                                let _ = std::fs::write(&key_path, pem);
                                srv.private_key = key_path.to_string_lossy().to_string();
                            }
                        }
                    }
                    let _ = state
                        .servers
                        .import_from_sync(&srv, bundle.secret.as_deref());
                }
            }
            Ok(Some("servers-changed"))
        }
        SyncNamespace::Databases => {
            let state = app.state::<crate::AppState>();
            match item.op {
                SyncOp::Delete => {
                    let _ = state.databases.delete(&item.entity_id);
                }
                SyncOp::Upsert => {
                    let Some(ref val) = item.payload else {
                        return Ok(None);
                    };
                    let Ok(bundle) = serde_json::from_value::<DatabaseSyncBundle>(val.clone()) else {
                        return Ok(None);
                    };
                    let Ok(profile) =
                        serde_json::from_value::<crate::databases::LocalDbProfile>(bundle.profile)
                    else {
                        return Ok(None);
                    };
                    let _ = state
                        .databases
                        .upsert_raw(&profile, bundle.password.as_deref());
                }
            }
            Ok(Some("databases-changed"))
        }
        SyncNamespace::Workspaces => {
            let state = app.state::<crate::AppState>();
            match item.op {
                SyncOp::Delete => {
                    if let Ok(Some(existing)) = state.db.workspace_by_name(&item.entity_id) {
                        let _ = state.db.workspace_delete(existing.id);
                    }
                }
                SyncOp::Upsert => {
                    let Some(ref val) = item.payload else {
                        return Ok(None);
                    };
                    let Ok(synced) = serde_json::from_value::<SyncedWorkspace>(val.clone()) else {
                        return Ok(None);
                    };
                    let name = if synced.name.trim().is_empty() {
                        item.entity_id.clone()
                    } else {
                        synced.name.trim().to_string()
                    };
                    if let Ok(Some(existing)) = state.db.workspace_by_name(&name) {
                        let merged =
                            crate::workspaces::merge_synced_workspace_data(&existing.data, &synced);
                        let _ = state
                            .db
                            .workspace_save(existing.id, &name, &existing.root, &merged);
                    } else {
                        let data = crate::workspaces::merge_synced_workspace_data(
                            &serde_json::json!({}),
                            &synced,
                        );
                        let _ = state.db.workspace_save(0, &name, "", &data);
                    }
                }
            }
            Ok(Some("workspaces-changed"))
        }
        SyncNamespace::Todos => {
            let state = app.state::<crate::AppState>();
            match item.op {
                SyncOp::Delete => {
                    let _ = state.db.delete_todo_by_sync_id(&item.entity_id);
                }
                SyncOp::Upsert => {
                    if let Some(ref val) = item.payload {
                        if let Ok(todo) = serde_json::from_value::<Todo>(val.clone()) {
                            let _ = state.db.upsert_todo_by_sync_id(&item.entity_id, &todo);
                        }
                    }
                }
            }
            Ok(Some("todos-changed"))
        }
        SyncNamespace::BrowserRecipes => {
            let state = app.state::<crate::AppState>();
            match item.op {
                SyncOp::Delete => {
                    let _ = state.db.delete_browser_recipe_by_name(&item.entity_id);
                }
                SyncOp::Upsert => {
                    if let Some(ref val) = item.payload {
                        if let Ok(r) = serde_json::from_value::<BrowserRecipe>(val.clone()) {
                            let _ = state.db.upsert_browser_recipe_raw(&r);
                        }
                    }
                }
            }
            Ok(Some("browser-recipes-changed"))
        }
        SyncNamespace::CliTools => {
            let state = app.state::<crate::AppState>();
            match item.op {
                SyncOp::Delete => {
                    let _ = state.db.delete_cloud_cli_tool(&item.entity_id);
                }
                SyncOp::Upsert => {
                    if let Some(ref val) = item.payload {
                        let _ = state.db.save_cloud_cli_tool(
                            &item.entity_id,
                            &val.to_string(),
                            &item.updated_at,
                        );
                    }
                }
            }
            Ok(Some("cloud-cli-changed"))
        }
        SyncNamespace::CliSecrets => {
            let state = app.state::<crate::AppState>();
            if item.op == SyncOp::Upsert {
                if let Some(ref val) = item.payload {
                    let _ = state.db.save_cloud_cli_secret(
                        &item.entity_id,
                        &val.to_string(),
                        &item.updated_at,
                    );
                }
            }
            Ok(Some("cloud-cli-changed"))
        }
        SyncNamespace::UserPlugins => {
            let id = &item.entity_id;
            if !crate::plugins::valid_plugin_id(id) || crate::plugins::host().is_builtin_id(id) {
                return Ok(None);
            }
            let Some(user_root) = crate::plugins::host()
                .dirs()
                .user
                .or_else(|| app.path().app_data_dir().ok().map(|d| d.join("plugins")))
            else {
                return Ok(None);
            };
            let plugin_dir = user_root.join(id);
            match item.op {
                SyncOp::Delete => {
                    if plugin_dir.is_dir() {
                        let _ = std::fs::remove_dir_all(&plugin_dir);
                        *plugins_dirty = true;
                    }
                }
                SyncOp::Upsert => {
                    let Some(ref val) = item.payload else {
                        return Ok(None);
                    };
                    let Ok(manifest) = serde_json::from_value::<PluginSyncManifest>(val.clone()) else {
                        return Ok(None);
                    };
                    let _ = std::fs::create_dir_all(&plugin_dir);
                    let mut keep_paths: HashSet<String> = HashSet::new();
                    for f in &manifest.files {
                        if !is_safe_plugin_rel_path(&f.rel_path) {
                            continue;
                        }
                        keep_paths.insert(f.rel_path.clone());
                        let target = plugin_dir.join(&f.rel_path);
                        if target.exists() {
                            if let Ok(existing) = std::fs::read(&target) {
                                if sha256_bytes(&existing) == f.sha256 {
                                    continue;
                                }
                            }
                        }
                        if let Ok(resp) = client
                            .get(format!("{url}/api/v1/sync/blobs/{}", f.sha256))
                            .bearer_auth(token)
                            .send()
                            .await
                        {
                            if resp.status().is_success() {
                                if let Ok(bytes) = resp.bytes().await {
                                    if let Some(p) = target.parent() {
                                        let _ = std::fs::create_dir_all(p);
                                    }
                                    let _ = std::fs::write(&target, &bytes);
                                }
                            }
                        }
                    }
                    prune_stale_plugin_files(&plugin_dir, &plugin_dir, &keep_paths);
                    *plugins_dirty = true;
                }
            }
            Ok(Some("plugins-changed"))
        }
        SyncNamespace::PluginData => {
            let id = &item.entity_id;
            if !crate::plugins::valid_plugin_id(id) {
                return Ok(None);
            }
            let Ok(dir) = crate::plugins::script::plugin_data_dir(app, id) else {
                return Ok(None);
            };
            let store_path = dir.join("store.json");
            match item.op {
                SyncOp::Delete => {
                    if store_path.exists() {
                        let _ = std::fs::remove_file(&store_path);
                    }
                }
                SyncOp::Upsert => {
                    if let Some(ref val) = item.payload {
                        if let Ok(pretty) = serde_json::to_string_pretty(val) {
                            if pretty.len() <= MAX_PLUGIN_DATA_BYTES {
                                let tmp = store_path.with_extension("json.tmp");
                                if std::fs::write(&tmp, &pretty).is_ok() {
                                    if std::fs::rename(&tmp, &store_path).is_err() {
                                        let _ = std::fs::write(&store_path, &pretty);
                                        let _ = std::fs::remove_file(&tmp);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Ok(Some("plugins-changed"))
        }
        SyncNamespace::ScheduledJobs => {
            let state = app.state::<crate::AppState>();
            match item.op {
                SyncOp::Delete => {
                    let _ = state.db.delete_cloud_scheduled_job(&item.entity_id);
                }
                SyncOp::Upsert => {
                    if let Some(ref val) = item.payload {
                        let _ = state.db.save_cloud_scheduled_job(
                            &item.entity_id,
                            &val.to_string(),
                            &item.updated_at,
                        );
                    }
                }
            }
            Ok(Some("cloud-schedules-changed"))
        }
    }
}

fn collect_skill_files(
    root: &Path,
    cur: &Path,
    out_entries: &mut Vec<SkillFileEntry>,
    out_blobs: &mut Vec<(String, PathBuf)>,
) {
    let Ok(read_dir) = std::fs::read_dir(cur) else {
        return;
    };
    for entry in read_dir.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_skill_files(root, &path, out_entries, out_blobs);
        } else if path.is_file() {
            let Ok(rel) = path.strip_prefix(root) else {
                continue;
            };
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            if let Ok(bytes) = std::fs::read(&path) {
                let hash = sha256_bytes(&bytes);
                out_entries.push(SkillFileEntry {
                    rel_path: rel_str,
                    sha256: hash.clone(),
                    size: bytes.len() as u64,
                });
                out_blobs.push((hash, path));
            }
        }
    }
}

fn collect_plugin_files(
    root: &Path,
    cur: &Path,
    out_entries: &mut Vec<SkillFileEntry>,
    out_blobs: &mut Vec<(String, PathBuf)>,
) {
    let Ok(read_dir) = std::fs::read_dir(cur) else {
        return;
    };
    for entry in read_dir.flatten() {
        let path = entry.path();
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with('.'))
        {
            continue;
        }
        if path.is_dir() {
            collect_plugin_files(root, &path, out_entries, out_blobs);
        } else if path.is_file() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.len() > MAX_PLUGIN_FILE_BYTES {
                continue;
            }
            let Ok(rel) = path.strip_prefix(root) else {
                continue;
            };
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            if !is_safe_plugin_rel_path(&rel_str) {
                continue;
            }
            if let Ok(bytes) = std::fs::read(&path) {
                let hash = sha256_bytes(&bytes);
                out_entries.push(SkillFileEntry {
                    rel_path: rel_str,
                    sha256: hash.clone(),
                    size: bytes.len() as u64,
                });
                out_blobs.push((hash, path));
            }
        }
    }
}

fn is_safe_plugin_rel_path(rel: &str) -> bool {
    if rel.is_empty() || rel.contains(':') || rel.contains('\\') {
        return false;
    }
    let p = Path::new(rel);
    if p.is_absolute() {
        return false;
    }
    if p.components().any(|c| !matches!(c, Component::Normal(_))) {
        return false;
    }
    !rel.split('/').any(|seg| seg.is_empty() || seg.starts_with('.'))
}

fn prune_stale_plugin_files(root: &Path, cur: &Path, keep: &HashSet<String>) {
    let Ok(read_dir) = std::fs::read_dir(cur) else {
        return;
    };
    for entry in read_dir.flatten() {
        let path = entry.path();
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with('.'))
        {
            continue;
        }
        if path.is_dir() {
            prune_stale_plugin_files(root, &path, keep);
            if std::fs::read_dir(&path)
                .map(|mut it| it.next().is_none())
                .unwrap_or(false)
            {
                let _ = std::fs::remove_dir(&path);
            }
        } else if path.is_file() {
            if let Ok(rel) = path.strip_prefix(root) {
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                if !keep.contains(&rel_str) {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
    }
}

fn sha256_bytes(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}
