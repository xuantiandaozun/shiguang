//! 聊天消息队列：AI 正在回复时用户追加的消息（追问）和后台事件通知先排队。
//! 主循环每轮开头取走当前会话的排队消息；一轮回复结束时还有剩余，就接着开新一轮。
//! 排队消息在被取走时才入库，保证数据库里的消息顺序和模型实际看到的一致。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::Mutex;

use serde_json::json;
use tauri::{AppHandle, Emitter, Manager};

/// 后台事件消息的前缀。以 user 角色入库，让模型据此继续；界面按通知样式显示。
pub const EVENT_PREFIX: &str = "【后台通知】";
/// 两条用户消息之间最多处理多少条后台事件，超过后只记系统消息、不再自动开新一轮，防止无人值守时打转。
const MAX_AUTO_TURNS: usize = 12;

/// 等待类工具被打断的原因：用户发来了新消息，或用户主动点「转后台」。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitInterrupt {
    UserMessage,
    Detached,
}

/// 后台事件回调的上下文元数据：用于同批合并、防重复分析、判断回调是否滞后于最新聊天。
#[derive(Clone, Debug)]
pub struct BgEvent {
    pub session_id: i64,
    /// 发起该后台任务时的用户消息轮次序号（与当前序号差值越大，说明之后用户聊了越多新内容）
    pub origin_turn_seq: u64,
    /// 失败/提问/需人工确认等紧急事件不等待同批其他任务，立刻触发；普通成功完成会等待同批其余任务汇合。
    pub urgent: bool,
    /// 同批任务尚在运行的数量（由调用方排除自身后统计）
    pub siblings_running: usize,
    /// 事件正文（不含 EVENT_PREFIX）
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct Pending {
    pub session_id: i64,
    pub content: String,
    /// true = 后台事件通知；false = 用户追问
    pub event: bool,
    /// 后台事件发起时的用户轮次（仅 event=true 有意义）
    pub origin_turn_seq: u64,
}

#[derive(Default)]
struct Inner {
    /// 正在运行中的会话集合（多聊天窗口支持不同会话并发执行）
    running_sessions: HashSet<i64>,
    pending: Vec<Pending>,
    /// 同批其他任务仍在跑时暂存的已完成事件，待同批全部完成或用户发新消息时一并带给 AI。
    held_events: HashMap<i64, Vec<BgEvent>>,
    auto_streak: HashMap<i64, usize>,
    /// 每个会话的真实用户消息序号（仅用户本人发消息时递增，后台通知不递增）
    user_turn_seq: HashMap<i64, u64>,
    /// 空闲态合并窗口代次，取消或用户发消息时递增使旧定时器失效
    coalesce_gen: HashMap<i64, u64>,
    /// 每个会话独立的「转后台」序号，防止窗口 A 点转后台误触窗口 B 的等待工具
    detach_seq: HashMap<i64, u64>,
}

#[derive(Default)]
pub struct ChatQueue {
    inner: Mutex<Inner>,
    user_wake: tokio::sync::Notify,
    detach_wake: tokio::sync::Notify,
}

/// 空闲时多个后台任务几乎同时完成的合并等待窗口（毫秒）。
const COALESCE_WINDOW_MS: u64 = 1200;

pub enum Submit {
    /// 当前空闲，调用方应立即开一轮
    Start,
    /// 已排队，等正在进行的回复取走
    Queued,
}

impl ChatQueue {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 当前会话的真实用户消息序号。
    pub fn user_turn_seq(&self, session_id: i64) -> u64 {
        if session_id <= 0 {
            return 0;
        }
        *self.lock().user_turn_seq.get(&session_id).unwrap_or(&0)
    }

    /// 当前会话是否正在运行回复。
    pub fn is_session_running(&self, session_id: i64) -> bool {
        self.lock().running_sessions.contains(&session_id)
    }

    /// 是否存在任意运行中的会话。
    pub fn any_running(&self) -> bool {
        !self.lock().running_sessions.is_empty()
    }

