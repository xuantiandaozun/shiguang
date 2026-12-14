//! 子代理：主代理把「要读一堆材料 / 做多步分析」的子任务整体委托出去。
//! 可同步等待，也可丢到后台；结论是 structured complete/blocked 汇报，中间过程不占主上下文。

use crate::commands::load_settings;
use crate::llm::{client, tools};
use anyhow::{anyhow, Result};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

const MAX_ROUNDS: usize = 15;
const TIMEOUT_SECS: u64 = 300;
const RESULT_MAX_CHARS: usize = 6000;

const ALLOWED_TOOLS: &[&str] = &[
    "scan_desktop",
    "search_files",
    "read_file",
    "get_file_info",
    "ocr_image",
    "read_image",
    "list_todos",
    "get_system_info",
    "list_skills",
    "load_skill",
    "web_search",
    "web_fetch",
];

fn resolve_role<'a>(requested: &'a str, task: &str) -> Result<&'a str> {
    match requested {
        "research" | "files" | "browser" => Ok(requested),
        "auto" => {
            let task = task.to_lowercase();
            if ["浏览器", "登录", "表单", "browser", "后台操作", "网页验收"].iter().any(|word| task.contains(word)) { Ok("browser") }
            else if ["文件", "目录", "文档", "file", "folder", "源码"].iter().any(|word| task.contains(word)) { Ok("files") }
            else { Ok("research") }
        }
        _ => Err(anyhow!("未知子代理类型")),
    }
}

fn tools_for_role(role: &str) -> Vec<&'static str> {
    ALLOWED_TOOLS.iter().copied().filter(|name| match role {
        "files" => !matches!(*name, "web_search" | "web_fetch"),
        "research" => !matches!(*name, "scan_desktop" | "search_files" | "get_system_info" | "list_todos"),
        _ => false,
    }).collect()
}

pub async fn reply_job(app: &AppHandle, args: &Value) -> Result<Value> {
    let id = args.get("job_id").and_then(Value::as_str).and_then(|id| id.strip_prefix("browser:"))
        .ok_or_else(|| anyhow!("仅浏览器子代理支持关键节点回复，请使用原job_id"))?;
    if !app.state::<crate::AppState>().db.delegation_agent(id)?.is_some_and(|(role,_)| role == "browser") { return Err(anyhow!("浏览器子任务不存在")); }
    let content = args.get("content").and_then(Value::as_str).unwrap_or("");
    let task = crate::delegation::reply(app,id,"external",content).await?;
    Ok(json!({
        "ok": true,
        "job_id": format!("browser:{id}"),
        "status": task.status,
        "notify": true,
        "note": "已沿用原上下文在后台异步继续，到达下个关键节点或完成后系统会自动发【后台通知】唤醒你；无需 await_subagent 挂起等待。",
    }))
}

#[derive(Debug, Clone, Serialize)]
pub struct SubagentJob {
    pub id: String,
    pub task: String,
    pub status: String,
    pub report: Option<Value>,
    pub started_at: String,
    pub finished_at: Option<String>,
}

struct JobEntry {
    info: SubagentJob,
    cancel: CancellationToken,
    done_rx: watch::Receiver<bool>,
    detached: Arc<AtomicBool>,
    awaiting: Arc<AtomicU32>,
    session_id: i64,
    origin_turn_seq: u64,
}

struct SubagentAwaitGuard(Arc<AtomicU32>);

impl Drop for SubagentAwaitGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

pub struct SubagentHub {
    seq: AtomicU64,
    jobs: Mutex<HashMap<String, JobEntry>>,
}

impl SubagentHub {
    pub fn new() -> Self {
        Self {
            seq: AtomicU64::new(1),
            jobs: Mutex::new(HashMap::new()),
        }
    }

    pub fn get(&self, id: &str) -> Option<SubagentJob> {
        self.lock().get(id).map(|e| e.info.clone())
    }

    pub fn list_running(&self) -> Vec<SubagentJob> {
        let jobs = self.lock();
        let mut out: Vec<SubagentJob> = jobs
            .values()
            .filter(|e| e.info.status == "running")
            .map(|e| e.info.clone())
            .collect();
        out.sort_by(|a, b| b.started_at.cmp(&a.started_at));
        out
    }

    /// 停止全部子代理（含后台异步子代理）。
    pub fn cancel_all(&self) {
        let jobs = self.lock();
        for entry in jobs.values() {
            entry.cancel.cancel();
        }
    }

