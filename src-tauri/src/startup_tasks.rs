//! 开机自动后台执行任务（本机设备维度）：
//! - 随拾光启动后在后台静默运行，支持三类执行器：
//!   1. `skill_program`：直接运行外部 Skill 的可执行脚本（零 Token、无黑窗、最快最稳）
//!   2. `command`：直接运行本机 PowerShell / CMD 命令（零 Token、无黑窗）
//!   3. `ai_prompt`：在独立后台会话「开机自动任务」中调用拾光 AI 执行自然语言指令，不打扰主聊天窗
//! - 支持「每次开机仅执行一次」（按系统启动时间去重，手动重启拾光不重复跑）或「每次启动拾光都执行」
//! - 支持启动延迟（等待网卡/代理就绪）与失败自动重试
//! - 用户可在「设置」中随时新增、编辑、开启/关闭、手动立即执行、查看日志或删除。

use crate::db::now_str;
use crate::skills::SkillStore;
use crate::tasks::CommandSpec;
use crate::AppState;
use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, Manager};
use tokio::time::{sleep, Duration};
use tokio_util::sync::CancellationToken;

const BOOT_DEDUP_TOLERANCE_SECS: i64 = 180;
const RETRY_BACKOFF_SECS: u64 = 20;
const STARTUP_AI_SESSION_TITLE: &str = "开机自动任务";

#[derive(Default)]
pub struct StartupTaskHub {
    running: Mutex<HashSet<String>>,
    ai_lock: Arc<tokio::sync::Mutex<()>>,
}

impl StartupTaskHub {
    pub fn try_mark_running(&self, id: &str) -> bool {
        let mut guard = self.running.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(id.to_string())
    }

    pub fn unmark_running(&self, id: &str) {
        let mut guard = self.running.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(id);
    }

