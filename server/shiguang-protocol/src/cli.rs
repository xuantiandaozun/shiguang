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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CliMigrationState {
    LocalOnly,
    PendingMigration,
    AwaitingCloudLogin,
    CloudReadyLocalRedundant,
    CloudOnly,
    CloudAndLocalKept,
    NotInstalled,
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
    /// 给 AI 登录助手的云端登录方式提示（命令、浏览器授权说明、AK/SK 方式等）
    #[serde(default)]
    pub login_hint: String,
    /// 本机 Windows 上该 CLI 的凭据/配置目录或文件（用于引导清理本机凭据）
    #[serde(default)]
    pub credential_dirs_win: Vec<String>,
    /// 匹配本机已有外部 Skill 的关键字
    #[serde(default)]
    pub skill_keywords: Vec<String>,
    /// 当本机无关联外部 Skill 时，自动封装的默认外部 Skill 名称
    #[serde(default)]
    pub default_skill_name: String,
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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CliExecRequest {
    pub command: String,
    #[serde(default)]
    pub account: Option<String>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CliExecResponse {
    pub tool_id: String,
    #[serde(default)]
    pub account_id: String,
    pub success: bool,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CliLoginSessionStartRequest {
    pub command: String,
    #[serde(default)]
    pub account_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CliLoginSessionInputRequest {
    pub input: String,
    #[serde(default = "default_true")]
    pub append_newline: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CliLoginSessionSnapshot {
    pub session_id: String,
    pub tool_id: String,
    #[serde(default)]
    pub account_id: String,
    pub command: String,
    pub running: bool,
    pub exit_code: Option<i32>,
    pub output: String,
    #[serde(default)]
    pub detected_urls: Vec<String>,
    #[serde(default)]
    pub detected_codes: Vec<String>,
    #[serde(default)]
    pub callback_ports: Vec<u16>,
    pub started_at: String,
}

/// 单个云端 CLI 的独立登录账户（按账户隔离 HOME 目录，天然支持所有 CLI 多账户并发不串号）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CliAccountProfile {
    pub id: String,
    pub tool_id: String,
    pub label: String,
    pub is_default: bool,
    /// true 表示复用 `$SHIGUANG_DATA/tools/home` 主目录（兼容已登录的默认个人账户）
    pub is_primary_home: bool,
    pub auth_ok: bool,
    #[serde(default)]
    pub identity: String,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub checked_at: String,
    #[serde(default)]
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CliAccountUpsertRequest {
    #[serde(default)]
    pub id: Option<String>,
    pub label: String,
    #[serde(default)]
    pub set_default: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CliLocalInstallInfo {
    pub tool_id: String,
    pub installed: bool,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub binary_path: String,
    /// npm | winget | scoop | uv | pip | standalone | unknown | none
    #[serde(default)]
    pub install_source: String,
    #[serde(default)]
    pub uninstall_cmd: String,
    #[serde(default)]
    pub can_auto_uninstall: bool,
    #[serde(default)]
    pub credential_paths: Vec<String>,
    #[serde(default)]
    pub kept_local: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CliUninstallResult {
    pub tool_id: String,
    pub binary_removed: bool,
    pub credentials_removed: Vec<String>,
    pub stdout: String,
    pub stderr: String,
    pub local_info: CliLocalInstallInfo,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CliSkillSyncResult {
    pub tool_id: String,
    #[serde(default)]
    pub mode: String, // "cloud" | "local"
    #[serde(default)]
    pub updated_skills: Vec<String>,
    #[serde(default)]
    pub created_skills: Vec<String>,
    #[serde(default)]
    pub restored_skills: Vec<String>,
    #[serde(default)]
    pub message: String,
}

/// 预置主流 CLI 跨平台配方（阿里云、百炼、飞书、火山引擎、GitHub、腾讯云）
pub fn builtin_cli_recipes() -> Vec<CliToolSpec> {
    vec![
        CliToolSpec {
            id: "aliyun".into(),
            name: "阿里云 CLI (aliyun)".into(),
            binary: "aliyun".into(),
            description: "阿里云官方命令行工具（ECS / OSS / 账单 / RAM / 云资源管理）".into(),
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
            login_hint: "支持两种方式，务必按用户选择执行：\n1) 浏览器 OAuth 授权（阿里云 CLI 3.5+ 官方推荐，个人/企业账号均支持）：用 `start_login` 启动 `aliyun configure --mode OAuth --no-browser`（不要用不存在的 `aliyun sso login`！）。若首屏停在 `OAuth Site Type (CN: 0 or INTL: 1, default: CN):`，用 `send_input` 发 `0`（中国站）或 `1`（国际站）回车；随后输出里会出现 `https://signin.aliyun.com/oauth2/v1/auth?...` 授权链接和 `http://127.0.0.1:12345/cli/callback` 提示，此时立刻调用 `browser_auth`（把 `https://signin.aliyun.com/...` 填到 `auth_url`，`callback_port` 填 `12345`，`callback_mode` 填 `capture`）弹出浏览器授权窗口！用户完成授权后（拾光会自动捕获完整回调 URL 或由用户粘贴），用 `send_input` 将完整回调 URL 发给活跃登录会话，若后续继续提示 Region/Language 则依次发送 `cn-hangzhou` 和回车，最后调用 `probe_server` 验真。\n2) AK/SK 方式：向用户收集 AccessKey ID、AccessKey Secret 与默认 Region（如 cn-hangzhou），执行 `aliyun configure set --profile default --mode AK --access-key-id <AK> --access-key-secret <SK> --region <region>` 后调用 `probe_server` 验真。".into(),
            credential_dirs_win: vec!["%USERPROFILE%/.aliyun".into()],
            skill_keywords: vec!["aliyun".into(), "alicloud".into(), "阿里云".into()],
            default_skill_name: "aliyun-cloud-cli".into(),
            updated_at: String::new(),
        },
        CliToolSpec {
            id: "bl".into(),
            name: "阿里云百炼 CLI (bl)".into(),
            binary: "bl".into(),
            description: "阿里云百炼 / DashScope 官方命令行工具（模型推理、生图生视频、微调、应用、用量与账单）".into(),
            sync_to_server: true,
            install_strategy: CliInstallStrategy::Npm,
            recipe: "bailian-cli".into(),
            package_name: "bailian-cli".into(),
            github_repo: String::new(),
            custom_linux_cmd: String::new(),
            custom_win_cmd: String::new(),
            auth_mode: CliAuthMode::OAuthDevice,
            env_keys: vec!["DASHSCOPE_API_KEY".into()],
            config_files: vec![CliConfigFileMapping {
                key: "config.json".into(),
                win_path: "%USERPROFILE%/.bailian/config.json".into(),
                linux_path: "~/.bailian/config.json".into(),
            }],
            verify_cmd: "bl --version".into(),
            auth_check_cmd: "bl auth status".into(),
            login_hint: "支持 `bl auth login`（可选阿里云 OAuth 浏览器授权、DashScope API Key 或 AK/SK）。若用户选择 OAuth/浏览器登录，在服务端用交互式会话运行 `bl auth login`，捕获输出中的授权 URL/设备码/localhost回调端口后通过浏览器授权弹窗交给用户点击；若用户直接提供 DashScope API Key，可先运行 `bl auth login --help` 查看非交互参数完成配置。完成后用 `bl auth status` 验真。".into(),
            credential_dirs_win: vec![
                "%USERPROFILE%/.bailian".into(),
                "%USERPROFILE%/.bl".into(),
                "%APPDATA%/bailian-cli".into(),
            ],
            skill_keywords: vec!["bailian".into(), "dashscope".into(), "百炼".into()],
            default_skill_name: "bailian-cloud-cli".into(),
            updated_at: String::new(),
        },
        CliToolSpec {
            id: "feishu".into(),
            name: "飞书 CLI (lark-cli)".into(),
            binary: "lark-cli".into(),
            description: "飞书/Lark 开放平台与协同命令行工具（机器人消息、文档、审批、日程、事件订阅）".into(),
            sync_to_server: true,
            install_strategy: CliInstallStrategy::Npm,
            recipe: "feishu-cli".into(),
            package_name: "@larksuite/cli".into(),
            github_repo: String::new(),
            custom_linux_cmd: String::new(),
            custom_win_cmd: String::new(),
            auth_mode: CliAuthMode::OAuthDevice,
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
            auth_check_cmd: "lark-cli auth status --json".into(),
            login_hint: "先运行 `lark-cli auth status --json` 或 `lark-cli config --help` / `lark-cli auth --help` 确认当前版本子命令。通常先配置应用的 App ID / App Secret（或直接运行 `lark-cli config init` / `lark-cli auth login`），涉及飞书网页/扫码授权时在服务端启动交互会话并把授权链接通过浏览器授权弹窗返回给用户点击。完成后用 `lark-cli auth status --json` 验真。".into(),
            credential_dirs_win: vec!["%USERPROFILE%/.lark-cli".into()],
            skill_keywords: vec!["lark-cli".into(), "feishu".into(), "飞书".into()],
            default_skill_name: "feishu-cloud-cli".into(),
            updated_at: String::new(),
        },
        CliToolSpec {
            id: "ve".into(),
            name: "火山引擎 CLI (ve)".into(),
            binary: "ve".into(),
            description: "火山引擎命令行工具（ECS / VPC / TOS / 方舟 Ark / 费用与账单）".into(),
            sync_to_server: true,
            install_strategy: CliInstallStrategy::Npm,
            recipe: "volcengine-cli".into(),
            package_name: "@volcengine/cli".into(),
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
            verify_cmd: "ve --version".into(),
            auth_check_cmd: "ve configure list".into(),
            login_hint: "先运行 `ve configure --help` 或 `ve auth --help` 确认参数，向用户收集 AccessKey、SecretKey 与默认 Region（如 cn-beijing）后执行配置命令，或根据 CLI 支持的浏览器/SSO 登录流程操作。完成后用 `ve configure list` 验真。".into(),
            credential_dirs_win: vec![
                "%USERPROFILE%/.volc".into(),
                "%USERPROFILE%/.ve".into(),
            ],
            skill_keywords: vec!["volcengine".into(), "火山引擎".into(), "ve ".into()],
            default_skill_name: "volcengine-cloud-cli".into(),
            updated_at: String::new(),
        },
        CliToolSpec {
            id: "gh".into(),
            name: "GitHub CLI (gh)".into(),
            binary: "gh".into(),
            description: "GitHub 官方命令行工具（Issue / PR / Release / Actions / Repo）".into(),
            sync_to_server: true,
            install_strategy: CliInstallStrategy::GithubRelease,
            recipe: "github-cli".into(),
            package_name: String::new(),
            github_repo: "cli/cli".into(),
            custom_linux_cmd: String::new(),
            custom_win_cmd: String::new(),
            auth_mode: CliAuthMode::OAuthDevice,
            env_keys: vec!["GH_TOKEN".into()],
            config_files: vec![CliConfigFileMapping {
                key: "hosts.yml".into(),
                win_path: "%APPDATA%/GitHub CLI/hosts.yml".into(),
                linux_path: "~/.config/gh/hosts.yml".into(),
            }],
            verify_cmd: "gh --version".into(),
            auth_check_cmd: "gh auth status".into(),
            login_hint: "推荐在服务端启动交互会话运行 `BROWSER=true gh auth login -h github.com -p https -w`，捕获输出的 `https://github.com/login/device` 与 8 位一次性设备码（如 ABCD-1234），通过浏览器授权弹窗给用户点击并输入设备码；若用户选择粘贴 PAT Token，可用 `printf '%s\\n' '<TOKEN>' | gh auth login --with-token`。完成后用 `gh auth status` 验真。".into(),
            credential_dirs_win: vec![
                "%APPDATA%/GitHub CLI".into(),
                "%USERPROFILE%/.config/gh".into(),
            ],
            skill_keywords: vec!["github-cli".into(), "gh auth".into(), "github".into()],
            default_skill_name: "github-cloud-cli".into(),
            updated_at: String::new(),
        },
        CliToolSpec {
            id: "tccli".into(),
            name: "腾讯云 CLI (tccli)".into(),
            binary: "tccli".into(),
            description: "腾讯云命令行工具（CVM / COS / 账单 / CAM 等，Python 隔离安装）".into(),
            sync_to_server: true,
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
            login_hint: "向用户收集 SecretId、SecretKey 与 Region（如 ap-guangzhou / ap-beijing），在服务端执行 `tccli configure set secretId <ID> secretKey <KEY> region <REGION>`，完成后用 `tccli configure list` 验真。".into(),
            credential_dirs_win: vec!["%USERPROFILE%/.tccli".into()],
            skill_keywords: vec!["tccli".into(), "tencent".into(), "腾讯云".into()],
            default_skill_name: "tencent-cloud-cli".into(),
            updated_at: String::new(),
        },
    ]
}