    /// 仅停止绑定在当前聊天轮次的同步/等待中子代理，不影响已转入后台异步运行的子代理。
    pub fn cancel_attached(&self) {
        let jobs = self.lock();
        for entry in jobs.values() {
            if !entry.detached.load(Ordering::SeqCst) {
                entry.cancel.cancel();
            }
        }
    }

    /// 仅停止指定会话中绑定在前台等待的子代理，不影响其他窗口会话或后台子代理。
    pub fn cancel_attached_for_session(&self, session_id: i64) {
        let jobs = self.lock();
        for entry in jobs.values() {
            if entry.session_id == session_id && !entry.detached.load(Ordering::SeqCst) {
                entry.cancel.cancel();
            }
        }
    }

    pub fn stop(&self, id: &str) -> Result<()> {
        let jobs = self.lock();
        let entry = jobs.get(id).ok_or_else(|| anyhow!("子代理任务不存在: {id}"))?;
        entry.cancel.cancel();
        Ok(())
    }

    pub fn detach(&self, id: &str) {
        if let Some(entry) = self.lock().get(id) {
            entry.detached.store(true, Ordering::SeqCst);
        }
    }

    pub fn count_running_in_turn(&self, session_id: i64, turn_seq: u64, exclude_id: &str) -> usize {
        self.lock()
            .iter()
            .filter(|(id, e)| {
                id.as_str() != exclude_id
                    && e.info.status == "running"
                    && e.detached.load(Ordering::SeqCst)
                    && e.session_id == session_id
                    && e.origin_turn_seq == turn_seq
            })
            .count()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, JobEntry>> {
        self.jobs.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn start(
        &self,
        app: AppHandle,
        session_id: i64,
        task: String,
        context: Option<String>,
        parent_cancel: Option<CancellationToken>,
        detached: bool,
        role: String,
    ) -> String {
        let id = format!("sa-{}", self.seq.fetch_add(1, Ordering::Relaxed));
        let cancel = CancellationToken::new();
        let detached_flag = Arc::new(AtomicBool::new(detached));
        let awaiting = Arc::new(AtomicU32::new(0));
        let (done_tx, done_rx) = watch::channel(false);
        let info = SubagentJob {
            id: id.clone(),
            task: task.clone(),
            status: "running".into(),
            report: None,
            started_at: crate::db::now_str(),
            finished_at: None,
        };
        let origin_turn_seq = app
            .state::<crate::AppState>()
            .chat_queue
            .user_turn_seq(session_id);
        self.lock().insert(
            id.clone(),
            JobEntry {
                info: info.clone(),
                cancel: cancel.clone(),
                done_rx,
                detached: detached_flag.clone(),
                awaiting,
                session_id,
                origin_turn_seq,
            },
        );
        let _ = app.emit(
            "subagent-started",
            json!({ "job_id": id, "session_id": session_id, "task": task }),
        );
        if let Some(parent) = parent_cancel {
            let child = cancel.clone();
            let flag = detached_flag.clone();
            tauri::async_runtime::spawn(async move {
                parent.cancelled().await;
                if !flag.load(Ordering::SeqCst) {
                    child.cancel();
                }
            });
        }
        let hub_id = id.clone();
        tauri::async_runtime::spawn(async move {
            let report = run_job(&app, session_id, &task, context.as_deref(), &cancel, &role).await;
            finish_job(&app, &hub_id, session_id, report).await;
            let _ = done_tx.send(true);
        });
        id
    }

    async fn wait(
        &self,
        app: &AppHandle,
        id: &str,
        timeout_secs: u64,
        cancel: &CancellationToken,
        session_id: i64,
    ) -> Result<(SubagentJob, Option<crate::chat_queue::WaitInterrupt>)> {
        let detach_base = app.state::<crate::AppState>().chat_queue.detach_seq(session_id);
        let (mut rx, existing, guard) = {
            let jobs = self.lock();
            let entry = jobs
                .get(id)
                .ok_or_else(|| anyhow!("子代理任务不存在: {id}"))?;
            if entry.info.status != "running" {
                return Ok((entry.info.clone(), None));
            }
            entry.awaiting.fetch_add(1, Ordering::SeqCst);
            (
                entry.done_rx.clone(),
                entry.info.clone(),
                SubagentAwaitGuard(entry.awaiting.clone()),
            )
        };
        if *rx.borrow() {
            drop(guard);
            return Ok((self.get(id).unwrap_or(existing), None));
        }
        let timeout = tokio::time::sleep(std::time::Duration::from_secs(timeout_secs.max(1)));
        let state = app.state::<crate::AppState>();
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                drop(guard);
                if let Some(entry) = self.lock().get(id) {
                    if !entry.detached.load(Ordering::SeqCst) {
                        entry.cancel.cancel();
                    }
                }
                Err(anyhow!("已中断"))
            }
            reason = state.chat_queue.wait_interrupted(session_id, detach_base) => {
                self.detach(id);
                drop(guard);
                let current = self.get(id).unwrap_or(existing);
                if current.status != "running" {
                    return Ok((current, None));
                }
                Ok((current, Some(reason)))
            }
            _ = rx.changed() => {
                drop(guard);
                Ok((self.get(id).unwrap_or(existing), None))
            }
            _ = timeout => {
                drop(guard);
                Ok((self.get(id).ok_or_else(|| anyhow!("子代理任务不存在: {id}"))?, None))
            }
        }
    }
}

