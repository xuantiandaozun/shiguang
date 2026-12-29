use anyhow::{Context, Result};
use base64::Engine;
use rand::RngCore;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub bind: String,
    pub data_dir: PathBuf,
    pub master_key: [u8; 32],
    pub bootstrap_token: String,
    pub public_url: Option<String>,
    pub workers: usize,
    pub max_concurrent_tasks: usize,
}

impl ServerConfig {
    pub fn from_env() -> Result<Self> {
        let bind = std::env::var("SHIGUANG_BIND").unwrap_or_else(|_| "0.0.0.0:18790".into());
        let data_dir = std::env::var("SHIGUANG_DATA_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("./shiguang-data"));
        std::fs::create_dir_all(&data_dir)
            .with_context(|| format!("创建数据目录失败: {}", data_dir.display()))?;

        let master_key = load_or_create_master_key(&data_dir)?;
        let bootstrap_token = load_or_create_bootstrap_token(&data_dir)?;
        let public_url = std::env::var("SHIGUANG_PUBLIC_URL")
            .ok()
            .map(|v| v.trim().trim_end_matches('/').to_string())
            .filter(|v| !v.is_empty());
        let workers = std::env::var("SHIGUANG_WORKERS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(2)
            .clamp(1, 8);
        let max_concurrent_tasks = std::env::var("SHIGUANG_MAX_CONCURRENT_TASKS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(3)
            .clamp(1, 16);

        Ok(Self {
            bind,
            data_dir,
            master_key,
            bootstrap_token,
            public_url,
            workers,
            max_concurrent_tasks,
        })
    }

    pub fn for_test(data_dir: PathBuf, bootstrap_token: String) -> Self {
        let mut master_key = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut master_key);
        Self {
            bind: "127.0.0.1:0".into(),
            data_dir,
            master_key,
            bootstrap_token,
            public_url: None,
            workers: 2,
            max_concurrent_tasks: 2,
        }
    }
}

fn parse_key_32(raw: &str) -> Result<[u8; 32]> {
    let trimmed = raw.trim();
    if trimmed.len() == 64 {
        if let Ok(bytes) = hex::decode(trimmed) {
            if bytes.len() == 32 {
                let mut out = [0u8; 32];
                out.copy_from_slice(&bytes);
                return Ok(out);
            }
        }
    }
    if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(trimmed) {
        if bytes.len() == 32 {
            let mut out = [0u8; 32];
            out.copy_from_slice(&bytes);
            return Ok(out);
        }
    }
    anyhow::bail!("SHIGUANG_MASTER_KEY 必须是 64 位 hex 或 32 字节 base64")
}

fn load_or_create_master_key(data_dir: &Path) -> Result<[u8; 32]> {
    if let Ok(raw) = std::env::var("SHIGUANG_MASTER_KEY") {
        if !raw.trim().is_empty() {
            return parse_key_32(&raw);
        }
    }
    let key_file = data_dir.join(".master.key");
    if key_file.exists() {
        let raw = std::fs::read_to_string(&key_file)?;
        return parse_key_32(&raw);
    }
    let mut key = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut key);
    let encoded = hex::encode(key);
    std::fs::write(&key_file, &encoded)?;
    set_owner_only_perm(&key_file);
    Ok(key)
}

fn load_or_create_bootstrap_token(data_dir: &Path) -> Result<String> {
    if let Ok(raw) = std::env::var("SHIGUANG_BOOTSTRAP_TOKEN") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }
    let token_file = data_dir.join(".bootstrap.token");
    if token_file.exists() {
        let raw = std::fs::read_to_string(&token_file)?;
        if !raw.trim().is_empty() {
            return Ok(raw.trim().to_string());
        }
    }
    let mut bytes = [0u8; 24];
    rand::thread_rng().fill_bytes(&mut bytes);
    let token = format!("sg_{}", hex::encode(bytes));
    std::fs::write(&token_file, &token)?;
    set_owner_only_perm(&token_file);
    Ok(token)
}

#[cfg(unix)]
pub fn set_owner_only_perm(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
pub fn set_owner_only_perm(_path: &Path) {}

/// 读取当前进程物理内存 RSS（KB），Linux 下直接读 `/proc/self/statm`，几乎零开销。
pub fn current_rss_kb() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let content = std::fs::read_to_string("/proc/self/statm").ok()?;
        let resident_pages: u64 = content.split_whitespace().nth(1)?.parse().ok()?;
        Some(resident_pages * 4)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}
