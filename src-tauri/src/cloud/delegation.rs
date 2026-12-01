//! 本地会话按需上下文打包 + 服务端任务委托（支持增量续传与检查点回复）。

use crate::cloud::{load_config, normalize_server_url};
use anyhow::{anyhow, Result};
use shiguang_protocol::*;
use tauri::{AppHandle, Emitter, Manager};

const SNAPSHOT_CHAR_BUDGET: usize = 24_000;

/// 从指定本地 `session_id` 按需构造上下文快照（本地聊天不全局同步，仅委托时按预算打包）。
pub fn build_session_context_snapshot(
    app: &AppHandle,
    session_id: i64,
    since_msg_id: Option<i64>,
    attachments: Vec<ContextAttachment>,
) -> Result<SessionContextSnapshot> {
    let state = app.state::<crate::AppState>();
    let cfg = load_config(&state.db);
    let sessions = state.db.list_sessions().unwrap_or_default();
    let session_title = sessions
        .iter()
        .find(|s| s.id == session_id)
        .map(|s| s.title.clone())
        .unwrap_or_else(|| format!("会话 #{session_id}"));

    let stored_compact = state.db.get_session_compact(session_id).ok().flatten();
    let mut history = state.db.load_chat(session_id, 80)?;
    if let Some((cover_until, _)) = &stored_compact {
        history.retain(|m| m.id > *cover_until);
    }
    if let Some(after) = since_msg_id {
        history.retain(|m| m.id > after);
    }

    let req_ids: Vec<i64> = history
        .iter()
        .filter(|m| m.role == "user")
        .map(|m| m.id)
        .collect();
    let tool_calls = state
        .db
        .load_tool_calls_for_messages(session_id, &req_ids)
        .unwrap_or_default();

    let mut used_chars = 0usize;
    let mut recent = Vec::new();
    let mut last_msg_id = since_msg_id.unwrap_or(0);
    // 从最新往前按字符预算截取，保证最近上下文完整
    for m in history.iter().rev() {
        if m.id > last_msg_id {
            last_msg_id = m.id;
        }
        let clipped: String = m.content.chars().take(3000).collect();
        if used_chars + clipped.len() > SNAPSHOT_CHAR_BUDGET && !recent.is_empty() {
            break;
        }
        used_chars += clipped.len();
        let tool_summary = if m.role == "user" {
            let names: Vec<String> = tool_calls
                .iter()
                .filter(|c| c.request_message_id == m.id)
                .map(|c| format!("{}({})", c.tool_name, c.status))
                .collect();
            if names.is_empty() {
                None
            } else {
                Some(names.join(", "))
            }
        } else {
            None
        };
        recent.push(ContextMessage {
            msg_id: m.id,
            role: m.role.clone(),
            content: clipped,
            tool_summary,
            created_at: m.created_at.clone(),
        });
    }
    recent.reverse();

    let active_skills: Vec<String> = state
        .skills
        .list()
        .into_iter()
        .filter(|s| s.enabled && s.scope == "external")
        .map(|s| s.name)
        .collect();

    // 关联工作区只传名称与非路径经验摘要，不传本机 Windows 盘符路径
    let workspace_hint = state
        .db
        .session_workspace(session_id)
        .ok()
        .flatten()
        .and_then(|wid| {
            state
                .db
                .workspace_list()
                .ok()?
                .into_iter()
                .find(|w| w.id == wid)
        })
        .map(|ws| WorkspaceHint {
            name: ws.name,
            summary: ws.data.to_string().chars().take(1500).collect(),
        });

    Ok(SessionContextSnapshot {
        origin_device_id: cfg.device_id,
        origin_session_id: session_id,
        session_title,
        compacted_summary: stored_compact.map(|(_, s)| s),
        recent_messages: recent,
        active_skills,
        workspace_hint,
        attachments,
        last_msg_id,
    })
}

