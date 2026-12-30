//! 工作区 CLI 启动器、工具探测、终端代理注入、VS Code / 资源管理器打开与本地会话索引。
//! 参考 CLI Manager 能力：终端代理仅注入所启动子进程，不改系统代理或全局环境变量；
//! 本地会话扫描采用保守只读匹配（文本文件 <= 2MB），绝不修改原始会话文件。
use crate::db::{CliLaunchRecord, CliSessionRecord, CliToolRow, Db, WorkspaceRow};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;
use tauri::{AppHandle, Manager};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

const PROXY_SETTINGS_KEY: &str = "workspace_cli_proxy";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CliTool {
    pub id: i64,
    pub name: String,
    pub command: String,
    pub detected_path: Option<String>,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CliProxyConfig {
    pub enabled: bool,
    pub host: String,
    pub port: String,
}

impl Default for CliProxyConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            host: "127.0.0.1".to_string(),
            port: "7890".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolSessionItem {
    pub id: String,
    pub title: String,
    pub updated: String,
    pub line: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolSessionList {
    pub command: String,
    pub output: String,
    pub stderr: String,
    pub lines: Vec<String>,
    pub sessions: Vec<ToolSessionItem>,
    pub interactive_only: bool,
    pub interactive_command: Option<String>,
}

// ---------- 路径归一化 ----------

pub fn clean_path_prefix(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    if let Some(rest) = normalized.strip_prefix("//?/UNC/") {
        return format!("//{rest}");
    }
    normalized
        .strip_prefix("//?/")
        .unwrap_or(&normalized)
        .to_string()
}

pub fn normalize_workspace_path(path: &str) -> Result<String, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("请选择一个存在的工作区目录".to_string());
    }
    let pb = PathBuf::from(trimmed);
    let canonical = pb
        .canonicalize()
        .map_err(|_| "请选择一个存在的工作区目录".to_string())?;
    if !canonical.is_dir() {
        return Err("工作区必须是目录".to_string());
    }
    Ok(clean_path_prefix(&canonical.to_string_lossy()))
}

pub fn workspace_name_from_path(path: &str) -> String {
    Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("workspace")
        .to_string()
}

// ---------- 代理配置 ----------

pub fn read_proxy_config(db: &Db) -> Result<CliProxyConfig, String> {
    let raw = db
        .get_setting(PROXY_SETTINGS_KEY)
        .map_err(|e| e.to_string())?;
    match raw {
        Some(v) => serde_json::from_str(&v).map_err(|e| e.to_string()),
        None => Ok(CliProxyConfig::default()),
    }
}

pub fn save_proxy_config(db: &Db, config: &CliProxyConfig) -> Result<CliProxyConfig, String> {
    let cleaned = CliProxyConfig {
        enabled: config.enabled,
        host: config.host.trim().to_string(),
        port: config.port.trim().to_string(),
    };
    let raw = serde_json::to_string(&cleaned).map_err(|e| e.to_string())?;
    db.set_setting(PROXY_SETTINGS_KEY, &raw)
        .map_err(|e| e.to_string())?;
    Ok(cleaned)
}

pub fn proxy_url(config: &CliProxyConfig) -> Option<String> {
    if !config.enabled || config.host.trim().is_empty() || config.port.trim().is_empty() {
        return None;
    }
    Some(format!(
        "http://{}:{}",
        config.host.trim(),
        config.port.trim()
    ))
}

// ---------- 工具探测与 PATH ----------

fn detect_cache() -> &'static Mutex<HashMap<String, Option<String>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Option<String>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn clear_detect_cache() {
    if let Ok(mut cache) = detect_cache().lock() {
        cache.clear();
    }
}

pub fn list_tools_with_detection(db: &Db, refresh: bool) -> Result<Vec<CliTool>, String> {
    if refresh {
        clear_detect_cache();
    }
    let rows = db.cli_tool_list().map_err(|e| e.to_string())?;
    Ok(rows
        .into_iter()
        .map(|row| CliTool {
            detected_path: detect_command(&row.command),
            id: row.id,
            name: row.name,
            command: row.command,
            enabled: row.enabled,
        })
        .collect())
}

pub fn detect_command(command: &str) -> Option<String> {
    let binary = command.split_whitespace().next()?;
    if let Ok(cache) = detect_cache().lock() {
        if let Some(cached) = cache.get(binary) {
            return cached.clone();
        }
    }
    let detected = detect_command_uncached(command);
    if let Ok(mut cache) = detect_cache().lock() {
        cache.insert(binary.to_string(), detected.clone());
    }
    detected
}

fn detect_command_uncached(command: &str) -> Option<String> {
    let binary = command.split_whitespace().next()?;
    let output = if cfg!(windows) {
        let mut cmd = Command::new("where.exe");
        cmd.arg(binary);
        #[cfg(windows)]
        cmd.creation_flags(crate::tasks::CREATE_NO_WINDOW);
        if let Some(path) = refreshed_path() {
            cmd.env("PATH", path);
        }
        cmd.output().ok()?
    } else {
        Command::new("which").arg(binary).output().ok()?
    };

    let detected = if output.status.success() {
        String::from_utf8(output.stdout)
            .ok()
            .and_then(|stdout| stdout.lines().next().map(|line| line.trim().to_string()))
            .filter(|line| !line.is_empty())
    } else {
        None
    };

    detected.or_else(|| fallback_command_path(binary))
}

fn fallback_command_path(binary: &str) -> Option<String> {
    if binary.eq_ignore_ascii_case("qodercli") {
        return qodercli_user_bin();
    }
    if binary.eq_ignore_ascii_case("copilot") {
        return find_copilot_npm_loader();
    }
    None
}