async fn finish_job(app: &AppHandle, id: &str, session_id: i64, report: Value) {
    let status = report
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("complete")
        .to_string();
    let summary = report
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let (awaiting, origin_turn_seq) = {
        let state = app.state::<crate::AppState>();
        let mut jobs = state.subagents.lock();
        if let Some(entry) = jobs.get_mut(id) {
            entry.info.status = status.clone();
            entry.info.report = Some(report.clone());
            entry.info.finished_at = Some(crate::db::now_str());
            (entry.awaiting.load(Ordering::SeqCst), entry.origin_turn_seq)
        } else {
            (0, 0)
        }
    };
    let _ = app.emit(
        "subagent-finished",
        json!({
            "job_id": id,
            "session_id": session_id,
            "status": status,
            "summary": summary,
            "report": report,
        }),
    );
    // 只要当前没有人在 await_subagent，就通过 chat_queue 通知主对话（同批其余任务在跑时自动合并，绝不丢通知）。
    if awaiting == 0 && status != "cancelled" && session_id > 0 {
        let line = match status.as_str() {
            "blocked" => format!("后台子任务 {id} 卡住了：{summary}（详情可用 await_subagent(job_id={id}) 立即读取）"),
            "error" => format!("后台子任务 {id} 出错：{summary}"),
            _ => format!("后台子任务 {id} 完成：{summary}（完整汇报可用 await_subagent(job_id={id}) 立即读取）"),
        };
        let siblings_running =
            crate::chat_queue::count_running_siblings(app, session_id, origin_turn_seq, id);
        let urgent = matches!(status.as_str(), "blocked" | "error");
        crate::chat_queue::post_event_with_meta(
            app,
            crate::chat_queue::BgEvent {
                session_id,
                origin_turn_seq,
                urgent,
                siblings_running,
                text: line,
            },
        );
    }
}

async fn run_job(
    app: &AppHandle,
    session_id: i64,
    task: &str,
    context: Option<&str>,
    cancel: &CancellationToken,
    role: &str,
) -> Value {
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => return json!({
            "status": "cancelled", "summary": "子代理已被用户中断",
            "findings": [], "evidence": [], "blockers": ["用户中断"],
        }),
        result = tokio::time::timeout(
            std::time::Duration::from_secs(TIMEOUT_SECS),
            run_inner(app, session_id, task, context, cancel, role),
        ) => result,
    };
    match result {
        Ok(Ok(text)) => parse_report(&text),
        Ok(Err(e)) => json!({
            "status": "error",
            "summary": e.to_string(),
            "findings": [],
            "evidence": [],
            "blockers": [e.to_string()],
        }),
        Err(_) => json!({
            "status": "blocked",
            "summary": format!("子代理超过 {TIMEOUT_SECS} 秒仍未结束"),
            "findings": [],
            "evidence": [],
            "blockers": [format!("执行超过 {TIMEOUT_SECS} 秒被中止，可拆小后重试")],
        }),
    }
}

/// 同步跑完子代理，返回结构化汇报（兼容旧调用）。
pub async fn run(
    app: &AppHandle,
    task: &str,
    context: Option<&str>,
    cancel: &CancellationToken,
) -> Result<Value> {
    let sid = app.state::<crate::AppState>().db.current_session_id().unwrap_or(0);
    Ok(run_job(app, sid, task, context, cancel, "research").await)
}

