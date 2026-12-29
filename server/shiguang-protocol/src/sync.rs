use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncNamespace {
    Settings,
    ProfileEntries,
    Skills,
    Servers,
    Databases,
    Workspaces,
    Todos,
    BrowserRecipes,
    PluginSettings,
    UserPlugins,
    PluginData,
    CliTools,
    CliSecrets,
    ScheduledJobs,
}

impl SyncNamespace {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Settings => "settings",
            Self::ProfileEntries => "profile_entries",
            Self::Skills => "skills",
            Self::Servers => "servers",
            Self::Databases => "databases",
            Self::Workspaces => "workspaces",
            Self::Todos => "todos",
            Self::BrowserRecipes => "browser_recipes",
            Self::PluginSettings => "plugin_settings",
            Self::UserPlugins => "user_plugins",
            Self::PluginData => "plugin_data",
            Self::CliTools => "cli_tools",
            Self::CliSecrets => "cli_secrets",
            Self::ScheduledJobs => "scheduled_jobs",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s {
            "settings" => Some(Self::Settings),
            "profile_entries" => Some(Self::ProfileEntries),
            "skills" => Some(Self::Skills),
            "servers" => Some(Self::Servers),
            "databases" => Some(Self::Databases),
            "workspaces" => Some(Self::Workspaces),
            "todos" => Some(Self::Todos),
            "browser_recipes" => Some(Self::BrowserRecipes),
            "plugin_settings" => Some(Self::PluginSettings),
            "user_plugins" => Some(Self::UserPlugins),
            "plugin_data" => Some(Self::PluginData),
            "cli_tools" => Some(Self::CliTools),
            "cli_secrets" => Some(Self::CliSecrets),
            "scheduled_jobs" => Some(Self::ScheduledJobs),
            _ => None,
        }
    }

    pub fn is_sensitive(&self) -> bool {
        matches!(
            self,
            Self::Settings
                | Self::Servers
                | Self::Databases
                | Self::CliSecrets
                | Self::PluginSettings
                | Self::PluginData
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncOp {
    Upsert,
    Delete,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncMutation {
    pub namespace: SyncNamespace,
    pub entity_id: String,
    pub op: SyncOp,
    #[serde(default)]
    pub payload: Option<Value>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncPushRequest {
    pub device_id: String,
    #[serde(default)]
    pub force_overwrite: bool,
    pub mutations: Vec<SyncMutation>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncConflict {
    pub namespace: SyncNamespace,
    pub entity_id: String,
    pub server_updated_at: String,
    pub client_updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncPushResponse {
    pub latest_rev: i64,
    pub applied: usize,
    pub conflicts: Vec<SyncConflict>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncRecord {
    pub rev: i64,
    pub namespace: SyncNamespace,
    pub entity_id: String,
    pub op: SyncOp,
    #[serde(default)]
    pub payload: Option<Value>,
    pub updated_at: String,
    pub source_device_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncPullResponse {
    pub latest_rev: i64,
    pub items: Vec<SyncRecord>,
    pub has_more: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncSummaryResponse {
    pub latest_rev: i64,
    pub counts: BTreeMap<String, i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillFileEntry {
    pub rel_path: String,
    pub sha256: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillSyncManifest {
    pub name: String,
    pub enabled: bool,
    #[serde(default)]
    pub synced_from: String,
    #[serde(default)]
    pub internal_only: bool,
    #[serde(default)]
    pub files: Vec<SkillFileEntry>,
    pub updated_at: String,
}

/// 用户插件目录同步清单（文件正文复用内容寻址 Blob 仓库）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginSyncManifest {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub files: Vec<SkillFileEntry>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlobCheckRequest {
    pub hashes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlobCheckResponse {
    pub missing: Vec<String>,
}

/// 同步服务器条目时同时携带加密凭据与私钥原文，避免换机/服务端因本机私钥路径失效。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerSyncBundle {
    pub server: Value,
    #[serde(default)]
    pub secret: Option<String>,
    #[serde(default)]
    pub private_key_content: Option<String>,
}
