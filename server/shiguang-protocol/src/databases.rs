use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 脱敏后的数据库连接配置（不包含明文密码）。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct DatabaseProfileSummary {
    pub id: String,
    pub name: String,
    /// `"mysql"` | `"postgres"`
    pub db_type: String,
    /// `"prod"` | `"staging"` | `"dev"` | 自定义
    pub env: String,
    pub group: String,
    pub host: String,
    pub port: u16,
    pub database: String,
    pub username: String,
    /// `"disabled"` | `"preferred"` | `"required"`
    pub ssl_mode: String,
    /// 可选：通过已配置的 SSH 服务器 ID 建立隧道访问内网数据库。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_server_id: Option<String>,
    /// 生产库可开启只读保护，禁止任何写 SQL。
    pub read_only: bool,
    pub note: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<i64>,
    pub has_password: bool,
}

/// 同步数据库条目时同时携带加密密码。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatabaseSyncBundle {
    pub profile: Value,
    #[serde(default)]
    pub password: Option<String>,
}

/// 新增或更新数据库连接请求；`password` 为 `None` 时编辑保留原密码，为 `Some("")` 时清空。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct UpsertDatabaseRequest {
    pub name: String,
    #[serde(default = "default_db_type")]
    pub db_type: String,
    #[serde(default = "default_db_env")]
    pub env: String,
    pub group: String,
    pub host: String,
    pub port: u16,
    pub database: String,
    pub username: String,
    #[serde(default = "default_ssl_mode")]
    pub ssl_mode: String,
    #[serde(default)]
    pub ssh_server_id: Option<String>,
    #[serde(default)]
    pub read_only: bool,
    pub note: String,
    pub password: Option<String>,
}

fn default_db_type() -> String {
    "mysql".into()
}

fn default_db_env() -> String {
    "dev".into()
}

fn default_ssl_mode() -> String {
    "preferred".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestDatabaseResponse {
    pub ok: bool,
    pub version: String,
    pub latency_ms: u64,
    pub via_ssh_tunnel: bool,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SqlRiskLevel {
    ReadOnly,
    Write,
    Dangerous,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbQueryRequest {
    pub sql: String,
    /// 可选：临时切换查询的 schema / database 名。
    #[serde(default)]
    pub database: Option<String>,
    /// 返回最大行数（默认 200，上限 2000）。
    #[serde(default = "default_max_rows")]
    pub max_rows: usize,
    /// 查询超时秒数（默认 15，上限 120）。
    #[serde(default = "default_query_timeout_secs")]
    pub timeout_secs: u64,
    /// 写操作（INSERT/UPDATE/DELETE）需显式确认允许。
    #[serde(default)]
    pub allow_write: bool,
    /// 高危操作（无 WHERE 的 UPDATE/DELETE、DROP/TRUNCATE/ALTER）需显式二次确认。
    #[serde(default)]
    pub allow_dangerous: bool,
}

fn default_max_rows() -> usize {
    200
}

fn default_query_timeout_secs() -> u64 {
    15
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbQueryResponse {
    pub risk_level: SqlRiskLevel,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    pub rows_affected: u64,
    pub truncated: bool,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbTableInfo {
    pub schema: String,
    pub name: String,
    pub table_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_estimate: Option<i64>,
    #[serde(default)]
    pub comment: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbTablesResponse {
    pub database: String,
    pub tables: Vec<DbTableInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbColumnInfo {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    pub is_primary_key: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_value: Option<String>,
    #[serde(default)]
    pub comment: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbIndexInfo {
    pub name: String,
    pub unique: bool,
    pub columns: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbSchemaResponse {
    pub schema: String,
    pub table: String,
    pub columns: Vec<DbColumnInfo>,
    pub indexes: Vec<DbIndexInfo>,
}
