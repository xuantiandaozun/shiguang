use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterDeviceRequest {
    #[serde(default)]
    pub bootstrap_token: String,
    /// 一次性设备导入令牌（`sginv_...`），与 `bootstrap_token` 二选一。
    #[serde(default)]
    pub invite_token: Option<String>,
    pub device_id: String,
    pub device_name: String,
    pub platform: String,
    pub arch: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterDeviceResponse {
    pub device_id: String,
    pub device_token: String,
    pub server_id: String,
    pub server_version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebLoginRequest {
    pub token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebLoginResponse {
    pub session_token: String,
    pub server_id: String,
    pub server_version: String,
    #[serde(default)]
    pub expires_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateWebLinkTokenRequest {
    /// 有效期（小时），默认 24（1 天），范围 1..=168
    #[serde(default = "default_web_token_ttl_hours")]
    pub ttl_hours: u64,
}

fn default_web_token_ttl_hours() -> u64 {
    24
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateWebLinkTokenResponse {
    pub token: String,
    pub expires_at: String,
    pub ttl_hours: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateDeviceInviteRequest {
    /// 有效期（分钟），默认 60 分钟，范围 5..=1440（最长 24 小时）
    #[serde(default = "default_invite_ttl_minutes")]
    pub ttl_minutes: u64,
}

fn default_invite_ttl_minutes() -> u64 {
    60
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateDeviceInviteResponse {
    pub invite_token: String,
    pub expires_at: String,
    pub ttl_minutes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub device_id: String,
    pub device_name: String,
    pub platform: String,
    pub arch: String,
    pub online: bool,
    pub last_seen_at: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthResponse {
    pub status: String,
    pub server_id: String,
    pub version: String,
    pub uptime_secs: u64,
    pub memory_rss_kb: Option<u64>,
    pub active_tasks: usize,
    pub connected_devices: usize,
}