    /// 空闲则占用本会话槽位（返回 Start），本会话忙则排队（返回 Queued）。
    /// 不同会话之间可完全并发执行，互不阻塞。
    pub fn submit(&self, app: &AppHandle, item: Pending) -> Submit {
        let mut inner = self.lock();
        if !item.event {
            inner.auto_streak.remove(&item.session_id);
            *inner.user_turn_seq.entry(item.session_id).or_default() += 1;
            // 用户发了新消息：作废空闲合并定时器，并把暂存的同批已完成事件顺手附带进本轮上下文（不另开轮）。
            *inner.coalesce_gen.entry(item.session_id).or_default() += 1;
        }
        if inner.running_sessions.contains(&item.session_id) {
            let user = !item.event;
            inner.pending.push(item);
            drop(inner);
            if user {
                self.user_wake.notify_waiters();
            }
            return Submit::Queued;
        }
        inner.running_sessions.insert(item.session_id);
        app.state::<crate::AppState>().chat_busy.store(true, Ordering::SeqCst);
        Submit::Start
    }

    /// 取出某会话在「等待同批其余任务」期间暂存的已完成事件。
    pub fn take_held_events(&self, session_id: i64) -> Vec<BgEvent> {
        self.lock()
            .held_events
            .remove(&session_id)
            .unwrap_or_default()
    }

    /// 取出某会话在空闲合并窗口里尚未发出、且已被新用户消息取代的后台事件（不取用户消息）。
    pub fn take_pending_events(&self, session_id: i64) -> Vec<Pending> {
        let mut inner = self.lock();
        let (events, rest): (Vec<_>, Vec<_>) = inner
            .pending
            .drain(..)
            .partition(|p| p.event && p.session_id == session_id);
        inner.pending = rest;
        coalesce_pending(events)
    }

    /// 取走某会话的全部排队消息（主循环每轮开头调用），并合并同类后台事件。
    pub fn take(&self, session_id: i64) -> Vec<Pending> {
        let mut inner = self.lock();
        let (mine, rest): (Vec<_>, Vec<_>) =
            inner.pending.drain(..).partition(|p| p.session_id == session_id);
        inner.pending = rest;
        coalesce_pending(mine)
    }

    fn has_user_message(&self, session_id: i64) -> bool {
        self.lock().pending.iter().any(|p| !p.event && p.session_id == session_id)
    }

    /// 等到该会话有新的用户追问。用于打断等待类工具（如 ask_user）。
    pub async fn user_message_arrived(&self, session_id: i64) {
        if session_id <= 0 {
            std::future::pending::<()>().await;
        }
        loop {
            let notified = self.user_wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.has_user_message(session_id) {
                return;
            }
            notified.await;
        }
    }

    /// 当前会话的「转后台」序号。进入等待前先读取，避免历史点击误触发新等待。
    pub fn detach_seq(&self, session_id: i64) -> u64 {
        if session_id <= 0 {
            return 0;
        }
        *self.lock().detach_seq.get(&session_id).unwrap_or(&0)
    }

    /// 用户在指定会话点击「转后台」：仅通知该会话正在等待的工具脱离对话并转入后台自动通知。
    pub fn request_detach(&self, session_id: i64) {
        if session_id <= 0 {
            return;
        }
        {
            let mut inner = self.lock();
            let entry = inner.detach_seq.entry(session_id).or_default();
            *entry = entry.wrapping_add(1);
        }
        self.detach_wake.notify_waiters();
    }