fn qodercli_user_bin() -> Option<String> {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    let home = PathBuf::from(home);
    [
        home.join(".qoder")
            .join("bin")
            .join("qodercli")
            .join("qodercli.exe"),
        home.join(".qoder")
            .join("bin")
            .join("qodercli")
            .join("qodercli"),
        home.join(".qoder-cn")
            .join("bin")
            .join("qodercli")
            .join("qodercli.exe"),
        home.join(".qoder-cn")
            .join("bin")
            .join("qodercli")
            .join("qodercli"),
    ]
    .into_iter()
    .find(|path| path.is_file())
    .map(|path| path.to_string_lossy().to_string())
}

fn resolve_qoder_launch_command(command: &str) -> String {
    let trimmed = command.trim();
    let Some(binary) = trimmed.split_whitespace().next() else {
        return trimmed.to_string();
    };
    if !binary.eq_ignore_ascii_case("qodercli") {
        return trimmed.to_string();
    }

    let Some(path) = detect_command(binary) else {
        return trimmed.to_string();
    };
    let normalized = path.replace('\\', "/").to_lowercase();
    if !normalized.contains("/.qoder/") && !normalized.contains("/.qoder-cn/") {
        return trimmed.to_string();
    }

    let rest = trimmed[binary.len()..].trim();
    let quoted = shell_arg(&clean_path_prefix(&path));
    #[cfg(windows)]
    {
        if rest.is_empty() {
            format!("& {quoted}")
        } else {
            format!("& {quoted} {rest}")
        }
    }
    #[cfg(not(windows))]
    {
        if rest.is_empty() {
            quoted
        } else {
            format!("{quoted} {rest}")
        }
    }
}

/// 读取用户最新的 PATH 并与当前进程 PATH 拼接（纯注册表读取，不弹出任何窗口）。
#[cfg(windows)]
fn refreshed_path() -> Option<String> {
    use windows_sys::Win32::System::Registry::{
        RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ,
    };
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let subkey = wide("Environment");
    let value_name = wide("Path");
    let mut buf = vec![0u16; 8192];
    let mut size = (buf.len() * 2) as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            value_name.as_ptr(),
            RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr() as *mut _,
            &mut size,
        )
    };
    if status != 0 {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let user_path = String::from_utf16_lossy(&buf[..len]).trim().to_string();
    if user_path.is_empty() {
        return None;
    }
    let current = std::env::var("PATH").unwrap_or_default();
    Some(format!("{user_path};{current}"))
}

#[cfg(not(windows))]
fn refreshed_path() -> Option<String> {
    None
}

// ---------- Copilot / Node 24 支持 ----------

fn is_copilot_tool(tool_name: &str) -> bool {
    tool_name.to_lowercase().contains("copilot")
}

#[derive(Debug, Deserialize)]
struct CopilotPackageMeta {
    version: String,
}

fn resolve_node24_bin_dir() -> Option<String> {
    static CACHED: OnceLock<Option<String>> = OnceLock::new();
    CACHED.get_or_init(detect_node24_bin_dir).clone()
}

fn find_copilot_npm_loader() -> Option<String> {
    let mut best: Option<(Vec<u32>, String)> = None;

    let mut nvm_homes = Vec::new();
    if let Ok(nvm_home) = std::env::var("NVM_HOME") {
        nvm_homes.push(PathBuf::from(nvm_home));
    }
    nvm_homes.push(PathBuf::from("D:\\nvm"));
    nvm_homes.push(PathBuf::from("C:\\nvm"));
    if let Ok(home) = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")) {
        nvm_homes.push(PathBuf::from(home).join("nvm"));
    }

    for nvm_home in nvm_homes {
        let Ok(entries) = fs::read_dir(&nvm_home) else {
            continue;
        };
        for entry in entries.flatten() {
            let node_root = entry.path();
            if !node_root.is_dir() {
                continue;
            }
            let loader = node_root
                .join("node_modules")
                .join("@github")
                .join("copilot")
                .join("npm-loader.js");
            if !loader.is_file() {
                continue;
            }
            let version = loader
                .parent()
                .and_then(|p| copilot_package_version(&p.join("package.json")))
                .unwrap_or_default();
            let loader_path = clean_path_prefix(&loader.to_string_lossy());
            if best.as_ref().is_none_or(|(current, _)| version > *current) {
                best = Some((version, loader_path));
            }
        }
    }

    if let Ok(appdata) = std::env::var("APPDATA") {
        let loader = PathBuf::from(appdata)
            .join("npm")
            .join("node_modules")
            .join("@github")
            .join("copilot")
            .join("npm-loader.js");
        if loader.is_file() {
            let version = loader
                .parent()
                .and_then(|p| copilot_package_version(&p.join("package.json")))
                .unwrap_or_default();
            let loader_path = clean_path_prefix(&loader.to_string_lossy());
            if best.as_ref().is_none_or(|(current, _)| version > *current) {
                best = Some((version, loader_path));
            }
        }
    }

    best.map(|(_, loader)| loader)
}

fn copilot_package_version(package_json: &Path) -> Option<Vec<u32>> {
    let content = fs::read_to_string(package_json).ok()?;
    let package: CopilotPackageMeta = serde_json::from_str(&content).ok()?;
    Some(parse_node_version(&package.version))
}

fn copilot_command_args(command: &str) -> String {
    let trimmed = command.trim();
    trimmed
        .strip_prefix("copilot")
        .map(str::trim)
        .unwrap_or(trimmed)
        .to_string()
}

#[cfg(windows)]
fn powershell_single_quoted(value: &str) -> String {
    value.replace('\'', "''")
}

#[cfg(not(windows))]
fn shell_single_quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn prepare_launch_command(tool_name: &str, command: &str) -> Result<String, String> {
    if is_copilot_tool(tool_name) {
        if let Ok(cmd) = build_copilot_launch_command(command) {
            return Ok(cmd);
        }
        // 回退到直接执行用户配置的命令（例如通过 winget 安装的独立 copilot.exe）
        return Ok(command.trim().to_string());
    }
    Ok(resolve_qoder_launch_command(command))
}

