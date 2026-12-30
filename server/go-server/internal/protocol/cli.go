package protocol

import "encoding/json"

type CliInstallStrategy string

const (
	CliInstallBuiltinRecipe  CliInstallStrategy = "builtin_recipe"
	CliInstallGithubRelease  CliInstallStrategy = "github_release"
	CliInstallNpm            CliInstallStrategy = "npm"
	CliInstallUvTool         CliInstallStrategy = "uv_tool"
	CliInstallCustomScript   CliInstallStrategy = "custom_script"
)

type CliAuthMode string

const (
	CliAuthNone        CliAuthMode = "none"
	CliAuthEnvVars     CliAuthMode = "env_vars"
	CliAuthConfigFiles CliAuthMode = "config_files"
	CliAuthEnvAndFiles CliAuthMode = "env_and_files"
	CliAuthOAuthDevice CliAuthMode = "oauth_device"
)

type CliConfigFileMapping struct {
	Key       string `json:"key"`
	WinPath   string `json:"win_path"`
	LinuxPath string `json:"linux_path"`
}

type CliToolSpec struct {
	ID                string                 `json:"id"`
	Name              string                 `json:"name"`
	Binary            string                 `json:"binary"`
	Description       string                 `json:"description"`
	SyncToServer      bool                   `json:"sync_to_server"`
	InstallStrategy   CliInstallStrategy     `json:"install_strategy"`
	Recipe            string                 `json:"recipe"`
	PackageName       string                 `json:"package_name"`
	GithubRepo        string                 `json:"github_repo"`
	CustomLinuxCmd    string                 `json:"custom_linux_cmd"`
	CustomWinCmd      string                 `json:"custom_win_cmd"`
	AuthMode          CliAuthMode            `json:"auth_mode"`
	EnvKeys           []string               `json:"env_keys"`
	ConfigFiles       []CliConfigFileMapping `json:"config_files"`
	VerifyCmd         string                 `json:"verify_cmd"`
	AuthCheckCmd      string                 `json:"auth_check_cmd"`
	LoginHint         string                 `json:"login_hint"`
	CredentialDirsWin []string               `json:"credential_dirs_win"`
	SkillKeywords     []string               `json:"skill_keywords"`
	DefaultSkillName  string                 `json:"default_skill_name"`
	UpdatedAt         string                 `json:"updated_at"`
}

func (s *CliToolSpec) UnmarshalJSON(data []byte) error {
	s.SyncToServer = true
	type alias CliToolSpec
	if err := json.Unmarshal(data, (*alias)(s)); err != nil {
		return err
	}
	if s.EnvKeys == nil {
		s.EnvKeys = []string{}
	}
	if s.ConfigFiles == nil {
		s.ConfigFiles = []CliConfigFileMapping{}
	}
	if s.CredentialDirsWin == nil {
		s.CredentialDirsWin = []string{}
	}
	if s.SkillKeywords == nil {
		s.SkillKeywords = []string{}
	}
	return nil
}

type CliToolSecrets struct {
	ToolID      string            `json:"tool_id"`
	EnvValues   map[string]string `json:"env_values"`
	ConfigFiles map[string]string `json:"config_files"`
	UpdatedAt   string            `json:"updated_at"`
}

type CliRuntimeStatus struct {
	ToolID    string `json:"tool_id"`
	HostKind  string `json:"host_kind"`
	Installed bool   `json:"installed"`
	Version   string `json:"version"`
	AuthOK    bool   `json:"auth_ok"`
	Message   string `json:"message"`
	CheckedAt string `json:"checked_at"`
}

type CliInstallResult struct {
	ToolID  string           `json:"tool_id"`
	Success bool             `json:"success"`
	Stdout  string           `json:"stdout"`
	Stderr  string           `json:"stderr"`
	Status  CliRuntimeStatus `json:"status"`
}

type CliExecRequest struct {
	Command     string            `json:"command"`
	Account     *string           `json:"account,omitempty"`
	TimeoutSecs *uint64           `json:"timeout_secs,omitempty"`
	Env         map[string]string `json:"env,omitempty"`
}

