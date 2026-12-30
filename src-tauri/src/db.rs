use anyhow::{anyhow, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Mutex;

pub fn now_str() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

fn query_like_tokens(query: Option<&str>) -> Vec<String> {
    query
        .map(|value| {
            value
                .split_whitespace()
                .filter(|token| token.chars().count() >= 2)
                .take(8)
                .map(|token| format!("%{token}%"))
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Todo {
    pub id: i64,
    pub title: String,
    pub note: String,
    pub due_at: Option<String>,
    pub repeat_rule: String,
    pub priority: i64,
    pub status: String,
    pub reminded: bool,
    /// 提醒方式：notify=仅系统通知 / popup=弹窗 / popup_input=弹窗+输入框（内容发给 AI）
    pub remind_mode: String,
    pub created_at: String,
    pub done_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Rule {
    pub id: i64,
    pub name: String,
    pub match_type: String,
    pub pattern: String,
    pub target_folder: String,
    pub enabled: bool,
    pub approved: bool,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OperationLog {
    pub id: i64,
    pub batch_id: String,
    pub op_type: String,
    pub src_path: String,
    pub dst_path: String,
    pub undone: bool,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanCategory {
    pub name: String,
    /// "move"=移动到分类文件夹（默认）；"delete"=移入回收站。老数据无此字段，按 move 处理
    #[serde(default = "default_category_action")]
    pub action: String,
    #[serde(default)]
    pub target_folder: String,
    pub files: Vec<String>,
}

fn default_category_action() -> String {
    "move".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Plan {
    pub id: i64,
    pub summary: String,
    pub categories: Vec<PlanCategory>,
    pub status: String,
    pub batch_id: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BatchPath {
    pub src: String,
    pub dst: String,
    pub op_type: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BatchSummary {
    pub batch_id: String,
    pub created_at: String,
    pub count: i64,
    pub undone: bool,
    pub paths: Vec<BatchPath>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChatMsg {
    pub id: i64,
    pub role: String,
    pub content: String,
    pub created_at: String,
    #[serde(default)]
    pub meta_json: String,
}

/// 写在工具轮里、没有进入最终助手气泡的中间草稿。
#[derive(Debug, Clone)]
pub struct SessionDraftHit {
    pub tool_call_id: i64,
    pub request_message_id: i64,
    pub response_message_id: Option<i64>,
    pub tool_name: String,
    pub assistant_content: String,
}

/// 一次主代理工具调用。通过 request_message_id / response_message_id 与原聊天消息组成完整调用链。
#[derive(Debug, Clone, Serialize)]
pub struct ToolCallRecord {
    pub id: i64,
    pub session_id: i64,
    pub request_message_id: i64,
    pub response_message_id: Option<i64>,
    pub round_index: i64,
    pub call_index: i64,
    pub tool_call_id: String,
    pub tool_name: String,
    pub arguments_json: String,
    pub result_json: Option<String>,
    pub status: String,
    pub assistant_content: String,
    pub reasoning_content: String,
    pub started_at: String,
    pub completed_at: Option<String>,
    pub session_title: String,
    pub request_content: String,
    pub response_content: Option<String>,
}

/// 回放到下一轮 LLM messages 的精简工具记录（不含会话标题等展示字段）。
#[derive(Debug, Clone)]
pub struct ToolCallReplay {
    pub request_message_id: i64,
    pub round_index: i64,
    pub call_index: i64,
    pub tool_call_id: String,
    pub tool_name: String,
    pub arguments_json: String,
    pub result_json: Option<String>,
    pub status: String,
    pub assistant_content: String,
    pub reasoning_content: String,
}

fn tool_call_record_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ToolCallRecord> {
    Ok(ToolCallRecord {
        id: row.get(0)?,
        session_id: row.get(1)?,
        request_message_id: row.get(2)?,
        response_message_id: row.get(3)?,
        round_index: row.get(4)?,
        call_index: row.get(5)?,
        tool_call_id: row.get(6)?,
        tool_name: row.get(7)?,
        arguments_json: row.get(8)?,
        result_json: row.get(9)?,
        status: row.get(10)?,
        assistant_content: row.get(11)?,
        reasoning_content: row.get(12)?,
        started_at: row.get(13)?,
        completed_at: row.get(14)?,
        session_title: row.get(15)?,
        request_content: row.get(16)?,
        response_content: row.get(17)?,
    })
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct LlmUsageTotals {
    pub requests: i64,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub total_tokens: i64,
    pub cache_hit_tokens: i64,
    pub cache_miss_tokens: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct LlmUsageBySource {
    pub source: String,
    pub requests: i64,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub total_tokens: i64,
    pub cache_hit_tokens: i64,
    pub cache_miss_tokens: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct LlmUsageDay {
    pub day: String,
    pub requests: i64,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub total_tokens: i64,
    pub cache_hit_tokens: i64,
    pub cache_miss_tokens: i64,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct LlmUsagePeriod {
    pub totals: LlmUsageTotals,
    pub by_source: Vec<LlmUsageBySource>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LlmUsageSnapshot {
    pub today: LlmUsagePeriod,
    pub last_7d: LlmUsagePeriod,
    pub all: LlmUsagePeriod,
    pub daily: Vec<LlmUsageDay>,
    pub recent: Vec<LlmUsageRequest>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LlmUsageRequest {
    pub id: i64,
    pub source: String,
    pub model: String,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub total_tokens: i64,
    pub cache_hit_tokens: i64,
    pub cache_miss_tokens: i64,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionInfo {
    pub id: i64,
    pub title: String,
    pub created_at: String,
    pub updated_at: String,
    pub msg_count: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Workflow {
    pub id: i64,
    pub site: String,
    pub title: String,
    pub keywords: String,
    pub steps: String,
    pub use_count: i64,
    pub updated_at: String,
}

/// 可直接执行的自动化流程。它和 Skill 不同：Skill 是 AI 的方法说明，
/// Workflow 是用户保存的、可手动或按计划触发的一次具体工作。
#[derive(Debug, Clone, Serialize)]
pub struct AutomationWorkflow {
    pub id: i64,
    pub name: String,
    pub description: String,
    pub prompt: String,
    pub schedule_rule: String,
    pub next_run_at: Option<String>,
    pub enabled: bool,
    pub run_count: i64,
    pub last_run_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// 经验证的浏览器操作配方：保存站点特征和声明式动作，不保存任意页面脚本或隐私内容。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowserRecipe {
    pub id: i64,
    pub name: String,
    pub site_pattern: String,
    pub goal: String,
    pub recipe_json: String,
    pub verification_json: String,
    pub success_count: i64,
    pub failure_count: i64,
    pub last_used_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

fn browser_recipe_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<BrowserRecipe> {
    Ok(BrowserRecipe {
        id: row.get(0)?,
        name: row.get(1)?,
        site_pattern: row.get(2)?,
        goal: row.get(3)?,
        recipe_json: row.get(4)?,
        verification_json: row.get(5)?,
        success_count: row.get(6)?,
        failure_count: row.get(7)?,
        last_used_at: row.get(8)?,
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
    })
}

fn automation_workflow_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<AutomationWorkflow> {
    Ok(AutomationWorkflow {
        id: row.get(0)?,
        name: row.get(1)?,
        description: row.get(2)?,
        prompt: row.get(3)?,
        schedule_rule: row.get(4)?,
        next_run_at: row.get(5)?,
        enabled: row.get::<_, i32>(6)? != 0,
        run_count: row.get(7)?,
        last_run_at: row.get(8)?,
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
    })
}

/// 个人信息自由条目（AI 在聊天中维护，用户也可在设置页手动管理）
#[derive(Debug, Clone, Serialize)]
pub struct ProfileEntry {
    pub id: i64,
    pub label: String,
    pub content: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolRegistryEntry {
    pub name: String,
    pub category: String,
    pub definition: serde_json::Value,
    pub executor_kind: String,
    pub executor_config: serde_json::Value,
    pub enabled: bool,
    pub source: String,
    pub revision: i64,
    pub updated_at: String,
}

pub struct Db {
    conn: Mutex<Connection>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DelegationTask {
    pub id: String,
    pub title: String,
    pub origin: String,
    pub status: String,
    pub question: Option<String>,
    pub result: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DelegationMessage {
    pub id: i64,
    pub task_id: String,
    pub role: String,
    pub content: String,
    pub created_at: String,
}

#[cfg(test)]
mod delegation_store_tests {
    use super::*;

    #[test]
    fn delegated_history_is_independent_and_recovers_running_tasks() {
        let path = std::env::temp_dir().join(format!("shiguang-delegation-{}.db", uuid::Uuid::new_v4()));
        let db = Db::new(&path).unwrap();
        let main = db.current_session_id().unwrap();
        db.save_chat(main, "user", "主聊天内容").unwrap();
        let one = db.create_delegation("任务一", "Codex", "查找资料").unwrap();
        let two = db.create_delegation("任务二", "Cursor", "分析方案").unwrap();
        db.append_delegation_message(&one.id, "shiguang", "需要项目版本").unwrap();
        db.set_delegation_state(&one.id, "waiting_peer", Some("需要项目版本"), None).unwrap();
        assert_eq!(db.delegation_messages(&one.id).unwrap().len(), 2);
        assert_eq!(db.delegation_messages(&two.id).unwrap().len(), 1);
        assert_eq!(db.load_chat(main, 10).unwrap().len(), 1);
        db.recover_delegations().unwrap();
        assert_eq!(db.get_delegation(&one.id).unwrap().unwrap().status, "waiting_peer");
        assert_eq!(db.get_delegation(&two.id).unwrap().unwrap().status, "blocked");
        drop(db);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("db-wal"));
        let _ = std::fs::remove_file(path.with_extension("db-shm"));
    }
}

impl Db {
    pub fn set_delegation_agent(&self, id: &str, role: &str, session_id: i64) -> Result<()> {
        self.conn.lock().unwrap().execute("INSERT INTO delegation_agents(task_id,role,session_id) VALUES(?1,?2,?3)", params![id,role,session_id])?;
        Ok(())
    }

    pub fn delegation_agent(&self, id: &str) -> Result<Option<(String, i64)>> {
        self.conn.lock().unwrap().query_row("SELECT role,session_id FROM delegation_agents WHERE task_id=?1", params![id], |row| Ok((row.get(0)?,row.get(1)?))).optional().map_err(Into::into)
    }

    pub fn create_delegation(&self, title: &str, origin: &str, initial: &str) -> Result<DelegationTask> {
        let id = uuid::Uuid::new_v4().to_string();
        let now = now_str();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO delegation_tasks(id,title,origin,status,created_at,updated_at) VALUES(?1,?2,?3,'running',?4,?4)",
            params![id, title, origin, now],
        )?;
        conn.execute(
            "INSERT INTO delegation_messages(task_id,role,content,created_at) VALUES(?1,?2,?3,?4)",
            params![id, if origin == "用户" { "user" } else { "external" }, initial, now],
        )?;
        drop(conn);
        self.get_delegation(&id)?.ok_or_else(|| anyhow!("委托任务创建失败"))
    }

    pub fn get_delegation(&self, id: &str) -> Result<Option<DelegationTask>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id,title,origin,status,question,result,created_at,updated_at FROM delegation_tasks WHERE id=?1",
            params![id],
            |r| Ok(DelegationTask { id:r.get(0)?, title:r.get(1)?, origin:r.get(2)?, status:r.get(3)?, question:r.get(4)?, result:r.get(5)?, created_at:r.get(6)?, updated_at:r.get(7)? }),
        ).optional().map_err(Into::into)
    }

    pub fn list_delegations(&self) -> Result<Vec<DelegationTask>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT id,title,origin,status,question,result,created_at,updated_at FROM delegation_tasks ORDER BY updated_at DESC LIMIT 200")?;
        let rows = stmt.query_map([], |r| Ok(DelegationTask { id:r.get(0)?, title:r.get(1)?, origin:r.get(2)?, status:r.get(3)?, question:r.get(4)?, result:r.get(5)?, created_at:r.get(6)?, updated_at:r.get(7)? }))?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    pub fn delegation_messages(&self, id: &str) -> Result<Vec<DelegationMessage>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT id,task_id,role,content,created_at FROM delegation_messages WHERE task_id=?1 ORDER BY id")?;
        let rows = stmt.query_map(params![id], |r| Ok(DelegationMessage { id:r.get(0)?, task_id:r.get(1)?, role:r.get(2)?, content:r.get(3)?, created_at:r.get(4)? }))?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    pub fn append_delegation_message(&self, id: &str, role: &str, content: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let now = now_str();
        conn.execute("INSERT INTO delegation_messages(task_id,role,content,created_at) VALUES(?1,?2,?3,?4)", params![id, role, content, now])?;
        conn.execute("UPDATE delegation_tasks SET updated_at=?2 WHERE id=?1", params![id, now])?;
        Ok(())
    }

    pub fn delegation_model_messages(&self, id: &str) -> Result<Vec<serde_json::Value>> {
        let conn = self.conn.lock().unwrap();
        let raw: String = conn.query_row("SELECT model_messages_json FROM delegation_tasks WHERE id=?1", params![id], |r| r.get(0))?;
        Ok(serde_json::from_str(&raw)?)
    }

    pub fn save_delegation_model_messages(&self, id: &str, messages: &[serde_json::Value]) -> Result<()> {
        let raw = serde_json::to_string(messages)?;
        let conn = self.conn.lock().unwrap();
        conn.execute("UPDATE delegation_tasks SET model_messages_json=?2,updated_at=?3 WHERE id=?1", params![id, raw, now_str()])?;
        Ok(())
    }

    pub fn set_delegation_state(&self, id: &str, status: &str, question: Option<&str>, result: Option<&str>) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("UPDATE delegation_tasks SET status=?2,question=?3,result=?4,updated_at=?5 WHERE id=?1", params![id, status, question, result, now_str()])?;
        Ok(())
    }

    pub fn recover_delegations(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let now = now_str();
        conn.execute(
            "UPDATE delegation_tasks SET status='blocked',result='拾光上次退出时任务仍在运行；补充意见后可继续',updated_at=?1 WHERE status='running'",
            params![now],
        )?;
        Ok(())
    }
}

impl Db {
    pub fn new(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path).context("打开数据库失败")?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")?;
        let db = Self {
            conn: Mutex::new(conn),
        };
        db.migrate()?;
        Ok(db)
    }

    fn migrate(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS todos(
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              title TEXT NOT NULL,
              note TEXT NOT NULL DEFAULT '',
              due_at TEXT,
              repeat_rule TEXT NOT NULL DEFAULT 'none',
              priority INTEGER NOT NULL DEFAULT 1,
              status TEXT NOT NULL DEFAULT 'pending',
              reminded INTEGER NOT NULL DEFAULT 0,
              remind_mode TEXT NOT NULL DEFAULT 'notify',
              created_at TEXT NOT NULL,
              done_at TEXT
            );
            CREATE TABLE IF NOT EXISTS rules(
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              name TEXT NOT NULL,
              match_type TEXT NOT NULL,
              pattern TEXT NOT NULL,
              target_folder TEXT NOT NULL,
              enabled INTEGER NOT NULL DEFAULT 1,
              approved INTEGER NOT NULL DEFAULT 1,
              created_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS operation_logs(
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              batch_id TEXT NOT NULL,
              op_type TEXT NOT NULL,
              src_path TEXT NOT NULL,
              dst_path TEXT NOT NULL,
              undone INTEGER NOT NULL DEFAULT 0,
              created_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS plans(
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              summary TEXT NOT NULL DEFAULT '',
              plan_json TEXT NOT NULL,
              status TEXT NOT NULL DEFAULT 'pending',
              batch_id TEXT,
              created_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS settings(
              key TEXT PRIMARY KEY,
              value TEXT NOT NULL DEFAULT ''
            );
            CREATE TABLE IF NOT EXISTS tool_registry(
              name TEXT PRIMARY KEY,
              category TEXT NOT NULL DEFAULT 'other',
              definition_json TEXT NOT NULL,
              executor_kind TEXT NOT NULL DEFAULT 'builtin'
                CHECK(executor_kind IN ('builtin', 'browser_action', 'alias')),
              executor_config_json TEXT NOT NULL DEFAULT '{}',
              enabled INTEGER NOT NULL DEFAULT 1,
              source TEXT NOT NULL DEFAULT 'builtin',
              revision INTEGER NOT NULL DEFAULT 1,
              created_at TEXT NOT NULL,
              updated_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_tool_registry_enabled_category
              ON tool_registry(enabled, category, name);
            CREATE TABLE IF NOT EXISTS chat_messages(
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              role TEXT NOT NULL,
              content TEXT NOT NULL,
              created_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS chat_sessions(
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              title TEXT NOT NULL DEFAULT '新会话',
              created_at TEXT NOT NULL,
              updated_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS delegation_tasks(
              id TEXT PRIMARY KEY,
              title TEXT NOT NULL,
              origin TEXT NOT NULL,
              status TEXT NOT NULL,
              question TEXT,
              result TEXT,
              model_messages_json TEXT NOT NULL DEFAULT '[]',
              created_at TEXT NOT NULL,
              updated_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS delegation_messages(
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              task_id TEXT NOT NULL REFERENCES delegation_tasks(id) ON DELETE CASCADE,
              role TEXT NOT NULL,
              content TEXT NOT NULL,
              created_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_delegation_messages_task ON delegation_messages(task_id, id);
            CREATE TABLE IF NOT EXISTS delegation_agents(
              task_id TEXT PRIMARY KEY REFERENCES delegation_tasks(id) ON DELETE CASCADE,
              role TEXT NOT NULL,
              session_id INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS session_compacts(
              session_id INTEGER PRIMARY KEY,
              cover_until_id INTEGER NOT NULL,
              summary TEXT NOT NULL,
              created_at TEXT NOT NULL,
              FOREIGN KEY(session_id) REFERENCES chat_sessions(id) ON DELETE CASCADE
            );
            CREATE TABLE IF NOT EXISTS chat_tool_calls(
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              session_id INTEGER NOT NULL,
              request_message_id INTEGER NOT NULL,
              response_message_id INTEGER,
              round_index INTEGER NOT NULL,
              call_index INTEGER NOT NULL,
              tool_call_id TEXT NOT NULL,
              tool_name TEXT NOT NULL,
              arguments_json TEXT NOT NULL,
              result_json TEXT,
              status TEXT NOT NULL CHECK(status IN ('running', 'done', 'error')),
              assistant_content TEXT NOT NULL DEFAULT '',
              reasoning_content TEXT NOT NULL DEFAULT '',
              started_at TEXT NOT NULL,
              completed_at TEXT,
              FOREIGN KEY(session_id) REFERENCES chat_sessions(id) ON DELETE CASCADE,
              FOREIGN KEY(request_message_id) REFERENCES chat_messages(id) ON DELETE CASCADE,
              FOREIGN KEY(response_message_id) REFERENCES chat_messages(id) ON DELETE SET NULL,
              UNIQUE(request_message_id, round_index, call_index)
            );
            CREATE INDEX IF NOT EXISTS idx_chat_tool_calls_session_id
              ON chat_tool_calls(session_id, id);
            CREATE INDEX IF NOT EXISTS idx_chat_tool_calls_request_message_id
              ON chat_tool_calls(request_message_id, round_index, call_index);
            CREATE INDEX IF NOT EXISTS idx_chat_tool_calls_tool_name
              ON chat_tool_calls(tool_name, id);
            CREATE TABLE IF NOT EXISTS workflows(
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              site TEXT NOT NULL DEFAULT '',
              title TEXT NOT NULL,
              keywords TEXT NOT NULL DEFAULT '',
              steps TEXT NOT NULL,
              use_count INTEGER NOT NULL DEFAULT 0,
              source_session_id INTEGER,
              created_at TEXT NOT NULL,
              updated_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS automation_workflows(
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              name TEXT NOT NULL UNIQUE,
              description TEXT NOT NULL DEFAULT '',
              prompt TEXT NOT NULL,
              schedule_rule TEXT NOT NULL DEFAULT 'manual',
              next_run_at TEXT,
              enabled INTEGER NOT NULL DEFAULT 1,
              run_count INTEGER NOT NULL DEFAULT 0,
              last_run_at TEXT,
              created_at TEXT NOT NULL,
              updated_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_automation_workflows_due
              ON automation_workflows(enabled, next_run_at);
            CREATE TABLE IF NOT EXISTS browser_recipes(
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              name TEXT NOT NULL UNIQUE,
              site_pattern TEXT NOT NULL,
              goal TEXT NOT NULL,
              recipe_json TEXT NOT NULL,
              verification_json TEXT NOT NULL DEFAULT '{}',
              success_count INTEGER NOT NULL DEFAULT 0,
              failure_count INTEGER NOT NULL DEFAULT 0,
              last_used_at TEXT,
              created_at TEXT NOT NULL,
              updated_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_browser_recipes_site ON browser_recipes(site_pattern);
            CREATE TABLE IF NOT EXISTS profile_entries(
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              label TEXT NOT NULL UNIQUE,
              content TEXT NOT NULL DEFAULT '',
              created_at TEXT NOT NULL,
              updated_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS llm_usage(
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              source TEXT NOT NULL,
              model TEXT NOT NULL DEFAULT '',
              prompt_tokens INTEGER NOT NULL DEFAULT 0,
              completion_tokens INTEGER NOT NULL DEFAULT 0,
              total_tokens INTEGER NOT NULL DEFAULT 0,
              cache_hit_tokens INTEGER NOT NULL DEFAULT 0,
              cache_miss_tokens INTEGER NOT NULL DEFAULT 0,
              created_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_llm_usage_created_at
              ON llm_usage(created_at);
            CREATE INDEX IF NOT EXISTS idx_llm_usage_source
              ON llm_usage(source, created_at);
            CREATE TABLE IF NOT EXISTS workspaces(
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              name TEXT NOT NULL UNIQUE,
              root TEXT NOT NULL,
              data_json TEXT NOT NULL DEFAULT '{}',
              last_used_at TEXT,
              created_at TEXT NOT NULL,
              updated_at TEXT NOT NULL,
              favorite INTEGER NOT NULL DEFAULT 0,
              group_name TEXT NOT NULL DEFAULT '',
              archived INTEGER NOT NULL DEFAULT 0,
              default_tool_id INTEGER
            );
            CREATE TABLE IF NOT EXISTS session_workspaces(
              session_id INTEGER PRIMARY KEY,
              workspace_id INTEGER NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE
            );
            CREATE TABLE IF NOT EXISTS agent_runs(
              id TEXT PRIMARY KEY,
              agent TEXT NOT NULL,
              workspace_id INTEGER,
              session_id INTEGER NOT NULL DEFAULT 0,
              title TEXT NOT NULL,
              root TEXT NOT NULL,
              mode TEXT NOT NULL,
              status TEXT NOT NULL,
              data_json TEXT NOT NULL DEFAULT '{}',
              created_at TEXT NOT NULL,
              updated_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS agent_run_events(
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              run_id TEXT NOT NULL REFERENCES agent_runs(id) ON DELETE CASCADE,
              kind TEXT NOT NULL,
              content TEXT NOT NULL,
              created_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_agent_run_events_run ON agent_run_events(run_id, id);
            CREATE TABLE IF NOT EXISTS deepseek_files(
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              local_path TEXT NOT NULL,
              file_size INTEGER NOT NULL,
              modified_secs INTEGER NOT NULL,
              purpose TEXT NOT NULL,
              file_id TEXT NOT NULL,
              filename TEXT NOT NULL,
              created_at TEXT NOT NULL,
              UNIQUE(local_path, file_size, modified_secs, purpose)
            );
            "#,
        )?;

        // 老库迁移：chat_messages 增加 session_id / meta_json 列
        let cols: Vec<String> = {
            let mut stmt = conn.prepare("PRAGMA table_info(chat_messages)")?;
            let collected: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(1))?
                .filter_map(|r| r.ok())
                .collect();
            collected
        };
        if !cols.iter().any(|c| c == "session_id") {
            conn.execute_batch(
                "ALTER TABLE chat_messages ADD COLUMN session_id INTEGER NOT NULL DEFAULT 0;",
            )?;
        }
        if !cols.iter().any(|c| c == "meta_json") {
            conn.execute_batch(
                "ALTER TABLE chat_messages ADD COLUMN meta_json TEXT NOT NULL DEFAULT '{}';",
            )?;
        }
        // Preserve reasoning content needed to reconstruct provider-specific tool rounds.
        let tool_call_cols: Vec<String> = {
            let mut stmt = conn.prepare("PRAGMA table_info(chat_tool_calls)")?;
            let collected = stmt
                .query_map([], |r| r.get::<_, String>(1))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            collected
        };
        if !tool_call_cols.iter().any(|c| c == "reasoning_content") {
            conn.execute_batch(
                "ALTER TABLE chat_tool_calls
                 ADD COLUMN reasoning_content TEXT NOT NULL DEFAULT '';",
            )?;
        }
        // 老库迁移：todos 增加 remind_mode 列
        let todo_cols: Vec<String> = {
            let mut stmt = conn.prepare("PRAGMA table_info(todos)")?;
            let collected: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(1))?
                .filter_map(|r| r.ok())
                .collect();
            collected
        };
        if !todo_cols.iter().any(|c| c == "remind_mode") {
            conn.execute_batch(
                "ALTER TABLE todos ADD COLUMN remind_mode TEXT NOT NULL DEFAULT 'notify';",
            )?;
        }
        if !todo_cols.iter().any(|c| c == "sync_id") {
            conn.execute_batch("ALTER TABLE todos ADD COLUMN sync_id TEXT NOT NULL DEFAULT '';")?;
        }
        {
            let missing_ids: Vec<i64> = {
                let mut stmt = conn.prepare("SELECT id FROM todos WHERE sync_id='' OR sync_id IS NULL")?;
                let rows: Vec<i64> = stmt
                    .query_map([], |r| r.get(0))?
                    .filter_map(|r| r.ok())
                    .collect();
                rows
            };
            for tid in missing_ids {
                let sid = uuid::Uuid::new_v4().to_string();
                let _ = conn.execute("UPDATE todos SET sync_id=?1 WHERE id=?2", params![sid, tid]);
            }
        }
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS cloud_sync_meta(
              key TEXT PRIMARY KEY,
              value TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS cloud_sync_outbox(
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              namespace TEXT NOT NULL,
              entity_id TEXT NOT NULL,
              op TEXT NOT NULL,
              payload_json TEXT NOT NULL DEFAULT '',
              updated_at TEXT NOT NULL,
              UNIQUE(namespace, entity_id)
            );
            CREATE TABLE IF NOT EXISTS cloud_cli_tools(
              id TEXT PRIMARY KEY,
              spec_json TEXT NOT NULL,
              updated_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS cloud_cli_secrets(
              tool_id TEXT PRIMARY KEY,
              secrets_json TEXT NOT NULL,
              updated_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS cloud_scheduled_jobs(
              id TEXT PRIMARY KEY,
              job_json TEXT NOT NULL,
              updated_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS cloud_job_runs(
              id TEXT PRIMARY KEY,
              job_id TEXT NOT NULL,
              run_json TEXT NOT NULL,
              started_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_cloud_job_runs_job ON cloud_job_runs(job_id, started_at DESC);
            CREATE TABLE IF NOT EXISTS startup_tasks(
              id TEXT PRIMARY KEY,
              task_json TEXT NOT NULL,
              updated_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS workspace_cli_tools(
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              name TEXT NOT NULL UNIQUE,
              command TEXT NOT NULL,
              enabled INTEGER NOT NULL DEFAULT 1
            );
            CREATE TABLE IF NOT EXISTS workspace_launch_history(
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              workspace_id INTEGER NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
              tool_id INTEGER NOT NULL REFERENCES workspace_cli_tools(id) ON DELETE CASCADE,
              command TEXT NOT NULL,
              launched_at TEXT NOT NULL,
              proxy_enabled INTEGER NOT NULL DEFAULT 0,
              proxy_url TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_ws_launch_history_at
              ON workspace_launch_history(launched_at DESC);
            CREATE TABLE IF NOT EXISTS workspace_cli_sessions(
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              workspace_id INTEGER NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
              tool_id INTEGER NOT NULL REFERENCES workspace_cli_tools(id) ON DELETE CASCADE,
              title TEXT NOT NULL,
              source_path TEXT NOT NULL,
              updated_at TEXT NOT NULL,
              matched_by TEXT NOT NULL,
              UNIQUE(workspace_id, tool_id, source_path)
            );
            CREATE INDEX IF NOT EXISTS idx_ws_cli_sessions_updated
              ON workspace_cli_sessions(updated_at DESC);
            "#,
        )?;
        // 老库迁移：workspaces 增加 favorite / group_name / archived / default_tool_id 列
        {
            let ws_cols: Vec<String> = {
                let mut stmt = conn.prepare("PRAGMA table_info(workspaces)")?;
                let collected: Vec<String> = stmt
                    .query_map([], |r| r.get::<_, String>(1))?
                    .filter_map(|r| r.ok())
                    .collect();
                collected
            };
            if !ws_cols.iter().any(|c| c == "favorite") {
                conn.execute_batch(
                    "ALTER TABLE workspaces ADD COLUMN favorite INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
            if !ws_cols.iter().any(|c| c == "group_name") {
                conn.execute_batch(
                    "ALTER TABLE workspaces ADD COLUMN group_name TEXT NOT NULL DEFAULT '';",
                )?;
            }
            if !ws_cols.iter().any(|c| c == "archived") {
                conn.execute_batch(
                    "ALTER TABLE workspaces ADD COLUMN archived INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
            if !ws_cols.iter().any(|c| c == "default_tool_id") {
                conn.execute_batch(
                    "ALTER TABLE workspaces ADD COLUMN default_tool_id INTEGER REFERENCES workspace_cli_tools(id) ON DELETE SET NULL;",
                )?;
            }
            conn.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_workspaces_activity ON workspaces(archived, favorite, last_used_at, created_at);",
            )?;
        }
        // 首次初始化默认 CLI 工具清单（仅种一次，尊重用户后续删除）
        {
            let seeded: Option<String> = conn
                .query_row(
                    "SELECT value FROM settings WHERE key='workspace_cli_tools_seeded'",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            if seeded.as_deref() != Some("1") {
                for (name, command) in BUILTIN_WORKSPACE_CLI_TOOLS {
                    conn.execute(
                        "INSERT INTO workspace_cli_tools(name, command, enabled) VALUES(?1, ?2, 1)
                         ON CONFLICT(name) DO NOTHING",
                        params![name, command],
                    )?;
                }
                conn.execute(
                    "INSERT INTO settings(key, value) VALUES('workspace_cli_tools_seeded', '1')
                     ON CONFLICT(key) DO UPDATE SET value='1'",
                    [],
                )?;
            }
        }
        // 迁移前的存量消息归入「之前的会话」
        let orphan: i64 = conn.query_row(
            "SELECT COUNT(*) FROM chat_messages WHERE session_id=0",
            [],
            |r| r.get(0),
        )?;
        if orphan > 0 {
            conn.execute(
                "INSERT INTO chat_sessions(title, created_at, updated_at) VALUES('之前的会话', ?1, ?1)",
                params![now_str()],
            )?;
            let sid = conn.last_insert_rowid();
            conn.execute(
                "UPDATE chat_messages SET session_id=?1 WHERE session_id=0",
                params![sid],
            )?;
        }
        let session_count: i64 =
            conn.query_row("SELECT COUNT(*) FROM chat_sessions", [], |r| r.get(0))?;
        if session_count == 0 {
            conn.execute(
                "INSERT INTO chat_sessions(title, created_at, updated_at) VALUES('新会话', ?1, ?1)",
                params![now_str()],
            )?;
        }
        // 确保 current_session_id 指向一个存在的会话
        let has_current: Option<String> = conn
            .query_row(
                "SELECT value FROM settings WHERE key='current_session_id'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        let current_valid = has_current
            .and_then(|v| v.parse::<i64>().ok())
            .map(|id| {
                conn.query_row(
                    "SELECT COUNT(*) FROM chat_sessions WHERE id=?1",
                    params![id],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap_or(0)
                    > 0
            })
            .unwrap_or(false);
        if !current_valid {
            let latest: Option<i64> = conn
                .query_row(
                    "SELECT id FROM chat_sessions ORDER BY updated_at DESC LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(id) = latest {
                conn.execute(
                    "INSERT INTO settings(key, value) VALUES('current_session_id', ?1)
                     ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                    params![id.to_string()],
                )?;
            }
        }
        Ok(())
    }

    // ---------- settings ----------

    pub fn get_setting(&self, key: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        let v = conn
            .query_row(
                "SELECT value FROM settings WHERE key=?1",
                params![key],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        Ok(v)
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO settings(key, value) VALUES(?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    // ---------- dynamic tool registry ----------

    /// 只补齐缺失的内建种子。已有记录由运行时数据管理，不在升级或重启时覆盖。
    pub fn seed_tool_registry(&self, entries: &[ToolRegistryEntry]) -> Result<usize> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let mut inserted = 0usize;
        for entry in entries {
            inserted += tx.execute(
                "INSERT OR IGNORE INTO tool_registry(
                   name, category, definition_json, executor_kind, executor_config_json,
                   enabled, source, revision, created_at, updated_at
                 ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
                params![
                    entry.name,
                    entry.category,
                    serde_json::to_string(&entry.definition)?,
                    entry.executor_kind,
                    serde_json::to_string(&entry.executor_config)?,
                    entry.enabled as i32,
                    entry.source,
                    entry.revision,
                    entry.updated_at,
                ],
            )?;
        }
        tx.commit()?;
        Ok(inserted)
    }

    pub fn enabled_tool_registry(&self) -> Result<Vec<ToolRegistryEntry>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT name, category, definition_json, executor_kind, executor_config_json,
                    enabled, source, revision, updated_at
             FROM tool_registry WHERE enabled=1 ORDER BY name",
        )?;
        let rows = stmt.query_map([], |row| {
            let definition_json: String = row.get(2)?;
            let executor_config_json: String = row.get(4)?;
            Ok(ToolRegistryEntry {
                name: row.get(0)?,
                category: row.get(1)?,
                definition: serde_json::from_str(&definition_json)
                    .unwrap_or(serde_json::Value::Null),
                executor_kind: row.get(3)?,
                executor_config: serde_json::from_str(&executor_config_json)
                    .unwrap_or_else(|_| serde_json::json!({})),
                enabled: row.get::<_, i32>(5)? != 0,
                source: row.get(6)?,
                revision: row.get(7)?,
                updated_at: row.get(8)?,
            })
        })?;
        Ok(rows.filter_map(|row| row.ok()).collect())
    }

    pub fn tool_registry_entry(&self, name: &str) -> Result<Option<ToolRegistryEntry>> {
        Ok(self
            .enabled_tool_registry()?
            .into_iter()
            .find(|entry| entry.name == name))
    }

    /// 管理端/迁移代码使用的完整覆盖写入。执行器类型受固定白名单约束，不能通过
    /// 注册表注入任意脚本或命令。
    pub fn put_tool_registry_entry(&self, entry: &ToolRegistryEntry) -> Result<()> {
        if !matches!(
            entry.executor_kind.as_str(),
            "builtin" | "browser_action" | "alias"
        ) {
            return Err(anyhow!("不支持的工具执行器: {}", entry.executor_kind));
        }
        let declared_name = entry
            .definition
            .pointer("/function/name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        if declared_name != entry.name {
            return Err(anyhow!("工具定义名称与注册键不一致"));
        }
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO tool_registry(
               name, category, definition_json, executor_kind, executor_config_json,
               enabled, source, revision, created_at, updated_at
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)
             ON CONFLICT(name) DO UPDATE SET
               category=excluded.category,
               definition_json=excluded.definition_json,
               executor_kind=excluded.executor_kind,
               executor_config_json=excluded.executor_config_json,
               enabled=excluded.enabled,
               source=excluded.source,
               revision=tool_registry.revision+1,
               updated_at=excluded.updated_at",
            params![
                entry.name,
                entry.category,
                serde_json::to_string(&entry.definition)?,
                entry.executor_kind,
                serde_json::to_string(&entry.executor_config)?,
                entry.enabled as i32,
                entry.source,
                entry.revision,
                now_str(),
            ],
        )?;
        Ok(())
    }

    // ---------- todos ----------

    fn row_to_todo(row: &rusqlite::Row) -> rusqlite::Result<Todo> {
        Ok(Todo {
            id: row.get(0)?,
            title: row.get(1)?,
            note: row.get(2)?,
            due_at: row.get(3)?,
            repeat_rule: row.get(4)?,
            priority: row.get(5)?,
            status: row.get(6)?,
            reminded: row.get(7)?,
            remind_mode: row.get(8)?,
            created_at: row.get(9)?,
            done_at: row.get(10)?,
        })
    }

    const TODO_COLS: &'static str =
        "id, title, note, due_at, repeat_rule, priority, status, reminded, remind_mode, created_at, done_at";

    pub fn insert_todo(
        &self,
        title: &str,
        note: &str,
        due_at: Option<&str>,
        repeat_rule: &str,
        priority: i64,
        remind_mode: &str,
    ) -> Result<Todo> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO todos(title, note, due_at, repeat_rule, priority, status, remind_mode, created_at)
             VALUES(?1, ?2, ?3, ?4, ?5, 'pending', ?6, ?7)",
            params![title, note, due_at, repeat_rule, priority, remind_mode, now_str()],
        )?;
        let id = conn.last_insert_rowid();
        let _ = conn.execute("UPDATE todos SET sync_id=?1 WHERE id=?2", params![uuid::Uuid::new_v4().to_string(), id]);
        let todo = conn.query_row(
            &format!("SELECT {} FROM todos WHERE id=?1", Self::TODO_COLS),
            params![id],
            Self::row_to_todo,
        )?;
        Ok(todo)
    }

    pub fn list_todos(&self, filter: &str) -> Result<Vec<Todo>> {
        let conn = self.conn.lock().unwrap();
        let where_clause = match filter {
            "done" => "WHERE status='done'",
            "all" => "",
            _ => "WHERE status='pending'",
        };
        let sql = format!(
            "SELECT {} FROM todos {} ORDER BY
               CASE WHEN due_at IS NULL THEN 1 ELSE 0 END,
               due_at ASC, priority DESC, id DESC",
            Self::TODO_COLS,
            where_clause
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], Self::row_to_todo)?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_todo(
        &self,
        id: i64,
        title: &str,
        note: &str,
        due_at: Option<&str>,
        repeat_rule: &str,
        priority: i64,
        remind_mode: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE todos SET title=?1, note=?2, due_at=?3, repeat_rule=?4, priority=?5, remind_mode=?6, reminded=0 WHERE id=?7",
            params![title, note, due_at, repeat_rule, priority, remind_mode, id],
        )?;
        Ok(())
    }

    pub fn set_todo_done(&self, id: i64, done: bool) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        if done {
            conn.execute(
                "UPDATE todos SET status='done', done_at=?1 WHERE id=?2",
                params![now_str(), id],
            )?;
        } else {
            conn.execute(
                "UPDATE todos SET status='pending', done_at=NULL, reminded=0 WHERE id=?1",
                params![id],
            )?;
        }
        Ok(())
    }

    pub fn delete_todo(&self, id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM todos WHERE id=?1", params![id])?;
        Ok(())
    }

    pub fn due_todos(&self, now: &str) -> Result<Vec<Todo>> {
        let conn = self.conn.lock().unwrap();
        let sql = format!(
            "SELECT {} FROM todos WHERE status='pending' AND reminded=0 AND due_at IS NOT NULL AND due_at <= ?1",
            Self::TODO_COLS
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![now], Self::row_to_todo)?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    pub fn mark_reminded(&self, id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("UPDATE todos SET reminded=1 WHERE id=?1", params![id])?;
        Ok(())
    }

    pub fn snooze(&self, id: i64, new_due: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE todos SET due_at=?1, reminded=0 WHERE id=?2",
            params![new_due, id],
        )?;
        Ok(())
    }

    // ---------- plans ----------

    fn parse_plan(
        id: i64,
        summary: String,
        plan_json: &str,
        status: String,
        batch_id: Option<String>,
        created_at: String,
    ) -> Plan {
        let categories: Vec<PlanCategory> = serde_json::from_str(plan_json).unwrap_or_default();
        Plan {
            id,
            summary,
            categories,
            status,
            batch_id,
            created_at,
        }
    }

    pub fn insert_plan(&self, summary: &str, categories: &[PlanCategory]) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        let plan_json = serde_json::to_string(categories)?;
        conn.execute(
            "INSERT INTO plans(summary, plan_json, status, created_at) VALUES(?1, ?2, 'pending', ?3)",
            params![summary, plan_json, now_str()],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn get_plan(&self, id: i64) -> Result<Plan> {
        let conn = self.conn.lock().unwrap();
        let row = conn.query_row(
            "SELECT id, summary, plan_json, status, batch_id, created_at FROM plans WHERE id=?1",
            params![id],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, String>(5)?,
                ))
            },
        )?;
        Ok(Self::parse_plan(row.0, row.1, &row.2, row.3, row.4, row.5))
    }

    pub fn pending_plan(&self) -> Result<Option<Plan>> {
        let conn = self.conn.lock().unwrap();
        let row = conn
            .query_row(
                "SELECT id, summary, plan_json, status, batch_id, created_at FROM plans
                 WHERE status='pending' ORDER BY id DESC LIMIT 1",
                [],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, String>(5)?,
                    ))
                },
            )
            .optional()?;
        Ok(row.map(|r| Self::parse_plan(r.0, r.1, &r.2, r.3, r.4, r.5)))
    }

    pub fn set_plan_status(&self, id: i64, status: &str, batch_id: Option<&str>) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE plans SET status=?1, batch_id=?2 WHERE id=?3",
            params![status, batch_id, id],
        )?;
        Ok(())
    }

    pub fn cancel_pending_plans(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE plans SET status='cancelled' WHERE status='pending'",
            [],
        )?;
        Ok(())
    }

    // ---------- operation logs ----------

    pub fn insert_log(&self, batch_id: &str, op_type: &str, src: &str, dst: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO operation_logs(batch_id, op_type, src_path, dst_path, created_at)
             VALUES(?1, ?2, ?3, ?4, ?5)",
            params![batch_id, op_type, src, dst, now_str()],
        )?;
        Ok(())
    }

    pub fn list_batches(&self) -> Result<Vec<BatchSummary>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT batch_id, MIN(created_at), COUNT(*), SUM(undone)
             FROM operation_logs GROUP BY batch_id ORDER BY MAX(id) DESC LIMIT 100",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Option<i64>>(3)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows.flatten() {
            let (batch_id, created_at, count, undone_sum) = row;
            let mut ps = conn.prepare(
                "SELECT src_path, dst_path, op_type FROM operation_logs WHERE batch_id=?1 ORDER BY id",
            )?;
            let paths: Vec<BatchPath> = ps
                .query_map(params![batch_id], |r| {
                    Ok(BatchPath {
                        src: r.get(0)?,
                        dst: r.get(1)?,
                        op_type: r.get(2)?,
                    })
                })?
                .filter_map(|r| r.ok())
                .collect();
            out.push(BatchSummary {
                batch_id,
                created_at,
                count,
                undone: undone_sum.unwrap_or(0) >= count,
                paths,
            });
        }
        Ok(out)
    }

    pub fn logs_for_batch(&self, batch_id: &str) -> Result<Vec<OperationLog>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, batch_id, op_type, src_path, dst_path, undone, created_at
             FROM operation_logs WHERE batch_id=?1 ORDER BY id DESC",
        )?;
        let rows = stmt.query_map(params![batch_id], |r| {
            Ok(OperationLog {
                id: r.get(0)?,
                batch_id: r.get(1)?,
                op_type: r.get(2)?,
                src_path: r.get(3)?,
                dst_path: r.get(4)?,
                undone: r.get(5)?,
                created_at: r.get(6)?,
            })
        })?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    pub fn mark_batch_undone(&self, batch_id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE operation_logs SET undone=1 WHERE batch_id=?1",
            params![batch_id],
        )?;
        Ok(())
    }

    // ---------- rules ----------

    fn row_to_rule(row: &rusqlite::Row) -> rusqlite::Result<Rule> {
        Ok(Rule {
            id: row.get(0)?,
            name: row.get(1)?,
            match_type: row.get(2)?,
            pattern: row.get(3)?,
            target_folder: row.get(4)?,
            enabled: row.get(5)?,
            approved: row.get(6)?,
            created_at: row.get(7)?,
        })
    }

    const RULE_COLS: &'static str =
        "id, name, match_type, pattern, target_folder, enabled, approved, created_at";

    pub fn list_rules(&self) -> Result<Vec<Rule>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT {} FROM rules ORDER BY id DESC",
            Self::RULE_COLS
        ))?;
        let rows = stmt.query_map([], Self::row_to_rule)?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    pub fn list_active_rules(&self) -> Result<Vec<Rule>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT {} FROM rules WHERE enabled=1 AND approved=1 ORDER BY id",
            Self::RULE_COLS
        ))?;
        let rows = stmt.query_map([], Self::row_to_rule)?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    pub fn upsert_rule(
        &self,
        id: Option<i64>,
        name: &str,
        match_type: &str,
        pattern: &str,
        target_folder: &str,
    ) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        if let Some(id) = id {
            conn.execute(
                "UPDATE rules SET name=?1, match_type=?2, pattern=?3, target_folder=?4 WHERE id=?5",
                params![name, match_type, pattern, target_folder, id],
            )?;
            Ok(id)
        } else {
            conn.execute(
                "INSERT INTO rules(name, match_type, pattern, target_folder, enabled, approved, created_at)
                 VALUES(?1, ?2, ?3, ?4, 1, 1, ?5)",
                params![name, match_type, pattern, target_folder, now_str()],
            )?;
            Ok(conn.last_insert_rowid())
        }
    }

    pub fn toggle_rule(&self, id: i64, enabled: bool) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE rules SET enabled=?1 WHERE id=?2",
            params![enabled, id],
        )?;
        Ok(())
    }

    pub fn delete_rule(&self, id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM rules WHERE id=?1", params![id])?;
        Ok(())
    }

    // ---------- chat sessions & messages ----------

    pub fn current_session_id(&self) -> Result<i64> {
        if let Some(v) = self.get_setting("current_session_id")? {
            if let Ok(id) = v.parse::<i64>() {
                let conn = self.conn.lock().unwrap();
                let exists: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM chat_sessions WHERE id=?1",
                    params![id],
                    |r| r.get(0),
                )?;
                if exists > 0 {
                    return Ok(id);
                }
            }
        }
        let conn = self.conn.lock().unwrap();
        let latest: Option<i64> = conn
            .query_row(
                "SELECT id FROM chat_sessions ORDER BY updated_at DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()?;
        let id = match latest {
            Some(x) => x,
            None => {
                conn.execute(
                    "INSERT INTO chat_sessions(title, created_at, updated_at) VALUES('新会话', ?1, ?1)",
                    params![now_str()],
                )?;
                conn.last_insert_rowid()
            }
        };
        drop(conn);
        self.set_setting("current_session_id", &id.to_string())?;
        Ok(id)
    }

    pub fn create_session(&self) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO chat_sessions(title, created_at, updated_at) VALUES('新会话', ?1, ?1)",
            params![now_str()],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn set_current_session(&self, id: i64) -> Result<()> {
        self.set_setting("current_session_id", &id.to_string())
    }

    /// 应用冷启动：当前会话已有消息则新开空白会话。
    /// 上次对话仍留在历史列表，避免界面是空的、模型却带着旧上下文。
    pub fn start_fresh_session_if_needed(&self) -> Result<i64> {
        let current = self.current_session_id()?;
        let n: i64 = {
            let conn = self.conn.lock().unwrap();
            conn.query_row(
                "SELECT COUNT(*) FROM chat_messages WHERE session_id=?1",
                params![current],
                |r| r.get(0),
            )?
        };
        if n == 0 {
            return Ok(current);
        }
        let id = self.create_session()?;
        self.set_current_session(id)?;
        Ok(id)
    }

    /// 用首条用户消息为未命名会话生成标题
    pub fn auto_title_session(&self, id: i64, first_text: &str) -> Result<()> {
        let title: String = first_text.chars().take(16).collect();
        if title.is_empty() {
            return Ok(());
        }
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE chat_sessions SET title=?1 WHERE id=?2 AND title='新会话'",
            params![title, id],
        )?;
        Ok(())
    }

    pub fn update_session_title(&self, id: i64, title: &str) -> Result<()> {
        let trimmed: String = title.trim().chars().take(60).collect();
        if trimmed.is_empty() {
            return Ok(());
        }
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE chat_sessions SET title=?1 WHERE id=?2",
            params![trimmed, id],
        )?;
        Ok(())
    }

    pub fn count_user_messages(&self, session_id: i64) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM chat_messages WHERE session_id=?1 AND role='user'",
            params![session_id],
            |r| r.get(0),
        )?;
        Ok(n)
    }

    pub fn list_sessions(&self) -> Result<Vec<SessionInfo>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT s.id, s.title, s.created_at, s.updated_at,
              (SELECT COUNT(*) FROM chat_messages m WHERE m.session_id=s.id)
             FROM chat_sessions s ORDER BY s.updated_at DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(SessionInfo {
                id: r.get(0)?,
                title: r.get(1)?,
                created_at: r.get(2)?,
                updated_at: r.get(3)?,
                msg_count: r.get(4)?,
            })
        })?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    /// 删除会话及其消息；若删的是当前会话则切换到最新会话（没有则新建），返回新的当前会话 id
    pub fn delete_session(&self, id: i64) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM session_compacts WHERE session_id=?1",
            params![id],
        )?;
        conn.execute("DELETE FROM chat_messages WHERE session_id=?1", params![id])?;
        conn.execute("DELETE FROM chat_sessions WHERE id=?1", params![id])?;
        let cur: Option<String> = conn
            .query_row(
                "SELECT value FROM settings WHERE key='current_session_id'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        let cur_id = cur.and_then(|v| v.parse::<i64>().ok());
        let need_switch = cur_id.map(|c| c == id).unwrap_or(true);
        let new_current = if need_switch {
            let latest: Option<i64> = conn
                .query_row(
                    "SELECT id FROM chat_sessions ORDER BY updated_at DESC LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            match latest {
                Some(x) => x,
                None => {
                    conn.execute(
                        "INSERT INTO chat_sessions(title, created_at, updated_at) VALUES('新会话', ?1, ?1)",
                        params![now_str()],
                    )?;
                    conn.last_insert_rowid()
                }
            }
        } else {
            cur_id.unwrap()
        };
        conn.execute(
            "INSERT INTO settings(key, value) VALUES('current_session_id', ?1)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![new_current.to_string()],
        )?;
        Ok(new_current)
    }

    pub fn get_session_compact(&self, session_id: i64) -> Result<Option<(i64, String)>> {
        let conn = self.conn.lock().unwrap();
        let row = conn
            .query_row(
                "SELECT cover_until_id, summary FROM session_compacts WHERE session_id=?1",
                params![session_id],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?;
        Ok(row)
    }

    pub fn put_session_compact(
        &self,
        session_id: i64,
        cover_until_id: i64,
        summary: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO session_compacts(session_id, cover_until_id, summary, created_at)
             VALUES(?1, ?2, ?3, ?4)
             ON CONFLICT(session_id) DO UPDATE SET
               cover_until_id=excluded.cover_until_id,
               summary=excluded.summary,
               created_at=excluded.created_at",
            params![session_id, cover_until_id, summary, now_str()],
        )?;
        Ok(())
    }

    pub fn save_chat(&self, session_id: i64, role: &str, content: &str) -> Result<i64> {
        self.save_chat_with_meta(session_id, role, content, "{}")
    }

    pub fn save_chat_with_meta(
        &self,
        session_id: i64,
        role: &str,
        content: &str,
        meta_json: &str,
    ) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        let now = now_str();
        let meta = if meta_json.trim().is_empty() { "{}" } else { meta_json };
        conn.execute(
            "INSERT INTO chat_messages(session_id, role, content, meta_json, created_at) VALUES(?1, ?2, ?3, ?4, ?5)",
            params![session_id, role, content, meta, now],
        )?;
        let id = conn.last_insert_rowid();
        conn.execute(
            "UPDATE chat_sessions SET updated_at=?1 WHERE id=?2",
            params![now, session_id],
        )?;
        Ok(id)
    }

    pub fn update_chat_meta(&self, id: i64, meta_json: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE chat_messages SET meta_json=?1 WHERE id=?2",
            params![meta_json, id],
        )?;
        Ok(())
    }

    pub fn update_chat_message(&self, id: i64, content: &str, meta_json: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE chat_messages SET content=?1, meta_json=?2 WHERE id=?3",
            params![content, meta_json, id],
        )?;
        Ok(())
    }

    pub fn delete_chat_message(&self, id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM chat_messages WHERE id=?1", params![id])?;
        Ok(())
    }

    pub fn load_chat(&self, session_id: i64, limit: usize) -> Result<Vec<ChatMsg>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, role, content, created_at, COALESCE(meta_json, '{}') FROM chat_messages
             WHERE session_id=?1 ORDER BY id DESC LIMIT ?2",
        )?;
        let mut rows: Vec<ChatMsg> = stmt
            .query_map(params![session_id, limit as i64], |r| {
                Ok(ChatMsg {
                    id: r.get(0)?,
                    role: r.get(1)?,
                    content: r.get(2)?,
                    created_at: r.get(3)?,
                    meta_json: r.get(4)?,
                })
            })?
            .filter_map(|r| r.ok())
            .collect();
        rows.reverse();
        Ok(rows)
    }

    /// 按 id 读取本会话的一条聊天消息。压缩只是不把旧消息塞进上下文，原文仍在这里。
    pub fn get_session_message(&self, session_id: i64, id: i64) -> Result<Option<ChatMsg>> {
        let conn = self.conn.lock().unwrap();
        let row = conn
            .query_row(
                "SELECT id, role, content, created_at, COALESCE(meta_json, '{}') FROM chat_messages
                 WHERE session_id=?1 AND id=?2",
                params![session_id, id],
                |r| {
                    Ok(ChatMsg {
                        id: r.get(0)?,
                        role: r.get(1)?,
                        content: r.get(2)?,
                        created_at: r.get(3)?,
                        meta_json: r.get(4)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    /// 在本会话全部消息里检索，包括已被检查点盖住、不再进入上下文的消息。
    pub fn search_session_messages(
        &self,
        session_id: i64,
        query: Option<&str>,
        before_id: Option<i64>,
        limit: usize,
    ) -> Result<Vec<ChatMsg>> {
        let conn = self.conn.lock().unwrap();
        let tokens = query_like_tokens(query);
        let mut sql = String::from(
            "SELECT id, role, content, created_at, COALESCE(meta_json, '{}') FROM chat_messages
             WHERE session_id=?1 AND (?2 IS NULL OR id<?2)",
        );
        if !tokens.is_empty() {
            sql.push_str(" AND (");
            for (index, _) in tokens.iter().enumerate() {
                if index > 0 {
                    sql.push_str(" OR ");
                }
                sql.push_str(&format!("content LIKE ?{}", 3 + index));
            }
            sql.push_str(")");
        }
        let limit_idx = 3 + tokens.len();
        sql.push_str(&format!(" ORDER BY id DESC LIMIT ?{limit_idx}"));
        let mut stmt = conn.prepare(&sql)?;
        let limit_i = limit.clamp(1, 30) as i64;
        let mut bind: Vec<&dyn rusqlite::ToSql> = vec![&session_id, &before_id];
        for token in &tokens {
            bind.push(token);
        }
        bind.push(&limit_i);
        let mut rows: Vec<ChatMsg> = stmt
            .query_map(bind.as_slice(), |r| {
                Ok(ChatMsg {
                    id: r.get(0)?,
                    role: r.get(1)?,
                    content: r.get(2)?,
                    created_at: r.get(3)?,
                    meta_json: r.get(4)?,
                })
            })?
            .filter_map(|r| r.ok())
            .collect();
        rows.reverse();
        Ok(rows)
    }

    pub fn get_cached_deepseek_file(
        &self,
        local_path: &str,
        file_size: i64,
        modified_secs: i64,
        purpose: &str,
    ) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT file_id FROM deepseek_files
             WHERE local_path=?1 AND file_size=?2 AND modified_secs=?3 AND purpose=?4",
            params![local_path, file_size, modified_secs, purpose],
            |r| r.get(0),
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn put_cached_deepseek_file(
        &self,
        local_path: &str,
        file_size: i64,
        modified_secs: i64,
        purpose: &str,
        file_id: &str,
        filename: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO deepseek_files(local_path, file_size, modified_secs, purpose, file_id, filename, created_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(local_path, file_size, modified_secs, purpose) DO UPDATE SET
               file_id=excluded.file_id,
               filename=excluded.filename,
               created_at=excluded.created_at",
            params![local_path, file_size, modified_secs, purpose, file_id, filename, now_str()],
        )?;
        Ok(())
    }

    pub fn delete_cached_deepseek_file_by_id(&self, file_id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM deepseek_files WHERE file_id=?1",
            params![file_id],
        )?;
        Ok(())
    }

    /// 工具轮里写下、但没有进入最终助手气泡的中间草稿。
    pub fn search_session_drafts(
        &self,
        session_id: i64,
        query: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SessionDraftHit>> {
        let conn = self.conn.lock().unwrap();
        let tokens = query_like_tokens(query);
        let mut sql = String::from(
            "SELECT t.id, t.request_message_id, t.response_message_id, t.tool_name, t.assistant_content
             FROM chat_tool_calls t
             LEFT JOIN chat_messages resp ON resp.id=t.response_message_id
             WHERE t.session_id=?1
               AND length(trim(t.assistant_content)) >= 40
               AND t.tool_name NOT IN ('recall_session', 'get_tool_call_history')
               AND trim(t.assistant_content) <> COALESCE(resp.content, '')",
        );
        if !tokens.is_empty() {
            sql.push_str(" AND (");
            for (index, _) in tokens.iter().enumerate() {
                if index > 0 {
                    sql.push_str(" OR ");
                }
                sql.push_str(&format!("t.assistant_content LIKE ?{}", 2 + index));
            }
            sql.push_str(")");
        }
        let limit_idx = 2 + tokens.len();
        sql.push_str(&format!(" ORDER BY t.id DESC LIMIT ?{limit_idx}"));
        let mut stmt = conn.prepare(&sql)?;
        let limit_i = limit.clamp(1, 20) as i64;
        let mut bind: Vec<&dyn rusqlite::ToSql> = vec![&session_id];
        for token in &tokens {
            bind.push(token);
        }
        bind.push(&limit_i);
        let mut rows: Vec<SessionDraftHit> = stmt
            .query_map(bind.as_slice(), |r| {
                Ok(SessionDraftHit {
                    tool_call_id: r.get(0)?,
                    request_message_id: r.get(1)?,
                    response_message_id: r.get(2)?,
                    tool_name: r.get(3)?,
                    assistant_content: r.get(4)?,
                })
            })?
            .filter_map(|r| r.ok())
            .collect();
        rows.reverse();
        Ok(rows)
    }

    pub fn drafts_for_request(
        &self,
        session_id: i64,
        request_message_id: i64,
    ) -> Result<Vec<SessionDraftHit>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT t.id, t.request_message_id, t.response_message_id, t.tool_name, t.assistant_content
             FROM chat_tool_calls t
             LEFT JOIN chat_messages resp ON resp.id=t.response_message_id
             WHERE t.session_id=?1 AND t.request_message_id=?2
               AND length(trim(t.assistant_content)) >= 40
               AND t.tool_name NOT IN ('recall_session', 'get_tool_call_history')
               AND trim(t.assistant_content) <> COALESCE(resp.content, '')
             ORDER BY t.id",
        )?;
        let rows = stmt
            .query_map(params![session_id, request_message_id], |r| {
                Ok(SessionDraftHit {
                    tool_call_id: r.get(0)?,
                    request_message_id: r.get(1)?,
                    response_message_id: r.get(2)?,
                    tool_name: r.get(3)?,
                    assistant_content: r.get(4)?,
                })
            })?
            .filter_map(|r| r.ok())
            .collect();
        Ok(rows)
    }

    /// 助手回复对应的用户消息：优先用工具调用上的关联，否则取它前面最近的用户消息。
    pub fn request_id_for_message(
        &self,
        session_id: i64,
        message_id: i64,
        role: &str,
    ) -> Result<Option<i64>> {
        if role == "user" {
            return Ok(Some(message_id));
        }
        let conn = self.conn.lock().unwrap();
        let linked: Option<i64> = conn
            .query_row(
                "SELECT request_message_id FROM chat_tool_calls
                 WHERE session_id=?1 AND response_message_id=?2
                 ORDER BY id DESC LIMIT 1",
                params![session_id, message_id],
                |r| r.get(0),
            )
            .optional()?;
        if linked.is_some() {
            return Ok(linked);
        }
        let previous = conn
            .query_row(
                "SELECT id FROM chat_messages
                 WHERE session_id=?1 AND role='user' AND id<?2
                 ORDER BY id DESC LIMIT 1",
                params![session_id, message_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(previous)
    }

    /// 执行工具前先写入 running 记录。如果触发消息不属于该会话，拒绝执行，
    /// 避免工具动作已发生却无法和对话对应。
    #[allow(clippy::too_many_arguments)]
    pub fn start_tool_call(
        &self,
        session_id: i64,
        request_message_id: i64,
        round_index: usize,
        call_index: usize,
        tool_call_id: &str,
        tool_name: &str,
        arguments_json: &str,
        assistant_content: &str,
        reasoning_content: &str,
    ) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute(
            "INSERT INTO chat_tool_calls(
               session_id, request_message_id, round_index, call_index,
               tool_call_id, tool_name, arguments_json, status, assistant_content,
               reasoning_content, started_at
             )
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, 'running', ?8, ?9, ?10
             FROM chat_messages
             WHERE id=?2 AND session_id=?1 AND role='user'",
            params![
                session_id,
                request_message_id,
                round_index as i64,
                call_index as i64,
                tool_call_id,
                tool_name,
                arguments_json,
                assistant_content,
                reasoning_content,
                now_str(),
            ],
        )?;
        anyhow::ensure!(changed == 1, "工具调用无法关联到当前用户消息");
        Ok(conn.last_insert_rowid())
    }

    /// 工具返回后落库完整结果；失败结果同样保留，便于之后复盘。
    pub fn finish_tool_call(&self, id: i64, status: &str, result_json: &str) -> Result<()> {
        anyhow::ensure!(matches!(status, "done" | "error"), "无效工具状态");
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute(
            "UPDATE chat_tool_calls
             SET status=?1, result_json=?2, completed_at=?3
             WHERE id=?4 AND status='running'",
            params![status, result_json, now_str(), id],
        )?;
        anyhow::ensure!(changed == 1, "工具调用记录不存在或已完成");
        Ok(())
    }

    /// 最终 AI 回复落库后，把该用户请求下的所有工具调用关联到回复消息。
    pub fn link_tool_calls_response(
        &self,
        session_id: i64,
        request_message_id: i64,
        response_message_id: i64,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let valid_response: bool = conn.query_row(
            "SELECT EXISTS(
               SELECT 1 FROM chat_messages
               WHERE id=?1 AND session_id=?2 AND role='assistant'
             )",
            params![response_message_id, session_id],
            |r| r.get(0),
        )?;
        anyhow::ensure!(valid_response, "工具调用无法关联到最终 AI 回复");
        conn.execute(
            "UPDATE chat_tool_calls SET response_message_id=?1
             WHERE session_id=?2 AND request_message_id=?3",
            params![response_message_id, session_id, request_message_id],
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn query_tool_calls(
        &self,
        session_id: Option<i64>,
        tool_name: Option<&str>,
        status: Option<&str>,
        query: Option<&str>,
        before_id: Option<i64>,
        limit: usize,
        include_history_queries: bool,
    ) -> Result<Vec<ToolCallRecord>> {
        let conn = self.conn.lock().unwrap();
        let query_tokens = query_like_tokens(query);
        let include_history_queries = if include_history_queries { 1 } else { 0 };
        let mut sql = String::from(
            "SELECT
               t.id, t.session_id, t.request_message_id, t.response_message_id,
               t.round_index, t.call_index, t.tool_call_id, t.tool_name,
               t.arguments_json, t.result_json, t.status, t.assistant_content,
               t.reasoning_content, t.started_at, t.completed_at, s.title,
               req.content, resp.content
             FROM chat_tool_calls t
             JOIN chat_sessions s ON s.id=t.session_id
             JOIN chat_messages req ON req.id=t.request_message_id
             LEFT JOIN chat_messages resp ON resp.id=t.response_message_id
             WHERE (?1 IS NULL OR t.session_id=?1)
               AND (?2 IS NULL OR t.tool_name=?2)
               AND (?3 IS NULL OR t.status=?3)
               AND (?4 IS NULL OR t.id<?4)",
        );
        if !query_tokens.is_empty() {
            sql.push_str(" AND (");
            for (index, _) in query_tokens.iter().enumerate() {
                if index > 0 {
                    sql.push_str(" OR ");
                }
                let n = 5 + index;
                sql.push_str(&format!(
                    "(t.tool_name LIKE ?{n}
                      OR t.arguments_json LIKE ?{n}
                      OR COALESCE(t.result_json, '') LIKE ?{n}
                      OR req.content LIKE ?{n}
                      OR COALESCE(resp.content, '') LIKE ?{n})"
                ));
            }
            sql.push_str(")");
        }
        let include_idx = 5 + query_tokens.len();
        let limit_idx = include_idx + 1;
        sql.push_str(&format!(
            " AND (?{include_idx}=1 OR t.tool_name NOT IN ('get_tool_call_history', 'recall_session'))
              ORDER BY t.id DESC
              LIMIT ?{limit_idx}"
        ));
        let mut stmt = conn.prepare(&sql)?;
        let limit_i = limit.clamp(1, 100) as i64;
        let mut bind: Vec<&dyn rusqlite::ToSql> =
            vec![&session_id, &tool_name, &status, &before_id];
        for token in &query_tokens {
            bind.push(token);
        }
        bind.push(&include_history_queries);
        bind.push(&limit_i);
        let mapped = stmt.query_map(bind.as_slice(), tool_call_record_from_row)?;
        let mut rows: Vec<ToolCallRecord> = mapped.collect::<rusqlite::Result<Vec<_>>>()?;
        rows.reverse();
        Ok(rows)
    }

    /// 按用户消息 id 取出工具调用，供下一轮对话按协议回放（assistant.tool_calls + role=tool）。
    pub fn load_tool_calls_for_messages(
        &self,
        session_id: i64,
        request_message_ids: &[i64],
    ) -> Result<Vec<ToolCallReplay>> {
        if request_message_ids.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.conn.lock().unwrap();
        let placeholders = vec!["?"; request_message_ids.len()].join(",");
        let sql = format!(
            "SELECT request_message_id, round_index, call_index, tool_call_id, tool_name,
                    arguments_json, result_json, status, assistant_content, reasoning_content
             FROM chat_tool_calls
             WHERE session_id=? AND request_message_id IN ({placeholders})
             ORDER BY request_message_id, round_index, call_index, id"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut params: Vec<&dyn rusqlite::ToSql> =
            Vec::with_capacity(request_message_ids.len() + 1);
        params.push(&session_id);
        for id in request_message_ids {
            params.push(id);
        }
        let rows = stmt.query_map(params.as_slice(), |r| {
            Ok(ToolCallReplay {
                request_message_id: r.get(0)?,
                round_index: r.get(1)?,
                call_index: r.get(2)?,
                tool_call_id: r.get(3)?,
                tool_name: r.get(4)?,
                arguments_json: r.get(5)?,
                result_json: r.get(6)?,
                status: r.get(7)?,
                assistant_content: r.get(8)?,
                reasoning_content: r.get(9)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub fn get_tool_call(&self, id: i64) -> Result<Option<ToolCallRecord>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT
               t.id, t.session_id, t.request_message_id, t.response_message_id,
               t.round_index, t.call_index, t.tool_call_id, t.tool_name,
               t.arguments_json, t.result_json, t.status, t.assistant_content,
               t.reasoning_content, t.started_at, t.completed_at, s.title,
               req.content, resp.content
             FROM chat_tool_calls t
             JOIN chat_sessions s ON s.id=t.session_id
             JOIN chat_messages req ON req.id=t.request_message_id
             LEFT JOIN chat_messages resp ON resp.id=t.response_message_id
             WHERE t.id=?1",
            params![id],
            tool_call_record_from_row,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn clear_chat(&self, session_id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM chat_messages WHERE session_id=?1",
            params![session_id],
        )?;
        Ok(())
    }

    /// 撤回一条用户消息：删除该消息，以及紧随其后、下一条用户消息之前的 AI 回复
    pub fn recall_message(&self, id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let row = conn
            .query_row(
                "SELECT session_id, role FROM chat_messages WHERE id=?1",
                params![id],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?;
        let Some((session_id, role)) = row else {
            return Ok(());
        };
        anyhow::ensure!(role == "user", "只能撤回自己的消息");
        conn.execute("DELETE FROM chat_messages WHERE id=?1", params![id])?;
        conn.execute(
            "DELETE FROM chat_messages
             WHERE session_id=?1 AND role='assistant' AND id>?2
               AND id < COALESCE(
                     (SELECT MIN(id) FROM chat_messages WHERE session_id=?1 AND role='user' AND id>?2),
                     9223372036854775807)",
            params![session_id, id],
        )?;
        Ok(())
    }

    // ---------- workflows ----------

    pub fn wf_insert(
        &self,
        site: &str,
        title: &str,
        keywords: &str,
        steps: &str,
        session_id: i64,
    ) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO workflows(site, title, keywords, steps, source_session_id, created_at, updated_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?6)",
            params![site, title, keywords, steps, session_id, now_str()],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn wf_update(
        &self,
        id: i64,
        site: &str,
        title: &str,
        keywords: &str,
        steps: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE workflows SET site=?1, title=?2, keywords=?3, steps=?4, updated_at=?5 WHERE id=?6",
            params![site, title, keywords, steps, now_str(), id],
        )?;
        Ok(())
    }

    pub fn wf_touch(&self, ids: &[i64]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let conn = self.conn.lock().unwrap();
        for id in ids {
            conn.execute(
                "UPDATE workflows SET use_count=use_count+1 WHERE id=?1",
                params![id],
            )?;
        }
        Ok(())
    }

    pub fn wf_delete(&self, id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM workflows WHERE id=?1", params![id])?;
        Ok(())
    }

    pub fn wf_list(&self) -> Result<Vec<Workflow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, site, title, keywords, steps, use_count, updated_at
             FROM workflows ORDER BY updated_at DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(Workflow {
                id: r.get(0)?,
                site: r.get(1)?,
                title: r.get(2)?,
                keywords: r.get(3)?,
                steps: r.get(4)?,
                use_count: r.get(5)?,
                updated_at: r.get(6)?,
            })
        })?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    /// 按用户消息匹配相关工作流：域名命中权重最高，关键词次之，标题再次。
    pub fn wf_find_relevant(&self, text: &str, limit: usize) -> Result<Vec<Workflow>> {
        let all = self.wf_list()?;
        if all.is_empty() {
            return Ok(Vec::new());
        }
        let lower = text.to_lowercase();
        let mut scored: Vec<(i64, Workflow)> = all
            .into_iter()
            .filter_map(|w| {
                let mut score = 0i64;
                if !w.site.is_empty() && lower.contains(&w.site.to_lowercase()) {
                    score += 10;
                }
                if !w.title.is_empty() && lower.contains(&w.title.to_lowercase()) {
                    score += 4;
                }
                for kw in w
                    .keywords
                    .split(',')
                    .map(|k| k.trim())
                    .filter(|k| !k.is_empty())
                {
                    if lower.contains(&kw.to_lowercase()) {
                        score += 3;
                    }
                }
                if score > 0 {
                    Some((score + w.use_count.min(5), w))
                } else {
                    None
                }
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.updated_at.cmp(&a.1.updated_at)));
        Ok(scored.into_iter().take(limit).map(|(_, w)| w).collect())
    }

    // ---------- automation workflows ----------

    pub fn automation_workflow_list(&self) -> Result<Vec<AutomationWorkflow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, name, description, prompt, schedule_rule, next_run_at, enabled, run_count, last_run_at, created_at, updated_at
             FROM automation_workflows ORDER BY updated_at DESC",
        )?;
        let rows = stmt.query_map([], automation_workflow_from_row)?;
        Ok(rows.filter_map(|row| row.ok()).collect())
    }

    pub fn automation_workflow_get(&self, id: i64) -> Result<Option<AutomationWorkflow>> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.query_row(
            "SELECT id, name, description, prompt, schedule_rule, next_run_at, enabled, run_count, last_run_at, created_at, updated_at
             FROM automation_workflows WHERE id=?1",
            params![id], automation_workflow_from_row,
        ).optional()?)
    }

    pub fn automation_workflow_save(
        &self,
        workflow: &AutomationWorkflow,
    ) -> Result<AutomationWorkflow> {
        let conn = self.conn.lock().unwrap();
        let now = now_str();
        if workflow.id == 0 {
            conn.execute(
                "INSERT INTO automation_workflows(name, description, prompt, schedule_rule, next_run_at, enabled, created_at, updated_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
                params![workflow.name.trim(), workflow.description.trim(), workflow.prompt.trim(), workflow.schedule_rule, workflow.next_run_at, workflow.enabled as i32, now],
            )?;
            let id = conn.last_insert_rowid();
            drop(conn);
            return Ok(self
                .automation_workflow_get(id)?
                .expect("inserted workflow"));
        }
        conn.execute(
            "UPDATE automation_workflows SET name=?1, description=?2, prompt=?3, schedule_rule=?4, next_run_at=?5, enabled=?6, updated_at=?7 WHERE id=?8",
            params![workflow.name.trim(), workflow.description.trim(), workflow.prompt.trim(), workflow.schedule_rule, workflow.next_run_at, workflow.enabled as i32, now, workflow.id],
        )?;
        drop(conn);
        self.automation_workflow_get(workflow.id)?
            .ok_or_else(|| anyhow!("工作流不存在"))
    }

    pub fn automation_workflow_delete(&self, id: i64) -> Result<()> {
        self.conn
            .lock()
            .unwrap()
            .execute("DELETE FROM automation_workflows WHERE id=?1", params![id])?;
        Ok(())
    }

    pub fn due_automation_workflows(&self, now: &str) -> Result<Vec<AutomationWorkflow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, name, description, prompt, schedule_rule, next_run_at, enabled, run_count, last_run_at, created_at, updated_at
             FROM automation_workflows WHERE enabled=1 AND next_run_at IS NOT NULL AND next_run_at<=?1",
        )?;
        let rows = stmt.query_map(params![now], automation_workflow_from_row)?;
        Ok(rows.filter_map(|row| row.ok()).collect())
    }

    pub fn mark_automation_workflow_run(&self, id: i64, next_run_at: Option<&str>) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "UPDATE automation_workflows SET run_count=run_count+1, last_run_at=?1, next_run_at=?2, updated_at=?1 WHERE id=?3",
            params![now_str(), next_run_at, id],
        )?;
        Ok(())
    }

    // ---------- browser recipes ----------

    pub fn browser_recipe_list(&self) -> Result<Vec<BrowserRecipe>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT id, name, site_pattern, goal, recipe_json, verification_json, success_count, failure_count, last_used_at, created_at, updated_at FROM browser_recipes ORDER BY updated_at DESC")?;
        let rows = stmt.query_map([], browser_recipe_from_row)?;
        Ok(rows.filter_map(|row| row.ok()).collect())
    }

    pub fn browser_recipe_get(&self, id: i64) -> Result<Option<BrowserRecipe>> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.query_row("SELECT id, name, site_pattern, goal, recipe_json, verification_json, success_count, failure_count, last_used_at, created_at, updated_at FROM browser_recipes WHERE id=?1", params![id], browser_recipe_from_row).optional()?)
    }

    pub fn browser_recipe_save(&self, recipe: &BrowserRecipe) -> Result<BrowserRecipe> {
        let conn = self.conn.lock().unwrap();
        let now = now_str();
        if recipe.id == 0 {
            conn.execute("INSERT INTO browser_recipes(name, site_pattern, goal, recipe_json, verification_json, created_at, updated_at) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?6)", params![recipe.name.trim(), recipe.site_pattern.trim(), recipe.goal.trim(), recipe.recipe_json, recipe.verification_json, now])?;
            let id = conn.last_insert_rowid();
            drop(conn);
            return Ok(self.browser_recipe_get(id)?.expect("inserted recipe"));
        }
        conn.execute("UPDATE browser_recipes SET name=?1, site_pattern=?2, goal=?3, recipe_json=?4, verification_json=?5, updated_at=?6 WHERE id=?7", params![recipe.name.trim(), recipe.site_pattern.trim(), recipe.goal.trim(), recipe.recipe_json, recipe.verification_json, now, recipe.id])?;
        drop(conn);
        self.browser_recipe_get(recipe.id)?
            .ok_or_else(|| anyhow!("浏览器配方不存在"))
    }

    pub fn browser_recipe_delete(&self, id: i64) -> Result<()> {
        self.conn
            .lock()
            .unwrap()
            .execute("DELETE FROM browser_recipes WHERE id=?1", params![id])?;
        Ok(())
    }

    pub fn browser_recipe_find(
        &self,
        url: &str,
        goal: &str,
        limit: usize,
    ) -> Result<Vec<BrowserRecipe>> {
        let mut all = self.browser_recipe_list()?;
        let u = url.to_lowercase();
        let g = goal.to_lowercase();
        all.retain(|recipe| {
            u.contains(&recipe.site_pattern.to_lowercase())
                && (g.is_empty()
                    || recipe.goal.to_lowercase().contains(&g)
                    || recipe.name.to_lowercase().contains(&g))
        });
        all.sort_by(|a, b| {
            (b.success_count - b.failure_count)
                .cmp(&(a.success_count - a.failure_count))
                .then(b.updated_at.cmp(&a.updated_at))
        });
        Ok(all.into_iter().take(limit).collect())
    }

    pub fn browser_recipe_mark(&self, id: i64, success: bool) -> Result<()> {
        let field = if success {
            "success_count"
        } else {
            "failure_count"
        };
        self.conn.lock().unwrap().execute(&format!("UPDATE browser_recipes SET {field}={field}+1, last_used_at=?1, updated_at=?1 WHERE id=?2"), params![now_str(), id])?;
        Ok(())
    }

    // ---------- profile entries ----------

    /// 新增或按 label 覆盖更新；返回条目 id
    pub fn pf_upsert(&self, label: &str, content: &str) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO profile_entries(label, content, created_at, updated_at) VALUES(?1, ?2, ?3, ?3)
             ON CONFLICT(label) DO UPDATE SET content=excluded.content, updated_at=excluded.updated_at",
            params![label, content, now_str()],
        )?;
        let id = conn.query_row(
            "SELECT id FROM profile_entries WHERE label=?1",
            params![label],
            |r| r.get(0),
        )?;
        Ok(id)
    }

    pub fn pf_update_by_id(&self, id: i64, label: &str, content: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE profile_entries SET label=?1, content=?2, updated_at=?3 WHERE id=?4",
            params![label, content, now_str(), id],
        )?;
        Ok(())
    }

    pub fn pf_delete(&self, id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM profile_entries WHERE id=?1", params![id])?;
        Ok(())
    }

    pub fn pf_list(&self) -> Result<Vec<ProfileEntry>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, label, content, updated_at FROM profile_entries ORDER BY updated_at DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(ProfileEntry {
                id: r.get(0)?,
                label: r.get(1)?,
                content: r.get(2)?,
                updated_at: r.get(3)?,
            })
        })?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    // ---------- LLM 用量 ----------

    pub fn insert_llm_usage(
        &self,
        source: &str,
        model: &str,
        prompt_tokens: i64,
        completion_tokens: i64,
        total_tokens: i64,
        cache_hit_tokens: i64,
        cache_miss_tokens: i64,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO llm_usage(
                source, model, prompt_tokens, completion_tokens, total_tokens,
                cache_hit_tokens, cache_miss_tokens, created_at
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                source,
                model,
                prompt_tokens,
                completion_tokens,
                total_tokens,
                cache_hit_tokens,
                cache_miss_tokens,
                now_str()
            ],
        )?;
        Ok(())
    }

    pub fn llm_usage_snapshot(&self) -> Result<LlmUsageSnapshot> {
        let today = chrono::Local::now().date_naive();
        let today_start = format!("{} 00:00:00", today.format("%Y-%m-%d"));
        let week_start = format!(
            "{} 00:00:00",
            (today - chrono::Duration::days(6)).format("%Y-%m-%d")
        );
        let daily_start = format!(
            "{} 00:00:00",
            (today - chrono::Duration::days(13)).format("%Y-%m-%d")
        );
        Ok(LlmUsageSnapshot {
            today: self.llm_usage_period(Some(&today_start))?,
            last_7d: self.llm_usage_period(Some(&week_start))?,
            all: self.llm_usage_period(None)?,
            daily: self.llm_usage_daily(&daily_start, today)?,
            recent: self.llm_usage_recent(20)?,
        })
    }

    fn llm_usage_period(&self, since: Option<&str>) -> Result<LlmUsagePeriod> {
        Ok(LlmUsagePeriod {
            totals: self.llm_usage_totals(since)?,
            by_source: self.llm_usage_by_source(since)?,
        })
    }

    fn llm_usage_totals(&self, since: Option<&str>) -> Result<LlmUsageTotals> {
        let conn = self.conn.lock().unwrap();
        let row = match since {
            Some(ts) => conn.query_row(
                "SELECT COUNT(*),
                        COALESCE(SUM(prompt_tokens), 0),
                        COALESCE(SUM(completion_tokens), 0),
                        COALESCE(SUM(total_tokens), 0),
                        COALESCE(SUM(cache_hit_tokens), 0),
                        COALESCE(SUM(cache_miss_tokens), 0)
                 FROM llm_usage WHERE created_at >= ?1",
                params![ts],
                Self::row_to_usage_totals,
            )?,
            None => conn.query_row(
                "SELECT COUNT(*),
                        COALESCE(SUM(prompt_tokens), 0),
                        COALESCE(SUM(completion_tokens), 0),
                        COALESCE(SUM(total_tokens), 0),
                        COALESCE(SUM(cache_hit_tokens), 0),
                        COALESCE(SUM(cache_miss_tokens), 0)
                 FROM llm_usage",
                [],
                Self::row_to_usage_totals,
            )?,
        };
        Ok(row)
    }

    fn row_to_usage_totals(row: &rusqlite::Row) -> rusqlite::Result<LlmUsageTotals> {
        Ok(LlmUsageTotals {
            requests: row.get(0)?,
            prompt_tokens: row.get(1)?,
            completion_tokens: row.get(2)?,
            total_tokens: row.get(3)?,
            cache_hit_tokens: row.get(4)?,
            cache_miss_tokens: row.get(5)?,
        })
    }

    fn llm_usage_by_source(&self, since: Option<&str>) -> Result<Vec<LlmUsageBySource>> {
        let conn = self.conn.lock().unwrap();
        let sql_all = "SELECT source,
                COUNT(*),
                COALESCE(SUM(prompt_tokens), 0),
                COALESCE(SUM(completion_tokens), 0),
                COALESCE(SUM(total_tokens), 0),
                COALESCE(SUM(cache_hit_tokens), 0),
                COALESCE(SUM(cache_miss_tokens), 0)
         FROM llm_usage GROUP BY source ORDER BY SUM(total_tokens) DESC";
        let sql_since = "SELECT source,
                COUNT(*),
                COALESCE(SUM(prompt_tokens), 0),
                COALESCE(SUM(completion_tokens), 0),
                COALESCE(SUM(total_tokens), 0),
                COALESCE(SUM(cache_hit_tokens), 0),
                COALESCE(SUM(cache_miss_tokens), 0)
         FROM llm_usage WHERE created_at >= ?1
         GROUP BY source ORDER BY SUM(total_tokens) DESC";
        let map_row = |r: &rusqlite::Row| {
            Ok(LlmUsageBySource {
                source: r.get(0)?,
                requests: r.get(1)?,
                prompt_tokens: r.get(2)?,
                completion_tokens: r.get(3)?,
                total_tokens: r.get(4)?,
                cache_hit_tokens: r.get(5)?,
                cache_miss_tokens: r.get(6)?,
            })
        };
        let rows = if let Some(ts) = since {
            let mut stmt = conn.prepare(sql_since)?;
            let mapped = stmt.query_map(params![ts], map_row)?;
            mapped.filter_map(|r| r.ok()).collect()
        } else {
            let mut stmt = conn.prepare(sql_all)?;
            let mapped = stmt.query_map([], map_row)?;
            mapped.filter_map(|r| r.ok()).collect()
        };
        Ok(rows)
    }

    fn llm_usage_daily(&self, since: &str, today: chrono::NaiveDate) -> Result<Vec<LlmUsageDay>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT substr(created_at, 1, 10),
                    COUNT(*),
                    COALESCE(SUM(prompt_tokens), 0),
                    COALESCE(SUM(completion_tokens), 0),
                    COALESCE(SUM(total_tokens), 0),
                    COALESCE(SUM(cache_hit_tokens), 0),
                    COALESCE(SUM(cache_miss_tokens), 0)
             FROM llm_usage WHERE created_at >= ?1
             GROUP BY substr(created_at, 1, 10)",
        )?;
        let mapped = stmt.query_map(params![since], |r| {
            Ok(LlmUsageDay {
                day: r.get(0)?,
                requests: r.get(1)?,
                prompt_tokens: r.get(2)?,
                completion_tokens: r.get(3)?,
                total_tokens: r.get(4)?,
                cache_hit_tokens: r.get(5)?,
                cache_miss_tokens: r.get(6)?,
            })
        })?;
        let mut by_day: std::collections::HashMap<String, LlmUsageDay> = mapped
            .filter_map(|r| r.ok())
            .map(|d| (d.day.clone(), d))
            .collect();
        let start = today - chrono::Duration::days(13);
        let mut days = Vec::with_capacity(14);
        for offset in 0..14 {
            let day = (start + chrono::Duration::days(offset))
                .format("%Y-%m-%d")
                .to_string();
            days.push(by_day.remove(&day).unwrap_or(LlmUsageDay {
                day: day.clone(),
                requests: 0,
                prompt_tokens: 0,
                completion_tokens: 0,
                total_tokens: 0,
                cache_hit_tokens: 0,
                cache_miss_tokens: 0,
            }));
        }
        Ok(days)
    }

    fn llm_usage_recent(&self, limit: usize) -> Result<Vec<LlmUsageRequest>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, source, model, prompt_tokens, completion_tokens, total_tokens,
                    cache_hit_tokens, cache_miss_tokens, created_at
             FROM llm_usage ORDER BY id DESC LIMIT ?1",
        )?;
        let mapped = stmt.query_map(params![limit.clamp(1, 50) as i64], |r| {
            Ok(LlmUsageRequest {
                id: r.get(0)?,
                source: r.get(1)?,
                model: r.get(2)?,
                prompt_tokens: r.get(3)?,
                completion_tokens: r.get(4)?,
                total_tokens: r.get(5)?,
                cache_hit_tokens: r.get(6)?,
                cache_miss_tokens: r.get(7)?,
                created_at: r.get(8)?,
            })
        })?;
        Ok(mapped.filter_map(|r| r.ok()).collect())
    }
}