fn build_copilot_launch_command(command: &str) -> Result<String, String> {
    let node_dir = resolve_node24_bin_dir().ok_or_else(|| {
        "未找到 Node.js 24。请先执行 nvm install 24，或设置 CLIMANAGER_NODE24_PATH 环境变量。"
            .to_string()
    })?;
    let loader = find_copilot_npm_loader().ok_or_else(|| {
        "未找到 GitHub Copilot CLI。请执行 npm install -g @github/copilot 安装。".to_string()
    })?;

    #[cfg(windows)]
    let node_exe = clean_path_prefix(
        &PathBuf::from(&node_dir)
            .join("node.exe")
            .to_string_lossy(),
    );
    #[cfg(not(windows))]
    let node_exe = clean_path_prefix(
        &PathBuf::from(&node_dir)
            .join("bin")
            .join("node")
            .to_string_lossy(),
    );

    let args = copilot_command_args(command);

    #[cfg(windows)]
    {
        let node = powershell_single_quoted(&node_exe);
        let loader_path = powershell_single_quoted(&loader);
        if args.is_empty() {
            Ok(format!("& '{node}' '{loader_path}'"))
        } else {
            Ok(format!("& '{node}' '{loader_path}' {args}"))
        }
    }

    #[cfg(not(windows))]
    {
        let node = shell_single_quoted(&node_exe);
        let loader_path = shell_single_quoted(&loader);
        if args.is_empty() {
            Ok(format!("{node} {loader_path}"))
        } else {
            Ok(format!("{node} {loader_path} {args}"))
        }
    }
}

fn detect_node24_bin_dir() -> Option<String> {
    if let Ok(path) = std::env::var("CLIMANAGER_NODE24_PATH") {
        let path = path.trim();
        if !path.is_empty() {
            let normalized = normalize_node_bin_dir(path);
            if node_binary_exists(&normalized) {
                return Some(normalized);
            }
        }
    }

    if let Ok(nvm_home) = std::env::var("NVM_HOME") {
        if let Some(dir) = find_nvm_node24_dir(Path::new(&nvm_home)) {
            return Some(dir);
        }
    }

    let mut nvm_candidates = vec![PathBuf::from("D:\\nvm"), PathBuf::from("C:\\nvm")];
    if let Ok(home) = std::env::var("USERPROFILE") {
        nvm_candidates.push(PathBuf::from(home).join("nvm"));
    }
    if let Ok(home) = std::env::var("HOME") {
        nvm_candidates.push(PathBuf::from(home).join("nvm"));
    }
    for candidate in nvm_candidates {
        if let Some(dir) = find_nvm_node24_dir(&candidate) {
            return Some(dir);
        }
    }

    if let Ok(home) = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")) {
        let home = PathBuf::from(home);
        if let Some(dir) = find_fnm_node24_dir(&home.join(".fnm").join("node-versions")) {
            return Some(dir);
        }
        if let Some(dir) = find_volta_node24_dir(
            &home
                .join(".volta")
                .join("tools")
                .join("image")
                .join("node"),
        ) {
            return Some(dir);
        }
    }

    None
}

fn normalize_node_bin_dir(path: &str) -> String {
    let path = PathBuf::from(path);
    if path.ends_with("node.exe") || path.ends_with("node") {
        return path
            .parent()
            .map(|parent| parent.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|| clean_path_prefix(&path.to_string_lossy()));
    }
    clean_path_prefix(&path.to_string_lossy())
}

fn node_binary_exists(dir: impl AsRef<Path>) -> bool {
    let dir = dir.as_ref();
    dir.join("node.exe").is_file() || dir.join("node").is_file()
}

fn find_nvm_node24_dir(nvm_home: &Path) -> Option<String> {
    let entries = fs::read_dir(nvm_home).ok()?;
    let mut best: Option<(Vec<u32>, PathBuf)> = None;

    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy();
        let Some(version_str) = name.strip_prefix('v') else {
            continue;
        };
        let version = parse_node_version(version_str);
        if version.first() != Some(&24) || !node_binary_exists(entry.path()) {
            continue;
        }
        if best.as_ref().is_none_or(|(current, _)| version > *current) {
            best = Some((version, entry.path()));
        }
    }

    best.map(|(_, path)| clean_path_prefix(&path.to_string_lossy()))
}

fn find_fnm_node24_dir(versions_root: &Path) -> Option<String> {
    let entries = fs::read_dir(versions_root).ok()?;
    let mut best: Option<(Vec<u32>, PathBuf)> = None;

    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy();
        let Some(version_str) = name.strip_prefix('v') else {
            continue;
        };
        let version = parse_node_version(version_str);
        if version.first() != Some(&24) {
            continue;
        }
        let install_dir = entry.path().join("installation");
        if !node_binary_exists(&install_dir) {
            continue;
        }
        if best.as_ref().is_none_or(|(current, _)| version > *current) {
            best = Some((version, install_dir));
        }
    }

    best.map(|(_, path)| clean_path_prefix(&path.to_string_lossy()))
}

fn find_volta_node24_dir(versions_root: &Path) -> Option<String> {
    let entries = fs::read_dir(versions_root).ok()?;
    let mut best: Option<(Vec<u32>, PathBuf)> = None;

    for entry in entries.flatten() {
        let version = parse_node_version(&entry.file_name().to_string_lossy());
        if version.first() != Some(&24) || !node_binary_exists(entry.path()) {
            continue;
        }
        if best.as_ref().is_none_or(|(current, _)| version > *current) {
            best = Some((version, entry.path()));
        }
    }

    best.map(|(_, path)| clean_path_prefix(&path.to_string_lossy()))
}

