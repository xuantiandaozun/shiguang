//! 多聊天窗口协调器：
//! - 维护每个聊天窗口（主窗 `"chat"` 与独立窗口 `"chat-2"` / `"chat-3"` ...）与 `session_id` 的一对一绑定；
//! - 跟踪各窗口当前执行状态（是否运行中、当前任务摘要、正在执行的工具、绑定工作区、已占用的共享资源）；
//! - 防止多窗口同时抢占独占型系统资源（浏览器操控、桌面输入/窗口操控、同一工作区的非隔离代码外派、桌面整理方案）；
//! - 为 AI 生成动态 `<parallel_windows>` 上下文提示，使多个聊天窗口中的 AI 彼此感知存在并主动避免冲突。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use serde::Serialize;
use serde_json::{json, Value};

use crate::db::Db;

/// 独占型共享资源：同一时刻只允许一个聊天会话持有，避免多窗口 AI 互相抢焦点、抢浏览器或踩脏同一工作区。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ResourceKind {
    Browser,
    DesktopInput,
    DesktopOrganize,
    WorkspaceWrite(String),
}

impl ResourceKind {
    pub fn key(&self) -> String {
        match self {
            Self::Browser => "browser".to_string(),
            Self::DesktopInput => "desktop_input".to_string(),
            Self::DesktopOrganize => "desktop_organize".to_string(),
            Self::WorkspaceWrite(root) => format!("workspace:{}", normalize_path(root)),
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::Browser => "浏览器操控".to_string(),
            Self::DesktopInput => "桌面窗口与键鼠操控".to_string(),
            Self::DesktopOrganize => "桌面整理方案".to_string(),
            Self::WorkspaceWrite(root) => format!("工作区写入（{root}）"),
        }
    }
}

fn normalize_path(raw: &str) -> String {
    raw.trim()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_lowercase()
}