#[cfg(test)]
mod tool_call_tests {
    use super::*;

    fn test_db() -> (Db, std::path::PathBuf) {
        let path =
            std::env::temp_dir().join(format!("shiguang-tool-history-{}.db", uuid::Uuid::new_v4()));
        (Db::new(&path).unwrap(), path)
    }

    fn cleanup(db: Db, path: &Path) {
        drop(db);
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(path.with_extension("db-wal"));
        let _ = std::fs::remove_file(path.with_extension("db-shm"));
    }

    #[test]
    fn tool_calls_keep_order_and_link_both_chat_messages() {
        let (db, path) = test_db();
        let session_id = db.current_session_id().unwrap();
        let request_id = db
            .save_chat(session_id, "user", "打开网页并完成设置")
            .unwrap();

        let failed_id = db
            .start_tool_call(
                session_id,
                request_id,
                0,
                0,
                "call-1",
                "browser_click",
                r#"{"ref":12}"#,
                "",
                "",
            )
            .unwrap();
        db.finish_tool_call(failed_id, "error", r#"{"error":"元素已失效"}"#)
            .unwrap();

        let recovered_id = db
            .start_tool_call(
                session_id,
                request_id,
                1,
                0,
                "call-2",
                "browser_snapshot",
                "{}",
                "我先重新观察页面。",
                "先判断原 ref 已失效。",
            )
            .unwrap();
        db.finish_tool_call(recovered_id, "done", r#"{"ok":true,"ref":27}"#)
            .unwrap();

        let response_id = db
            .save_chat(session_id, "assistant", "已重新定位控件并完成设置。")
            .unwrap();
        db.link_tool_calls_response(session_id, request_id, response_id)
            .unwrap();

        let calls = db
            .query_tool_calls(Some(session_id), None, None, None, None, 20, false)
            .unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].id, failed_id);
        assert_eq!(calls[0].status, "error");
        assert_eq!(calls[1].id, recovered_id);
        assert_eq!(calls[1].status, "done");
        assert_eq!(calls[1].request_message_id, request_id);
        assert_eq!(calls[1].response_message_id, Some(response_id));
        assert_eq!(calls[1].request_content, "打开网页并完成设置");
        assert_eq!(
            calls[1].response_content.as_deref(),
            Some("已重新定位控件并完成设置。")
        );

        let exact = db.get_tool_call(failed_id).unwrap().unwrap();
        assert_eq!(
            exact.result_json.as_deref(),
            Some(r#"{"error":"元素已失效"}"#)
        );

        let replay = db
            .load_tool_calls_for_messages(session_id, &[request_id])
            .unwrap();
        assert_eq!(replay.len(), 2);
        assert_eq!(replay[0].tool_name, "browser_click");
        assert_eq!(replay[0].round_index, 0);
        assert_eq!(replay[1].tool_name, "browser_snapshot");
        assert_eq!(replay[1].round_index, 1);
        assert_eq!(replay[1].reasoning_content, "先判断原 ref 已失效。");
        assert!(db
            .load_tool_calls_for_messages(session_id, &[])
            .unwrap()
            .is_empty());

        cleanup(db, &path);
    }

    #[test]
    fn session_recall_finds_covered_messages_and_unpublished_drafts() {
        let (db, path) = test_db();
        let session_id = db.current_session_id().unwrap();
        let request_id = db.save_chat(session_id, "user", "把定稿发出去").unwrap();
        let draft = "这是只写在工具轮里的中间草稿，提到了蓝绿部署，没有进入最终气泡。后面再补一句，避免短状态句被当成草稿。";
        db.start_tool_call(
            session_id,
            request_id,
            0,
            0,
            "call-draft",
            "ask_user",
            "{}",
            draft,
            "",
        )
        .unwrap();
        let response_id = db
            .save_chat(session_id, "assistant", "好的，先不发布。")
            .unwrap();
        db.link_tool_calls_response(session_id, request_id, response_id)
            .unwrap();
        let covered_id = db
            .save_chat(
                session_id,
                "assistant",
                "四条定稿里第二条讲的是蓝绿部署代理，原文必须原样发布。",
            )
            .unwrap();
        db.put_session_compact(session_id, covered_id, "摘要里没有定稿原文")
            .unwrap();

        let hits = db
            .search_session_messages(session_id, Some("蓝绿"), None, 8)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, covered_id);
        let drafts = db
            .search_session_drafts(session_id, Some("蓝绿"), 8)
            .unwrap();
        assert_eq!(drafts.len(), 1);
        assert!(drafts[0].assistant_content.contains("蓝绿部署"));
        assert_eq!(
            db.request_id_for_message(session_id, response_id, "assistant")
                .unwrap(),
            Some(request_id)
        );
        let msg = db
            .get_session_message(session_id, response_id)
            .unwrap()
            .unwrap();
        assert_eq!(msg.content, "好的，先不发布。");
        let other = db.create_session().unwrap();
        assert!(db
            .get_session_message(other, response_id)
            .unwrap()
            .is_none());

        cleanup(db, &path);
    }