pub async fn delegate_to_server(
    app: &AppHandle,
    session_id: i64,
    title: &str,
    goal: &str,
    policy: Option<ServerExecutionPolicy>,
    model_override: Option<String>,
) -> Result<ServerTaskSummary> {
    let (cfg, client) = {
        let state = app.state::<crate::AppState>();
        let cfg = load_config(&state.db);
        if cfg.app_mode != "server" || cfg.server_url.is_empty() || cfg.device_token.is_empty() {
            anyhow::bail!("当前未处于服务端模式，请先在「云端模式」页连接或部署拾光服务端");
        }
        (cfg, state.cloud.http.clone())
    };
    let snapshot = if session_id > 0 {
        Some(build_session_context_snapshot(app, session_id, None, Vec::new())?)
    } else {
        None
    };
    let req = CreateServerTaskRequest {
        title: if title.trim().is_empty() {
            goal.chars().take(24).collect()
        } else {
            title.trim().to_string()
        },
        goal: goal.to_string(),
        context_snapshot: snapshot,
        execution_policy: policy.unwrap_or_default(),
        model_override,
    };
    let url = normalize_server_url(&cfg.server_url);
    let resp = client
        .post(format!("{url}/api/v1/tasks"))
        .bearer_auth(&cfg.device_token)
        .json(&req)
        .send()
        .await
        .map_err(|e| anyhow!("提交服务端委托任务失败: {e}"))?;
    if !resp.status().is_success() {
        let text = resp.text().await.unwrap_or_default();
        anyhow::bail!("服务端拒绝委托任务: {text}");
    }
    let summary: ServerTaskSummary = resp.json().await?;
    let _ = app.emit("cloud-task-updated", &summary);
    Ok(summary)
}

pub async fn list_server_tasks(app: &AppHandle) -> Result<Vec<ServerTaskSummary>> {
    let (cfg, client) = require_server_client(app)?;
    let url = normalize_server_url(&cfg.server_url);
    let resp = client
        .get(format!("{url}/api/v1/tasks"))
        .bearer_auth(&cfg.device_token)
        .send()
        .await?;
    if !resp.status().is_success() {
        anyhow::bail!("查询服务端任务失败: HTTP {}", resp.status());
    }
    Ok(resp.json().await?)
}

pub async fn get_server_task(app: &AppHandle, task_id: &str) -> Result<ServerTaskDetail> {
    let (cfg, client) = require_server_client(app)?;
    let url = normalize_server_url(&cfg.server_url);
    let resp = client
        .get(format!("{url}/api/v1/tasks/{task_id}"))
        .bearer_auth(&cfg.device_token)
        .send()
        .await?;
    if !resp.status().is_success() {
        anyhow::bail!("获取服务端任务详情失败: HTTP {}", resp.status());
    }
    Ok(resp.json().await?)
}

/// 回复等待中的服务端任务；若提供 `session_id`，自动计算原会话自上次同步后的增量消息（delta）一并附带。
pub async fn reply_server_task(
    app: &AppHandle,
    task_id: &str,
    message: &str,
    session_id: Option<i64>,
    approve_checkpoint: Option<bool>,
) -> Result<()> {
    let (cfg, client) = require_server_client(app)?;
    let delta_messages = if let Some(sid) = session_id.filter(|&s| s > 0) {
        let last_id = get_server_task(app, task_id)
            .await
            .ok()
            .map(|d| d.task.last_msg_id)
            .unwrap_or(0);
        build_session_context_snapshot(app, sid, Some(last_id), Vec::new())
            .map(|s| s.recent_messages)
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let url = normalize_server_url(&cfg.server_url);
    let resp = client
        .post(format!("{url}/api/v1/tasks/{task_id}/reply"))
        .bearer_auth(&cfg.device_token)
        .json(&ReplyServerTaskRequest {
            message: message.to_string(),
            delta_messages,
            approve_checkpoint,
        })
        .send()
        .await?;
    if !resp.status().is_success() {
        let text = resp.text().await.unwrap_or_default();
        anyhow::bail!("回复服务端任务失败: {text}");
    }
    Ok(())
}

pub async fn cancel_server_task(app: &AppHandle, task_id: &str) -> Result<bool> {
    let (cfg, client) = require_server_client(app)?;
    let url = normalize_server_url(&cfg.server_url);
    let resp = client
        .post(format!("{url}/api/v1/tasks/{task_id}/cancel"))
        .bearer_auth(&cfg.device_token)
        .send()
        .await?;
    let val: serde_json::Value = resp.json().await.unwrap_or_default();
    Ok(val
        .get("cancelled")
        .and_then(|v| v.as_bool())
        .unwrap_or(false))
}

fn require_server_client(app: &AppHandle) -> Result<(crate::cloud::CloudModeConfig, reqwest::Client)> {
    let state = app.state::<crate::AppState>();
    let cfg = load_config(&state.db);
    if cfg.app_mode != "server" || cfg.server_url.is_empty() || cfg.device_token.is_empty() {
        anyhow::bail!("当前未连接拾光服务端");
    }
    Ok((cfg, state.cloud.http.clone()))
}