fn parse_node_version(version: &str) -> Vec<u32> {
    version
        .split(|character| !char::is_ascii_digit(&character))
        .filter(|part| !part.is_empty())
        .filter_map(|part| part.parse().ok())
        .collect()
}

fn append_copilot_node24_prefix(script: &mut String, tool_name: &str) {
    if !is_copilot_tool(tool_name) {
        return;
    }

    if let Some(node_dir) = resolve_node24_bin_dir() {
        #[cfg(windows)]
        {
            let escaped = node_dir.replace('\'', "''");
            script.push_str(&format!("$env:PATH='{escaped};'+$env:PATH; "));
            script.push_str(&format!(
                "Write-Host '[拾光工作区] Copilot 使用 Node 24: {escaped}' -ForegroundColor DarkGray; "
            ));
        }
        #[cfg(not(windows))]
        {
            let escaped = node_dir.replace('\'', "'\\''");
            script.push_str(&format!("export PATH='{escaped}':\"$PATH\"; "));
        }
    }
}

// ---------- 终端启动 / VS Code / 资源管理器 ----------

fn is_codex_launch(tool_name: &str, command: &str) -> bool {
    tool_name.to_lowercase().contains("codex") || command.to_lowercase().contains("codex")
}

pub fn spawn_terminal(
    cwd: &str,
    tool_name: &str,
    command: &str,
    proxy_url: Option<&str>,
) -> Result<(), String> {
    let cwd = cwd.trim();
    if cwd.is_empty() || !Path::new(cwd).is_dir() {
        return Err("工作区没有有效的本地目录，无法启动终端".to_string());
    }
    let command = prepare_launch_command(tool_name, command)?;

    #[cfg(windows)]
    {
        const CREATE_NEW_CONSOLE: u32 = 0x00000010;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x01000000;
        let mut script = String::new();
        if let Some(proxy_url) = proxy_url {
            let escaped = powershell_single_quoted(proxy_url);
            script.push_str(&format!(
                "$env:HTTP_PROXY='{0}'; $env:HTTPS_PROXY='{0}'; $env:ALL_PROXY='{0}'; ",
                escaped
            ));
        }
        append_copilot_node24_prefix(&mut script, tool_name);
        if is_codex_launch(tool_name, &command) {
            script.push_str("chcp 65001 > $null; [Console]::InputEncoding=[Text.UTF8Encoding]::new($false); [Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); $OutputEncoding=[Text.UTF8Encoding]::new($false); ");
        }
        script.push_str(&command);

        let mut cmd = Command::new("powershell.exe");
        cmd.current_dir(cwd)
            .creation_flags(CREATE_NEW_CONSOLE | CREATE_BREAKAWAY_FROM_JOB)
            .args(["-NoExit", "-Command", &script]);
        if let Some(path) = refreshed_path() {
            cmd.env("PATH", path);
        }
        cmd.spawn()
            .map_err(|err| format!("启动终端失败: {err}"))?;

        Ok(())
    }

    #[cfg(not(windows))]
    {
        let mut shell_command = String::new();
        if let Some(proxy_url) = proxy_url {
            let escaped = proxy_url.replace('\'', "'\\''");
            shell_command.push_str(&format!(
                "export HTTP_PROXY='{0}' HTTPS_PROXY='{0}' ALL_PROXY='{0}'; ",
                escaped
            ));
        }
        append_copilot_node24_prefix(&mut shell_command, tool_name);
        shell_command.push_str(&command);

        Command::new("sh")
            .current_dir(cwd)
            .args(["-lc", &shell_command])
            .spawn()
            .map_err(|err| format!("启动终端失败: {err}"))?;

        Ok(())
    }
}

pub fn launch_tool(
    db: &Db,
    workspace_id: i64,
    tool_id: i64,
) -> Result<Vec<CliLaunchRecord>, String> {
    let workspace = db
        .workspace_get(workspace_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "工作区不存在".to_string())?;
    let tool = db
        .cli_tool_get(tool_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "工具不存在".to_string())?;
    if !tool.enabled {
        return Err("工具已禁用".to_string());
    }

    let proxy = read_proxy_config(db)?;
    let proxy_url = proxy_url(&proxy);
    let launch_command = if tool.name.to_lowercase().contains("codex") {
        format!(
            "{} --sandbox workspace-write --ask-for-approval on-request -c approvals_reviewer=auto_review",
            tool.command.trim()
        )
    } else {
        tool.command.clone()
    };

    spawn_terminal(
        &workspace.root,
        &tool.name,
        &launch_command,
        proxy_url.as_deref(),
    )?;

    db.cli_launch_history_add(
        workspace.id,
        tool.id,
        &tool.command,
        proxy_url.is_some(),
        proxy_url.as_deref(),
    )
    .map_err(|e| e.to_string())?;

    db.cli_launch_history_list(50).map_err(|e| e.to_string())
}

pub fn open_in_vscode(path: &str) -> Result<(), String> {
    let trimmed = path.trim();
    if trimmed.is_empty() || !Path::new(trimmed).is_dir() {
        return Err("工作区没有有效的本地目录，无法用 VS Code 打开".to_string());
    }
    #[cfg(windows)]
    {
        if detect_command("code").is_none() {
            return Err("未检测到 VS Code 的 code 命令".to_string());
        }
        let mut cmd = Command::new("cmd.exe");
        cmd.creation_flags(crate::tasks::CREATE_NO_WINDOW)
            .args(["/C", "code", trimmed]);
        if let Some(p) = refreshed_path() {
            cmd.env("PATH", p);
        }
        cmd.spawn()
            .map_err(|err| format!("启动 VS Code 失败，请确认已安装 code 命令: {err}"))?;
    }

    #[cfg(not(windows))]
    {
        let vscode_command =
            detect_command("code").ok_or_else(|| "未检测到 VS Code 的 code 命令".to_string())?;
        Command::new(vscode_command)
            .arg(trimmed)
            .spawn()
            .map_err(|err| format!("启动 VS Code 失败，请确认已安装 code 命令: {err}"))?;
    }

    Ok(())
}