    #[test]
    fn recalling_request_cascades_to_its_tool_history() {
        let (db, path) = test_db();
        let session_id = db.current_session_id().unwrap();
        let request_id = db.save_chat(session_id, "user", "测试撤回").unwrap();
        let call_id = db
            .start_tool_call(
                session_id,
                request_id,
                0,
                0,
                "call-recall",
                "browser_status",
                "{}",
                "",
                "",
            )
            .unwrap();
        db.finish_tool_call(call_id, "done", r#"{"ok":true}"#)
            .unwrap();
        let response_id = db.save_chat(session_id, "assistant", "完成").unwrap();
        db.link_tool_calls_response(session_id, request_id, response_id)
            .unwrap();

        db.recall_message(request_id).unwrap();

        assert!(db.get_tool_call(call_id).unwrap().is_none());
        assert!(db.load_chat(session_id, 10).unwrap().is_empty());

        cleanup(db, &path);
    }

    #[test]
    fn clearing_chat_cascades_to_all_tool_history_in_the_session() {
        let (db, path) = test_db();
        let session_id = db.current_session_id().unwrap();
        let request_id = db.save_chat(session_id, "user", "清空会话").unwrap();
        let call_id = db
            .start_tool_call(
                session_id,
                request_id,
                0,
                0,
                "call-clear",
                "browser_status",
                "{}",
                "",
                "",
            )
            .unwrap();
        db.finish_tool_call(call_id, "done", r#"{"ok":true}"#)
            .unwrap();

        db.clear_chat(session_id).unwrap();

        assert!(db.get_tool_call(call_id).unwrap().is_none());
        cleanup(db, &path);
    }

    #[test]
    fn tool_call_requires_a_user_message_in_the_same_session() {
        let (db, path) = test_db();
        let session_id = db.current_session_id().unwrap();
        let assistant_id = db
            .save_chat(session_id, "assistant", "不是用户消息")
            .unwrap();

        let result = db.start_tool_call(
            session_id,
            assistant_id,
            0,
            0,
            "call-invalid",
            "browser_status",
            "{}",
            "",
            "",
        );

        assert!(result.is_err());
        cleanup(db, &path);
    }

    #[test]
    fn querying_tool_calls_does_not_leak_other_sessions() {
        let (db, path) = test_db();
        let current = db.current_session_id().unwrap();
        let other = db.create_session().unwrap();

        let current_request = db.save_chat(current, "user", "当前会话").unwrap();
        let current_call = db
            .start_tool_call(
                current,
                current_request,
                0,
                0,
                "call-current",
                "browser_status",
                "{}",
                "",
                "",
            )
            .unwrap();
        db.finish_tool_call(current_call, "done", r#"{"ok":true}"#)
            .unwrap();

        let other_request = db.save_chat(other, "user", "其他会话").unwrap();
        let other_call = db
            .start_tool_call(
                other,
                other_request,
                0,
                0,
                "call-other",
                "browser_click",
                "{}",
                "",
                "",
            )
            .unwrap();
        db.finish_tool_call(other_call, "done", r#"{"ok":true}"#)
            .unwrap();

        let current_only = db
            .query_tool_calls(Some(current), None, None, None, None, 20, false)
            .unwrap();
        assert_eq!(current_only.len(), 1);
        assert_eq!(current_only[0].id, current_call);

        let all = db
            .query_tool_calls(None, None, None, None, None, 20, false)
            .unwrap();
        assert_eq!(all.len(), 2);

        cleanup(db, &path);
    }

    #[test]
    fn querying_tool_calls_splits_keywords() {
        let (db, path) = test_db();
        let session_id = db.current_session_id().unwrap();
        let request_id = db.save_chat(session_id, "user", "上传截图").unwrap();
        let call_id = db
            .start_tool_call(
                session_id,
                request_id,
                0,
                0,
                "call-upload",
                "browser_evaluate",
                r#"{"expression":"DataTransfer"}"#,
                "",
                "",
            )
            .unwrap();
        db.finish_tool_call(call_id, "done", r#"{"ok":true}"#)
            .unwrap();

        let hits = db
            .query_tool_calls(
                Some(session_id),
                None,
                None,
                Some("upload_file DataTransfer base64"),
                None,
                20,
                false,
            )
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, call_id);

        cleanup(db, &path);
    }
}

#[cfg(test)]
mod session_tests {
    use super::*;

    fn test_db() -> (Db, std::path::PathBuf) {
        let path =
            std::env::temp_dir().join(format!("shiguang-session-{}.db", uuid::Uuid::new_v4()));
        (Db::new(&path).unwrap(), path)
    }

    fn cleanup(db: Db, path: &Path) {
        drop(db);
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(path.with_extension("db-wal"));
        let _ = std::fs::remove_file(path.with_extension("db-shm"));
    }

    #[test]
    fn launch_opens_fresh_session_when_last_one_has_messages() {
        let (db, path) = test_db();
        let old = db.current_session_id().unwrap();
        db.save_chat(old, "user", "昨天的对话").unwrap();

        let fresh = db.start_fresh_session_if_needed().unwrap();
        assert_ne!(fresh, old);
        assert!(db.load_chat(fresh, 10).unwrap().is_empty());
        assert_eq!(db.current_session_id().unwrap(), fresh);
        assert_eq!(db.load_chat(old, 10).unwrap().len(), 1);

        let again = db.start_fresh_session_if_needed().unwrap();
        assert_eq!(again, fresh);
        cleanup(db, &path);
    }
}

#[cfg(test)]
mod llm_usage_tests {
    use super::*;

    fn test_db() -> (Db, std::path::PathBuf) {
        let path =
            std::env::temp_dir().join(format!("shiguang-llm-usage-{}.db", uuid::Uuid::new_v4()));
        (Db::new(&path).unwrap(), path)
    }

    fn cleanup(db: Db, path: &Path) {
        drop(db);
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(path.with_extension("db-wal"));
        let _ = std::fs::remove_file(path.with_extension("db-shm"));
    }

    #[test]
    fn usage_snapshot_aggregates_tokens_and_cache() {
        let (db, path) = test_db();
        db.insert_llm_usage("chat", "deepseek-chat", 1000, 80, 1080, 800, 200)
            .unwrap();
        db.insert_llm_usage("subagent", "deepseek-chat", 400, 20, 420, 300, 100)
            .unwrap();
        db.insert_llm_usage("vision", "qwen-vl-max", 200, 50, 250, 0, 200)
            .unwrap();

        let snap = db.llm_usage_snapshot().unwrap();
        assert_eq!(snap.all.totals.requests, 3);
        assert_eq!(snap.all.totals.prompt_tokens, 1600);
        assert_eq!(snap.all.totals.completion_tokens, 150);
        assert_eq!(snap.all.totals.total_tokens, 1750);
        assert_eq!(snap.all.totals.cache_hit_tokens, 1100);
        assert_eq!(snap.all.totals.cache_miss_tokens, 500);
        assert_eq!(snap.today.totals.requests, 3);
        assert_eq!(snap.last_7d.totals.total_tokens, 1750);
        assert_eq!(snap.all.by_source.len(), 3);
        assert_eq!(snap.all.by_source[0].source, "chat");
        assert_eq!(snap.daily.len(), 14);
        assert_eq!(snap.daily.last().unwrap().requests, 3);
        assert_eq!(snap.recent.len(), 3);
        assert_eq!(snap.recent[0].source, "vision");
        assert_eq!(snap.recent[0].cache_hit_tokens, 0);
        assert_eq!(snap.recent[2].source, "chat");

        cleanup(db, &path);
    }
}

// ---------- workspaces & agent runs ----------

pub const BUILTIN_WORKSPACE_CLI_TOOLS: &[(&str, &str)] = &[
    ("opencode", "opencode"),
    ("codex", "codex"),
    ("claude code", "claude"),
    ("antigravity cli", "agy"),
    ("cursor", "agent"),
    ("github copilot cli", "copilot"),
    ("devin cli", "devin"),
    ("qoder cli", "qodercli"),
    ("kiro cli", "kiro-cli"),
    ("pi", "pi"),
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceRow {
    pub id: i64,
    pub name: String,
    pub root: String,
    pub data: serde_json::Value,
    pub last_used_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub favorite: bool,
    pub group_name: String,
    pub archived: bool,
    pub default_tool_id: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CliToolRow {
    pub id: i64,
    pub name: String,
    pub command: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CliLaunchRecord {
    pub id: i64,
    pub workspace_id: i64,
    pub workspace_name: String,
    pub workspace_path: String,
    pub tool_id: i64,
    pub tool_name: String,
    pub command: String,
    pub launched_at: String,
    pub proxy_enabled: bool,
    pub proxy_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CliSessionRecord {
    pub id: i64,
    pub workspace_id: i64,
    pub workspace_name: String,
    pub tool_id: i64,
    pub tool_name: String,
    pub title: String,
    pub source_path: String,
    pub updated_at: String,
    pub matched_by: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentRunRow {
    pub id: String,
    pub agent: String,
    pub workspace_id: Option<i64>,
    pub session_id: i64,
    pub title: String,
    pub root: String,
    pub mode: String,
    pub status: String,
    pub data: serde_json::Value,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentRunEvent {
    pub id: i64,
    pub run_id: String,
    pub kind: String,
    pub content: String,
    pub created_at: String,
}

fn workspace_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<WorkspaceRow> {
    let raw: String = r.get(3)?;
    Ok(WorkspaceRow {
        id: r.get(0)?,
        name: r.get(1)?,
        root: r.get(2)?,
        data: serde_json::from_str(&raw).unwrap_or_else(|_| serde_json::json!({})),
        last_used_at: r.get(4)?,
        created_at: r.get(5)?,
        updated_at: r.get(6)?,
        favorite: r.get::<_, i64>(7).unwrap_or(0) != 0,
        group_name: r.get::<_, String>(8).unwrap_or_default(),
        archived: r.get::<_, i64>(9).unwrap_or(0) != 0,
        default_tool_id: r.get(10).unwrap_or(None),
    })
}

fn agent_run_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<AgentRunRow> {
    let raw: String = r.get(8)?;
    Ok(AgentRunRow {
        id: r.get(0)?,
        agent: r.get(1)?,
        workspace_id: r.get(2)?,
        session_id: r.get(3)?,
        title: r.get(4)?,
        root: r.get(5)?,
        mode: r.get(6)?,
        status: r.get(7)?,
        data: serde_json::from_str(&raw).unwrap_or_else(|_| serde_json::json!({})),
        created_at: r.get(9)?,
        updated_at: r.get(10)?,
    })
}

const WORKSPACE_COLS: &str = "id, name, root, data_json, last_used_at, created_at, updated_at, favorite, group_name, archived, default_tool_id";
const AGENT_RUN_COLS: &str = "id, agent, workspace_id, session_id, title, root, mode, status, data_json, created_at, updated_at";

impl Db {
    pub fn workspace_list(&self) -> Result<Vec<WorkspaceRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT {WORKSPACE_COLS} FROM workspaces
             ORDER BY archived ASC, favorite DESC, COALESCE(last_used_at, updated_at, created_at) DESC, LOWER(name) ASC, id DESC"
        ))?;
        let rows = stmt.query_map([], workspace_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    pub fn workspace_get(&self, id: i64) -> Result<Option<WorkspaceRow>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(&format!("SELECT {WORKSPACE_COLS} FROM workspaces WHERE id=?1"), params![id], workspace_from_row)
            .optional()
            .map_err(Into::into)
    }

    pub fn workspace_by_name(&self, name: &str) -> Result<Option<WorkspaceRow>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(&format!("SELECT {WORKSPACE_COLS} FROM workspaces WHERE name=?1 COLLATE NOCASE"), params![name.trim()], workspace_from_row)
            .optional()
            .map_err(Into::into)
    }

    pub fn workspace_by_root(&self, normalized_root: &str) -> Result<Option<WorkspaceRow>> {
        let needle = normalized_root.trim().replace('\\', "/").to_lowercase();
        if needle.is_empty() {
            return Ok(None);
        }
        let all = self.workspace_list()?;
        Ok(all.into_iter().find(|w| {
            let r = w.root.trim().replace('\\', "/").to_lowercase();
            r == needle
        }))
    }

    /// id=0 新建；否则更新。名称唯一（忽略大小写）。更新时保留 favorite/group_name/archived/default_tool_id。
    pub fn workspace_save(&self, id: i64, name: &str, root: &str, data: &serde_json::Value) -> Result<WorkspaceRow> {
        let name = name.trim();
        if name.is_empty() {
            return Err(anyhow!("工作区名称不能为空"));
        }
        if let Some(existing) = self.workspace_by_name(name)? {
            if existing.id != id {
                return Err(anyhow!("已有同名工作区「{}」", existing.name));
            }
        }
        let now = now_str();
        let raw = serde_json::to_string(data)?;
        let conn = self.conn.lock().unwrap();
        let id = if id == 0 {
            conn.execute(
                "INSERT INTO workspaces(name, root, data_json, last_used_at, created_at, updated_at) VALUES(?1, ?2, ?3, ?4, ?4, ?4)",
                params![name, root.trim(), raw, now],
            )?;
            conn.last_insert_rowid()
        } else {
            let changed = conn.execute(
                "UPDATE workspaces SET name=?1, root=?2, data_json=?3, updated_at=?4 WHERE id=?5",
                params![name, root.trim(), raw, now, id],
            )?;
            if changed == 0 {
                return Err(anyhow!("工作区不存在"));
            }
            id
        };
        drop(conn);
        self.workspace_get(id)?.ok_or_else(|| anyhow!("工作区保存失败"))
    }

    pub fn workspace_update_org(
        &self,
        id: i64,
        group_name: Option<&str>,
        default_tool_id: Option<Option<i64>>,
    ) -> Result<WorkspaceRow> {
        let conn = self.conn.lock().unwrap();
        if let Some(g) = group_name {
            let changed = conn.execute(
                "UPDATE workspaces SET group_name=?1, updated_at=?2 WHERE id=?3",
                params![g.trim(), now_str(), id],
            )?;
            if changed == 0 {
                return Err(anyhow!("工作区不存在"));
            }
        }
        if let Some(tid) = default_tool_id {
            let changed = conn.execute(
                "UPDATE workspaces SET default_tool_id=?1, updated_at=?2 WHERE id=?3",
                params![tid, now_str(), id],
            )?;
            if changed == 0 {
                return Err(anyhow!("工作区不存在"));
            }
        }
        drop(conn);
        self.workspace_get(id)?.ok_or_else(|| anyhow!("工作区不存在"))
    }

    pub fn workspace_toggle_favorite(&self, id: i64) -> Result<WorkspaceRow> {
        let changed = self.conn.lock().unwrap().execute(
            "UPDATE workspaces SET favorite = CASE favorite WHEN 1 THEN 0 ELSE 1 END WHERE id=?1",
            params![id],
        )?;
        if changed == 0 {
            return Err(anyhow!("工作区不存在"));
        }
        self.workspace_get(id)?.ok_or_else(|| anyhow!("工作区不存在"))
    }

    pub fn workspace_toggle_archived(&self, id: i64) -> Result<WorkspaceRow> {
        let changed = self.conn.lock().unwrap().execute(
            "UPDATE workspaces SET archived = CASE archived WHEN 1 THEN 0 ELSE 1 END WHERE id=?1",
            params![id],
        )?;
        if changed == 0 {
            return Err(anyhow!("工作区不存在"));
        }
        self.workspace_get(id)?.ok_or_else(|| anyhow!("工作区不存在"))
    }

    pub fn workspace_set_default_tool(&self, workspace_id: i64, tool_id: Option<i64>) -> Result<WorkspaceRow> {
        let changed = self.conn.lock().unwrap().execute(
            "UPDATE workspaces SET default_tool_id=?1 WHERE id=?2",
            params![tool_id, workspace_id],
        )?;
        if changed == 0 {
            return Err(anyhow!("工作区不存在"));
        }
        self.workspace_get(workspace_id)?.ok_or_else(|| anyhow!("工作区不存在"))
    }

    pub fn workspace_delete(&self, id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM session_workspaces WHERE workspace_id=?1", params![id])?;
        conn.execute("DELETE FROM workspace_launch_history WHERE workspace_id=?1", params![id])?;
        conn.execute("DELETE FROM workspace_cli_sessions WHERE workspace_id=?1", params![id])?;
        conn.execute("DELETE FROM workspaces WHERE id=?1", params![id])?;
        Ok(())
    }

    pub fn workspace_touch(&self, id: i64) -> Result<()> {
        self.conn.lock().unwrap().execute("UPDATE workspaces SET last_used_at=?1 WHERE id=?2", params![now_str(), id])?;
        Ok(())
    }

    /// 从外部工具（如 CLI Manager）导入或补全单个工作区：已存在时保留原 data_json，仅补全分组/收藏/归档/默认工具/最近时间。
    /// 返回 (WorkspaceRow, 是否为新建)。
    pub fn workspace_import_upsert(
        &self,
        name: &str,
        root: &str,
        favorite: bool,
        group_name: &str,
        archived: bool,
        default_tool_id: Option<i64>,
        last_used_at: Option<&str>,
        created_at: Option<&str>,
    ) -> Result<(WorkspaceRow, bool)> {
        let trimmed_name = name.trim();
        let trimmed_root = root.trim();
        let trimmed_group = group_name.trim();
        let existing = if !trimmed_root.is_empty() {
            self.workspace_by_root(trimmed_root)?
        } else {
            None
        }
        .or_else(|| self.workspace_by_name(trimmed_name).ok().flatten());

        if let Some(ex) = existing {
            let next_fav = ex.favorite || favorite;
            let next_group = if !trimmed_group.is_empty() {
                trimmed_group.to_string()
            } else {
                ex.group_name.clone()
            };
            let next_arch = ex.archived || archived;
            let next_tool = ex.default_tool_id.or(default_tool_id);
            let next_last = match (&ex.last_used_at, last_used_at) {
                (None, Some(v)) if !v.trim().is_empty() => Some(v.to_string()),
                (Some(cur), Some(v)) if !v.trim().is_empty() && v > cur.as_str() => Some(v.to_string()),
                (cur, _) => cur.clone(),
            };
            let conn = self.conn.lock().unwrap();
            conn.execute(
                "UPDATE workspaces SET favorite=?1, group_name=?2, archived=?3, default_tool_id=?4, last_used_at=?5 WHERE id=?6",
                params![
                    if next_fav { 1 } else { 0 },
                    next_group,
                    if next_arch { 1 } else { 0 },
                    next_tool,
                    next_last,
                    ex.id
                ],
            )?;
            drop(conn);
            let updated = self.workspace_get(ex.id)?.ok_or_else(|| anyhow!("工作区更新失败"))?;
            return Ok((updated, false));
        }

        let base = if trimmed_name.is_empty() { "workspace" } else { trimmed_name };
        let mut final_name = base.to_string();
        let mut suffix = 2u32;
        while self.workspace_by_name(&final_name)?.is_some() {
            final_name = format!("{base} ({suffix})");
            suffix += 1;
        }
        let now = now_str();
        let created = created_at
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&now);
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO workspaces(name, root, data_json, last_used_at, created_at, updated_at, favorite, group_name, archived, default_tool_id)
             VALUES(?1, ?2, '{}', ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                final_name,
                trimmed_root,
                last_used_at.filter(|s| !s.trim().is_empty()),
                created,
                now,
                if favorite { 1 } else { 0 },
                trimmed_group,
                if archived { 1 } else { 0 },
                default_tool_id,
            ],
        )?;
        let id = conn.last_insert_rowid();
        drop(conn);
        let inserted = self.workspace_get(id)?.ok_or_else(|| anyhow!("工作区插入失败"))?;
        Ok((inserted, true))
    }

    // ---------- workspace CLI tools / history / sessions ----------

    pub fn cli_tool_list(&self) -> Result<Vec<CliToolRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT id, name, command, enabled FROM workspace_cli_tools ORDER BY id ASC")?;
        let rows = stmt.query_map([], |r| {
            Ok(CliToolRow {
                id: r.get(0)?,
                name: r.get(1)?,
                command: r.get(2)?,
                enabled: r.get::<_, i64>(3)? != 0,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    pub fn cli_tool_get(&self, id: i64) -> Result<Option<CliToolRow>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, name, command, enabled FROM workspace_cli_tools WHERE id=?1",
            params![id],
            |r| {
                Ok(CliToolRow {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    command: r.get(2)?,
                    enabled: r.get::<_, i64>(3)? != 0,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn cli_tool_save(&self, id: i64, name: &str, command: &str, enabled: bool) -> Result<CliToolRow> {
        let name = name.trim();
        let command = command.trim();
        if name.is_empty() {
            return Err(anyhow!("工具名称不能为空"));
        }
        if command.is_empty() {
            return Err(anyhow!("启动命令不能为空"));
        }
        let conn = self.conn.lock().unwrap();
        let saved_id = if id == 0 {
            conn.execute(
                "INSERT INTO workspace_cli_tools(name, command, enabled) VALUES(?1, ?2, ?3)",
                params![name, command, if enabled { 1 } else { 0 }],
            )
            .map_err(|e| anyhow!("保存工具失败（名称可能重复）: {e}"))?;
            conn.last_insert_rowid()
        } else {
            let changed = conn
                .execute(
                    "UPDATE workspace_cli_tools SET name=?1, command=?2, enabled=?3 WHERE id=?4",
                    params![name, command, if enabled { 1 } else { 0 }, id],
                )
                .map_err(|e| anyhow!("更新工具失败（名称可能重复）: {e}"))?;
            if changed == 0 {
                return Err(anyhow!("工具不存在"));
            }
            id
        };
        drop(conn);
        self.cli_tool_get(saved_id)?.ok_or_else(|| anyhow!("工具保存失败"))
    }

    pub fn cli_tool_delete(&self, id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("UPDATE workspaces SET default_tool_id=NULL WHERE default_tool_id=?1", params![id])?;
        conn.execute("DELETE FROM workspace_launch_history WHERE tool_id=?1", params![id])?;
        conn.execute("DELETE FROM workspace_cli_sessions WHERE tool_id=?1", params![id])?;
        let changed = conn.execute("DELETE FROM workspace_cli_tools WHERE id=?1", params![id])?;
        if changed == 0 {
            return Err(anyhow!("工具不存在"));
        }
        Ok(())
    }

    pub fn cli_tool_seed_builtins(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        for (name, command) in BUILTIN_WORKSPACE_CLI_TOOLS {
            conn.execute(
                "INSERT INTO workspace_cli_tools(name, command, enabled) VALUES(?1, ?2, 1)
                 ON CONFLICT(name) DO NOTHING",
                params![name, command],
            )?;
        }
        Ok(())
    }

    pub fn cli_launch_history_add(
        &self,
        workspace_id: i64,
        tool_id: i64,
        command: &str,
        proxy_enabled: bool,
        proxy_url: Option<&str>,
    ) -> Result<()> {
        let now = now_str();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO workspace_launch_history(workspace_id, tool_id, command, launched_at, proxy_enabled, proxy_url)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
            params![workspace_id, tool_id, command, now, if proxy_enabled { 1 } else { 0 }, proxy_url],
        )?;
        conn.execute(
            "UPDATE workspaces SET last_used_at=?1 WHERE id=?2",
            params![now, workspace_id],
        )?;
        conn.execute(
            "DELETE FROM workspace_launch_history
             WHERE id NOT IN (SELECT id FROM workspace_launch_history ORDER BY launched_at DESC, id DESC LIMIT 200)",
            [],
        )?;
        Ok(())
    }

    pub fn cli_launch_history_list(&self, limit: usize) -> Result<Vec<CliLaunchRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT h.id, h.workspace_id, w.name, w.root, h.tool_id, t.name, h.command, h.launched_at, h.proxy_enabled, h.proxy_url
             FROM workspace_launch_history h
             JOIN workspaces w ON w.id = h.workspace_id
             JOIN workspace_cli_tools t ON t.id = h.tool_id
             ORDER BY h.launched_at DESC, h.id DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |r| {
            Ok(CliLaunchRecord {
                id: r.get(0)?,
                workspace_id: r.get(1)?,
                workspace_name: r.get(2)?,
                workspace_path: r.get(3)?,
                tool_id: r.get(4)?,
                tool_name: r.get(5)?,
                command: r.get(6)?,
                launched_at: r.get(7)?,
                proxy_enabled: r.get::<_, i64>(8)? != 0,
                proxy_url: r.get(9)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    pub fn cli_session_upsert(
        &self,
        workspace_id: i64,
        tool_id: i64,
        title: &str,
        source_path: &str,
        updated_at: &str,
        matched_by: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO workspace_cli_sessions(workspace_id, tool_id, title, source_path, updated_at, matched_by)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(workspace_id, tool_id, source_path)
             DO UPDATE SET title=excluded.title, updated_at=excluded.updated_at, matched_by=excluded.matched_by",
            params![workspace_id, tool_id, title, source_path, updated_at, matched_by],
        )?;
        Ok(())
    }

    pub fn cli_sessions_list(&self, limit: usize) -> Result<Vec<CliSessionRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT s.id, s.workspace_id, w.name, s.tool_id, t.name, s.title, s.source_path, s.updated_at, s.matched_by
             FROM workspace_cli_sessions s
             JOIN workspaces w ON w.id = s.workspace_id
             JOIN workspace_cli_tools t ON t.id = s.tool_id
             ORDER BY s.updated_at DESC, s.id DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |r| {
            Ok(CliSessionRecord {
                id: r.get(0)?,
                workspace_id: r.get(1)?,
                workspace_name: r.get(2)?,
                tool_id: r.get(3)?,
                tool_name: r.get(4)?,
                title: r.get(5)?,
                source_path: r.get(6)?,
                updated_at: r.get(7)?,
                matched_by: r.get(8)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    pub fn session_workspace(&self, session_id: i64) -> Result<Option<i64>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT workspace_id FROM session_workspaces WHERE session_id=?1", params![session_id], |r| r.get(0))
            .optional()
            .map_err(Into::into)
    }

    pub fn set_session_workspace(&self, session_id: i64, workspace_id: Option<i64>) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        match workspace_id {
            Some(id) => conn.execute(
                "INSERT INTO session_workspaces(session_id, workspace_id) VALUES(?1, ?2)
                 ON CONFLICT(session_id) DO UPDATE SET workspace_id=excluded.workspace_id",
                params![session_id, id],
            )?,
            None => conn.execute("DELETE FROM session_workspaces WHERE session_id=?1", params![session_id])?,
        };
        Ok(())
    }

    pub fn agent_run_create(&self, run: &AgentRunRow) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO agent_runs(id, agent, workspace_id, session_id, title, root, mode, status, data_json, created_at, updated_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)",
            params![run.id, run.agent, run.workspace_id, run.session_id, run.title, run.root, run.mode, run.status, serde_json::to_string(&run.data)?, now_str()],
        )?;
        Ok(())
    }

    pub fn agent_run_get(&self, id: &str) -> Result<Option<AgentRunRow>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(&format!("SELECT {AGENT_RUN_COLS} FROM agent_runs WHERE id=?1"), params![id], agent_run_from_row)
            .optional()
            .map_err(Into::into)
    }

    pub fn agent_run_list(&self, limit: usize) -> Result<Vec<AgentRunRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!("SELECT {AGENT_RUN_COLS} FROM agent_runs ORDER BY updated_at DESC LIMIT ?1"))?;
        let rows = stmt.query_map(params![limit as i64], agent_run_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    pub fn agent_run_update(&self, id: &str, status: &str, data: &serde_json::Value) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "UPDATE agent_runs SET status=?2, data_json=?3, updated_at=?4 WHERE id=?1",
            params![id, status, serde_json::to_string(data)?, now_str()],
        )?;
        Ok(())
    }

    pub fn agent_run_event(&self, run_id: &str, kind: &str, content: &str) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO agent_run_events(run_id, kind, content, created_at) VALUES(?1, ?2, ?3, ?4)",
            params![run_id, kind, content, now_str()],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn agent_run_events(&self, run_id: &str, after: i64, limit: usize) -> Result<Vec<AgentRunEvent>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT id, run_id, kind, content, created_at FROM agent_run_events WHERE run_id=?1 AND id>?2 ORDER BY id LIMIT ?3")?;
        let rows = stmt.query_map(params![run_id, after, limit as i64], |r| {
            Ok(AgentRunEvent { id: r.get(0)?, run_id: r.get(1)?, kind: r.get(2)?, content: r.get(3)?, created_at: r.get(4)? })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    /// 应用重启时外派进程已不存在：运行中的标记为 idle（可用原会话追问续接）。
    pub fn recover_agent_runs(&self) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "UPDATE agent_runs SET status='idle', updated_at=?1 WHERE status IN ('running','asking')",
            params![now_str()],
        )?;
        Ok(())
    }

    // ---- 服务端模式：同步元数据、Outbox、外部 CLI 与双端定时任务存储 ----

    pub fn list_all_settings(&self) -> Result<Vec<(String, String)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT key, value FROM settings ORDER BY key ASC")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    pub fn delete_setting(&self, key: &str) -> Result<()> {
        self.conn
            .lock()
            .unwrap()
            .execute("DELETE FROM settings WHERE key=?1", params![key])?;
        Ok(())
    }

    pub fn cloud_meta_get(&self, key: &str) -> Result<Option<String>> {
        self.conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT value FROM cloud_sync_meta WHERE key=?1",
                params![key],
                |r| r.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn cloud_meta_set(&self, key: &str, value: &str) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT OR REPLACE INTO cloud_sync_meta(key, value) VALUES(?1, ?2)",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn cloud_outbox_put(
        &self,
        namespace: &str,
        entity_id: &str,
        op: &str,
        payload_json: &str,
        updated_at: &str,
    ) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT INTO cloud_sync_outbox(namespace, entity_id, op, payload_json, updated_at)
             VALUES(?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(namespace, entity_id) DO UPDATE SET
               op=excluded.op, payload_json=excluded.payload_json, updated_at=excluded.updated_at",
            params![namespace, entity_id, op, payload_json, updated_at],
        )?;
        Ok(())
    }

    pub fn cloud_outbox_list(&self, limit: usize) -> Result<Vec<(i64, String, String, String, String, String)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, namespace, entity_id, op, payload_json, updated_at
             FROM cloud_sync_outbox ORDER BY id ASC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    pub fn cloud_outbox_delete(&self, ids: &[i64]) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        for id in ids {
            conn.execute("DELETE FROM cloud_sync_outbox WHERE id=?1", params![id])?;
        }
        Ok(())
    }

    pub fn cloud_outbox_count(&self) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.query_row("SELECT COUNT(*) FROM cloud_sync_outbox", [], |r| r.get(0))?)
    }

    pub fn list_todos_with_sync_id(&self) -> Result<Vec<(String, Todo)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT sync_id, id, title, note, due_at, repeat_rule, priority, status, reminded, remind_mode, created_at, done_at
             FROM todos ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            let sid: String = r.get(0)?;
            Ok((
                sid,
                Todo {
                    id: r.get(1)?,
                    title: r.get(2)?,
                    note: r.get(3)?,
                    due_at: r.get(4)?,
                    repeat_rule: r.get(5)?,
                    priority: r.get(6)?,
                    status: r.get(7)?,
                    reminded: r.get::<_, i64>(8)? != 0,
                    remind_mode: r.get(9)?,
                    created_at: r.get(10)?,
                    done_at: r.get(11)?,
                },
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    pub fn upsert_todo_by_sync_id(&self, sync_id: &str, t: &Todo) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let existing: Option<i64> = conn
            .query_row(
                "SELECT id FROM todos WHERE sync_id=?1",
                params![sync_id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = existing {
            conn.execute(
                "UPDATE todos SET title=?1, note=?2, due_at=?3, repeat_rule=?4, priority=?5, status=?6, reminded=?7, remind_mode=?8, done_at=?9 WHERE id=?10",
                params![
                    t.title, t.note, t.due_at, t.repeat_rule, t.priority, t.status,
                    if t.reminded { 1 } else { 0 }, t.remind_mode, t.done_at, id
                ],
            )?;
        } else {
            conn.execute(
                "INSERT INTO todos(sync_id, title, note, due_at, repeat_rule, priority, status, reminded, remind_mode, created_at, done_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    sync_id, t.title, t.note, t.due_at, t.repeat_rule, t.priority, t.status,
                    if t.reminded { 1 } else { 0 }, t.remind_mode, t.created_at, t.done_at
                ],
            )?;
        }
        Ok(())
    }

    pub fn delete_todo_by_sync_id(&self, sync_id: &str) -> Result<()> {
        self.conn
            .lock()
            .unwrap()
            .execute("DELETE FROM todos WHERE sync_id=?1", params![sync_id])?;
        Ok(())
    }

    pub fn upsert_profile_entry_raw(&self, label: &str, content: &str, updated_at: &str) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT INTO profile_entries(label, content, created_at, updated_at) VALUES(?1, ?2, ?3, ?3)
             ON CONFLICT(label) DO UPDATE SET content=excluded.content, updated_at=excluded.updated_at",
            params![label, content, updated_at],
        )?;
        Ok(())
    }

    pub fn delete_profile_entry_by_label(&self, label: &str) -> Result<()> {
        self.conn
            .lock()
            .unwrap()
            .execute("DELETE FROM profile_entries WHERE label=?1", params![label])?;
        Ok(())
    }

    pub fn list_all_browser_recipes(&self) -> Result<Vec<BrowserRecipe>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, name, site_pattern, goal, recipe_json, verification_json, success_count, failure_count, last_used_at, created_at, updated_at
             FROM browser_recipes ORDER BY updated_at DESC",
        )?;
        let rows = stmt.query_map([], browser_recipe_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    pub fn upsert_browser_recipe_raw(&self, r: &BrowserRecipe) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT INTO browser_recipes(name, site_pattern, goal, recipe_json, verification_json, success_count, failure_count, last_used_at, created_at, updated_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(name) DO UPDATE SET
               site_pattern=excluded.site_pattern, goal=excluded.goal, recipe_json=excluded.recipe_json,
               verification_json=excluded.verification_json, updated_at=excluded.updated_at",
            params![
                r.name, r.site_pattern, r.goal, r.recipe_json, r.verification_json,
                r.success_count, r.failure_count, r.last_used_at, r.created_at, r.updated_at
            ],
        )?;
        Ok(())
    }

    pub fn delete_browser_recipe_by_name(&self, name: &str) -> Result<()> {
        self.conn
            .lock()
            .unwrap()
            .execute("DELETE FROM browser_recipes WHERE name=?1", params![name])?;
        Ok(())
    }

    pub fn list_cloud_cli_tools(&self) -> Result<Vec<(String, String, String)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT id, spec_json, updated_at FROM cloud_cli_tools ORDER BY id ASC")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    pub fn save_cloud_cli_tool(&self, id: &str, spec_json: &str, updated_at: &str) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT OR REPLACE INTO cloud_cli_tools(id, spec_json, updated_at) VALUES(?1, ?2, ?3)",
            params![id, spec_json, updated_at],
        )?;
        Ok(())
    }

    pub fn delete_cloud_cli_tool(&self, id: &str) -> Result<()> {
        self.conn
            .lock()
            .unwrap()
            .execute("DELETE FROM cloud_cli_tools WHERE id=?1", params![id])?;
        Ok(())
    }

    pub fn list_cloud_cli_secrets(&self) -> Result<Vec<(String, String, String)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT tool_id, secrets_json, updated_at FROM cloud_cli_secrets ORDER BY tool_id ASC")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    pub fn get_cloud_cli_secret(&self, tool_id: &str) -> Result<Option<String>> {
        self.conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT secrets_json FROM cloud_cli_secrets WHERE tool_id=?1",
                params![tool_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn save_cloud_cli_secret(&self, tool_id: &str, secrets_json: &str, updated_at: &str) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT OR REPLACE INTO cloud_cli_secrets(tool_id, secrets_json, updated_at) VALUES(?1, ?2, ?3)",
            params![tool_id, secrets_json, updated_at],
        )?;
        Ok(())
    }