pub async fn execute(app: &AppHandle, args: &Value, cancel: &CancellationToken) -> Result<Value> {
    let session = app.state::<crate::AppState>().db.current_session_id()?;
    execute_in_session(app, args, cancel, session).await
}

pub async fn execute_in_session(app: &AppHandle, args: &Value, cancel: &CancellationToken, session_id: i64) -> Result<Value> {
    if args.get("job_id").and_then(Value::as_str).is_some() {
        return await_job_in_session(app, args, cancel, session_id).await;
    }
    let task = args
        .get("task")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("缺少 task"))?;
    let context = args
        .get("context")
        .and_then(Value::as_str)
        .map(|s| s.to_string());
    let role = resolve_role(args.get("role").and_then(Value::as_str).unwrap_or("auto"), task)?;
    crate::commands::settings_for_subagent(&load_settings(&app.state::<crate::AppState>().db), role)?;
    // 默认后台异步运行并在结束后自动发【后台通知】，不阻塞用户与 AI 的正常交互。
    let background = args
        .get("run_in_background")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let should_await = args
        .get("await")
        .and_then(Value::as_bool)
        .unwrap_or(!background);
    let detached = !should_await;
    if role == "browser" {
        let goal = format!("浏览器子任务：{task}\n\n主代理上下文与范围：{}\n\n主代理负责关键节点审核；指定对象、环境或上下文不足先ask_peer，不搜源码或全盘找文件。到达约定关键节点用report_checkpoint暂停回传，简单任务直接返回结果。", context.as_deref().unwrap_or("未补充"));
        let delegated = crate::delegation::create_browser_subagent(app, &goal, session_id, cancel, detached)?;
        let job_id = format!("browser:{}", delegated.id);
        if should_await {
            return await_job_in_session(app, &json!({"job_id":job_id,"timeout_secs":TIMEOUT_SECS}), cancel, session_id).await;
        }
        return Ok(json!({
            "ok": true,
            "status": "started",
            "job_id": job_id,
            "notify": true,
            "note": "浏览器子代理已在后台异步运行，不阻塞当前对话。到达关键节点、需要审核或完成后系统会自动发来【后台通知】唤醒你。现在简短告诉用户任务已在后台跑、有进展会自动通知，然后结束本次回复；不要调用 await_subagent 挂起等待，也不要同时操作同一浏览器。",
        }));
    }
    let id = {
        let state = app.state::<crate::AppState>();
        state.subagents.start(
            app.clone(),
            session_id,
            task.to_string(),
            context,
            if detached { None } else { Some(cancel.clone()) },
            detached,
            role.to_string(),
        )
    };
    if should_await {
        return await_job_in_session(
            app,
            &json!({ "job_id": id, "timeout_secs": TIMEOUT_SECS }),
            cancel,
            session_id,
        )
        .await;
    }
    Ok(json!({
        "ok": true,
        "status": "started",
        "job_id": id,
        "notify": true,
        "note": "子代理已在后台异步运行，不阻塞当前对话。完成后系统会自动发来【后台通知】唤醒你继续处理。现在简短告诉用户任务已在后台跑、完成后会自动通知，然后结束本次回复；不要调用 await_subagent 挂起等待。",
    }))
}

pub async fn await_job(app: &AppHandle, args: &Value, cancel: &CancellationToken) -> Result<Value> {
    await_job_in_session(app, args, cancel, 0).await
}