pub fn open_in_explorer(path: &str) -> Result<(), String> {
    let trimmed = path.trim();
    if trimmed.is_empty() || !Path::new(trimmed).is_dir() {
        return Err("工作区没有有效的本地目录，无法打开资源管理器".to_string());
    }
    #[cfg(windows)]
    {
        let win_path = trimmed.replace('/', "\\");
        Command::new("explorer")
            .arg(&win_path)
            .spawn()
            .map_err(|err| format!("打开资源管理器失败: {err}"))?;
    }

    #[cfg(target_os = "macos")]
    Command::new("open")
        .arg(trimmed)
        .spawn()
        .map_err(|err| format!("打开 Finder 失败: {err}"))?;

    #[cfg(target_os = "linux")]
    Command::new("xdg-open")
        .arg(trimmed)
        .spawn()
        .map_err(|err| format!("打开文件管理器失败: {err}"))?;

    Ok(())
}

// ---------- 实时查询工具会话列表 & 打开指定会话 ----------

fn shell_arg(value: &str) -> String {
    if value
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '-' | '.'))
    {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "''"))
    }
}

fn unsupported_background_session_list(tool_name: &str, command: &str) -> Option<ToolSessionList> {
    let lower = tool_name.to_lowercase();
    let command = command.trim();

    let (cmd, message) = if lower.contains("codex") {
        (
            format!("{command} resume --all"),
            "Codex 当前通过交互式选择器恢复会话：codex resume --all。该命令要求真实终端，不能在后台捕获为列表；可直接点击「在终端打开选择器」。",
        )
    } else if lower.contains("claude") {
        (
            format!("{command} --resume"),
            "Claude Code 当前通过交互式选择器恢复会话：claude --resume。该命令要求真实终端，不能在后台捕获为列表；可直接点击「在终端打开选择器」。",
        )
    } else if lower.contains("antigravity") {
        (
            format!("{command} --resume"),
            "Antigravity CLI 当前通过交互式选择器恢复会话：agy --resume。该命令要求真实终端，不能在后台捕获为列表；可直接点击「在终端打开选择器」。",
        )
    } else if lower.contains("copilot") {
        (
            format!("{command} --resume"),
            "GitHub Copilot CLI 当前通过交互式选择器恢复会话：copilot --resume。该命令要求真实终端，不能在后台捕获为列表；可直接点击「在终端打开选择器」。",
        )
    } else if lower.contains("devin") {
        (
            format!("{command} --resume"),
            "Devin CLI 当前通过交互式选择器恢复会话：devin --resume。该命令要求真实终端，不能在后台捕获为列表；可直接点击「在终端打开选择器」。",
        )
    } else if lower == "pi" {
        (
            format!("{command} --resume"),
            "Pi 当前通过交互式选择器恢复会话：pi --resume。该命令要求真实终端，不能在后台捕获为列表；可直接点击「在终端打开选择器」。",
        )
    } else {
        return None;
    };

    Some(ToolSessionList {
        command: cmd.clone(),
        output: message.to_string(),
        stderr: String::new(),
        lines: vec![message.to_string()],
        sessions: Vec::new(),
        interactive_only: true,
        interactive_command: Some(cmd),
    })
}

pub fn tool_session_command(tool_name: &str, command: &str) -> String {
    let command = command.trim();
    let lower = tool_name.to_lowercase();

    if lower.contains("opencode") {
        format!("{command} session list")
    } else if lower.contains("codex") {
        format!("{command} resume --all")
    } else if lower.contains("claude") {
        format!("{command} --resume")
    } else if lower.contains("antigravity") {
        format!("{command} --resume")
    } else if lower.contains("copilot") {
        format!("{command} --resume")
    } else if lower.contains("devin") {
        format!("{command} --resume")
    } else if lower.contains("qoder") {
        format!("{command} --list-sessions")
    } else if lower == "pi" {
        format!("{command} --resume")
    } else {
        format!("{command} session")
    }
}

pub fn tool_open_session_command(
    tool_name: &str,
    command: &str,
    session_id: &str,
) -> Result<String, String> {
    let session_id = session_id.trim();
    if session_id.is_empty() {
        return Err("会话 ID 不能为空".to_string());
    }

    let command = command.trim();
    let lower = tool_name.to_lowercase();

    if lower.contains("opencode") {
        Ok(format!("{command} -s {}", shell_arg(session_id)))
    } else if lower.contains("codex") {
        Ok(format!("{command} resume {}", shell_arg(session_id)))
    } else if lower.contains("claude") {
        Ok(format!("{command} --resume {}", shell_arg(session_id)))
    } else if lower.contains("antigravity") {
        Ok(format!("{command} --resume {}", shell_arg(session_id)))
    } else if lower.contains("copilot") {
        Ok(format!("{command} --resume {}", shell_arg(session_id)))
    } else if lower.contains("devin") {
        Ok(format!("{command} --resume {}", shell_arg(session_id)))
    } else if lower.contains("qoder") {
        Ok(format!("{command} --resume {}", shell_arg(session_id)))
    } else if lower == "pi" {
        Ok(format!("{command} --session {}", shell_arg(session_id)))
    } else {
        Err(format!("暂不支持打开 {tool_name} 的指定会话"))
    }
}