type CliExecResponse struct {
	ToolID    string `json:"tool_id"`
	AccountID string `json:"account_id"`
	Success   bool   `json:"success"`
	ExitCode  *int   `json:"exit_code"`
	Stdout    string `json:"stdout"`
	Stderr    string `json:"stderr"`
}

type CliLoginSessionStartRequest struct {
	Command   string  `json:"command"`
	AccountID *string `json:"account_id,omitempty"`
}

type CliLoginSessionInputRequest struct {
	Input         string `json:"input"`
	AppendNewline bool   `json:"append_newline"`
}

func (r *CliLoginSessionInputRequest) UnmarshalJSON(data []byte) error {
	r.AppendNewline = true
	type alias CliLoginSessionInputRequest
	return json.Unmarshal(data, (*alias)(r))
}

type CliLoginSessionSnapshot struct {
	SessionID     string   `json:"session_id"`
	ToolID        string   `json:"tool_id"`
	AccountID     string   `json:"account_id"`
	Command       string   `json:"command"`
	Running       bool     `json:"running"`
	ExitCode      *int     `json:"exit_code"`
	Output        string   `json:"output"`
	DetectedURLs  []string `json:"detected_urls"`
	DetectedCodes []string `json:"detected_codes"`
	CallbackPorts []uint16 `json:"callback_ports"`
	StartedAt     string   `json:"started_at"`
}

type CliAccountProfile struct {
	ID            string `json:"id"`
	ToolID        string `json:"tool_id"`
	Label         string `json:"label"`
	IsDefault     bool   `json:"is_default"`
	IsPrimaryHome bool   `json:"is_primary_home"`
	AuthOK        bool   `json:"auth_ok"`
	Identity      string `json:"identity"`
	Message       string `json:"message"`
	CheckedAt     string `json:"checked_at"`
	UpdatedAt     string `json:"updated_at"`
}

type CliAccountUpsertRequest struct {
	ID         *string `json:"id,omitempty"`
	Label      string  `json:"label"`
	SetDefault bool    `json:"set_default"`
}

