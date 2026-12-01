use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CliInstallStrategy {
    BuiltinRecipe,
    GithubRelease,
    Npm,
    UvTool,
    CustomScript,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CliAuthMode {
    None,
    EnvVars,
    ConfigFiles,
    EnvAndFiles,
    OAuthDevice,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CliConfigFileMapping {
    pub key: String,
    pub win_path: String,
    pub linux_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CliToolSpec {
    pub id: String,
    pub name: String,
    pub binary: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_true")]
    pub sync_to_server: bool,
    pub install_strategy: CliInstallStrategy,
    #[serde(default)]
    pub recipe: String,
    #[serde(default)]
    pub package_name: String,
    #[serde(default)]
    pub github_repo: String,
    #[serde(default)]
    pub custom_linux_cmd: String,
    #[serde(default)]
    pub custom_win_cmd: String,
    pub auth_mode: CliAuthMode,
    #[serde(default)]
    pub env_keys: Vec<String>,
    #[serde(default)]
    pub config_files: Vec<CliConfigFileMapping>,
    #[serde(default)]
    pub verify_cmd: String,
    #[serde(default)]
    pub auth_check_cmd: String,
    #[serde(default)]
    pub updated_at: String,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CliToolSecrets {
    pub tool_id: String,
    #[serde(default)]
    pub env_values: BTreeMap<String, String>,
    #[serde(default)]
    pub config_files: BTreeMap<String, String>,
    #[serde(default)]
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CliRuntimeStatus {
    pub tool_id: String,
    pub host_kind: String, // "server" | "local"
    pub installed: bool,
    #[serde(default)]
    pub version: String,
    pub auth_ok: bool,
    #[serde(default)]
    pub message: String,
    pub checked_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CliInstallResult {
    pub tool_id: String,
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
    pub status: CliRuntimeStatus,
}

/// 预置主流 CLI 跨平台配方（阿里云、飞书、火山引擎、GitHub、腾讯云）
pub fn builtin_cli_recipes() -> Vec<CliToolSpec> {
    vec![
        CliToolSpec {
            id: "aliyun".into(),
            name: "阿里云 CLI (aliyun)".into(),
            binary: "aliyun".into(),
            description: "阿里云官方命令行工具（静态二进制，低内存，支持 ECS/OSS/账单/RAM 等）".into(),
            sync_to_server: true,
            install_strategy: CliInstallStrategy::BuiltinRecipe,
            recipe: "aliyun-cli".into(),
            package_name: String::new(),
            github_repo: "aliyun/aliyun-cli".into(),
            custom_linux_cmd: String::new(),
            custom_win_cmd: String::new(),
            auth_mode: CliAuthMode::EnvAndFiles,
            env_keys: vec![
                "ALIBABA_CLOUD_ACCESS_KEY_ID".into(),
                "ALIBABA_CLOUD_ACCESS_KEY_SECRET".into(),
                "ALIBABA_CLOUD_REGION_ID".into(),
            ],
            config_files: vec![CliConfigFileMapping {
                key: "config.json".into(),
                win_path: "%USERPROFILE%/.aliyun/config.json".into(),
                linux_path: "~/.aliyun/config.json".into(),
            }],
            verify_cmd: "aliyun version".into(),
            auth_check_cmd: "aliyun configure list".into(),
            updated_at: String::new(),
        },
        CliToolSpec {
            id: "feishu".into(),
            name: "飞书 CLI (lark-cli)".into(),
            binary: "lark-cli".into(),
            description: "飞书/Lark 开放平台与协同命令行工具（支持机器人消息、文档、审批、日程等）".into(),
            sync_to_server: true,
            install_strategy: CliInstallStrategy::Npm,
            recipe: "feishu-cli".into(),
            package_name: "@larksuite/cli".into(),
            github_repo: String::new(),
            custom_linux_cmd: String::new(),
            custom_win_cmd: String::new(),
            auth_mode: CliAuthMode::EnvAndFiles,
            env_keys: vec![
                "FEISHU_APP_ID".into(),
                "FEISHU_APP_SECRET".into(),
                "LARK_APP_ID".into(),
                "LARK_APP_SECRET".into(),
            ],
            config_files: vec![CliConfigFileMapping {
                key: "config.json".into(),
                win_path: "%USERPROFILE%/.lark-cli/config.json".into(),
                linux_path: "~/.lark-cli/config.json".into(),
            }],
            verify_cmd: "lark-cli --version".into(),
            auth_check_cmd: "lark-cli --version".into(),
            updated_at: String::new(),
        },
        CliToolSpec {
            id: "ve".into(),
            name: "火山引擎 CLI (ve)".into(),
            binary: "ve".into(),
            description: "火山引擎命令行工具（ECS/VPC/TOS/方舟 Ark/账单）".into(),
            sync_to_server: true,
            install_strategy: CliInstallStrategy::BuiltinRecipe,
            recipe: "volcengine-cli".into(),
            package_name: String::new(),
            github_repo: "volcengine/volcengine-cli".into(),
            custom_linux_cmd: String::new(),
            custom_win_cmd: String::new(),
            auth_mode: CliAuthMode::EnvAndFiles,
            env_keys: vec![
                "VOLC_ACCESSKEY".into(),
                "VOLC_SECRETKEY".into(),
                "VOLC_REGION".into(),
            ],
            config_files: vec![CliConfigFileMapping {
                key: "config.json".into(),
                win_path: "%USERPROFILE%/.volc/config.json".into(),
                linux_path: "~/.volc/config.json".into(),
            }],
            verify_cmd: "ve version".into(),
            auth_check_cmd: "ve configure list".into(),
            updated_at: String::new(),
        },
        CliToolSpec {
            id: "gh".into(),
            name: "GitHub CLI (gh)".into(),
            binary: "gh".into(),
            description: "GitHub 官方命令行工具（Issue/PR/Release/Actions）".into(),
            sync_to_server: true,
            install_strategy: CliInstallStrategy::GithubRelease,
            recipe: "github-cli".into(),
            package_name: String::new(),
            github_repo: "cli/cli".into(),
            custom_linux_cmd: String::new(),
            custom_win_cmd: String::new(),
            auth_mode: CliAuthMode::EnvAndFiles,
            env_keys: vec!["GH_TOKEN".into()],
            config_files: vec![CliConfigFileMapping {
                key: "hosts.yml".into(),
                win_path: "%APPDATA%/GitHub CLI/hosts.yml".into(),
                linux_path: "~/.config/gh/hosts.yml".into(),
            }],
            verify_cmd: "gh --version".into(),
            auth_check_cmd: "gh auth status".into(),
            updated_at: String::new(),
        },
        CliToolSpec {
            id: "tccli".into(),
            name: "腾讯云 CLI (tccli)".into(),
            binary: "tccli".into(),
            description: "腾讯云命令行工具（Python uv/pip 独立隔离安装）".into(),
            sync_to_server: false,
            install_strategy: CliInstallStrategy::UvTool,
            recipe: "tencent-cli".into(),
            package_name: "tccli".into(),
            github_repo: String::new(),
            custom_linux_cmd: String::new(),
            custom_win_cmd: String::new(),
            auth_mode: CliAuthMode::EnvAndFiles,
            env_keys: vec![
                "TENCENTCLOUD_SECRET_ID".into(),
                "TENCENTCLOUD_SECRET_KEY".into(),
                "TENCENTCLOUD_REGION".into(),
            ],
            config_files: vec![CliConfigFileMapping {
                key: "default.credential".into(),
                win_path: "%USERPROFILE%/.tccli/default.credential".into(),
                linux_path: "~/.tccli/default.credential".into(),
            }],
            verify_cmd: "tccli --version".into(),
            auth_check_cmd: "tccli configure list".into(),
            updated_at: String::new(),
        },
    ]
}