pub fn run_tool_session_command(
    cwd: &str,
    tool_name: &str,
    command: &str,
    proxy_url: Option<&str>,
) -> Result<ToolSessionList, String> {
    let cwd = cwd.trim();
    if cwd.is_empty() || !Path::new(cwd).is_dir() {
        return Err("工作区没有有效的本地目录，无法查询会话".to_string());
    }
    if let Some(unsupported) = unsupported_background_session_list(tool_name, command) {
        return Ok(unsupported);
    }

    let session_command = resolve_qoder_launch_command(&tool_session_command(tool_name, command));

    #[cfg(windows)]
    let output = {
        let mut script = String::new();
        if let Some(proxy_url) = proxy_url {
            let escaped = powershell_single_quoted(proxy_url);
            script.push_str(&format!(
                "$env:HTTP_PROXY='{0}'; $env:HTTPS_PROXY='{0}'; $env:ALL_PROXY='{0}'; ",
                escaped
            ));
        }
        append_copilot_node24_prefix(&mut script, tool_name);
        script.push_str(&session_command);

        let mut cmd = Command::new("powershell.exe");
        cmd.current_dir(cwd)
            .creation_flags(crate::tasks::CREATE_NO_WINDOW)
            .args(["-NoProfile", "-NonInteractive", "-Command", &script]);
        if let Some(path) = refreshed_path() {
            cmd.env("PATH", path);
        }
        cmd.output()
            .map_err(|err| format!("查询会话列表失败: {err}"))?
    };

    #[cfg(not(windows))]
    let output = {
        let mut shell_command = String::new();
        if let Some(proxy_url) = proxy_url {
            let escaped = proxy_url.replace('\'', "'\\''");
            shell_command.push_str(&format!(
                "export HTTP_PROXY='{0}' HTTPS_PROXY='{0}' ALL_PROXY='{0}'; ",
                escaped
            ));
        }
        append_copilot_node24_prefix(&mut shell_command, tool_name);
        shell_command.push_str(&session_command);

        Command::new("sh")
            .current_dir(cwd)
            .args(["-lc", &shell_command])
            .output()
            .map_err(|err| format!("查询会话列表失败: {err}"))?
    };

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();

    if !output.status.success() && stdout.is_empty() {
        return Err(if stderr.is_empty() {
            "查询会话列表失败".to_string()
        } else {
            stderr
        });
    }

    let lines = stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    let sessions = parse_tool_sessions(tool_name, &lines);

    Ok(ToolSessionList {
        command: session_command,
        output: stdout,
        stderr,
        lines,
        sessions,
        interactive_only: false,
        interactive_command: None,
    })
}

fn parse_tool_sessions(tool_name: &str, lines: &[String]) -> Vec<ToolSessionItem> {
    let lower = tool_name.to_lowercase();
    if lower.contains("opencode") {
        return lines
            .iter()
            .filter_map(|line| parse_opencode_session_line(line))
            .collect();
    }
    if lower.contains("qoder") {
        return lines
            .iter()
            .filter_map(|line| parse_qoder_session_line(line))
            .collect();
    }
    lines
        .iter()
        .filter_map(|line| parse_generic_session_line(line))
        .collect()
}

fn parse_qoder_session_line(line: &str) -> Option<ToolSessionItem> {
    let trimmed = line.trim();
    let id_start = trimmed.rfind('[')?;
    let id_end = trimmed.rfind(']')?;
    if id_end <= id_start + 1 {
        return None;
    }

    let id = trimmed[id_start + 1..id_end].trim();
    if id.len() < 8
        || !id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '-'))
    {
        return None;
    }

    let before = trimmed[..id_start].trim();
    let updated_start = before.rfind('(')?;
    let updated_end = before.rfind(')')?;
    if updated_end <= updated_start {
        return None;
    }

    let updated = before[updated_start + 1..updated_end]
        .trim()
        .trim_end_matches(", current")
        .trim()
        .to_string();
    let title_part = before[..updated_start].trim();
    let title = title_part
        .split_once(". ")
        .map(|(_, title)| title.trim())
        .filter(|title| !title.is_empty())
        .unwrap_or(title_part);
    if title.is_empty() {
        return None;
    }

    Some(ToolSessionItem {
        id: id.to_string(),
        title: title.to_string(),
        updated,
        line: line.to_string(),
    })
}

fn parse_opencode_session_line(line: &str) -> Option<ToolSessionItem> {
    let first = line.split_whitespace().next()?;
    if !first.starts_with("ses_") {
        return None;
    }

    let rest = line.strip_prefix(first)?.trim();
    let mut parts = rest.rsplitn(2, char::is_whitespace);
    let updated = parts.next().unwrap_or_default().trim().to_string();
    let title = parts.next().unwrap_or(rest).trim().to_string();

    Some(ToolSessionItem {
        id: first.to_string(),
        title: if title.is_empty() {
            first.to_string()
        } else {
            title
        },
        updated,
        line: line.to_string(),
    })
}

fn parse_generic_session_line(line: &str) -> Option<ToolSessionItem> {
    let first = line.split_whitespace().next()?;
    let looks_like_id = first.len() >= 8
        && first
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '-'));
    if !looks_like_id {
        return None;
    }

    let title = line.strip_prefix(first).unwrap_or_default().trim();
    Some(ToolSessionItem {
        id: first.to_string(),
        title: if title.is_empty() {
            first.to_string()
        } else {
            title.to_string()
        },
        updated: String::new(),
        line: line.to_string(),
    })
}

// ---------- 本地会话文件扫描索引 ----------

fn session_roots(app: &AppHandle) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(home) = app.path().home_dir() {
        roots.extend([
            home.join(".opencode"),
            home.join(".codex"),
            home.join(".claude"),
            home.join(".antigravity"),
            home.join(".copilot"),
            home.join(".pi"),
            home.join(".qoder"),
            home.join(".qoder-cn"),
            home.join(".local").join("share").join("opencode"),
            home.join("AppData").join("Roaming").join("opencode"),
            home.join("AppData").join("Roaming").join("Claude"),
            home.join("AppData").join("Local").join("agy"),
        ]);
    }
    roots
}