    /// 等待当前阻塞工具被打断（用户发了新消息，或点了「转后台」）。
    /// 非聊天会话（session_id <= 0，如 MCP 或独立委托）永远不触发打断。
    pub async fn wait_interrupted(&self, session_id: i64, detach_base: u64) -> WaitInterrupt {
        if session_id <= 0 {
            return std::future::pending().await;
        }
        loop {
            let user_n = self.user_wake.notified();
            let detach_n = self.detach_wake.notified();
            tokio::pin!(user_n);
            tokio::pin!(detach_n);
            user_n.as_mut().enable();
            detach_n.as_mut().enable();
            if self.has_user_message(session_id) {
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

    /// 一轮结束：本会话还有排队消息就返回下一批（保持占用），否则释放本会话槽位。
    fn next_or_idle(&self, app: &AppHandle, session_id: i64) -> Option<Vec<Pending>> {
        let mut inner = self.lock();
        let (mine, rest): (Vec<_>, Vec<_>) = inner
            .pending
            .drain(..)
            .partition(|p| p.session_id == session_id);
        inner.pending = rest;
        if !mine.is_empty() {
            return Some(coalesce_pending(mine));
        }
        inner.running_sessions.remove(&session_id);
        let any_busy = !inner.running_sessions.is_empty();
        app.state::<crate::AppState>()
            .chat_busy
            .store(any_busy, Ordering::SeqCst);
        None
    }

    /// 放弃指定会话的占用（开轮前出错或中断时用）。
    pub fn release(&self, app: &AppHandle, session_id: i64) {
        let mut inner = self.lock();
        inner.running_sessions.remove(&session_id);
        let any_busy = !inner.running_sessions.is_empty();
        app.state::<crate::AppState>()
            .chat_busy
            .store(any_busy, Ordering::SeqCst);
    }

    /// 尝试占用指定会话的对话槽位（供续写/重新生成等操作使用）。
    pub fn try_acquire(&self, app: &AppHandle, session_id: i64) -> bool {
        let mut inner = self.lock();
        if !inner.running_sessions.insert(session_id) {
            return false;
        }
        app.state::<crate::AppState>()
            .chat_busy
            .store(true, Ordering::SeqCst);
        true
    }

    /// 用户在指定会话点停止：仅取消该会话的合并定时器并取出该会话的真实追问，不影响其他窗口会话。
    pub fn drain_user_and_clear_session(&self, session_id: i64) -> Vec<Pending> {
        let mut inner = self.lock();
        let g = inner.coalesce_gen.entry(session_id).or_default();
        *g = g.wrapping_add(1);
        let (mine, rest): (Vec<_>, Vec<_>) = inner
            .pending
            .drain(..)
            .partition(|p| p.session_id == session_id);
        inner.pending = rest;
        mine.into_iter().filter(|p| !p.event).collect()
    }

    /// 用户点停止：取消全部待触发的合并定时器，只把真实用户追问交回入库。
    pub fn drain_user_and_clear(&self) -> Vec<Pending> {
        let mut inner = self.lock();
        for g in inner.coalesce_gen.values_mut() {
            *g = g.wrapping_add(1);
        }
        let all = std::mem::take(&mut inner.pending);
        all.into_iter().filter(|p| !p.event).collect()
    }

    /// 用户点停止（兼容旧名）。
    pub fn drain_all(&self) -> Vec<Pending> {
        self.drain_user_and_clear()
    }

    fn bump_auto_streak(&self, session_id: i64) -> bool {
        let mut inner = self.lock();
        let streak = inner.auto_streak.entry(session_id).or_default();
        if *streak >= MAX_AUTO_TURNS {
            return false;
        }
        *streak += 1;
        true
    }
}

/// 排队消息入库，返回消息 id，并通知界面把它放进对话。
/// answering=true 表示 AI 正在这一轮里接着回应它（界面补流式占位）。
pub fn persist(app: &AppHandle, item: &Pending, answering: bool) -> anyhow::Result<i64> {
    let state = app.state::<crate::AppState>();
    let id = state.db.save_chat(item.session_id, "user", &item.content)?;
    let _ = app.emit(
        "chat-queued-absorbed",
        json!({
            "session_id": item.session_id,
            "content": item.content,
            "id": id,
            "event": item.event,
            "answering": answering,
        }),
    );
    Ok(id)
}

/// 启动指定会话的一轮回复，结束后若该会话还有排队消息就接着下一轮，直到该会话队列清空。
/// 调用前必须已通过 submit 拿到 Start（或 try_acquire 成功）。
/// 在 spawn 之前就同步安装该会话专属的 CancellationToken，消除「刚发出去立刻点停止」的空窗。
pub fn start_runner(app: AppHandle, session_id: i64, request_message_id: i64) {
    let initial_cancel = tokio_util::sync::CancellationToken::new();
    {
        let state = app.state::<crate::AppState>();
        let mut guard = state.chat_cancels.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(session_id, initial_cancel.clone());
    }
    tauri::async_runtime::spawn(async move {
        let sid = session_id;
        let mut mid = request_message_id;
        let mut first_cancel = Some(initial_cancel);
        loop {
            let cancel = first_cancel.take().unwrap_or_else(|| {
                let c = tokio_util::sync::CancellationToken::new();
                let state = app.state::<crate::AppState>();
                let mut guard = state.chat_cancels.lock().unwrap_or_else(|e| e.into_inner());
                guard.insert(sid, c.clone());
                c
            });
            let _ = app.emit("chat-turn-started", json!({ "session_id": sid }));
            let _ = app.emit("chat-windows-changed", ());
            // 统一走 agent：本地 skill / 工具优先，DeepSeek 能力只做兜底和特定场景。
            let result = crate::llm::agent::run_chat(app.clone(), sid, mid, cancel.clone()).await;
            if let Err(e) = result {
                let _ = app.emit(
                    "llm-error",
                    json!({ "session_id": sid, "message": e.to_string() }),
                );
            }
            let state = app.state::<crate::AppState>();
            {
                let mut guard = state.chat_cancels.lock().unwrap_or_else(|e| e.into_inner());
                if guard
                    .get(&sid)
                    .is_some_and(|cur| cur.is_cancelled() || !cancel.is_cancelled())
                {
                    guard.remove(&sid);
                }
            }
            state.chat_windows.set_turn_finished(sid);
            let _ = app.emit("chat-windows-changed", ());
            if cancel.is_cancelled() {
                state.chat_queue.release(&app, sid);
                break;
            }
            let Some(batch) = state.chat_queue.next_or_idle(&app, sid) else {
                break;
            };
            let mut last = None;
            for item in &batch {
                match persist(&app, item, false) {
                    Ok(id) => last = Some(id),
                    Err(e) => log::warn!("排队消息入库失败: {e}"),
                }
            }
            let Some(id) = last else {
                // 入库全部失败：释放占用，避免卡死。
                state.chat_queue.release(&app, sid);
                break;
            };
            // 有用户新消息才算新的一轮任务；纯后台通知接着当前进度走。
            if batch.iter().any(|p| !p.event) {
                let snapshot = state.session_todos.begin_turn(sid);
                let _ = app.emit("session-todos", &snapshot);
            }
            let _ = app.emit("sessions-changed", ());
            mid = id;
        }
    });
}

/// 把同一批次里的多条后台事件合并成一条【后台通知】，避免模型收到多条连续 user 消息并逐条重复分析。
fn coalesce_pending(items: Vec<Pending>) -> Vec<Pending> {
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
    let session_id = events[0].session_id;
    let min_origin = events
        .iter()
        .map(|e| e.origin_turn_seq)
        .filter(|&s| s > 0)
        .min()
        .unwrap_or(0);
    let mut body = format!("以下 {} 个后台任务已结束（已自动合并为一次通知，请结合当前聊天上下文统一处理）：", events.len());
    for (idx, ev) in events.iter().enumerate() {
        let trimmed = ev.content.strip_prefix(EVENT_PREFIX).unwrap_or(&ev.content).trim();
        body.push_str(&format!("\n\n[{}]\n{}", idx + 1, trimmed));
    }
    users.push(Pending {
        session_id,
        content: format!("{EVENT_PREFIX}{body}"),
        event: true,
        origin_turn_seq: min_origin,
    });
    users
}

/// 后台事件（任务结束、子代理/外派汇报）通知主对话（兼容简写入口）。
pub fn post_event(app: &AppHandle, session_id: i64, text: &str) {
    let origin_turn_seq = app
        .state::<crate::AppState>()
        .chat_queue
        .user_turn_seq(session_id);
    post_event_with_meta(
        app,
        BgEvent {
            session_id,
            origin_turn_seq,
            urgent: true,
            siblings_running: 0,
            text: text.to_string(),
        },
    );
}

/// 带批次与上下文元数据的后台事件通知：
/// - 若同批仍有其他后台任务在跑且本条非失败/提问等紧急事件，先暂存并在界面轻提示，待同批全部完成后一次性合并唤醒 AI；
/// - 若 AI 空闲，经短合并窗口（1.2s）合并相近完成的回调，避免一连串任务逐个触发多轮重复分析；
/// - 若 AI 正忙，排进队列并在下一步合并吸收。
pub fn post_event_with_meta(app: &AppHandle, event: BgEvent) {
    let state = app.state::<crate::AppState>();
    let session_id = event.session_id;
    let current = state.db.current_session_id().ok();
    let is_open = state.chat_windows.is_session_open(session_id) || current == Some(session_id);
    if session_id <= 0 || !is_open {
        let _ = state.db.save_chat(session_id, "system", &event.text);
        let _ = app.emit("subagent-chat", json!({ "session_id": session_id, "content": event.text }));
        return;
    }

    // 非紧急成功完成，且同轮次发起的兄弟任务仍在运行：先暂存，不打断对话也不提前触发半成品分析。
    if !event.urgent && event.siblings_running > 0 {
        let first_line = event.text.lines().next().unwrap_or(&event.text).trim();
        let quiet = format!(
            "🔔 {first_line}（同批还有 {} 个后台任务运行中，全部完成后统一汇报）",
            event.siblings_running
        );
        {
            let mut inner = state.chat_queue.lock();
            inner.held_events.entry(session_id).or_default().push(event);
        }
        let _ = app.emit("subagent-chat", json!({ "session_id": session_id, "content": quiet }));
        return;
    }

    // 把之前同批暂存的已完成事件一并合并进来。
    let mut combined_events = state.chat_queue.take_held_events(session_id);
    combined_events.push(event);

    let min_origin = combined_events
        .iter()
        .map(|e| e.origin_turn_seq)
        .filter(|&s| s > 0)
        .min()
        .unwrap_or(0);
    let merged_text = if combined_events.len() == 1 {
        combined_events.pop().unwrap().text
    } else {
        let mut s = format!(
            "同批 {} 个后台任务已全部结束（已合并为一次回调，请结合当前聊天上下文统一处理）：",
            combined_events.len()
        );
        for (idx, ev) in combined_events.iter().enumerate() {
            s.push_str(&format!("\n\n[{}]\n{}", idx + 1, ev.text.trim()));
        }
        s
    };

    if !state.chat_queue.bump_auto_streak(session_id) {
        let _ = state.db.save_chat(session_id, "system", &merged_text);
        let _ = app.emit("subagent-chat", json!({ "session_id": session_id, "content": merged_text }));
        return;
    }

    let content = format!("{EVENT_PREFIX}{merged_text}");
    let item = Pending {
        session_id,
        content,
        event: true,
        origin_turn_seq: min_origin,
    };

    // 如果该会话 AI 正忙：直接入队等待本轮吸收/结束时合并；如果该会话空闲：走短合并窗口，把 1.2 秒内接连完成的任务合成一轮。
    let schedule_gen = {
        let mut inner = state.chat_queue.lock();
        if inner.running_sessions.contains(&session_id) {
            inner.pending.push(item);
            None
        } else {
            inner.pending.push(item);
            let gen_entry = inner.coalesce_gen.entry(session_id).or_default();
            *gen_entry = gen_entry.wrapping_add(1);
            Some(*gen_entry)
        }
    };

    if let Some(expected_gen) = schedule_gen {
        let app_clone = app.clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(COALESCE_WINDOW_MS)).await;
            let state = app_clone.state::<crate::AppState>();
            let batch = {
                let mut inner = state.chat_queue.lock();
                let current_gen = *inner.coalesce_gen.get(&session_id).unwrap_or(&0);
                if current_gen != expected_gen || inner.running_sessions.contains(&session_id) {
                    return;
                }
                let (mine, rest): (Vec<_>, Vec<_>) =
                    inner.pending.drain(..).partition(|p| p.session_id == session_id);
                inner.pending = rest;
                if mine.is_empty() {
                    return;
                }
                inner.running_sessions.insert(session_id);
                state.chat_busy.store(true, Ordering::SeqCst);
                coalesce_pending(mine)
            };
            let mut last = None;
            for item in &batch {
                match persist(&app_clone, item, false) {
                    Ok(id) => last = Some(id),
                    Err(e) => log::warn!("后台通知入库失败: {e}"),
                }
            }
            if let Some(id) = last {
                start_runner(app_clone.clone(), session_id, id);
            } else {
                state.chat_queue.release(&app_clone, session_id);
            }
        });
    }
}

/// 统计同一会话、同一用户轮次发起且仍在运行的其他后台任务数量（用于同批合并回调）。
pub fn count_running_siblings(
    app: &AppHandle,
    session_id: i64,
    origin_turn_seq: u64,
    exclude_id: &str,
) -> usize {
    if session_id <= 0 || origin_turn_seq == 0 {
        return 0;
    }
    let state = app.state::<crate::AppState>();
    state.tasks.count_running_in_turn(session_id, origin_turn_seq, exclude_id)
        + state.bg_jobs.count_running_in_turn(session_id, origin_turn_seq, exclude_id)
        + state.subagents.count_running_in_turn(session_id, origin_turn_seq, exclude_id)
}

/// 收集当前仍在后台运行的所有任务摘要，供回调轮次提醒 AI 结合全局状态决策。
pub fn running_background_labels(app: &AppHandle) -> Vec<String> {
    let state = app.state::<crate::AppState>();
    let mut labels = Vec::new();
    for t in state.tasks.list_running() {
        labels.push(format!("命令 {}「{}」", t.id, t.label));
    }
    for j in state.bg_jobs.list_running() {
        labels.push(format!("分析 {}「{}」", j.id, j.label));
    }
    for s in state.subagents.list_running() {
        let short: String = s.task.lines().next().unwrap_or(&s.task).chars().take(32).collect();
        labels.push(format!("子代理 {}「{}」", s.id, short));
    }
    if let Ok(runs) = state.db.agent_run_list(15) {
        for r in runs {
            if matches!(r.status.as_str(), "running" | "asking") {
                labels.push(format!("外派 {}「{}」", r.id, r.title));
            }
        }
    }
    for rt in state.servers.list_running_tasks() {
        labels.push(format!("远程 {}「{}」", rt.id, rt.server_name));
    }
    labels
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[tokio::test]
    async fn wait_interrupted_wakes_on_detach_without_spurious_reuse() {
        let queue = Arc::new(ChatQueue::default());
        let base = queue.detach_seq(1);
        let base_other = queue.detach_seq(2);
        let q2 = queue.clone();
        let handle = tokio::spawn(async move { q2.wait_interrupted(1, base).await });
        tokio::task::yield_now().await;
        // Detaching another session must NOT wake session 1.
        queue.request_detach(2);
        tokio::task::yield_now().await;
        assert_eq!(queue.detach_seq(1), base);
        assert_ne!(queue.detach_seq(2), base_other);

        queue.request_detach(1);
        assert_eq!(handle.await.unwrap(), WaitInterrupt::Detached);

        // New wait captures updated base and should NOT wake immediately.
        let next_base = queue.detach_seq(1);
        let res = tokio::time::timeout(
            std::time::Duration::from_millis(30),
            queue.wait_interrupted(1, next_base),
        )
        .await;
        assert!(res.is_err());
    }

    #[tokio::test]
    async fn wait_interrupted_wakes_on_user_message_for_same_session() {
        let queue = Arc::new(ChatQueue::default());
        let base = queue.detach_seq(7);
        let q2 = queue.clone();
        let handle = tokio::spawn(async move { q2.wait_interrupted(7, base).await });
        tokio::task::yield_now().await;
        {
            let mut inner = queue.lock();
            inner.pending.push(Pending {
                session_id: 7,
                content: "hi".into(),
                event: false,
                origin_turn_seq: 0,
            });
        }
        queue.user_wake.notify_waiters();
        assert_eq!(handle.await.unwrap(), WaitInterrupt::UserMessage);
    }

    #[tokio::test]
    async fn wait_interrupted_ignores_non_chat_session() {
        let queue = Arc::new(ChatQueue::default());
        let base = queue.detach_seq(0);
        queue.request_detach(0);
        let res = tokio::time::timeout(
            std::time::Duration::from_millis(30),
            queue.wait_interrupted(0, base),
        )
        .await;
        assert!(res.is_err());
    }

    #[test]
    fn coalesce_pending_merges_multiple_events_into_one() {
        let items = vec![
            Pending { session_id: 1, content: "用户追问".into(), event: false, origin_turn_seq: 0 },
            Pending { session_id: 1, content: format!("{EVENT_PREFIX}任务 A 完成"), event: true, origin_turn_seq: 2 },
            Pending { session_id: 1, content: format!("{EVENT_PREFIX}任务 B 完成"), event: true, origin_turn_seq: 3 },
        ];
        let merged = coalesce_pending(items);
        assert_eq!(merged.len(), 2);
        assert!(!merged[0].event);
        assert!(merged[1].event);
        assert!(merged[1].content.starts_with(EVENT_PREFIX));
        assert!(merged[1].content.contains("任务 A 完成"));
        assert!(merged[1].content.contains("任务 B 完成"));
        assert_eq!(merged[1].origin_turn_seq, 2);
    }

    #[test]
    fn drain_user_and_clear_drops_undelivered_events() {
        let queue = ChatQueue::default();
        {
            let mut inner = queue.lock();
            inner.pending.push(Pending { session_id: 1, content: "真实追问".into(), event: false, origin_turn_seq: 0 });
            inner.pending.push(Pending { session_id: 1, content: format!("{EVENT_PREFIX}过期回调"), event: true, origin_turn_seq: 1 });
        }
        let drained = queue.drain_user_and_clear();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].content, "真实追问");
        assert!(queue.lock().pending.is_empty());
    }
}
