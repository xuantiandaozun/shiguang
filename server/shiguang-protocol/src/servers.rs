use serde::{Deserialize, Serialize};

/// 脱敏后的服务器信息（绝不包含明文密码或私钥内容）。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct RemoteServerSummary {
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub group: String,
    pub tags: Vec<String>,
    pub note: String,
    pub auth: String,
    pub private_key: String,
    pub fingerprint: Option<String>,
    pub allow_host_key_changes: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<i64>,
    pub has_secret: bool,
    pub has_private_key: bool,
}

/// 新增或更新服务器请求；`secret` / `private_key_content` 为 `None` 时编辑保留原值，为 `Some("")` 时清空。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct UpsertServerRequest {
    pub name: String,
    pub host: String,
    #[serde(default = "default_ssh_port")]
    pub port: u16,
    pub username: String,
    pub group: String,
    pub tags: Vec<String>,
    pub note: String,
    /// `"password"` | `"key"` | `"agent"`
    #[serde(default = "default_auth_kind")]
    pub auth: String,
    pub private_key: String,
    pub allow_host_key_changes: bool,
    pub secret: Option<String>,
    pub private_key_content: Option<String>,
}

fn default_ssh_port() -> u16 {
    22
}

fn default_auth_kind() -> String {
    "password".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestServerResponse {
    /// `"connected"` | `"needs_trust"` | `"error"`
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_fingerprint: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrustHostKeyRequest {
    pub fingerprint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SshExecRequest {
    pub command: String,
    #[serde(default)]
    pub workdir: Option<String>,
    #[serde(default = "default_exec_timeout_secs")]
    pub timeout_secs: u64,
    /// 可选同步等待毫秒数（上限 30000）；>0 时若命令在此时间内结束则直接返回结果和输出。
    #[serde(default)]
    pub wait_ms: u64,
}

fn default_exec_timeout_secs() -> u64 {
    600
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteExecTask {
    pub id: String,
    pub server_id: String,
    pub server_name: String,
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
    /// `"running"` | `"succeeded"` | `"failed"` | `"cancelled"` | `"timeout"`
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub output_bytes: u64,
    pub started_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteExecTaskOutputResponse {
    pub task: RemoteExecTask,
    pub output: String,
    pub next_offset: u64,
    pub has_more: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SftpEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified: Option<i64>,
    #[serde(default)]
    pub permissions: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SftpListResponse {
    pub path: String,
    pub entries: Vec<SftpEntry>,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SftpReadTextResponse {
    pub path: String,
    pub content: String,
    pub size: u64,
    pub truncated: bool,
    pub from_tail: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TerminalWsClientMsg {
    /// UTF-8 或控制字符输入（支持直接发送文本或 base64，默认 UTF-8 文本）。
    Input {
        data: String,
        #[serde(default)]
        encoding: Option<String>,
    },
    Resize {
        cols: u32,
        rows: u32,
    },
    Ping,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TerminalWsServerMsg {
    Connected {
        server_id: String,
        server_name: String,
    },
    /// 终端输出（UTF-8 损失转换后的文本，同时可选 raw_base64）。
    Output {
        data: String,
    },
    Exit {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<i32>,
        reason: String,
    },
    Error {
        message: String,
    },
    Pong,
}