fn roots_for_tool(roots: &[PathBuf], tool_name: &str) -> Vec<PathBuf> {
    let needle = tool_name.to_lowercase();
    roots
        .iter()
        .filter(|root| {
            let root_name = root.to_string_lossy().to_lowercase();
            if needle.contains("claude") {
                root_name.contains("claude")
            } else if needle.contains("codex") {
                root_name.contains("codex")
            } else if needle.contains("opencode") {
                root_name.contains("opencode")
            } else if needle.contains("antigravity") {
                root_name.contains("antigravity") || root_name.contains("agy")
            } else if needle.contains("copilot") {
                root_name.contains("copilot")
            } else if needle == "pi" {
                root_name.contains(".pi")
            } else if needle.contains("qoder") {
                root_name.contains("qoder")
            } else {
                false
            }
        })
        .cloned()
        .collect()
}

fn is_session_candidate(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|ext| ext.to_str()) else {
        return false;
    };
    matches!(
        ext.to_lowercase().as_str(),
        "json" | "jsonl" | "md" | "txt" | "log" | "yaml" | "yml"
    )
}

fn read_small_text_file(path: &Path) -> Option<String> {
    let metadata = fs::metadata(path).ok()?;
    if metadata.len() > 2_000_000 {
        return None;
    }
    let mut file = fs::File::open(path).ok()?;
    let mut content = String::new();
    file.read_to_string(&mut content).ok()?;
    Some(content)
}

fn file_updated_at(path: &Path) -> String {
    let modified = fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .unwrap_or_else(|_| SystemTime::now());
    let datetime: chrono::DateTime<Utc> = modified.into();
    datetime.to_rfc3339()
}

struct ScannedMatch {
    workspace_id: i64,
    tool_id: i64,
    title: String,
    source_path: String,
    updated_at: String,
    matched_by: &'static str,
}

fn scan_root_for_workspaces(
    workspaces: &[WorkspaceRow],
    tool: &CliToolRow,
    root: &Path,
) -> Vec<ScannedMatch> {
    let mut matches = Vec::new();
    let mut stack = vec![root.to_path_buf()];

    let matchers: Vec<(i64, String, String, String)> = workspaces
        .iter()
        .map(|w| {
            let clean = clean_path_prefix(&w.root);
            let p_slash = clean.trim().to_lowercase();
            let p_win = clean.trim().replace('/', "\\").to_lowercase();
            let name = w.name.trim().to_lowercase();
            (w.id, p_slash, p_win, name)
        })
        .collect();

    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if stack.len() < 512 {
                    stack.push(path);
                }
                continue;
            }
            if !is_session_candidate(&path) {
                continue;
            }
            let Some(raw) = read_small_text_file(&path) else {
                continue;
            };
            let content = raw.to_lowercase();
            let title = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("session")
                .to_string();
            let source_path = clean_path_prefix(&path.to_string_lossy());
            let updated_at = file_updated_at(&path);

            for (ws_id, p_slash, p_win, ws_name) in &matchers {
                let matched_by = if !p_slash.is_empty() && content.contains(p_slash.as_str()) {
                    "workspace_path"
                } else if !p_win.is_empty() && content.contains(p_win.as_str()) {
                    "workspace_path_windows"
                } else if ws_name.chars().count() >= 2 && content.contains(ws_name.as_str()) {
                    "workspace_name"
                } else {
                    continue;
                };

                matches.push(ScannedMatch {
                    workspace_id: *ws_id,
                    tool_id: tool.id,
                    title: title.clone(),
                    source_path: source_path.clone(),
                    updated_at: updated_at.clone(),
                    matched_by,
                });
            }
        }
    }

    matches
}

pub fn scan_sessions(app: &AppHandle, db: &Db) -> Result<Vec<CliSessionRecord>, String> {
    let workspaces = db.workspace_list().map_err(|e| e.to_string())?;
    let tools = db.cli_tool_list().map_err(|e| e.to_string())?;
    let roots = session_roots(app);

    let mut all_matches = Vec::new();
    for tool in &tools {
        for root in roots_for_tool(&roots, &tool.name) {
            if !root.exists() {
                continue;
            }
            all_matches.extend(scan_root_for_workspaces(&workspaces, tool, &root));
        }
    }

    for item in all_matches {
        db.cli_session_upsert(
            item.workspace_id,
            item.tool_id,
            &item.title,
            &item.source_path,
            &item.updated_at,
            item.matched_by,
        )
        .map_err(|e| e.to_string())?;
    }

    db.cli_sessions_list(100).map_err(|e| e.to_string())
}

// ---------- 从 CLI Manager (climanager.sqlite3) 导入 ----------

const CLIMANAGER_AUTO_IMPORT_KEY: &str = "climanager_auto_imported_v1";

#[derive(Debug, Clone, Serialize)]
pub struct CliManagerImportReport {
    pub added: usize,
    pub updated: usize,
    pub proxy_imported: bool,
    pub source_path: String,
}