    pub fn list_cloud_scheduled_jobs(&self) -> Result<Vec<(String, String, String)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT id, job_json, updated_at FROM cloud_scheduled_jobs ORDER BY updated_at DESC")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    pub fn save_cloud_scheduled_job(&self, id: &str, job_json: &str, updated_at: &str) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT OR REPLACE INTO cloud_scheduled_jobs(id, job_json, updated_at) VALUES(?1, ?2, ?3)",
            params![id, job_json, updated_at],
        )?;
        Ok(())
    }

    pub fn delete_cloud_scheduled_job(&self, id: &str) -> Result<()> {
        self.conn
            .lock()
            .unwrap()
            .execute("DELETE FROM cloud_scheduled_jobs WHERE id=?1", params![id])?;
        Ok(())
    }

    pub fn save_cloud_job_run(&self, id: &str, job_id: &str, run_json: &str, started_at: &str) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT OR REPLACE INTO cloud_job_runs(id, job_id, run_json, started_at) VALUES(?1, ?2, ?3, ?4)",
            params![id, job_id, run_json, started_at],
        )?;
        Ok(())
    }

    pub fn list_cloud_job_runs(&self, job_id: Option<&str>, limit: usize) -> Result<Vec<String>> {
        let conn = self.conn.lock().unwrap();
        if let Some(jid) = job_id {
            let mut stmt = conn.prepare("SELECT run_json FROM cloud_job_runs WHERE job_id=?1 ORDER BY started_at DESC LIMIT ?2")?;
            let rows = stmt.query_map(params![jid, limit as i64], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
        } else {
            let mut stmt = conn.prepare("SELECT run_json FROM cloud_job_runs ORDER BY started_at DESC LIMIT ?1")?;
            let rows = stmt.query_map(params![limit as i64], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
        }
    }

    pub fn list_startup_tasks(&self) -> Result<Vec<(String, String, String)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, task_json, updated_at FROM startup_tasks ORDER BY updated_at DESC",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    pub fn get_startup_task(&self, id: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT task_json FROM startup_tasks WHERE id=?1",
            params![id],
            |r| r.get(0),
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn save_startup_task(&self, id: &str, task_json: &str, updated_at: &str) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT OR REPLACE INTO startup_tasks(id, task_json, updated_at) VALUES(?1, ?2, ?3)",
            params![id, task_json, updated_at],
        )?;
        Ok(())
    }

    pub fn delete_startup_task(&self, id: &str) -> Result<bool> {
        let affected = self
            .conn
            .lock()
            .unwrap()
            .execute("DELETE FROM startup_tasks WHERE id=?1", params![id])?;
        Ok(affected > 0)
    }

    /// 查找或创建指定标题的独立后台会话，不切换 `current_session_id`。
    pub fn get_or_create_named_session(&self, title: &str) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        let existing: Option<i64> = conn
            .query_row(
                "SELECT id FROM chat_sessions WHERE title=?1 ORDER BY id ASC LIMIT 1",
                params![title],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = existing {
            return Ok(id);
        }
        let now = now_str();
        conn.execute(
            "INSERT INTO chat_sessions(title, created_at, updated_at) VALUES(?1, ?2, ?2)",
            params![title, now],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// 读取指定会话在某条请求消息之后最新一条 assistant 回复内容。
    pub fn latest_assistant_message_after(&self, session_id: i64, after_id: i64) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT content FROM chat_messages
             WHERE session_id=?1 AND id>?2 AND role='assistant'
             ORDER BY id DESC LIMIT 1",
            params![session_id, after_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(Into::into)
    }
}

#[cfg(test)]
mod workspace_store_tests {
    use super::*;

    #[test]
    fn workspaces_are_unique_and_bound_per_session() {
        let path = std::env::temp_dir().join(format!("shiguang-ws-{}.db", uuid::Uuid::new_v4()));
        let db = Db::new(&path).unwrap();
        let ws = db.workspace_save(0, "博客", "D:/blok", &serde_json::json!({"aliases":["blog"]})).unwrap();
        assert!(db.workspace_save(0, "博客", "D:/other", &serde_json::json!({})).is_err());
        let updated = db.workspace_save(ws.id, "博客", "D:/blok2", &serde_json::json!({})).unwrap();
        assert_eq!(updated.root, "D:/blok2");
        db.set_session_workspace(7, Some(ws.id)).unwrap();
        assert_eq!(db.session_workspace(7).unwrap(), Some(ws.id));
        db.workspace_delete(ws.id).unwrap();
        assert_eq!(db.session_workspace(7).unwrap(), None);
        drop(db);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("db-wal"));
        let _ = std::fs::remove_file(path.with_extension("db-shm"));
    }

    #[test]
    fn workspace_cli_org_tools_history_and_sessions() {
        let path = std::env::temp_dir().join(format!("shiguang-ws-cli-{}.db", uuid::Uuid::new_v4()));
        let db = Db::new(&path).unwrap();

        // Builtin tools seeded on first init
        let tools = db.cli_tool_list().unwrap();
        assert!(tools.len() >= 10);
        let codex = tools.iter().find(|t| t.name == "codex").unwrap();

        // Create workspace & update org metadata
        let ws = db
            .workspace_save(0, "测试项目", "D:/openspace/demo", &serde_json::json!({}))
            .unwrap();
        let ws = db
            .workspace_update_org(ws.id, Some("公司项目"), Some(Some(codex.id)))
            .unwrap();
        assert_eq!(ws.group_name, "公司项目");
        assert_eq!(ws.default_tool_id, Some(codex.id));

        // Toggle favorite & archived
        let ws = db.workspace_toggle_favorite(ws.id).unwrap();
        assert!(ws.favorite);
        let ws = db.workspace_toggle_archived(ws.id).unwrap();
        assert!(ws.archived);

        // Save keeps org metadata intact
        let ws = db
            .workspace_save(ws.id, "测试项目", "D:/openspace/demo", &serde_json::json!({"summary":"hi"}))
            .unwrap();
        assert!(ws.favorite);
        assert!(ws.archived);
        assert_eq!(ws.group_name, "公司项目");
        assert_eq!(ws.default_tool_id, Some(codex.id));

        // Launch history & session index
        db.cli_launch_history_add(ws.id, codex.id, "codex", true, Some("http://127.0.0.1:7890"))
            .unwrap();
        let hist = db.cli_launch_history_list(10).unwrap();
        assert_eq!(hist.len(), 1);
        assert!(hist[0].proxy_enabled);
        assert_eq!(hist[0].proxy_url.as_deref(), Some("http://127.0.0.1:7890"));

        db.cli_session_upsert(ws.id, codex.id, "rollout.jsonl", "C:/Users/u/.codex/rollout.jsonl", "2026-12-30T00:00:00Z", "workspace_path")
            .unwrap();
        let sess = db.cli_sessions_list(10).unwrap();
        assert_eq!(sess.len(), 1);
        assert_eq!(sess[0].title, "rollout.jsonl");

        // Deleting tool clears workspace.default_tool_id and cleans related records
        db.cli_tool_delete(codex.id).unwrap();
        let ws_after = db.workspace_get(ws.id).unwrap().unwrap();
        assert_eq!(ws_after.default_tool_id, None);
        assert!(db.cli_launch_history_list(10).unwrap().is_empty());
        assert!(db.cli_sessions_list(10).unwrap().is_empty());

        drop(db);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("db-wal"));
        let _ = std::fs::remove_file(path.with_extension("db-shm"));
    }
}