pub async fn await_job_in_session(
    app: &AppHandle,
    args: &Value,
    cancel: &CancellationToken,
    session_id: i64,
) -> Result<Value> {
    let id = args
        .get("job_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("缺少 job_id"))?;
    let timeout = args
        .get("timeout_secs")
        .and_then(Value::as_u64)
        .unwrap_or(TIMEOUT_SECS as u64);
    let notify_only = args.get("mode").and_then(Value::as_str) == Some("notify");
    if let Some(browser_id) = id.strip_prefix("browser:") {
        if notify_only {
            let view = crate::delegation::get(app, browser_id)?;
            if view.task.status == "running" {
                app.state::<crate::AppState>().delegations.detach(browser_id);
                return Ok(json!({
                    "ok": true,
                    "job_id": format!("browser:{browser_id}"),
                    "status": "running",
                    "notify": true,
                    "note": "浏览器子代理已转为后台异步运行，到达关键节点或完成后系统会自动发【后台通知】唤醒你。现在简短告知用户并结束本次回复。",
                }));
            }
            return Ok(json!({"job_id":format!("browser:{browser_id}"),"status":view.task.status,"question":view.task.question,"checkpoint":view.checkpoint,"result":view.task.result,"note":"waiting_peer用reply_subagent补充上下文或审核/纠偏；waiting_user由用户在独立窗口回答；blocked/error修复原因后用原job_id回复继续；complete仍需核对验收证据。"}));
        }
        let detach_base = app.state::<crate::AppState>().chat_queue.detach_seq(session_id);
        let _guard = app.state::<crate::AppState>().delegations.begin_await(browser_id);
        let started = tokio::time::Instant::now();
        loop {
            if cancel.is_cancelled() {
                let _ = crate::delegation::cancel(app, browser_id).await;
                return Err(anyhow!("已中断"));
            }
            let view = crate::delegation::get(app, browser_id)?;
            if view.task.status != "running" || started.elapsed().as_secs() >= timeout.clamp(1, 300) {
                return Ok(json!({"job_id":format!("browser:{browser_id}"),"status":view.task.status,"question":view.task.question,"checkpoint":view.checkpoint,"result":view.task.result,"note":"waiting_peer用reply_subagent补充上下文或审核/纠偏；waiting_user由用户在独立窗口回答；blocked/error修复原因后用原job_id回复继续；complete仍需核对验收证据。"}));
            }
            let state = app.state::<crate::AppState>();
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {}
                reason = state.chat_queue.wait_interrupted(session_id, detach_base) => {
                    state.delegations.detach(browser_id);
                    drop(_guard);
                    let note = match reason {
                        crate::chat_queue::WaitInterrupt::Detached => "用户已将浏览器子代理切到后台异步运行，到达关键节点或完成后系统会自动发【后台通知】唤醒你。简短告知用户并结束本次回复。",
                        crate::chat_queue::WaitInterrupt::UserMessage => "用户发来了新消息，浏览器子代理已自动转入后台异步运行，有进展时系统会自动发【后台通知】唤醒你。先回应用户的新消息即可。",
                    };
                    return Ok(json!({
                        "ok": true,
                        "job_id": format!("browser:{browser_id}"),
                        "status": "running",
                        "backgrounded": true,
                        "notify": true,
                        "note": note,
                    }));
                }
                _ = tokio::time::sleep(std::time::Duration::from_millis(750)) => {}
            }
        }
    }
    if notify_only {
        let state = app.state::<crate::AppState>();
        if let Some(job) = state.subagents.get(id) {
            if job.status == "running" {
                state.subagents.detach(id);
                return Ok(json!({
                    "ok": true,
                    "job_id": job.id,
                    "status": "running",
                    "notify": true,
                    "note": "子代理已转为后台异步运行，完成后系统会自动发【后台通知】唤醒你。现在简短告知用户并结束本次回复。",
                }));
            }
        }
    }
    let (job, interrupted) = {
        let state = app.state::<crate::AppState>();
        state.subagents.wait(app, id, timeout, cancel, session_id).await?
    };
    if let Some(reason) = interrupted {
        let note = match reason {
            crate::chat_queue::WaitInterrupt::Detached => "用户已将该子代理切到后台异步运行，完成后系统会自动发【后台通知】唤醒你。不要再 await_subagent；简短告知用户并结束本次回复。",
            crate::chat_queue::WaitInterrupt::UserMessage => "用户发来了新消息，该子代理已自动转入后台异步运行，完成后系统会自动发【后台通知】唤醒你。不要再 await_subagent；先回应用户的新消息即可。",
        };
        return Ok(json!({
            "ok": true,
            "job_id": job.id,
            "status": "running",
            "backgrounded": true,
            "notify": true,
            "note": note,
        }));
    }
    if job.status == "running" {
        return Ok(json!({
            "status": "running",
            "job_id": job.id,
            "note": "仍在后台运行，完成后会自动发【后台通知】唤醒你；无需反复等待，可直接告知用户并结束本次回复。",
        }));
    }
    Ok(json!({
        "job_id": job.id,
        "report": job.report,
        "status": job.status,
        "note": "status=blocked 表示缺材料或权限，不要当成已完成。",
    }))
}