pub fn default_climanager_db_path(app: &AppHandle) -> Option<PathBuf> {
    if let Ok(app_data) = app.path().app_data_dir() {
        if let Some(parent) = app_data.parent() {
            let candidate = parent.join("dev.climanager.app").join("climanager.sqlite3");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    if let Ok(appdata) = std::env::var("APPDATA") {
        let candidate = PathBuf::from(appdata)
            .join("dev.climanager.app")
            .join("climanager.sqlite3");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub fn import_from_climanager_path(
    db: &Db,
    source_path: &Path,
) -> Result<CliManagerImportReport, String> {
    if !source_path.is_file() {
        return Err(format!(
            "未找到 CLI Manager 数据库文件：{}",
            source_path.display()
        ));
    }
    let src = rusqlite::Connection::open_with_flags(
        source_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .map_err(|e| format!("打开 CLI Manager 数据库失败: {e}"))?;

    // 1. 映射 tools: old_id -> new_id（按工具名称对齐，缺失则补充）
    let mut tool_id_map: HashMap<i64, i64> = HashMap::new();
    let mut existing_tools: HashMap<String, i64> = db
        .cli_tool_list()
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|t| (t.name.trim().to_lowercase(), t.id))
        .collect();

    if let Ok(mut stmt) = src.prepare("SELECT id, name, command, enabled FROM tools") {
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3).unwrap_or(1) != 0,
                ))
            })
            .map_err(|e| e.to_string())?;
        for row in rows.flatten() {
            let (old_id, name, command, enabled) = row;
            let key = name.trim().to_lowercase();
            let new_id = if let Some(&id) = existing_tools.get(&key) {
                id
            } else if let Ok(saved) = db.cli_tool_save(0, &name, &command, enabled) {
                existing_tools.insert(key, saved.id);
                saved.id
            } else {
                continue;
            };
            tool_id_map.insert(old_id, new_id);
        }
    }

    // 2. 导入全部工作区（所有分组、收藏、归档、默认工具、最近时间）
    let mut added = 0usize;
    let mut updated = 0usize;
    let mut stmt = src
        .prepare(
            "SELECT name, path, created_at, last_opened_at, favorite, group_name, archived, default_tool_id
             FROM workspaces",
        )
        .map_err(|e| format!("读取 CLI Manager 工作区失败: {e}"))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, i64>(4).unwrap_or(0) != 0,
                r.get::<_, String>(5).unwrap_or_default(),
                r.get::<_, i64>(6).unwrap_or(0) != 0,
                r.get::<_, Option<i64>>(7).unwrap_or(None),
            ))
        })
        .map_err(|e| e.to_string())?;

    for row in rows.flatten() {
        let (name, raw_path, created_at, last_opened_at, favorite, group_name, archived, old_tool_id) =
            row;
        let clean_root = clean_path_prefix(&raw_path);
        let mapped_tool = old_tool_id.and_then(|tid| tool_id_map.get(&tid).copied());
        let (_, is_new) = db
            .workspace_import_upsert(
                &name,
                &clean_root,
                favorite,
                &group_name,
                archived,
                mapped_tool,
                last_opened_at.as_deref(),
                created_at.as_deref(),
            )
            .map_err(|e| e.to_string())?;
        if is_new {
            added += 1;
        } else {
            updated += 1;
        }
    }

    // 3. 若拾光尚未启用代理，同步 CLI Manager 的代理配置
    let mut proxy_imported = false;
    if let Ok(current_proxy) = read_proxy_config(db) {
        if !current_proxy.enabled {
            let src_proxy: Option<String> = src
                .query_row("SELECT value FROM settings WHERE key='proxy'", [], |r| r.get(0))
                .ok();
            if let Some(raw) = src_proxy {
                if let Ok(cfg) = serde_json::from_str::<CliProxyConfig>(&raw) {
                    if cfg.enabled && !cfg.host.trim().is_empty() && !cfg.port.trim().is_empty() {
                        if save_proxy_config(db, &cfg).is_ok() {
                            proxy_imported = true;
                        }
                    }
                }
            }
        }
    }

    Ok(CliManagerImportReport {
        added,
        updated,
        proxy_imported,
        source_path: clean_path_prefix(&source_path.to_string_lossy()),
    })
}

/// 首次自动导入本机 CLI Manager 的全部工作区与代理配置（幂等且线程安全，仅执行一次）。
pub fn auto_import_climanager_once(app: &AppHandle, db: &Db) {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let _guard = LOCK.get_or_init(|| Mutex::new(())).lock().unwrap();
    if db
        .get_setting(CLIMANAGER_AUTO_IMPORT_KEY)
        .ok()
        .flatten()
        .as_deref()
        == Some("1")
    {
        return;
    }
    if let Some(path) = default_climanager_db_path(app) {
        if let Ok(report) = import_from_climanager_path(db, &path) {
            log::info!(
                "已自动从 CLI Manager 导入工作区：新增 {}，补全 {}，代理导入={}",
                report.added,
                report.updated,
                report.proxy_imported
            );
        }
    }
    let _ = db.set_setting(CLIMANAGER_AUTO_IMPORT_KEY, "1");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_qoder_session_list_line() {
        let line = "  1. Fix launch path (2026-03-01 10:11, current) [ses-1234abcd]";
        let item = parse_qoder_session_line(line).expect("session line");
        assert_eq!(item.id, "ses-1234abcd");
        assert_eq!(item.title, "Fix launch path");
        assert_eq!(item.updated, "2026-03-01 10:11");
    }

    #[test]
    fn ignores_qoder_session_header() {
        assert!(parse_qoder_session_line("Found 2 session(s):").is_none());
    }

    #[test]
    fn parses_opencode_session_line() {
        let line = "ses_abc12345  Refactor workspace launcher  2026-05-14";
        let item = parse_opencode_session_line(line).expect("opencode line");
        assert_eq!(item.id, "ses_abc12345");
        assert_eq!(item.title, "Refactor workspace launcher");
        assert_eq!(item.updated, "2026-05-14");
    }

    #[test]
    fn cleans_windows_verbatim_prefix() {
        assert_eq!(clean_path_prefix(r"\\?\D:\openspace\demo"), "D:/openspace/demo");
        assert_eq!(clean_path_prefix(r"\\?\UNC\server\share"), "//server/share");
    }
}
