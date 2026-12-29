use serde::{Deserialize, Serialize};

/// 工作区关联的服务器运维条目。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
pub struct WorkspaceServerLink {
    pub server_id: String,
    /// 角色标签，如 `"prod-api"` / `"worker"` / `"test"`
    pub role: String,
    /// 服务名，如 `"order-service"` / `"nginx"`
    pub service_name: String,
    /// 常用日志路径，如 `"/var/log/order/app.log"`
    pub log_path: String,
    /// 常用重启或恢复命令，如 `"systemctl restart order-service"`
    pub restart_cmd: String,
}

/// 工作区关联的数据库运维条目。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
pub struct WorkspaceDatabaseLink {
    pub database_id: String,
    /// 角色标签，如 `"prod-main"` / `"staging"` / `"analytics"`
    pub role: String,
    /// 用途或注意事项
    pub note: String,
}

/// 跨端同步的工作区运维元数据（剥离本机路径 `root`，只同步跨端可共享信息）。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SyncedWorkspace {
    pub name: String,
    pub aliases: Vec<String>,
    pub summary: String,
    pub deploy: String,
    pub rules: Vec<String>,
    pub notes: Vec<String>,
    pub servers: Vec<WorkspaceServerLink>,
    pub databases: Vec<WorkspaceDatabaseLink>,
}

/// 服务端返回给移动端 / Web 端的富化工作区视图（附带关联服务器和数据库摘要名称）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceServerView {
    #[serde(flatten)]
    pub link: WorkspaceServerLink,
    pub server_name: String,
    pub host: String,
    pub port: u16,
    pub group: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceDatabaseView {
    #[serde(flatten)]
    pub link: WorkspaceDatabaseLink,
    pub database_name: String,
    pub db_type: String,
    pub env: String,
    pub read_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceOverview {
    pub name: String,
    pub aliases: Vec<String>,
    pub summary: String,
    pub deploy: String,
    pub rules: Vec<String>,
    pub notes: Vec<String>,
    pub servers: Vec<WorkspaceServerView>,
    pub databases: Vec<WorkspaceDatabaseView>,
}