pub fn parse_report(text: &str) -> Value {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return json!({
            "status": "blocked",
            "summary": "子代理未产出有效结论",
            "findings": [],
            "evidence": [],
            "blockers": ["未产出有效结论"],
        });
    }
    if let Some(value) = extract_json_object(trimmed) {
        return normalize_report(value, trimmed);
    }
    let clamped = clamp_text(trimmed);
    json!({
        "status": "complete",
        "summary": first_line(&clamped),
        "findings": [clamped],
        "evidence": [],
        "blockers": [],
    })
}

fn extract_json_object(text: &str) -> Option<Value> {
    let candidates = [
        text,
        text.strip_prefix("```json")
            .and_then(|s| s.strip_suffix("```"))
            .unwrap_or(text),
        text.strip_prefix("```")
            .and_then(|s| s.strip_suffix("```"))
            .unwrap_or(text),
    ];
    for raw in candidates {
        let raw = raw.trim();
        if let Ok(v) = serde_json::from_str::<Value>(raw) {
            if v.is_object() {
                return Some(v);
            }
        }
        if let (Some(start), Some(end)) = (raw.find('{'), raw.rfind('}')) {
            if end > start {
                if let Ok(v) = serde_json::from_str::<Value>(&raw[start..=end]) {
                    if v.is_object() {
                        return Some(v);
                    }
                }
            }
        }
    }
    None
}

fn normalize_report(mut value: Value, fallback: &str) -> Value {
    let obj = match value.as_object_mut() {
        Some(o) => o,
        None => {
            return json!({
                "status": "complete",
                "summary": clamp_text(fallback),
                "findings": [],
                "evidence": [],
                "blockers": [],
            })
        }
    };
    let status = obj
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("complete");
    let status = match status {
        "blocked" | "error" | "cancelled" => status,
        _ => "complete",
    };
    let summary = obj
        .get("summary")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| first_line(fallback))
        .to_string();
    let findings = obj.get("findings").cloned().unwrap_or_else(|| json!([]));
    let evidence = obj.get("evidence").cloned().unwrap_or_else(|| json!([]));
    let blockers = obj.get("blockers").cloned().unwrap_or_else(|| json!([]));
    json!({
        "status": status,
        "summary": summary,
        "findings": findings,
        "evidence": evidence,
        "blockers": blockers,
    })
}

fn first_line(text: &str) -> &str {
    text.lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or(text)
        .trim()
}

fn clamp_text(content: &str) -> String {
    let trimmed = content.trim();
    let count = trimmed.chars().count();
    if count <= RESULT_MAX_CHARS {
        trimmed.to_string()
    } else {
        format!(
            "{}…\n（结论过长已截断，原 {} 字符）",
            trimmed.chars().take(RESULT_MAX_CHARS).collect::<String>(),
            count
        )
    }
}

