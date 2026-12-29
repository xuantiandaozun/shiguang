use crate::ssh_mgr::SshManager;
use crate::store::now_iso;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use shiguang_protocol::WsServerEvent;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, Notify};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// 后台任务完成后系统自动回流会话的消息前缀（与桌面端 chat_queue.rs 保持一致）。
pub const EVENT_PREFIX: &str = "【后台通知】";
/// 两条用户消息之间最多自动触发的后台通知轮次，防无人值守死循环。
const MAX_AUTO_TURNS: usize = 12;
/// 每个会话内存中保留的实时事件上限（适配低内存规范）。
const MAX_SESSION_EVENTS: usize = 512;
/// 内存中保留的后台排查任务上限。
const MAX_BG_INVESTIGATIONS: usize = 40;
/// 单条 SSH 命令或服务端脚本/命令在聊天中的快速等待窗口（毫秒）；超过即自动转后台并在完成后回调通知。
pub const SSH_FAST_WAIT_MS: u64 = 8_000;
pub const SHELL_FAST_WAIT_MS: u64 = 8_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitInterrupt {
    UserMessage,
    Detached,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LiveBlock {
    Thinking {
        text: String,
    },
    Tool {
        name: String,
        status: String,
        detail: String,
    },
    Markdown {
        text: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueuedUserItem {
    pub id: String,
    pub content: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveBgTaskItem {
    pub id: String,
    pub kind: String, // "remote" | "investigation"
    pub session_id: String,
    pub title: String,
    pub status: String, // "running" | "succeeded" | "failed" | "cancelled" | "timeout"
    pub step_summary: String,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub output_preview: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BgTaskDetail {
    pub task: ActiveBgTaskItem,
    pub blocks: Vec<LiveBlock>,
    pub output: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionEventEnvelope {
    pub seq: u64,
    pub event: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatSessionStateSnapshot {
    pub session_id: String,
    pub running: bool,
    pub last_seq: u64,
    pub active_blocks: Vec<LiveBlock>,
    pub queued_messages: Vec<QueuedUserItem>,
    pub bg_tasks: Vec<ActiveBgTaskItem>,
}

#[derive(Debug, Clone)]
pub struct PendingChatItem {
    pub id: String,
    pub content: String,
    pub event: bool,
    pub model_override: Option<String>,
    pub created_at: String,
}

pub enum SubmitOutcome {
    Start {
        cancel: CancellationToken,
        cursor: u64,
    },
    Queued {
        queue_id: String,
        queued: Vec<QueuedUserItem>,
        cursor: u64,
    },
}

struct SessionSlot {
    running: bool,
    cancel: Option<CancellationToken>,
    detach_seq: u64,
    user_turn_seq: u64,
    auto_streak: usize,
    pending: Vec<PendingChatItem>,
    last_seq: u64,
    events: VecDeque<SessionEventEnvelope>,
    active_blocks: Vec<LiveBlock>,
    tx: broadcast::Sender<SessionEventEnvelope>,
    user_wake: Arc<Notify>,
    detach_wake: Arc<Notify>,
}

impl SessionSlot {
    fn new() -> Self {
        let (tx, _) = broadcast::channel(256);
        Self {
            running: false,
            cancel: None,
            detach_seq: 0,
            user_turn_seq: 0,
            auto_streak: 0,
            pending: Vec::new(),
            last_seq: 0,
            events: VecDeque::new(),
            active_blocks: Vec::new(),
            tx,
            user_wake: Arc::new(Notify::new()),
            detach_wake: Arc::new(Notify::new()),
        }
    }

    fn queued_user_items(&self) -> Vec<QueuedUserItem> {
        self.pending
            .iter()
            .filter(|p| !p.event)
            .map(|p| QueuedUserItem {
                id: p.id.clone(),
                content: p.content.clone(),
                created_at: p.created_at.clone(),
            })
            .collect()
    }

    fn push_event(&mut self, event: Value) -> SessionEventEnvelope {
        self.last_seq += 1;
        apply_event_to_blocks(&mut self.active_blocks, &event);
        let env = SessionEventEnvelope {
            seq: self.last_seq,
            event,
        };
        self.events.push_back(env.clone());
        while self.events.len() > MAX_SESSION_EVENTS {
            self.events.pop_front();
        }
        let _ = self.tx.send(env.clone());
        env
    }
}

struct BgInvestigationRecord {
    item: ActiveBgTaskItem,
    blocks: Vec<LiveBlock>,
    cancel: CancellationToken,
}

pub struct ServerChatQueue {
    sessions: Mutex<HashMap<String, SessionSlot>>,
    bg_tasks: Mutex<HashMap<String, BgInvestigationRecord>>,
    bg_order: Mutex<Vec<String>>,
    ws_tx: broadcast::Sender<WsServerEvent>,
}

impl ServerChatQueue {
    pub fn new(ws_tx: broadcast::Sender<WsServerEvent>) -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            bg_tasks: Mutex::new(HashMap::new()),
            bg_order: Mutex::new(Vec::new()),
            ws_tx,
        }
    }

    fn lock_sessions(&self) -> std::sync::MutexGuard<'_, HashMap<String, SessionSlot>> {
        self.sessions.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn is_running(&self, session_id: &str) -> bool {
        self.lock_sessions()
            .get(session_id)
            .map(|s| s.running)
            .unwrap_or(false)
    }

    pub fn submit_user(
        &self,
        session_id: &str,
        content: String,
        model_override: Option<String>,
    ) -> SubmitOutcome {
        let (outcome, wake) = {
            let mut map = self.lock_sessions();
            let slot = map
                .entry(session_id.to_string())
                .or_insert_with(SessionSlot::new);
            slot.auto_streak = 0;
            slot.user_turn_seq = slot.user_turn_seq.wrapping_add(1);
            if slot.running {
                let qid = format!("q_{}", Uuid::new_v4().simple());
                slot.pending.push(PendingChatItem {
                    id: qid.clone(),
                    content,
                    event: false,
                    model_override,
                    created_at: now_iso(),
                });
                let queued = slot.queued_user_items();
                let env = slot.push_event(json!({
                    "type": "queued_updated",
                    "queued": queued,
                }));
                let wake = slot.user_wake.clone();
                (
                    SubmitOutcome::Queued {
                        queue_id: qid,
                        queued,
                        cursor: env.seq,
                    },
                    Some(wake),
                )
            } else {
                slot.running = true;
                let cancel = CancellationToken::new();
                slot.cancel = Some(cancel.clone());
                slot.active_blocks.clear();
                let cursor = slot.last_seq;
                (SubmitOutcome::Start { cancel, cursor }, None)
            }
        };
        if let Some(w) = wake {
            w.notify_waiters();
        }
        outcome
    }

    /// 后台任务完成后向会话投递通知。若会话空闲则返回 Start 槽位，由调用方立刻开轮处理。
    pub fn enqueue_bg_event(
        &self,
        session_id: &str,
        text: String,
    ) -> Option<(CancellationToken, PendingChatItem)> {
        let mut map = self.lock_sessions();
        let slot = map
            .entry(session_id.to_string())
            .or_insert_with(SessionSlot::new);
        if slot.auto_streak >= MAX_AUTO_TURNS {
            return None;
        }
        slot.auto_streak += 1;
        let item = PendingChatItem {
            id: format!("ev_{}", Uuid::new_v4().simple()),
            content: format!("{EVENT_PREFIX}{text}"),
            event: true,
            model_override: None,
            created_at: now_iso(),
        };
        if slot.running {
            slot.pending.push(item);
            None
        } else {
            slot.running = true;
            let cancel = CancellationToken::new();
            slot.cancel = Some(cancel.clone());
            slot.active_blocks.clear();
            Some((cancel, item))
        }
    }

    /// 主循环每轮开头吸收排队消息（同类后台事件自动合并）。
    pub fn take_pending(&self, session_id: &str) -> Vec<PendingChatItem> {
        let mut map = self.lock_sessions();
        let Some(slot) = map.get_mut(session_id) else {
            return Vec::new();
        };
        if slot.pending.is_empty() {
            return Vec::new();
        }
        let items = std::mem::take(&mut slot.pending);
        let merged = coalesce_pending(items);
        let queued = slot.queued_user_items();
        slot.push_event(json!({
            "type": "queued_updated",
            "queued": queued,
        }));
        merged
    }

    /// 一轮结束后检查是否仍有排队消息；有则保持占用并开启下一轮，否则释放槽位。
    pub fn next_or_idle(&self, session_id: &str) -> Option<(CancellationToken, Vec<PendingChatItem>)> {
        let (res, last_seq) = {
            let mut map = self.lock_sessions();
            let Some(slot) = map.get_mut(session_id) else {
                return None;
            };
            if !slot.pending.is_empty() {
                let items = std::mem::take(&mut slot.pending);
                let merged = coalesce_pending(items);
                let queued = slot.queued_user_items();
                slot.push_event(json!({
                    "type": "queued_updated",
                    "queued": queued,
                }));
                let cancel = CancellationToken::new();
                slot.cancel = Some(cancel.clone());
                slot.active_blocks.clear();
                (Some((cancel, merged)), slot.last_seq)
            } else {
                slot.running = false;
                slot.cancel = None;
                slot.active_blocks.clear();
                (None, slot.last_seq)
            }
        };
        if res.is_none() {
            let _ = self.ws_tx.send(WsServerEvent::ChatSessionUpdated {
                session_id: session_id.to_string(),
                status: "idle".into(),
                last_seq,
            });
        }
        res
    }

    /// 强行释放槽位（用户点击停止或异常退出时使用）。
    pub fn release(&self, session_id: &str) {
        let last_seq = {
            let mut map = self.lock_sessions();
            let Some(slot) = map.get_mut(session_id) else {
                return;
            };
            slot.running = false;
            slot.cancel = None;
            slot.active_blocks.clear();
            slot.last_seq
        };
        let _ = self.ws_tx.send(WsServerEvent::ChatSessionUpdated {
            session_id: session_id.to_string(),
            status: "idle".into(),
            last_seq,
        });
    }

    /// 用户点击停止：取消当前前台轮次，并清空排队中的追问（返回真实用户追问以便提示）。
    pub fn stop_session(&self, session_id: &str) -> bool {
        let mut map = self.lock_sessions();
        let Some(slot) = map.get_mut(session_id) else {
            return false;
        };
        let had_running = slot.running;
        if let Some(ref c) = slot.cancel {
            c.cancel();
        }
        if !slot.pending.is_empty() {
            slot.pending.clear();
            slot.push_event(json!({
                "type": "queued_updated",
                "queued": [],
            }));
        }
        had_running
    }

    pub fn detach_seq(&self, session_id: &str) -> u64 {
        self.lock_sessions()
            .get(session_id)
            .map(|s| s.detach_seq)
            .unwrap_or(0)
    }

    /// 用户点击「转后台」：递增 detach_seq 并唤醒等待中的工具或下一轮边界。
    pub fn request_detach(&self, session_id: &str) -> bool {
        let wake = {
            let mut map = self.lock_sessions();
            let Some(slot) = map.get_mut(session_id) else {
                return false;
            };
            if !slot.running {
                return false;
            }
            slot.detach_seq = slot.detach_seq.wrapping_add(1);
            slot.detach_wake.clone()
        };
        wake.notify_waiters();
        true
    }

    pub fn has_pending_user(&self, session_id: &str) -> bool {
        self.lock_sessions()
            .get(session_id)
            .map(|s| s.pending.iter().any(|p| !p.event))
            .unwrap_or(false)
    }

    pub async fn wait_interrupted(&self, session_id: &str, detach_base: u64) -> WaitInterrupt {
        let (user_wake, detach_wake) = {
            let mut map = self.lock_sessions();
            let slot = map
                .entry(session_id.to_string())
                .or_insert_with(SessionSlot::new);
            (slot.user_wake.clone(), slot.detach_wake.clone())
        };
        loop {
            let user_n = user_wake.notified();
            let detach_n = detach_wake.notified();
            tokio::pin!(user_n);
            tokio::pin!(detach_n);
            user_n.as_mut().enable();
            detach_n.as_mut().enable();
            if self.has_pending_user(session_id) {
                return WaitInterrupt::UserMessage;
            }
            if self.detach_seq(session_id) != detach_base {
                return WaitInterrupt::Detached;
            }
            tokio::select! {
                _ = user_n => {}
                _ = detach_n => {}
            }
        }
    }

    /// 向会话推送实时事件，同时更新内存快照与低频 WS 通知。
    pub fn emit(&self, session_id: &str, event: Value) -> u64 {
        let ev_type = event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let (seq, running) = {
            let mut map = self.lock_sessions();
            let slot = map
                .entry(session_id.to_string())
                .or_insert_with(SessionSlot::new);
            let env = slot.push_event(event);
            (env.seq, slot.running)
        };
        // 仅在关键状态变更时经全局 WS 广播，避免高频 token 撑爆全局通道
        if matches!(
            ev_type.as_str(),
            "turn_started"
                | "queued_absorbed"
                | "turn_checkpoint"
                | "detached_to_bg"
                | "done"
                | "cancelled"
                | "error"
        ) {
            let _ = self.ws_tx.send(WsServerEvent::ChatSessionUpdated {
                session_id: session_id.to_string(),
                status: if running { "running" } else { "idle" }.into(),
                last_seq: seq,
            });
        }
        seq
    }

    pub fn subscribe(
        &self,
        session_id: &str,
        after_seq: u64,
    ) -> (Vec<SessionEventEnvelope>, broadcast::Receiver<SessionEventEnvelope>) {
        let mut map = self.lock_sessions();
        let slot = map
            .entry(session_id.to_string())
            .or_insert_with(SessionSlot::new);
        let backlog: Vec<SessionEventEnvelope> = slot
            .events
            .iter()
            .filter(|e| e.seq > after_seq)
            .cloned()
            .collect();
        let rx = slot.tx.subscribe();
        (backlog, rx)
    }

    pub fn snapshot(&self, session_id: &str, ssh: &SshManager) -> ChatSessionStateSnapshot {
        let (running, last_seq, active_blocks, queued_messages) = {
            let map = self.lock_sessions();
            if let Some(slot) = map.get(session_id) {
                (
                    slot.running,
                    slot.last_seq,
                    slot.active_blocks.clone(),
                    slot.queued_user_items(),
                )
            } else {
                (false, 0, Vec::new(), Vec::new())
            }
        };
        let bg_tasks = self.list_bg_tasks(ssh, Some(session_id));
        ChatSessionStateSnapshot {
            session_id: session_id.to_string(),
            running,
            last_seq,
            active_blocks,
            queued_messages,
            bg_tasks,
        }
    }

    pub fn active_blocks_clone(&self, session_id: &str) -> Vec<LiveBlock> {
        self.lock_sessions()
            .get(session_id)
            .map(|s| s.active_blocks.clone())
            .unwrap_or_default()
    }

    // ---- 后台排查任务管理（自动转后台 / 手动转后台） ----

    pub fn register_bg_investigation(
        &self,
        session_id: &str,
        title: String,
        step_summary: String,
        initial_blocks: Vec<LiveBlock>,
        ssh: &SshManager,
    ) -> (String, CancellationToken) {
        let id = format!("bgi_{}", Uuid::new_v4().simple());
        let cancel = CancellationToken::new();
        let item = ActiveBgTaskItem {
            id: id.clone(),
            kind: "investigation".into(),
            session_id: session_id.to_string(),
            title,
            status: "running".into(),
            step_summary,
            started_at: now_iso(),
            finished_at: None,
            output_preview: String::new(),
        };
        {
            let mut map = self.bg_tasks.lock().unwrap_or_else(|e| e.into_inner());
            let mut order = self.bg_order.lock().unwrap_or_else(|e| e.into_inner());
            map.insert(
                id.clone(),
                BgInvestigationRecord {
                    item,
                    blocks: initial_blocks,
                    cancel: cancel.clone(),
                },
            );
            order.push(id.clone());
            while order.len() > MAX_BG_INVESTIGATIONS {
                if let Some(pos) = order.iter().position(|tid| {
                    map.get(tid)
                        .map(|r| r.item.status != "running")
                        .unwrap_or(true)
                }) {
                    let old_id = order.remove(pos);
                    map.remove(&old_id);
                } else {
                    break;
                }
            }
        }
        self.broadcast_bg_changed(ssh);
        (id, cancel)
    }

    pub fn update_bg_investigation_event(&self, task_id: &str, step_summary: Option<String>, ev: Option<&Value>) {
        let mut map = self.bg_tasks.lock().unwrap_or_else(|e| e.into_inner());
        let Some(rec) = map.get_mut(task_id) else {
            return;
        };
        if let Some(s) = step_summary {
            rec.item.step_summary = s;
        }
        if let Some(event) = ev {
            apply_event_to_blocks(&mut rec.blocks, event);
        }
    }

    pub fn register_bg_shell(
        &self,
        session_id: &str,
        command_preview: String,
        ssh: &SshManager,
    ) -> (String, CancellationToken) {
        let id = format!("sh_{}", Uuid::new_v4().simple());
        let cancel = CancellationToken::new();
        let item = ActiveBgTaskItem {
            id: id.clone(),
            kind: "shell".into(),
            session_id: session_id.to_string(),
            title: command_preview,
            status: "running".into(),
            step_summary: "服务端脚本/命令后台执行中…".into(),
            started_at: now_iso(),
            finished_at: None,
            output_preview: String::new(),
        };
        {
            let mut map = self.bg_tasks.lock().unwrap_or_else(|e| e.into_inner());
            let mut order = self.bg_order.lock().unwrap_or_else(|e| e.into_inner());
            map.insert(
                id.clone(),
                BgInvestigationRecord {
                    item,
                    blocks: Vec::new(),
                    cancel: cancel.clone(),
                },
            );
            order.push(id.clone());
            while order.len() > MAX_BG_INVESTIGATIONS {
                if let Some(pos) = order.iter().position(|tid| {
                    map.get(tid)
                        .map(|r| r.item.status != "running")
                        .unwrap_or(true)
                }) {
                    let old_id = order.remove(pos);
                    map.remove(&old_id);
                } else {
                    break;
                }
            }
        }
        self.broadcast_bg_changed(ssh);
        (id, cancel)
    }

    pub fn update_bg_shell_output(&self, task_id: &str, chunk: &str) {
        let mut map = self.bg_tasks.lock().unwrap_or_else(|e| e.into_inner());
        let Some(rec) = map.get_mut(task_id) else {
            return;
        };
        rec.item.output_preview.push_str(chunk);
        const MAX_KEEP: usize = 32 * 1024;
        if rec.item.output_preview.len() > MAX_KEEP {
            let cut = rec.item.output_preview.len() - MAX_KEEP;
            let mut idx = cut;
            while !rec.item.output_preview.is_char_boundary(idx) && idx < rec.item.output_preview.len() {
                idx += 1;
            }
            rec.item.output_preview.drain(..idx);
        }
        rec.item.step_summary = format!("服务端脚本运行中 · 已输出 {} B", rec.item.output_preview.len());
    }

    pub fn finish_bg_investigation(
        &self,
        task_id: &str,
        status: &str,
        step_summary: String,
        output_preview: String,
        ssh: &SshManager,
    ) {
        {
            let mut map = self.bg_tasks.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(rec) = map.get_mut(task_id) {
                rec.item.status = status.to_string();
                rec.item.step_summary = step_summary;
                if !output_preview.is_empty() {
                    rec.item.output_preview = output_preview.chars().take(8000).collect();
                }
                rec.item.finished_at = Some(now_iso());
            }
        }
        self.broadcast_bg_changed(ssh);
    }

    pub fn cancel_all_bg_tasks(&self, ssh: &SshManager, session_id: Option<&str>) -> Vec<String> {
        let mut stopped = Vec::new();
        {
            let mut map = self.bg_tasks.lock().unwrap_or_else(|e| e.into_inner());
            for rec in map.values_mut() {
                if rec.item.status != "running" {
                    continue;
                }
                if let Some(sid) = session_id {
                    if !rec.item.session_id.is_empty() && rec.item.session_id != sid {
                        continue;
                    }
                }
                rec.cancel.cancel();
                rec.item.status = "cancelled".into();
                rec.item.step_summary = "已停止".into();
                rec.item.finished_at = Some(now_iso());
                stopped.push(format!("{}（{}）", rec.item.id, rec.item.title));
            }
        }
        for rt in ssh.list_running_tasks() {
            if ssh.cancel_task(&rt.id).unwrap_or(false) {
                let short_cmd: String = rt.command.chars().take(40).collect();
                stopped.push(format!("{}（{} · {}）", rt.id, rt.server_name, short_cmd));
            }
        }
        if !stopped.is_empty() {
            self.broadcast_bg_changed(ssh);
        }
        stopped
    }

    pub fn cancel_bg_task(&self, task_id: &str, ssh: &SshManager) -> bool {
        if task_id.starts_with("rt_") {
            let ok = ssh.cancel_task(task_id).unwrap_or(false);
            if ok {
                self.broadcast_bg_changed(ssh);
            }
            return ok;
        }
        let cancelled = {
            let mut map = self.bg_tasks.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(rec) = map.get_mut(task_id) {
                if rec.item.status == "running" {
                    rec.cancel.cancel();
                    rec.item.status = "cancelled".into();
                    rec.item.step_summary = "已手动停止".into();
                    rec.item.finished_at = Some(now_iso());
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if cancelled {
            self.broadcast_bg_changed(ssh);
        }
        cancelled
    }

    pub fn list_bg_tasks(
        &self,
        ssh: &SshManager,
        session_filter: Option<&str>,
    ) -> Vec<ActiveBgTaskItem> {
        let mut out = Vec::new();
        {
            let order = self.bg_order.lock().unwrap_or_else(|e| e.into_inner());
            let map = self.bg_tasks.lock().unwrap_or_else(|e| e.into_inner());
            for id in order.iter().rev() {
                if let Some(rec) = map.get(id) {
                    if let Some(sf) = session_filter {
                        if rec.item.session_id != sf && rec.item.status != "running" {
                            continue;
                        }
                    }
                    out.push(rec.item.clone());
                }
            }
        }
        for rt in ssh.list_tasks().into_iter().take(20) {
            if rt.status != "running" && session_filter.is_some() {
                continue;
            }
            let short_cmd: String = rt.command.chars().take(60).collect();
            let step = if rt.status == "running" {
                format!("远程执行中 · 已输出 {} B", rt.output_bytes)
            } else if let Some(err) = rt.error.as_deref() {
                err.chars().take(80).collect()
            } else {
                format!("结束 (exit={})", rt.exit_code.unwrap_or(0))
            };
            out.push(ActiveBgTaskItem {
                id: rt.id,
                kind: "remote".into(),
                session_id: String::new(),
                title: format!("{} · {}", rt.server_name, short_cmd),
                status: rt.status,
                step_summary: step,
                started_at: rt.started_at,
                finished_at: rt.finished_at,
                output_preview: String::new(),
            });
        }
        // 运行中的排前面
        out.sort_by(|a, b| {
            let a_run = a.status == "running";
            let b_run = b.status == "running";
            b_run.cmp(&a_run).then_with(|| b.started_at.cmp(&a.started_at))
        });
        out
    }

    pub fn get_bg_task_detail(&self, task_id: &str, ssh: &SshManager) -> Option<BgTaskDetail> {
        if task_id.starts_with("rt_") {
            let res = ssh.get_task_output(task_id, None, 32 * 1024).ok()?;
            let rt = res.task;
            let short_cmd: String = rt.command.chars().take(80).collect();
            let item = ActiveBgTaskItem {
                id: rt.id,
                kind: "remote".into(),
                session_id: String::new(),
                title: format!("{} · {}", rt.server_name, short_cmd),
                status: rt.status.clone(),
                step_summary: if rt.status == "running" {
                    format!("远程执行中 · 已输出 {} B", rt.output_bytes)
                } else {
                    format!("结束 (exit={})", rt.exit_code.unwrap_or(0))
                },
                started_at: rt.started_at,
                finished_at: rt.finished_at,
                output_preview: res.output.chars().take(400).collect(),
            };
            return Some(BgTaskDetail {
                task: item,
                blocks: Vec::new(),
                output: res.output,
            });
        }
        let map = self.bg_tasks.lock().unwrap_or_else(|e| e.into_inner());
        let rec = map.get(task_id)?;
        Some(BgTaskDetail {
            task: rec.item.clone(),
            blocks: rec.blocks.clone(),
            output: rec.item.output_preview.clone(),
        })
    }

    pub fn running_bg_labels(&self, ssh: &SshManager) -> Vec<String> {
        let mut labels = Vec::new();
        {
            let map = self.bg_tasks.lock().unwrap_or_else(|e| e.into_inner());
            for rec in map.values() {
                if rec.item.status == "running" {
                    let kind_cn = if rec.item.kind == "shell" {
                        "服务端脚本"
                    } else {
                        "后台排查"
                    };
                    labels.push(format!(
                        "{kind_cn} {}「{}」（{}）",
                        rec.item.id, rec.item.title, rec.item.step_summary
                    ));
                }
            }
        }
        for rt in ssh.list_running_tasks() {
            let short_cmd: String = rt.command.chars().take(40).collect();
            labels.push(format!(
                "远程命令 {}「{} · {}」",
                rt.id, rt.server_name, short_cmd
            ));
        }
        labels
    }

    pub fn active_bg_count(&self, ssh: &SshManager) -> usize {
        let inv = self
            .bg_tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|r| r.item.status == "running")
            .count();
        inv + ssh.list_running_tasks().len()
    }

    pub fn broadcast_bg_changed(&self, ssh: &SshManager) {
        let _ = self.ws_tx.send(WsServerEvent::BgTasksChanged {
            active_count: self.active_bg_count(ssh),
        });
    }
}

fn coalesce_pending(items: Vec<PendingChatItem>) -> Vec<PendingChatItem> {
    let mut users = Vec::new();
    let mut events = Vec::new();
    for item in items {
        if item.event {
            events.push(item);
        } else {
            users.push(item);
        }
    }
    if events.len() <= 1 {
        users.extend(events);
        return users;
    }
    let mut body = format!(
        "以下 {} 个后台任务已结束（已合并为一次通知，请结合当前对话统一回复）：",
        events.len()
    );
    for (i, ev) in events.iter().enumerate() {
        let clean = ev.content.strip_prefix(EVENT_PREFIX).unwrap_or(&ev.content).trim();
        body.push_str(&format!("\n\n[{}]\n{}", i + 1, clean));
    }
    users.push(PendingChatItem {
        id: format!("ev_{}", Uuid::new_v4().simple()),
        content: format!("{EVENT_PREFIX}{body}"),
        event: true,
        model_override: None,
        created_at: now_iso(),
    });
    users
}

fn apply_event_to_blocks(blocks: &mut Vec<LiveBlock>, ev: &Value) {
    let kind = ev.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "reasoning" => {
            let text = ev.get("text").and_then(Value::as_str).unwrap_or("");
            if text.is_empty() {
                return;
            }
            if let Some(LiveBlock::Thinking { text: prev }) = blocks.last_mut() {
                prev.push_str(text);
            } else {
                blocks.push(LiveBlock::Thinking {
                    text: text.to_string(),
                });
            }
        }
        "tool" => {
            let name = ev.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            let status = ev
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("running")
                .to_string();
            let detail = ev
                .get("preview")
                .or_else(|| ev.get("summary"))
                .or_else(|| ev.get("output"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if status == "done" {
                if let Some(LiveBlock::Tool {
                    status: st,
                    detail: dt,
                    ..
                }) = blocks
                    .iter_mut()
                    .rev()
                    .find(|b| matches!(b, LiveBlock::Tool { name: n, status: s, .. } if n == &name && s != "done"))
                {
                    *st = "done".into();
                    if !detail.is_empty() {
                        *dt = detail;
                    }
                    return;
                }
            }
            blocks.push(LiveBlock::Tool {
                name,
                status,
                detail,
            });
        }
        "token" => {
            let text = ev.get("text").and_then(Value::as_str).unwrap_or("");
            if text.is_empty() {
                return;
            }
            if let Some(LiveBlock::Markdown { text: prev }) = blocks.last_mut() {
                prev.push_str(text);
            } else {
                blocks.push(LiveBlock::Markdown {
                    text: text.to_string(),
                });
            }
        }
        "turn_started" | "turn_checkpoint" | "detached_to_bg" | "done" | "cancelled" | "error" => {
            blocks.clear();
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_serializes_concurrent_user_messages_and_coalesces_events() {
        let (ws_tx, _) = broadcast::channel(32);
        let q = ServerChatQueue::new(ws_tx);

        let first = q.submit_user("s1", "查一下服务器".into(), None);
        assert!(matches!(first, SubmitOutcome::Start { .. }));
        assert!(q.is_running("s1"));

        let second = q.submit_user("s1", "还没好".into(), None);
        match second {
            SubmitOutcome::Queued { queued, .. } => {
                assert_eq!(queued.len(), 1);
                assert_eq!(queued[0].content, "还没好");
            }
            _ => panic!("expected queued while session is running"),
        }

        assert!(q.enqueue_bg_event("s1", "SSH 任务 A 完成".into()).is_none());
        assert!(q.enqueue_bg_event("s1", "SSH 任务 B 完成".into()).is_none());

        let batch = q.take_pending("s1");
        assert_eq!(batch.len(), 2);
        assert!(!batch[0].event);
        assert_eq!(batch[0].content, "还没好");
        assert!(batch[1].event);
        assert!(batch[1].content.contains("SSH 任务 A 完成"));
        assert!(batch[1].content.contains("SSH 任务 B 完成"));

        assert!(q.next_or_idle("s1").is_none());
        assert!(!q.is_running("s1"));
    }

    #[tokio::test]
    async fn wait_interrupted_wakes_on_detach_and_user_message() {
        let (ws_tx, _) = broadcast::channel(32);
        let q = Arc::new(ServerChatQueue::new(ws_tx));
        let _ = q.submit_user("s1", "第一句".into(), None);

        let base = q.detach_seq("s1");
        let q2 = q.clone();
        let h = tokio::spawn(async move { q2.wait_interrupted("s1", base).await });
        tokio::task::yield_now().await;
        assert!(q.request_detach("s1"));
        assert_eq!(h.await.unwrap(), WaitInterrupt::Detached);

        let base2 = q.detach_seq("s1");
        let q3 = q.clone();
        let h2 = tokio::spawn(async move { q3.wait_interrupted("s1", base2).await });
        tokio::task::yield_now().await;
        let _ = q.submit_user("s1", "追问".into(), None);
        assert_eq!(h2.await.unwrap(), WaitInterrupt::UserMessage);
    }
}