func BuiltinCliRecipes() []CliToolSpec {
	return []CliToolSpec{
		{
			ID:              "aliyun",
			Name:            "阿里云 CLI (aliyun)",
			Binary:          "aliyun",
			Description:     "阿里云官方命令行工具（ECS / OSS / 账单 / RAM / 云资源管理）",
			SyncToServer:    true,
			InstallStrategy: CliInstallBuiltinRecipe,
			Recipe:          "aliyun-cli",
			GithubRepo:      "aliyun/aliyun-cli",
			AuthMode:        CliAuthEnvAndFiles,
			EnvKeys:         []string{"ALIBABA_CLOUD_ACCESS_KEY_ID", "ALIBABA_CLOUD_ACCESS_KEY_SECRET", "ALIBABA_CLOUD_REGION_ID"},
			ConfigFiles: []CliConfigFileMapping{
				{Key: "config.json", WinPath: "%USERPROFILE%/.aliyun/config.json", LinuxPath: "~/.aliyun/config.json"},
			},
			VerifyCmd:         "aliyun version",
			AuthCheckCmd:      "aliyun configure list",
			LoginHint:         "支持两种方式，务必按用户选择执行：\n1) 浏览器 OAuth 授权（阿里云 CLI 3.5+ 官方推荐，个人/企业账号均支持）：用 `start_login` 启动 `aliyun configure --mode OAuth --no-browser`（不要用不存在的 `aliyun sso login`！）。若首屏停在 `OAuth Site Type (CN: 0 or INTL: 1, default: CN):`，用 `send_input` 发 `0`（中国站）或 `1`（国际站）回车；随后输出里会出现 `https://signin.aliyun.com/oauth2/v1/auth?...` 授权链接和 `http://127.0.0.1:12345/cli/callback` 提示，此时立刻调用 `browser_auth`（把 `https://signin.aliyun.com/...` 填到 `auth_url`，`callback_port` 填 `12345`，`callback_mode` 填 `capture`）弹出浏览器授权窗口！用户完成授权后（拾光会自动捕获完整回调 URL 或由用户粘贴），用 `send_input` 将完整回调 URL 发给活跃登录会话，若后续继续提示 Region/Language 则依次发送 `cn-hangzhou` 和回车，最后调用 `probe_server` 验真。\n2) AK/SK 方式：向用户收集 AccessKey ID、AccessKey Secret 与默认 Region（如 cn-hangzhou），执行 `aliyun configure set --profile default --mode AK --access-key-id <AK> --access-key-secret <SK> --region <region>` 后调用 `probe_server` 验真。",
			CredentialDirsWin: []string{"%USERPROFILE%/.aliyun"},
			SkillKeywords:     []string{"aliyun", "alicloud", "阿里云"},
			DefaultSkillName:  "aliyun-cloud-cli",
		},
		{
			ID:              "bl",
			Name:            "阿里云百炼 CLI (bl)",
			Binary:          "bl",
			Description:     "阿里云百炼 / DashScope 官方命令行工具（模型推理、生图生视频、微调、应用、用量与账单）",
			SyncToServer:    true,
			InstallStrategy: CliInstallNpm,
			Recipe:          "bailian-cli",
			PackageName:     "bailian-cli",
			AuthMode:        CliAuthOAuthDevice,
			EnvKeys:         []string{"DASHSCOPE_API_KEY"},
			ConfigFiles: []CliConfigFileMapping{
				{Key: "config.json", WinPath: "%USERPROFILE%/.bailian/config.json", LinuxPath: "~/.bailian/config.json"},
			},
			VerifyCmd:         "bl --version",
			AuthCheckCmd:      "bl auth status",
			LoginHint:         "支持 `bl auth login`（可选阿里云 OAuth 浏览器授权、DashScope API Key 或 AK/SK）。若用户选择 OAuth/浏览器登录，在服务端用交互式会话运行 `bl auth login`，捕获输出中的授权 URL/设备码/localhost回调端口后通过浏览器授权弹窗交给用户点击；若用户直接提供 DashScope API Key，可先运行 `bl auth login --help` 查看非交互参数完成配置。完成后用 `bl auth status` 验真。",
			CredentialDirsWin: []string{"%USERPROFILE%/.bailian", "%USERPROFILE%/.bl", "%APPDATA%/bailian-cli"},
			SkillKeywords:     []string{"bailian", "dashscope", "百炼"},
			DefaultSkillName:  "bailian-cloud-cli",
		},
		{
			ID:              "feishu",
			Name:            "飞书 CLI (lark-cli)",
			Binary:          "lark-cli",
			Description:     "飞书/Lark 开放平台与协同命令行工具（机器人消息、文档、审批、日程、事件订阅）",
			SyncToServer:    true,
			InstallStrategy: CliInstallNpm,
			Recipe:          "feishu-cli",
			PackageName:     "@larksuite/cli",
			AuthMode:        CliAuthOAuthDevice,
			EnvKeys:         []string{"FEISHU_APP_ID", "FEISHU_APP_SECRET", "LARK_APP_ID", "LARK_APP_SECRET"},
			ConfigFiles: []CliConfigFileMapping{
				{Key: "config.json", WinPath: "%USERPROFILE%/.lark-cli/config.json", LinuxPath: "~/.lark-cli/config.json"},
			},
			VerifyCmd:         "lark-cli --version",
			AuthCheckCmd:      "lark-cli auth status --json",
			LoginHint:         "先运行 `lark-cli auth status --json` 或 `lark-cli config --help` / `lark-cli auth --help` 确认当前版本子命令。通常先配置应用的 App ID / App Secret（或直接运行 `lark-cli config init` / `lark-cli auth login`），涉及飞书网页/扫码授权时在服务端启动交互会话并把授权链接通过浏览器授权弹窗返回给用户点击。完成后用 `lark-cli auth status --json` 验真。",
			CredentialDirsWin: []string{"%USERPROFILE%/.lark-cli"},
			SkillKeywords:     []string{"lark-cli", "feishu", "飞书"},
			DefaultSkillName:  "feishu-cloud-cli",
		},
		{
			ID:              "ve",
			Name:            "火山引擎 CLI (ve)",
			Binary:          "ve",
			Description:     "火山引擎命令行工具（ECS / VPC / TOS / 方舟 Ark / 费用与账单）",
			SyncToServer:    true,
			InstallStrategy: CliInstallNpm,
			Recipe:          "volcengine-cli",
			PackageName:     "@volcengine/cli",
			GithubRepo:      "volcengine/volcengine-cli",
			AuthMode:        CliAuthEnvAndFiles,
			EnvKeys:         []string{"VOLC_ACCESSKEY", "VOLC_SECRETKEY", "VOLC_REGION"},
			ConfigFiles: []CliConfigFileMapping{
				{Key: "config.json", WinPath: "%USERPROFILE%/.volc/config.json", LinuxPath: "~/.volc/config.json"},
			},
			VerifyCmd:         "ve --version",
			AuthCheckCmd:      "ve configure list",
			LoginHint:         "先运行 `ve configure --help` 或 `ve auth --help` 确认参数，向用户收集 AccessKey、SecretKey 与默认 Region（如 cn-beijing）后执行配置命令，或根据 CLI 支持的浏览器/SSO 登录流程操作。完成后用 `ve configure list` 验真。",
			CredentialDirsWin: []string{"%USERPROFILE%/.volc", "%USERPROFILE%/.ve"},
			SkillKeywords:     []string{"volcengine", "火山引擎", "ve "},
			DefaultSkillName:  "volcengine-cloud-cli",
		},
		{
			ID:              "gh",
			Name:            "GitHub CLI (gh)",
			Binary:          "gh",
			Description:     "GitHub 官方命令行工具（Issue / PR / Release / Actions / Repo）",
			SyncToServer:    true,
			InstallStrategy: CliInstallGithubRelease,
			Recipe:          "github-cli",
			GithubRepo:      "cli/cli",
			AuthMode:        CliAuthOAuthDevice,
			EnvKeys:         []string{"GH_TOKEN"},
			ConfigFiles: []CliConfigFileMapping{
				{Key: "hosts.yml", WinPath: "%APPDATA%/GitHub CLI/hosts.yml", LinuxPath: "~/.config/gh/hosts.yml"},
			},
			VerifyCmd:         "gh --version",
			AuthCheckCmd:      "gh auth status",
			LoginHint:         "推荐在服务端启动交互会话运行 `BROWSER=true gh auth login -h github.com -p https -w`，捕获输出的 `https://github.com/login/device` 与 8 位一次性设备码（如 ABCD-1234），通过浏览器授权弹窗给用户点击并输入设备码；若用户选择粘贴 PAT Token，可用 `printf '%s\\n' '<TOKEN>' | gh auth login --with-token`。完成后用 `gh auth status` 验真。",
			CredentialDirsWin: []string{"%APPDATA%/GitHub CLI", "%USERPROFILE%/.config/gh"},
			SkillKeywords:     []string{"github-cli", "gh auth", "github"},
			DefaultSkillName:  "github-cloud-cli",
		},
		{
			ID:              "tccli",
			Name:            "腾讯云 CLI (tccli)",
			Binary:          "tccli",
			Description:     "腾讯云命令行工具（CVM / COS / 账单 / CAM 等，Python 隔离安装）",
			SyncToServer:    true,
			InstallStrategy: CliInstallUvTool,
			Recipe:          "tencent-cli",
			PackageName:     "tccli",
			AuthMode:        CliAuthEnvAndFiles,
			EnvKeys:         []string{"TENCENTCLOUD_SECRET_ID", "TENCENTCLOUD_SECRET_KEY", "TENCENTCLOUD_REGION"},
			ConfigFiles: []CliConfigFileMapping{
				{Key: "default.credential", WinPath: "%USERPROFILE%/.tccli/default.credential", LinuxPath: "~/.tccli/default.credential"},
			},
			VerifyCmd:         "tccli --version",
			AuthCheckCmd:      "tccli configure list",
			LoginHint:         "向用户收集 SecretId、SecretKey 与 Region（如 ap-guangzhou / ap-beijing），在服务端执行 `tccli configure set secretId <ID> secretKey <KEY> region <REGION>`，完成后用 `tccli configure list` 验真。",
			CredentialDirsWin: []string{"%USERPROFILE%/.tccli"},
			SkillKeywords:     []string{"tccli", "tencent", "腾讯云"},
			DefaultSkillName:  "tencent-cloud-cli",
		},
	}
}