async fn run_inner(
    app: &AppHandle,
    origin_session_id: i64,
    task: &str,
    context: Option<&str>,
    cancel: &CancellationToken,
    role: &str,
) -> Result<String> {
    if cancel.is_cancelled() {
        return Ok(json!({
            "status": "cancelled",
            "summary": "子代理已被用户中断",
            "findings": [],
            "evidence": [],
            "blockers": ["用户中断"],
        })
        .to_string());
    }
    let (settings, skills_catalog, session_id) = {
        let state = app.state::<crate::AppState>();
        let sid = if origin_session_id > 0 {
            origin_session_id
        } else {
            state.db.current_session_id()?
        };
        (
            load_settings(&state.db),
            state.skills.catalog_reminder(),
            sid,
        )
    };
    let settings = crate::commands::settings_for_subagent(&settings, role)?;
    let cfg = client::LlmConfig::new(
        &settings.base_url,
        &settings.api_key,
        &settings.model,
    );

    let mut user_msg = format!("子任务：{}", task.trim());
    if let Some(ctx) = context.map(str::trim).filter(|s| !s.is_empty()) {
        user_msg.push_str(&format!("\n\n背景信息（主代理提供）：\n{}", ctx));
    }
    let mut messages: Vec<Value> = vec![json!({ "role": "system", "content": system_prompt() })];
    if let Some(catalog) = skills_catalog {
        messages.push(json!({ "role": "system", "content": catalog }));
    }
    messages.push(json!({ "role": "user", "content": user_msg }));

    let http = reqwest::Client::new();
    let spill_dir = crate::tempfs::tool_spill_dir(app).ok();
    let mut repeat_guard = crate::repeat_guard::RepeatGuard::new();
    for _round in 0..MAX_ROUNDS {
        crate::commands::ensure_profile_usable(&settings, &settings.active_llm_profile_id)?;
        if cancel.is_cancelled() {
            return Ok(json!({
                "status": "cancelled",
                "summary": "子代理已被用户中断",
                "findings": [],
                "evidence": [],
                "blockers": ["用户中断"],
            })
            .to_string());
        }
        crate::retention::trim_old_tool_messages_with_budget(
            &mut messages,
            spill_dir.as_deref(),
            crate::retention::trim_bytes_for_window(settings.context_window),
        );
        let mut body = request_body(&cfg, &settings, &messages);
        let allowed: Vec<_> = tools_for_role(role).into_iter().filter(|name| *name != "read_image" || !settings.model_supports_vision).collect();
        body["tools"] = tools::definitions_for(&allowed);
        let resp = client::stream_chat(&http, &cfg, &body, cancel, |_| {}, |_| {}).await?;
        let usage_model = body
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(&cfg.model);
        crate::llm::persist_usage(app, "subagent", usage_model, &resp.usage);

        if resp.interrupted {
            return Ok(json!({
                "status": "cancelled",
                "summary": "子代理已被用户中断",
                "findings": [],
                "evidence": [],
                "blockers": ["用户中断"],
            })
            .to_string());
        }
        if resp.tool_calls.is_empty() {
            return Ok(crate::llm::agent::strip_tool_call_text(&resp.content));
        }

        let tool_calls_json: Vec<Value> = resp
            .tool_calls
            .iter()
            .map(|t| {
                json!({
                    "id": t.id,
                    "type": "function",
                    "function": { "name": t.name, "arguments": t.arguments },
                })
            })
            .collect();
        let mut assistant_msg = json!({
            "role": "assistant",
            "content": if resp.content.is_empty() { Value::Null } else { json!(resp.content) },
            "tool_calls": tool_calls_json,
        });
        if !resp.reasoning_content.is_empty() {
            assistant_msg["reasoning_content"] = json!(resp.reasoning_content);
        }
        messages.push(assistant_msg);

        let mut round_reminders = Vec::new();
        for call in &resp.tool_calls {
            let result = if tools_for_role(role).contains(&call.name.as_str()) {
                let parsed: Value =
                    serde_json::from_str(&call.arguments).unwrap_or_else(|_| json!({}));
                if call.name == "search_files"
                    && !matches!(
                        parsed
                            .get("action")
                            .and_then(Value::as_str)
                            .unwrap_or("search"),
                        "search" | "status"
                    )
                {
                    messages.push(json!({
                        "role": "tool",
                        "tool_call_id": call.id,
                        "content": json!({
                            "error": "子代理只能查询已有文件索引；建库、停止和 NTFS/UAC 动作必须由主代理向用户申请后执行"
                        }).to_string(),
                    }));
                    if let Some(reminder) = repeat_guard.observe(&call.name, &call.arguments) {
                        round_reminders.push(reminder);
                    }
                    continue;
                }
                match Box::pin(tools::execute(app, &call.name, &parsed, cancel, session_id)).await {
                    Ok(v) => v,
                    Err(e) => json!({ "error": e.to_string() }),
                }
            } else {
                json!({ "error": format!("子代理无权使用工具 {}，请基于已有信息直接给结论", call.name) })
            };
            let content = crate::retention::bound_and_spill(
                spill_dir.as_deref(),
                &call.name,
                &call.id,
                &result.to_string(),
                crate::retention::fresh_for_window(settings.context_window),
            );
            messages.push(json!({
                "role": "tool",
                "tool_call_id": call.id,
                "content": content,
            }));
            if let Some(reminder) = repeat_guard.observe(&call.name, &call.arguments) {
                round_reminders.push(reminder);
            }
        }
        for reminder in round_reminders {
            messages.push(crate::repeat_guard::reminder_message(&reminder));
        }
    }
    Ok(json!({
        "status": "blocked",
        "summary": "子代理步骤预算用完，未能得出结论",
        "findings": [],
        "evidence": [],
        "blockers": ["步骤预算用完，可把子任务拆得更小后重试"],
    })
    .to_string())
}