#[derive(Debug, Clone, Serialize)]
pub struct ChatWindowInfo {
    pub label: String,
    pub title: String,
    pub session_id: i64,
    pub session_title: String,
    pub is_main: bool,
    pub running: bool,
    pub current_tool: Option<String>,
    pub goal: String,
    pub workspace_name: Option<String>,
    pub resources: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ResourceConflict {
    pub resource: ResourceKind,
    pub holder_session_id: i64,
    pub holder_window_label: String,
    pub holder_window_title: String,
    pub holder_goal: String,
}

impl ResourceConflict {
    pub fn to_tool_result(&self) -> Value {
        let task_part = if self.holder_goal.is_empty() {
            String::new()
        } else {
            format!("（正在处理「{}」）", self.holder_goal)
        };
        let msg = format!(
            "资源冲突：{}（会话 #{}）{}当前正在使用「{}」。为避免多窗口同时操作互相干扰，本次调用未执行。请先推进不依赖该资源的步骤，或告知用户等待{}完成后再继续。",
            self.holder_window_title,
            self.holder_session_id,
            task_part,
            self.resource.label(),
            self.holder_window_title
        );
        json!({
            "error": msg,
            "conflict": {
                "resource": self.resource.key(),
                "resource_label": self.resource.label(),
                "holder_window": self.holder_window_title,
                "holder_window_label": self.holder_window_label,
                "holder_session_id": self.holder_session_id,
                "holder_goal": self.holder_goal,
            }
        })
    }
}

#[derive(Debug, Clone)]
struct WindowEntry {
    label: String,
    index: u64,
    session_id: i64,
}

#[derive(Debug, Clone, Default)]
struct SessionActivity {
    running: bool,
    goal: String,
    current_tool: Option<String>,
    workspace_name: Option<String>,
    workspace_root: Option<String>,
}

#[derive(Default)]
struct Inner {
    /// window_label -> WindowEntry
    windows: HashMap<String, WindowEntry>,
    /// session_id -> active execution telemetry
    activities: HashMap<i64, SessionActivity>,
    /// resource -> holder session_id
    leases: HashMap<ResourceKind, i64>,
}

pub struct ChatWindowRegistry {
    next_index: AtomicU64,
    inner: Mutex<Inner>,
}

impl Default for ChatWindowRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ChatWindowRegistry {
    pub fn new() -> Self {
        Self {
            next_index: AtomicU64::new(2),
            inner: Mutex::new(Inner::default()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 分配一个新的次级聊天窗口 label（chat-2、chat-3 ...）与序号。
    pub fn allocate_secondary(&self) -> (String, u64) {
        let idx = self.next_index.fetch_add(1, Ordering::SeqCst);
        (format!("chat-{idx}"), idx)
    }

    /// 窗口可读名称：主窗 `"chat"` 为 `"窗口 1"`，次级窗 `"chat-N"` 为 `"窗口 N"`。
    pub fn window_title_for(label: &str) -> String {
        if label == "chat" {
            return "窗口 1".to_string();
        }
        if let Some(num) = label.strip_prefix("chat-") {
            return format!("窗口 {num}");
        }
        label.to_string()
    }

    fn index_for(label: &str) -> u64 {
        if label == "chat" {
            1
        } else {
            label
                .strip_prefix("chat-")
                .and_then(|n| n.parse::<u64>().ok())
                .unwrap_or(99)
        }
    }

    /// 注册或更新窗口绑定的会话。
    /// 若 `session_id` 已被**其他**聊天窗口打开，返回 `Err(other_window_label)` 阻止双窗同会话冲突。
    pub fn bind_window(&self, label: &str, session_id: i64) -> Result<(), String> {
        let mut inner = self.lock();
        if let Some(other) = inner
            .windows
            .values()
            .find(|w| w.session_id == session_id && w.label != label)
        {
            return Err(other.label.clone());
        }
        let index = Self::index_for(label);
        inner.windows.insert(
            label.to_string(),
            WindowEntry {
                label: label.to_string(),
                index,
                session_id,
            },
        );
        Ok(())
    }

    /// 窗口关闭/销毁时解除注册（主窗 `"chat"` 只是隐藏，不调用此方法）。
    pub fn unregister_window(&self, label: &str) -> Option<i64> {
        self.lock().windows.remove(label).map(|w| w.session_id)
    }

    /// 查找某个会话当前绑定在哪个聊天窗口。
    pub fn window_for_session(&self, session_id: i64) -> Option<String> {
        self.lock()
            .windows
            .values()
            .find(|w| w.session_id == session_id)
            .map(|w| w.label.clone())
    }

    /// 查找某个聊天窗口当前绑定的会话。
    pub fn session_for_window(&self, label: &str) -> Option<i64> {
        self.lock().windows.get(label).map(|w| w.session_id)
    }

    /// 某会话当前是否被任意一个已打开的聊天窗口绑定。
    pub fn is_session_open(&self, session_id: i64) -> bool {
        self.lock()
            .windows
            .values()
            .any(|w| w.session_id == session_id)
    }

    /// 某会话是否被**除 `exclude_label` 以外**的其他窗口绑定。
    pub fn other_window_holding_session(&self, session_id: i64, exclude_label: &str) -> Option<String> {
        self.lock()
            .windows
            .values()
            .find(|w| w.session_id == session_id && w.label != exclude_label)
            .map(|w| w.label.clone())
    }

    /// 当前打开的聊天窗口总数。
    pub fn window_count(&self) -> usize {
        self.lock().windows.len()
    }

    /// 返回当前已注册的全部窗口 label（按序号排序）。
    pub fn window_labels(&self) -> Vec<String> {
        let mut entries: Vec<WindowEntry> = self.lock().windows.values().cloned().collect();
        entries.sort_by_key(|e| e.index);
        entries.into_iter().map(|e| e.label).collect()
    }

    pub fn set_turn_started(
        &self,
        session_id: i64,
        goal: &str,
        workspace: Option<(String, String)>,
    ) {
        let mut inner = self.lock();
        let act = inner.activities.entry(session_id).or_default();
        act.running = true;
        act.goal = summarize_goal(goal);
        act.current_tool = None;
        if let Some((name, root)) = workspace {
            act.workspace_name = Some(name);
            act.workspace_root = Some(root);
        }
    }

    pub fn set_session_workspace(&self, session_id: i64, name: String, root: String) {
        let mut inner = self.lock();
        let act = inner.activities.entry(session_id).or_default();
        act.workspace_name = Some(name);
        act.workspace_root = Some(root);
    }

    pub fn set_current_tool(&self, session_id: i64, tool: Option<String>) {
        let mut inner = self.lock();
        if let Some(act) = inner.activities.get_mut(&session_id) {
            act.current_tool = tool;
        }
    }

    /// 一轮对话结束或被中断：清空运行态并自动释放该会话持有的全部独占资源租约。
    pub fn set_turn_finished(&self, session_id: i64) {
        let mut inner = self.lock();
        if let Some(act) = inner.activities.get_mut(&session_id) {
            act.running = false;
            act.current_tool = None;
        }
        inner.leases.retain(|_, holder| *holder != session_id);
    }

    pub fn is_session_running(&self, session_id: i64) -> bool {
        self.lock()
            .activities
            .get(&session_id)
            .is_some_and(|a| a.running)
    }

    /// 尝试为 `session_id` 申请独占资源租约：
    /// - 已由本会话持有：直接放行；
    /// - 空闲或原持有会话已不再运行：授予本会话；
    /// - 正被另一个运行中的会话持有：返回 `Err(ResourceConflict)`。
    pub fn claim_resource(&self, session_id: i64, kind: ResourceKind) -> Result<(), ResourceConflict> {
        if session_id <= 0 {
            return Ok(());
        }
        let mut inner = self.lock();
        if let Some(&holder) = inner.leases.get(&kind) {
            if holder == session_id {
                return Ok(());
            }
            let holder_running = inner
                .activities
                .get(&holder)
                .is_some_and(|a| a.running);
            if holder_running {
                let holder_label = inner
                    .windows
                    .values()
                    .find(|w| w.session_id == holder)
                    .map(|w| w.label.clone())
                    .unwrap_or_else(|| format!("session-{holder}"));
                let holder_title = Self::window_title_for(&holder_label);
                let holder_goal = inner
                    .activities
                    .get(&holder)
                    .map(|a| a.goal.clone())
                    .unwrap_or_default();
                return Err(ResourceConflict {
                    resource: kind,
                    holder_session_id: holder,
                    holder_window_label: holder_label,
                    holder_window_title: holder_title,
                    holder_goal,
                });
            }
        }
        inner.leases.insert(kind, session_id);
        Ok(())
    }

    pub fn release_resource(&self, session_id: i64, kind: &ResourceKind) {
        let mut inner = self.lock();
        if inner.leases.get(kind) == Some(&session_id) {
            inner.leases.remove(kind);
        }
    }

    /// 返回全部打开的聊天窗口快照（含各会话标题、运行态、工具与资源占用）。
    pub fn list_windows(&self, db: &Db) -> Vec<ChatWindowInfo> {
        let (entries, activities, leases) = {
            let inner = self.lock();
            let mut entries: Vec<WindowEntry> = inner.windows.values().cloned().collect();
            entries.sort_by_key(|e| e.index);
            (entries, inner.activities.clone(), inner.leases.clone())
        };
        let session_titles: HashMap<i64, String> = db
            .list_sessions()
            .unwrap_or_default()
            .into_iter()
            .map(|s| (s.id, s.title))
            .collect();

        entries
            .into_iter()
            .map(|w| {
                let act = activities.get(&w.session_id);
                let mut res_labels: Vec<String> = leases
                    .iter()
                    .filter(|(_, holder)| **holder == w.session_id)
                    .map(|(k, _)| k.label())
                    .collect();
                res_labels.sort();
                let ws_name = act
                    .and_then(|a| a.workspace_name.clone())
                    .or_else(|| {
                        crate::workspaces::current(db, w.session_id).map(|ws| ws.name)
                    });
                ChatWindowInfo {
                    title: Self::window_title_for(&w.label),
                    is_main: w.label == "chat",
                    label: w.label,
                    session_title: session_titles
                        .get(&w.session_id)
                        .cloned()
                        .unwrap_or_else(|| "新会话".to_string()),
                    session_id: w.session_id,
                    running: act.is_some_and(|a| a.running),
                    current_tool: act.and_then(|a| a.current_tool.clone()),
                    goal: act.map(|a| a.goal.clone()).unwrap_or_default(),
                    workspace_name: ws_name,
                    resources: res_labels,
                }
            })
            .collect()
    }

    /// 生成注入到对话末尾动态 system 消息的 `<parallel_windows>` 段落。
    /// 当仅有当前 1 个窗口且没有其他后台运行中的会话时返回 `None`，不增加多余 token。
    pub fn peer_context_note(&self, session_id: i64, db: &Db) -> Option<String> {
        let windows = self.list_windows(db);
        let my_title = windows
            .iter()
            .find(|w| w.session_id == session_id)
            .map(|w| w.title.clone())
            .unwrap_or_else(|| format!("会话 #{session_id}"));

        let mut peer_lines = Vec::new();
        let mut seen_sessions = HashSet::new();
        seen_sessions.insert(session_id);

        for w in &windows {
            if w.session_id == session_id {
                continue;
            }
            seen_sessions.insert(w.session_id);
            let status = if w.running { "正在执行" } else { "空闲" };
            let mut parts = vec![format!("{}（会话 #{}｜{}）", w.title, w.session_id, status)];
            let topic = if !w.goal.is_empty() {
                w.goal.as_str()
            } else {
                w.session_title.as_str()
            };
            if !topic.is_empty() && topic != "新会话" {
                parts.push(format!("主题：「{topic}」"));
            }
            if let Some(tool) = &w.current_tool {
                parts.push(format!("当前工具：{tool}"));
            }
            if let Some(ws) = &w.workspace_name {
                parts.push(format!("工作区：{ws}"));
            }
            if !w.resources.is_empty() {
                parts.push(format!("正占用独占资源：{}", w.resources.join("、")));
            }
            peer_lines.push(format!("- {}", parts.join("；")));
        }

        // 也把已关闭窗口但仍在后台运行的会话纳入感知范围，防止撞车。
        let hidden_running: Vec<(i64, SessionActivity)> = {
            let inner = self.lock();
            inner
                .activities
                .iter()
                .filter(|(sid, act)| act.running && !seen_sessions.contains(sid))
                .map(|(sid, act)| (*sid, act.clone()))
                .collect()
        };
        for (sid, act) in hidden_running {
            let mut parts = vec![format!("后台会话 #{}（正在执行）", sid)];
            if !act.goal.is_empty() {
                parts.push(format!("主题：「{}」", act.goal));
            }
            if let Some(tool) = &act.current_tool {
                parts.push(format!("当前工具：{tool}"));
            }
            if let Some(ws) = &act.workspace_name {
                parts.push(format!("工作区：{ws}"));
            }
            peer_lines.push(format!("- {}", parts.join("；")));
        }

        if peer_lines.is_empty() {
            return None;
        }

        Some(format!(
            "<parallel_windows>\n\
             当前处于多聊天窗口并行模式，你所在的是「{}」（会话 #{}）。以下其他聊天窗口/会话正在同一台电脑上同时存在：\n\
             {}\n\
             多窗口协作与防冲突原则：\n\
             1. 彼此独立完成各自窗口的任务，不要去关闭、打断或覆盖其他窗口正在进行的任务和文件；\n\
             2. 独占型系统资源（浏览器操控、桌面窗口与键鼠操控、同一代码工作区的直接修改、桌面整理方案）同一时刻只能由一个窗口使用；若另一窗口正在占用，请勿抢占，先完成不依赖该资源的步骤或提醒用户等待对方完成；\n\
             3. 纯只读查询、独立目录文件处理、独立命令和对话分析可完全并行，不受其他窗口影响。\n\
             </parallel_windows>",
            my_title,
            session_id,
            peer_lines.join("\n")
        ))
    }
}

fn summarize_goal(raw: &str) -> String {
    let first = raw
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .trim_start_matches(crate::chat_queue::EVENT_PREFIX)
        .trim();
    let chars: Vec<char> = first.chars().collect();
    if chars.len() > 42 {
        format!("{}…", chars[..42].iter().collect::<String>())
    } else {
        first.to_string()
    }
}

/// 根据工具名与参数判定是否需要申请独占型共享资源租约。
pub fn required_resource(
    tool_name: &str,
    args: &Value,
    bound_workspace_root: Option<&str>,
) -> Option<ResourceKind> {
    if tool_name.starts_with("browser_") {
        if matches!(
            tool_name,
            "browser_status" | "browser_capabilities" | "browser_list_recipes"
        ) {
            return None;
        }
        return Some(ResourceKind::Browser);
    }

    if tool_name == "desktop_window" {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("list");
        if action == "list" {
            return None;
        }
        return Some(ResourceKind::DesktopInput);
    }

    if tool_name == "desktop_action" {
        let action = args.get("action").and_then(Value::as_str).unwrap_or("");
        let has_mutating_steps = args
            .get("steps")
            .and_then(Value::as_array)
            .is_some_and(|steps| {
                steps.iter().any(|s| {
                    !matches!(
                        s.get("action").and_then(Value::as_str).unwrap_or(""),
                        "read" | "locate" | "wait"
                    )
                })
            });
        if matches!(action, "read" | "locate" | "wait") && !has_mutating_steps {
            return None;
        }
        return Some(ResourceKind::DesktopInput);
    }

    if matches!(tool_name, "propose_organization" | "propose_organize_plan") {
        return Some(ResourceKind::DesktopOrganize);
    }

    if tool_name == "delegate_to_agent" {
        let isolation = args
            .get("isolation")
            .and_then(Value::as_str)
            .unwrap_or("");
        if isolation.eq_ignore_ascii_case("worktree") {
            return None;
        }
        let root = args
            .get("root")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .or(bound_workspace_root);
        if let Some(root) = root {
            return Some(ResourceKind::WorkspaceWrite(normalize_path(root)));
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prevents_binding_same_session_in_two_windows() {
        let reg = ChatWindowRegistry::new();
        assert!(reg.bind_window("chat", 1).is_ok());
        assert!(reg.bind_window("chat-2", 2).is_ok());
        assert_eq!(reg.bind_window("chat-2", 1), Err("chat".to_string()));
        // Rebinding the same window to its own session or another free session works.
        assert!(reg.bind_window("chat-2", 2).is_ok());
        assert!(reg.bind_window("chat-2", 3).is_ok());
        // Now session 2 is free for chat.
        assert!(reg.bind_window("chat", 2).is_ok());
    }

    #[test]
    fn exclusive_resource_blocks_peer_while_running_and_releases_on_finish() {
        let reg = ChatWindowRegistry::new();
        reg.bind_window("chat", 10).unwrap();
        reg.bind_window("chat-2", 20).unwrap();
        reg.set_turn_started(10, "打开网站提交表单", None);
        reg.set_turn_started(20, "帮我查网页资料", None);

        assert!(reg.claim_resource(10, ResourceKind::Browser).is_ok());
        // Same session can re-claim smoothly.
        assert!(reg.claim_resource(10, ResourceKind::Browser).is_ok());
        // Peer session is blocked with structured conflict info.
        let conflict = reg.claim_resource(20, ResourceKind::Browser).unwrap_err();
        assert_eq!(conflict.holder_session_id, 10);
        assert_eq!(conflict.holder_window_title, "窗口 1");
        assert!(conflict.to_tool_result()["error"]
            .as_str()
            .unwrap()
            .contains("浏览器操控"));

        // Different resource is not blocked!
        assert!(reg.claim_resource(20, ResourceKind::DesktopInput).is_ok());

        // Finishing session 10 automatically frees Browser for session 20.
        reg.set_turn_finished(10);
        assert!(reg.claim_resource(20, ResourceKind::Browser).is_ok());
    }

    #[test]
    fn required_resource_distinguishes_readonly_and_mutating_tools() {
        assert_eq!(
            required_resource("browser_status", &json!({}), None),
            None
        );
        assert_eq!(
            required_resource("browser_action", &json!({"action": "click"}), None),
            Some(ResourceKind::Browser)
        );
        assert_eq!(
            required_resource("desktop_window", &json!({"action": "list"}), None),
            None
        );
        assert_eq!(
            required_resource("desktop_window", &json!({"action": "focus"}), None),
            Some(ResourceKind::DesktopInput)
        );
        assert_eq!(
            required_resource("desktop_action", &json!({"action": "read"}), None),
            None
        );
        assert_eq!(
            required_resource("desktop_action", &json!({"action": "click"}), None),
            Some(ResourceKind::DesktopInput)
        );
        assert_eq!(
            required_resource("delegate_to_agent", &json!({"isolation": "worktree"}), Some("D:/repo")),
            None
        );
        assert_eq!(
            required_resource("delegate_to_agent", &json!({}), Some("D:\\Repo\\")),
            Some(ResourceKind::WorkspaceWrite("d:/repo".into()))
        );
    }

    #[test]
    fn peer_context_note_lists_other_windows_and_omits_when_single() {
        let path = std::env::temp_dir().join(format!(
            "shiguang-chat-win-{}.db",
            uuid::Uuid::new_v4()
        ));
        let db = Db::new(&path).unwrap();
        let s1 = db.current_session_id().unwrap();
        let s2 = db.create_session().unwrap();
        let reg = ChatWindowRegistry::new();
        reg.bind_window("chat", s1).unwrap();
        assert!(reg.peer_context_note(s1, &db).is_none());

        reg.bind_window("chat-2", s2).unwrap();
        reg.set_turn_started(s1, "整理本周报表并上传", None);
        reg.set_current_tool(s1, Some("browser_action".into()));
        reg.claim_resource(s1, ResourceKind::Browser).unwrap();

        let note = reg.peer_context_note(s2, &db).unwrap();
        assert!(note.contains("<parallel_windows>"));
        assert!(note.contains("窗口 2"));
        assert!(note.contains("窗口 1"));
        assert!(note.contains("整理本周报表并上传"));
        assert!(note.contains("浏览器操控"));

        drop(db);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("db-wal"));
        let _ = std::fs::remove_file(path.with_extension("db-shm"));
    }
}
