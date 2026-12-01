use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextMessage {
    pub msg_id: i64,
    pub role: String,
    pub content: String,
    #[serde(default)]
    pub tool_summary: Option<String>,
    #[serde(default)]
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextAttachment {
    pub name: String,
    #[serde(default)]
    pub content_type: String,
    #[serde(default)]
    pub text_content: Option<String>,
    #[serde(default)]
    pub blob_sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceHint {
    pub name: String,
    #[serde(default)]
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionContextSnapshot {
    pub origin_device_id: String,
    pub origin_session_id: i64,
    #[serde(default)]
    pub session_title: String,
    #[serde(default)]
    pub compacted_summary: Option<String>,
    #[serde(default)]
    pub recent_messages: Vec<ContextMessage>,
    #[serde(default)]
    pub active_skills: Vec<String>,
    #[serde(default)]
    pub workspace_hint: Option<WorkspaceHint>,
    #[serde(default)]
    pub attachments: Vec<ContextAttachment>,
    #[serde(default)]
    pub last_msg_id: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerExecutionPolicy {
    #[serde(default = "default_true")]
    pub allow_web: bool,
    #[serde(default = "default_true")]
    pub allow_shell: bool,
    #[serde(default = "default_true")]
    pub allow_cli_tools: bool,
    #[serde(default = "default_true")]
    pub allow_skills: bool,
    #[serde(default = "default_true")]
    pub checkpoint_on_risk: bool,
    #[serde(default = "default_max_rounds")]
    pub max_rounds: usize,
}

fn default_true() -> bool {
    true
}
fn default_max_rounds() -> usize {
    30
}

impl Default for ServerExecutionPolicy {
    fn default() -> Self {
        Self {
            allow_web: true,
            allow_shell: true,
            allow_cli_tools: true,
            allow_skills: true,
            checkpoint_on_risk: true,
            max_rounds: 30,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateServerTaskRequest {
    pub title: String,
    pub goal: String,
    #[serde(default)]
    pub context_snapshot: Option<SessionContextSnapshot>,
    #[serde(default)]
    pub execution_policy: ServerExecutionPolicy,
    #[serde(default)]
    pub model_override: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplyServerTaskRequest {
    pub message: String,
    #[serde(default)]
    pub delta_messages: Vec<ContextMessage>,
    #[serde(default)]
    pub approve_checkpoint: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerTaskSummary {
    pub id: String,
    pub title: String,
    pub goal: String,
    pub origin_device_id: String,
    pub origin_session_id: i64,
    pub status: String,
    #[serde(default)]
    pub question: Option<String>,
    #[serde(default)]
    pub result: Option<String>,
    #[serde(default)]
    pub last_msg_id: i64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerTaskMessage {
    pub id: i64,
    pub task_id: String,
    pub role: String,
    pub content: String,
    #[serde(default)]
    pub meta_json: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerTaskDetail {
    pub task: ServerTaskSummary,
    pub messages: Vec<ServerTaskMessage>,
    #[serde(default)]
    pub checkpoint: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerChatSession {
    pub id: String,
    pub title: String,
    pub created_at: String,
    pub updated_at: String,
    pub msg_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerChatMessage {
    pub id: i64,
    pub session_id: String,
    pub role: String,
    pub content: String,
    #[serde(default)]
    pub reasoning: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateServerChatRequest {
    #[serde(default)]
    pub title: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendServerChatRequest {
    pub content: String,
    #[serde(default)]
    pub model_override: Option<String>,
}