    pub fn is_running(&self, id: &str) -> bool {
        let guard = self.running.lock().unwrap_or_else(|e| e.into_inner());
        guard.contains(id)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StartupTask {
    #[serde(default)]
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// skill_program / command / ai_prompt
    #[serde(default = "default_kind")]
    pub kind: String,
    // ---- skill_program ----
    #[serde(default)]
    pub skill_name: String,
    #[serde(default)]
    pub skill_entry: String,
    /// powershell / python / node / direct
    #[serde(default = "default_runtime")]
    pub skill_runtime: String,
    #[serde(default)]
    pub skill_args: Vec<String>,
    // ---- command ----
    #[serde(default)]
    pub command: String,
    /// powershell / cmd
    #[serde(default = "default_shell")]
    pub shell: String,
    #[serde(default)]
    pub workdir: String,
    // ---- ai_prompt ----
    #[serde(default)]
    pub prompt: String,
    // ---- scheduling & resilience ----
    /// on_boot（每次开机仅自动执行一次） / every_launch（每次启动拾光都执行）
    #[serde(default = "default_trigger_mode")]
    pub trigger_mode: String,
    #[serde(default = "default_delay_secs")]
    pub delay_secs: u64,
    #[serde(default = "default_retry_count")]
    pub retry_count: u32,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    /// always（成功和失败都通知） / on_error（仅失败通知） / silent（静默）
    #[serde(default = "default_notify_mode")]
    pub notify_mode: String,
    // ---- runtime state ----
    #[serde(default)]
    pub last_status: String,
    #[serde(default)]
    pub last_run_at: Option<String>,
    #[serde(default)]
    pub last_boot_time: Option<i64>,
    #[serde(default)]
    pub last_summary: String,
    #[serde(default)]
    pub last_output: String,
    #[serde(default)]
    pub run_count: i64,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillProgramOption {
    pub skill_name: String,
    pub skill_description: String,
    pub entry: String,
    pub runtime: String,
}

fn default_true() -> bool {
    true
}
fn default_kind() -> String {
    "skill_program".into()
}
fn default_runtime() -> String {
    "powershell".into()
}
fn default_shell() -> String {
    "powershell".into()
}
fn default_trigger_mode() -> String {
    "on_boot".into()
}
fn default_delay_secs() -> u64 {
    20
}
fn default_retry_count() -> u32 {
    2
}
fn default_timeout_secs() -> u64 {
    90
}
fn default_notify_mode() -> String {
    "always".into()
}

pub fn current_boot_time() -> i64 {
    sysinfo::System::boot_time() as i64
}

pub fn is_same_boot(last_boot_time: Option<i64>, current_boot: i64) -> bool {
    match last_boot_time {
        Some(prev) if prev > 0 && current_boot > 0 => {
            (prev - current_boot).abs() <= BOOT_DEDUP_TOLERANCE_SECS
        }
        _ => false,
    }
}

pub fn infer_runtime_from_path(entry: &str) -> Option<&'static str> {
    let ext = Path::new(entry)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "ps1" => Some("powershell"),
        "py" => Some("python"),
        "js" | "mjs" | "cjs" => Some("node"),
        "exe" | "cmd" | "bat" | "com" => Some("direct"),
        _ => None,
    }
}

/// 扫描用户外部 Skills 中的可执行脚本，供设置页下拉快速选择。
pub fn list_skill_programs(skills: &SkillStore) -> Vec<SkillProgramOption> {
    let mut out = Vec::new();
    for info in skills.list() {
        if info.scope != "external" {
            continue;
        }
        let Ok(resources) = skills.list_resources(&info.name) else {
            continue;
        };
        for item in resources {
            let Some(rel) = item.get("path").and_then(Value::as_str) else {
                continue;
            };
            let Some(runtime) = infer_runtime_from_path(rel) else {
                continue;
            };
            out.push(SkillProgramOption {
                skill_name: info.name.clone(),
                skill_description: info.description.clone(),
                entry: rel.to_string(),
                runtime: runtime.to_string(),
            });
        }
    }
    out.sort_by(|a, b| {
        a.skill_name
            .cmp(&b.skill_name)
            .then_with(|| a.entry.cmp(&b.entry))
    });
    out
}

pub fn list_tasks(app: &AppHandle) -> Result<Vec<StartupTask>> {
    let state = app.state::<AppState>();
    let rows = state.db.list_startup_tasks()?;
    let mut tasks: Vec<StartupTask> = rows
        .into_iter()
        .filter_map(|(_, raw, _)| serde_json::from_str::<StartupTask>(&raw).ok())
        .collect();
    for t in &mut tasks {
        if state.startup_tasks.is_running(&t.id) {
            t.last_status = "running".into();
        }
    }
    tasks.sort_by(|a, b| a.created_at.cmp(&b.created_at).then_with(|| a.name.cmp(&b.name)));
    Ok(tasks)
}

pub fn load_task(app: &AppHandle, id: &str) -> Result<Option<StartupTask>> {
    let state = app.state::<AppState>();
    let Some(raw) = state.db.get_startup_task(id)? else {
        return Ok(None);
    };
    Ok(serde_json::from_str::<StartupTask>(&raw).ok())
}

pub fn normalize_and_validate(mut task: StartupTask, existing: Option<&StartupTask>) -> Result<StartupTask> {
    task.name = task.name.trim().to_string();
    task.description = task.description.trim().to_string();
    if task.name.is_empty() {
        bail!("开机任务名称不能为空");
    }
    task.kind = match task.kind.trim() {
        "skill_program" | "command" | "ai_prompt" => task.kind.trim().to_string(),
        other => bail!("不支持的任务类型: {other}（应为 skill_program / command / ai_prompt）"),
    };
    match task.kind.as_str() {
        "skill_program" => {
            task.skill_name = task.skill_name.trim().to_string();
            task.skill_entry = task.skill_entry.trim().replace('\\', "/");
            if task.skill_name.is_empty() || task.skill_entry.is_empty() {
                bail!("技能脚本任务必须填写技能名与脚本路径");
            }
            let rt = task.skill_runtime.trim();
            task.skill_runtime = if matches!(rt, "powershell" | "python" | "node" | "direct") {
                rt.to_string()
            } else if let Some(inferred) = infer_runtime_from_path(&task.skill_entry) {
                inferred.to_string()
            } else {
                bail!("无法识别脚本运行环境，请指定 powershell / python / node / direct");
            };
        }
        "command" => {
            task.command = task.command.trim().to_string();
            task.workdir = task.workdir.trim().to_string();
            if task.command.is_empty() {
                bail!("命令任务不能为空");
            }
            task.shell = match task.shell.trim().to_ascii_lowercase().as_str() {
                "cmd" => "cmd".into(),
                _ => "powershell".into(),
            };
        }
        "ai_prompt" => {
            task.prompt = task.prompt.trim().to_string();
            if task.prompt.is_empty() {
                bail!("AI 指令内容不能为空");
            }
        }
        _ => {}
    }

    task.trigger_mode = match task.trigger_mode.trim() {
        "every_launch" => "every_launch".into(),
        _ => "on_boot".into(),
    };
    task.notify_mode = match task.notify_mode.trim() {
        "on_error" => "on_error".into(),
        "silent" => "silent".into(),
        _ => "always".into(),
    };
    task.delay_secs = task.delay_secs.min(600);
    task.retry_count = task.retry_count.min(5);
    task.timeout_secs = task.timeout_secs.clamp(10, 600);

    let now = now_str();
    if let Some(prev) = existing {
        task.id = prev.id.clone();
        task.created_at = if prev.created_at.is_empty() {
            now.clone()
        } else {
            prev.created_at.clone()
        };
        // 编辑配置时保留历史执行状态，避免把上次运行结果清空
        if task.last_status.is_empty() {
            task.last_status = prev.last_status.clone();
        }
        if task.last_run_at.is_none() {
            task.last_run_at = prev.last_run_at.clone();
        }
        if task.last_boot_time.is_none() {
            task.last_boot_time = prev.last_boot_time;
        }
        if task.last_summary.is_empty() {
            task.last_summary = prev.last_summary.clone();
        }
        if task.last_output.is_empty() {
            task.last_output = prev.last_output.clone();
        }
        if task.run_count == 0 {
            task.run_count = prev.run_count;
        }
    } else {
        if task.id.trim().is_empty() {
            task.id = format!("st_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        }
        if task.created_at.is_empty() {
            task.created_at = now.clone();
        }
    }
    task.updated_at = now;
    Ok(task)
}

pub fn save_task(app: &AppHandle, task: StartupTask) -> Result<StartupTask> {
    let existing = if !task.id.trim().is_empty() {
        load_task(app, task.id.trim())?
    } else {
        None
    };
    let normalized = normalize_and_validate(task, existing.as_ref())?;
    // 校验 skill_program 指向的脚本真实存在
    if normalized.kind == "skill_program" {
        let state = app.state::<AppState>();
        state
            .skills
            .executable_resource(&normalized.skill_name, &normalized.skill_entry)?;
    }
    persist_task(app, &normalized)?;
    Ok(normalized)
}

pub fn toggle_task(app: &AppHandle, id: &str, enabled: bool) -> Result<StartupTask> {
    let mut task = load_task(app, id)?.ok_or_else(|| anyhow!("开机任务不存在: {id}"))?;
    task.enabled = enabled;
    task.updated_at = now_str();
    persist_task(app, &task)?;
    Ok(task)
}

pub fn delete_task(app: &AppHandle, id: &str) -> Result<bool> {
    let deleted = {
        let state = app.state::<AppState>();
        state.db.delete_startup_task(id)?
    };
    let _ = app.emit("startup-tasks-changed", ());
    Ok(deleted)
}

fn persist_task(app: &AppHandle, task: &StartupTask) -> Result<()> {
    let raw = serde_json::to_string(task)?;
    {
        let state = app.state::<AppState>();
        state.db.save_startup_task(&task.id, &raw, &task.updated_at)?;
    }
    let _ = app.emit("startup-tasks-changed", ());
    Ok(())
}

/// 拾光启动时调用：恢复上次异常中断状态，并异步调度所有已启用的开机任务。
pub fn spawn_on_startup(app: AppHandle) {
    let boot_time = current_boot_time();
    let tasks = match list_tasks(&app) {
        Ok(list) => list,
        Err(e) => {
            log::warn!("加载开机自动任务失败: {e}");
            return;
        }
    };

    for mut task in tasks {
        if task.last_status == "running" {
            task.last_status = "failed".into();
            if task.last_summary.is_empty() {
                task.last_summary = "上次应用退出时任务尚未结束".into();
            }
            let _ = persist_task(&app, &task);
        }
        if !task.enabled {
            continue;
        }
        if task.trigger_mode == "on_boot" && is_same_boot(task.last_boot_time, boot_time) {
            log::info!(
                "开机任务「{}」({}) 本次开机已成功执行过，跳过自动触发",
                task.name,
                task.id
            );
            continue;
        }

        let app_clone = app.clone();
        let task_id = task.id.clone();
        let delay = task.delay_secs;
        tauri::async_runtime::spawn(async move {
            if delay > 0 {
                sleep(Duration::from_secs(delay)).await;
            }
            // 延迟结束后重新读取：若期间被关闭/删除/手动执行成功，则不再重复执行
            let Ok(Some(fresh)) = load_task(&app_clone, &task_id) else {
                return;
            };
            if !fresh.enabled {
                return;
            }
            if fresh.trigger_mode == "on_boot" && is_same_boot(fresh.last_boot_time, boot_time) {
                return;
            }
            let _ = run_task_internal(&app_clone, &task_id, false, boot_time).await;
        });
    }
}

/// 手动立即触发一次（忽略延迟与开机去重），后台异步运行并立刻返回。
pub fn trigger_now_async(app: &AppHandle, id: &str) -> Result<String> {
    let task = load_task(app, id)?.ok_or_else(|| anyhow!("开机任务不存在: {id}"))?;
    let state = app.state::<AppState>();
    if state.startup_tasks.is_running(&task.id) {
        return Ok("already_running".into());
    }
    let app_clone = app.clone();
    let task_id = task.id.clone();
    let boot_time = current_boot_time();
    tauri::async_runtime::spawn(async move {
        let _ = run_task_internal(&app_clone, &task_id, true, boot_time).await;
    });
    Ok("started".into())
}

async fn run_task_internal(
    app: &AppHandle,
    task_id: &str,
    manual: bool,
    boot_time: i64,
) -> Result<()> {
    let Some(mut task) = load_task(app, task_id)? else {
        return Ok(());
    };
    {
        let state = app.state::<AppState>();
        if !state.startup_tasks.try_mark_running(task_id) {
            return Ok(());
        }
    }

    task.last_status = "running".into();
    task.last_run_at = Some(now_str());
    task.last_summary = if manual {
        "正在手动后台执行…".into()
    } else {
        "正在开机后台执行…".into()
    };
    let _ = persist_task(app, &task);

    // 手动触发不自动等待重试（立即反馈）；开机自动执行按 retry_count 重试以对抗刚开机无网/代理未就绪
    let max_attempts = if manual { 1 } else { 1 + task.retry_count };
    let mut final_ok = false;
    let mut final_summary = String::new();
    let mut final_output = String::new();

    for attempt in 1..=max_attempts {
        match execute_task_once(app, &task).await {
            Ok((ok, summary, output)) => {
                final_ok = ok;
                final_summary = summary;
                final_output = output;
                if ok {
                    break;
                }
            }
            Err(e) => {
                final_ok = false;
                final_summary = e.to_string();
                final_output = e.to_string();
            }
        }
        if attempt < max_attempts {
            log::warn!(
                "开机任务「{}」第 {attempt}/{max_attempts} 次执行失败（{}），{} 秒后重试",
                task.name,
                final_summary,
                RETRY_BACKOFF_SECS
            );
            if let Ok(Some(mut cur)) = load_task(app, task_id) {
                cur.last_status = "running".into();
                cur.last_summary = format!(
                    "第 {attempt} 次失败（{}），{}s 后重试…",
                    truncate_chars(&final_summary, 60),
                    RETRY_BACKOFF_SECS
                );
                let _ = persist_task(app, &cur);
            }
            sleep(Duration::from_secs(RETRY_BACKOFF_SECS)).await;
            // 重试前检查是否已被删除或禁用
            match load_task(app, task_id) {
                Ok(Some(fresh)) if manual || fresh.enabled => {
                    task = fresh;
                }
                _ => {
                    app.state::<AppState>().startup_tasks.unmark_running(task_id);
                    return Ok(());
                }
            }
        }
    }

    app.state::<AppState>().startup_tasks.unmark_running(task_id);

    // 写回最终结果（若期间被用户删除则跳过写回）
    if let Ok(Some(mut latest)) = load_task(app, task_id) {
        latest.last_status = if final_ok {
            "success".into()
        } else {
            "failed".into()
        };
        latest.last_run_at = Some(now_str());
        latest.last_summary = truncate_chars(&final_summary, 200);
        latest.last_output = truncate_chars(&final_output, 4000);
        latest.run_count += 1;
        if final_ok {
            latest.last_boot_time = Some(boot_time);
        }
        latest.updated_at = now_str();
        let _ = persist_task(app, &latest);

        match latest.notify_mode.as_str() {
            "always" => {
                if final_ok {
                    crate::notify_user(
                        app,
                        &format!("开机任务已完成 · {}", latest.name),
                        &latest.last_summary,
                    );
                } else {
                    crate::notify_user(
                        app,
                        &format!("开机任务失败 · {}", latest.name),
                        &latest.last_summary,
                    );
                }
            }
            "on_error" if !final_ok => {
                crate::notify_user(
                    app,
                    &format!("开机任务失败 · {}", latest.name),
                    &latest.last_summary,
                );
            }
            _ => {}
        }
    }

    Ok(())
}

async fn execute_task_once(app: &AppHandle, task: &StartupTask) -> Result<(bool, String, String)> {
    match task.kind.as_str() {
        "skill_program" => execute_skill_program(app, task).await,
        "command" => execute_command(app, task).await,
        "ai_prompt" => execute_ai_prompt(app, task).await,
        other => bail!("未知开机任务类型: {other}"),
    }
}

async fn execute_skill_program(
    app: &AppHandle,
    task: &StartupTask,
) -> Result<(bool, String, String)> {
    let (root, program) = {
        let state = app.state::<AppState>();
        state
            .skills
            .executable_resource(&task.skill_name, &task.skill_entry)?
    };
    let ext = program
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let program_text = program.to_string_lossy().to_string();
    let mut argv: Vec<String> = match task.skill_runtime.as_str() {
        "python" if ext == "py" => vec!["python".into(), program_text],
        "node" if ["js", "mjs", "cjs"].contains(&ext.as_str()) => vec!["node".into(), program_text],
        "powershell" if ext == "ps1" => vec![
            "powershell".into(),
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-ExecutionPolicy".into(),
            "Bypass".into(),
            "-File".into(),
            program_text,
        ],
        "direct" if ["exe", "cmd", "bat", "com"].contains(&ext.as_str()) => vec![program_text],
        _ => bail!(
            "脚本运行环境 {} 与文件扩展名 .{} 不匹配",
            task.skill_runtime,
            ext
        ),
    };
    argv.extend(task.skill_args.iter().cloned());

    let workdir = root.to_string_lossy().to_string();
    let label = format!("开机任务 · {}", task.name);
    let cancel = CancellationToken::new();
    let empty_env = HashMap::new();
    let (info, outcome) = {
        let state = app.state::<AppState>();
        state
            .tasks
            .run_sync(
                app,
                CommandSpec {
                    command: "",
                    argv: &argv,
                    stdin: None,
                    label: Some(&label),
                    workdir: Some(&workdir),
                    shell: None,
                    powershell_strict: false,
                    success_exit_codes: &[0],
                    script_args: &Value::Null,
                    environment: &empty_env,
                },
                task.timeout_secs,
                &cancel,
                0,
            )
            .await?
    };
    let tail = app
        .state::<AppState>()
        .tasks
        .head_tail(&info.id, 4000)
        .map(|(s, _)| s)
        .unwrap_or_default();
    Ok(inspect_command_result(&info.status, info.exit_code, outcome, &tail))
}

async fn execute_command(app: &AppHandle, task: &StartupTask) -> Result<(bool, String, String)> {
    let label = format!("开机任务 · {}", task.name);
    let cancel = CancellationToken::new();
    let empty_env = HashMap::new();
    let workdir_opt = if task.workdir.trim().is_empty() {
        None
    } else {
        Some(task.workdir.trim())
    };
    let (info, outcome) = {
        let state = app.state::<AppState>();
        state
            .tasks
            .run_sync(
                app,
                CommandSpec {
                    command: &task.command,
                    argv: &[],
                    stdin: None,
                    label: Some(&label),
                    workdir: workdir_opt,
                    shell: Some(&task.shell),
                    powershell_strict: false,
                    success_exit_codes: &[0],
                    script_args: &Value::Null,
                    environment: &empty_env,
                },
                task.timeout_secs,
                &cancel,
                0,
            )
            .await?
    };
    let tail = app
        .state::<AppState>()
        .tasks
        .head_tail(&info.id, 4000)
        .map(|(s, _)| s)
        .unwrap_or_default();
    Ok(inspect_command_result(&info.status, info.exit_code, outcome, &tail))
}

async fn execute_ai_prompt(app: &AppHandle, task: &StartupTask) -> Result<(bool, String, String)> {
    let lock = {
        let state = app.state::<AppState>();
        Arc::clone(&state.startup_tasks.ai_lock)
    };
    let _guard = lock.lock().await;

    let (sid, msg_id) = {
        let state = app.state::<AppState>();
        let sid = state
            .db
            .get_or_create_named_session(STARTUP_AI_SESSION_TITLE)?;
        // 清理该独立后台会话的旧消息，避免长期累计撑大上下文；不影响用户主聊天窗会话
        let _ = state.db.clear_chat(sid);
        let desc = if task.description.is_empty() {
            String::new()
        } else {
            format!("\n说明：{}", task.description)
        };
        let prompt_msg = format!(
            "【开机自动后台任务】{}{}\n\n请直接在后台完成以下任务并给出简明结果：\n{}",
            task.name, desc, task.prompt
        );
        let msg_id = state.db.save_chat(sid, "user", &prompt_msg)?;
        (sid, msg_id)
    };

    {
        let state = app.state::<AppState>();
        if !state.chat_queue.try_acquire(app, sid) {
            bail!("后台 AI 会话正忙，请稍后重试");
        }
    }

    let cancel = CancellationToken::new();
    let timeout = Duration::from_secs(task.timeout_secs.max(120));
    let run_res = tokio::time::timeout(
        timeout,
        crate::llm::agent::run_chat(app.clone(), sid, msg_id, cancel.clone()),
    )
    .await;

    {
        let state = app.state::<AppState>();
        state.chat_queue.release(app, sid);
    }

    let reply = app
        .state::<AppState>()
        .db
        .latest_assistant_message_after(sid, msg_id)
        .ok()
        .flatten()
        .unwrap_or_default();

    match run_res {
        Err(_) => {
            cancel.cancel();
            Ok((false, format!("执行超时（>{}s）", timeout.as_secs()), reply))
        }
        Ok(Err(e)) => Ok((false, e.to_string(), if reply.is_empty() { e.to_string() } else { reply })),
        Ok(Ok(())) => {
            let trimmed = reply.trim();
            if trimmed.is_empty() {
                Ok((true, "已完成（无额外回复）".into(), String::new()))
            } else {
                let first_line = trimmed
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .unwrap_or("已完成");
                Ok((true, truncate_chars(first_line, 160), trimmed.to_string()))
            }
        }
    }
}

/// 综合退出码与结构化 JSON 输出判断成败并提炼可读摘要。
pub fn inspect_command_result(
    status: &str,
    exit_code: Option<i32>,
    outcome: &str,
    output: &str,
) -> (bool, String, String) {
    let trimmed = output.trim();
    if outcome == "timeout" || status == "timeout" {
        return (false, "命令执行超时".into(), trimmed.to_string());
    }
    let proc_ok = status == "done";

    if let Some(json_val) = parse_json_payload(trimmed) {
        if let Some((json_ok, summary)) = summarize_json_output(&json_val) {
            return (proc_ok && json_ok, summary, trimmed.to_string());
        }
    }

    if !proc_ok {
        let err_line = last_meaningful_line(trimmed).unwrap_or_else(|| {
            format!(
                "退出码 {}",
                exit_code.map(|c| c.to_string()).unwrap_or_else(|| "未知".into())
            )
        });
        return (false, truncate_chars(&err_line, 160), trimmed.to_string());
    }

    let summary = last_meaningful_line(trimmed).unwrap_or_else(|| "执行成功".into());
    (true, truncate_chars(&summary, 160), trimmed.to_string())
}

fn parse_json_payload(text: &str) -> Option<Value> {
    if text.is_empty() {
        return None;
    }
    if let Ok(v) = serde_json::from_str::<Value>(text) {
        return Some(v);
    }
    // 兼容前置日志 + 尾部 JSON 块
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    if end > start {
        serde_json::from_str::<Value>(&text[start..=end]).ok()
    } else {
        None
    }
}

fn summarize_json_output(v: &Value) -> Option<(bool, String)> {
    let obj = v.as_object()?;
    let mut ok = obj.get("ok").and_then(Value::as_bool).unwrap_or(true);
    if let Some(err) = obj.get("error").and_then(Value::as_str) {
        if !err.trim().is_empty() {
            return Some((false, truncate_chars(err.trim(), 160)));
        }
    }
    if let Some(targets) = obj.get("targets").and_then(Value::as_array) {
        let mut parts = Vec::new();
        let mut errs = Vec::new();
        for t in targets {
            let name = t.get("name").and_then(Value::as_str).unwrap_or("target");
            let t_ok = t.get("ok").and_then(Value::as_bool).unwrap_or(true);
            let action = t.get("action").and_then(Value::as_str).unwrap_or("");
            if !t_ok || action == "error" {
                ok = false;
                let msg = t.get("error").and_then(Value::as_str).unwrap_or("失败");
                errs.push(format!("{name}: {msg}"));
            } else {
                let cn = match action {
                    "no-change" => "已是最新",
                    "updated" => "已更新",
                    "dry-run" => "演练",
                    "" => "成功",
                    other => other,
                };
                parts.push(format!("{name}({cn})"));
            }
        }
        let ip_prefix = obj
            .get("ip")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|ip| format!("IP {ip} · "))
            .unwrap_or_default();
        if !ok {
            return Some((false, format!("{ip_prefix}部分失败: {}", errs.join("; "))));
        }
        if !parts.is_empty() {
            return Some((true, format!("{ip_prefix}{}", parts.join("、"))));
        }
    }
    if let Some(s) = obj
        .get("summary")
        .or_else(|| obj.get("message"))
        .and_then(Value::as_str)
    {
        if !s.trim().is_empty() {
            return Some((ok, truncate_chars(s.trim(), 160)));
        }
    }
    None
}

fn last_meaningful_line(text: &str) -> Option<String> {
    text.lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(str::to_string)
}

fn truncate_chars(s: &str, max: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in s.chars().enumerate() {
        if idx >= max {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_boot_allows_small_clock_jitter() {
        assert!(is_same_boot(Some(1_700_000_000), 1_700_000_005));
        assert!(is_same_boot(Some(1_700_000_100), 1_700_000_000));
        assert!(!is_same_boot(Some(1_700_000_000), 1_700_000_500));
        assert!(!is_same_boot(None, 1_700_000_000));
    }

    #[test]
    fn inspect_json_targets_detects_partial_failure() {
        let json_ok = r#"{"ip":"1.2.3.4/32","targets":[{"name":"a","action":"no-change","ok":true},{"name":"b","action":"updated","ok":true}]}"#;
        let (ok, summary, _) = inspect_command_result("done", Some(0), "completed", json_ok);
        assert!(ok);
        assert!(summary.contains("1.2.3.4/32"));
        assert!(summary.contains("a(已是最新)"));
        assert!(summary.contains("b(已更新)"));

        let json_fail = r#"{"ip":"1.2.3.4/32","targets":[{"name":"a","action":"updated","ok":true},{"name":"b","action":"error","ok":false,"error":"timeout"}]}"#;
        let (ok2, summary2, _) = inspect_command_result("done", Some(0), "completed", json_fail);
        assert!(!ok2);
        assert!(summary2.contains("b: timeout"));
    }

    #[test]
    fn normalize_preserves_runtime_history_on_edit() {
        let prev = StartupTask {
            id: "st_abc".into(),
            name: "旧名".into(),
            description: "".into(),
            enabled: true,
            kind: "command".into(),
            skill_name: "".into(),
            skill_entry: "".into(),
            skill_runtime: "powershell".into(),
            skill_args: vec![],
            command: "echo 1".into(),
            shell: "powershell".into(),
            workdir: "".into(),
            prompt: "".into(),
            trigger_mode: "on_boot".into(),
            delay_secs: 20,
            retry_count: 2,
            timeout_secs: 90,
            notify_mode: "always".into(),
            last_status: "success".into(),
            last_run_at: Some("2026-12-01 09:00:00".into()),
            last_boot_time: Some(1_700_000_000),
            last_summary: "完成".into(),
            last_output: "ok".into(),
            run_count: 3,
            created_at: "2026-11-30 08:00:00".into(),
            updated_at: "2026-12-01 09:00:00".into(),
        };
        let edited = StartupTask {
            id: "st_abc".into(),
            name: "新名".into(),
            description: "备注".into(),
            enabled: false,
            kind: "command".into(),
            skill_name: "".into(),
            skill_entry: "".into(),
            skill_runtime: "".into(),
            skill_args: vec![],
            command: "echo 2".into(),
            shell: "cmd".into(),
            workdir: "".into(),
            prompt: "".into(),
            trigger_mode: "every_launch".into(),
            delay_secs: 10,
            retry_count: 1,
            timeout_secs: 60,
            notify_mode: "on_error".into(),
            last_status: "".into(),
            last_run_at: None,
            last_boot_time: None,
            last_summary: "".into(),
            last_output: "".into(),
            run_count: 0,
            created_at: "".into(),
            updated_at: "".into(),
        };
        let merged = normalize_and_validate(edited, Some(&prev)).unwrap();
        assert_eq!(merged.name, "新名");
        assert_eq!(merged.last_status, "success");
        assert_eq!(merged.run_count, 3);
        assert_eq!(merged.last_boot_time, Some(1_700_000_000));
        assert_eq!(merged.created_at, "2026-11-30 08:00:00");
    }
}