fn request_body(
    cfg: &client::LlmConfig,
    settings: &crate::commands::Settings,
    messages: &[Value],
) -> Value {
    let native_vision = settings.model_supports_vision || crate::llm::models::supports_vision(&cfg.model);
    let api_messages = if native_vision {
        crate::llm::agent::prepare_messages_for_api(messages)
    } else {
        messages.to_vec()
    };
    let tools = if settings.read_image_enabled {
        tools::definitions_for(ALLOWED_TOOLS)
    } else {
        let names: Vec<&str> = ALLOWED_TOOLS
            .iter()
            .copied()
            .filter(|name| *name != "read_image")
            .collect();
        tools::definitions_for(&names)
    };
    let mut body = json!({
        "model": cfg.model,
        "messages": api_messages,
        "stream": true,
        "stream_options": { "include_usage": true },
        "tools": tools,
        "tool_choice": "auto",
    });
    if cfg.base_url.contains("deepseek") {
        if settings.subagent_thinking_enabled {
            body["thinking"] = json!({ "type": "enabled" });
            body["reasoning_effort"] = json!(settings.subagent_reasoning_effort);
        } else {
            body["thinking"] = json!({ "type": "disabled" });
            body["temperature"] = json!(0.2);
        }
    } else {
        body["temperature"] = json!(0.2);
    }
    crate::llm::provider_headers::sanitize_agentrouter_body(&mut body, &cfg.base_url, &cfg.model);
    body
}

fn system_prompt() -> String {
    "你是拾光的子代理，负责完成主代理交办的一个具体子任务（通常是阅读一批材料后给出分析结论）。\n\
     - 只围绕该子任务行动，用可用的只读工具收集信息；\n\
     - 系统提示之后若有 Skills 目录，任务明显匹配时先 load_skill；对话里已有该技能的 <skill_content> 则不要再 load；\n\
     - 查公开网页可用 web_search / web_fetch；不要使用浏览器工具；\n\
     - 主代理看不到你的中间过程，只能看到最终 JSON 汇报——关键事实、路径、数据必须写进汇报；\n\
     - 信息不足或工具不够用时 status 用 blocked，不要编造；\n\
     - 严禁在正文里输出工具调用语法。\n\
     最终只输出一个 JSON 对象，不要 Markdown 围栏以外的说明：\n\
     {\"status\":\"complete 或 blocked\",\"summary\":\"一两句结论\",\"findings\":[\"要点\"],\"evidence\":[{\"ref\":\"路径或出处\",\"note\":\"说明\"}],\"blockers\":[\"卡住的原因\"]}"
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_selection_and_tool_scopes_are_distinct() {
        assert_eq!(resolve_role("auto","登录浏览器验收表单").unwrap(),"browser");
        assert_eq!(resolve_role("auto","阅读指定目录的文件").unwrap(),"files");
        assert_eq!(resolve_role("auto","调研公开资料").unwrap(),"research");
        assert!(resolve_role("invalid","task").is_err());
        assert!(tools_for_role("files").contains(&"search_files"));
        assert!(!tools_for_role("files").contains(&"web_search"));
        assert!(tools_for_role("research").contains(&"web_search"));
        assert!(!tools_for_role("research").contains(&"search_files"));
        for role in ["files","research"] { assert!(!tools_for_role(role).contains(&"run_subagent")); }
    }

    #[test]
    fn parse_plain_text_as_complete() {
        let v = parse_report("桌面上有 3 个 PDF，都是发票。");
        assert_eq!(v["status"], "complete");
        assert!(v["summary"].as_str().unwrap().contains("PDF"));
    }

    #[test]
    fn parse_json_blocked() {
        let v = parse_report(
            r#"{"status":"blocked","summary":"没有索引","findings":[],"evidence":[],"blockers":["需要 UAC"]}"#,
        );
        assert_eq!(v["status"], "blocked");
        assert_eq!(v["blockers"][0], "需要 UAC");
    }

    #[test]
    fn parse_fenced_json() {
        let v = parse_report("```json\n{\"status\":\"complete\",\"summary\":\"已汇总\",\"findings\":[\"a\"],\"evidence\":[],\"blockers\":[]}\n```");
        assert_eq!(v["status"], "complete");
        assert_eq!(v["summary"], "已汇总");
    }
}
