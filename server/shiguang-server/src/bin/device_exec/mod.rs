//! Remote shell / argv / Python command execution engine for `shiguang-device`.
use anyhow::{anyhow, bail, Result};
use base64::Engine as _;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const MAX_ARGV_ITEMS: usize = 64;
const MAX_ARGV_ITEM_CHARS: usize = 32_768;
const MAX_STDIN_BYTES: usize = 256 * 1024;
const MAX_STREAM_CAPTURE: usize = 128 * 1024;
const DEFAULT_TIMEOUT_SECS: u64 = 60;
const MAX_TIMEOUT_SECS: u64 = 600;

#[derive(Debug, Deserialize, Default)]
pub(crate) struct CommandSpec {
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub argv: Vec<String>,
    #[serde(default)]
    pub python_code: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub shell: Option<String>,
    #[serde(default)]
    pub workdir: Option<String>,
    #[serde(default)]
    pub stdin: Option<String>,
    #[serde(default)]
    pub environment: HashMap<String, String>,
    #[serde(default)]
    pub files: HashMap<String, Value>,
    #[serde(default)]
    pub script_args: Value,
    #[serde(default = "default_true")]
    pub powershell_strict: bool,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug)]
pub(crate) struct ExecOutcome {
    pub status: &'static str,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
    pub duration_ms: u64,
    pub error: Option<String>,
}

pub(crate) async fn run_command_job(
    api_base: String,
    job_id: String,
    secret: String,
    raw_spec: Value,
    cancel: CancellationToken,
) {
    let client = match reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(c) => c,
        Err(_) => return,
    };
    let handle = format!("{api_base}/commands/{job_id}");

    let outcome = match serde_json::from_value::<CommandSpec>(raw_spec) {
        Ok(spec) => {
            let live_client = client.clone();
            let live_url = format!("{handle}/output");
            let live_secret = secret.clone();
            let last_sent = Arc::new(Mutex::new(Instant::now() - Duration::from_secs(1)));
            let pending = Arc::new(Mutex::new(String::new()));
            let on_chunk = move |chunk: &str| {
                if chunk.is_empty() {
                    return;
                }
                let mut buf = pending.lock().unwrap();
                buf.push_str(chunk);
                let mut last = last_sent.lock().unwrap();
                if buf.len() < 4096 && last.elapsed() < Duration::from_millis(800) {
                    return;
                }
                *last = Instant::now();
                let payload = std::mem::take(&mut *buf);
                drop(last);
                drop(buf);
                let req = live_client
                    .post(&live_url)
                    .bearer_auth(&live_secret)
                    .timeout(Duration::from_secs(3))
                    .json(&json!({ "text": payload }));
                tokio::spawn(async move {
                    let _ = req.send().await;
                });
            };
            execute_spec(spec, cancel, on_chunk).await
        }
        Err(err) => ExecOutcome {
            status: "failed",
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            truncated: false,
            duration_ms: 0,
            error: Some(format!("命令参数解析失败: {err}")),
        },
    };

    let report = json!({
        "status": outcome.status,
        "exit_code": outcome.exit_code,
        "stdout": outcome.stdout,
        "stderr": outcome.stderr,
        "truncated": outcome.truncated,
        "duration_ms": outcome.duration_ms,
        "error": outcome.error,
    });

    for delay in [0, 1, 2, 4, 8] {
        if delay > 0 {
            tokio::time::sleep(Duration::from_secs(delay)).await;
        }
        if let Ok(resp) = client
            .post(format!("{handle}/report"))
            .bearer_auth(&secret)
            .timeout(Duration::from_secs(10))
            .json(&report)
            .send()
            .await
        {
            if !resp.status().is_server_error() {
                break;
            }
        }
    }
}

pub(crate) async fn execute_spec<F>(
    spec: CommandSpec,
    cancel: CancellationToken,
    on_chunk: F,
) -> ExecOutcome
where
    F: Fn(&str) + Send + Sync + 'static,
{
    let started = Instant::now();
    match execute_spec_inner(spec, cancel, Arc::new(on_chunk), started).await {
        Ok(outcome) => outcome,
        Err(err) => ExecOutcome {
            status: "failed",
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            truncated: false,
            duration_ms: started.elapsed().as_millis() as u64,
            error: Some(err.to_string()),
        },
    }
}

async fn execute_spec_inner(
    spec: CommandSpec,
    cancel: CancellationToken,
    on_chunk: Arc<dyn Fn(&str) + Send + Sync>,
    started: Instant,
) -> Result<ExecOutcome> {
    let timeout_secs = spec
        .timeout_secs
        .unwrap_or(DEFAULT_TIMEOUT_SECS)
        .clamp(1, MAX_TIMEOUT_SECS);
    let stdin_data = normalize_stdin(spec.stdin.as_deref())?;

    // Ephemeral directory for temporary scripts (python / large ps1) or default workdir when files are given.
    let _ephemeral_dir = tempfile::Builder::new().prefix("sg-dev-").tempdir()?;
    let temp_root = _ephemeral_dir.path().to_path_buf();

    let workdir = resolve_workdir(spec.workdir.as_deref(), !spec.files.is_empty(), &temp_root)?;
    materialize_files(&workdir, &spec.files)?;

    let mut transient_ps1: Option<PathBuf> = None;
    let mut cmd = if let Some(code) = spec
        .python_code
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if spec.args.len() > MAX_ARGV_ITEMS {
            bail!("Python 参数过多（最多 {MAX_ARGV_ITEMS} 项）");
        }
        let script_path = temp_root.join("script.py");
        std::fs::write(&script_path, code.as_bytes())?;
        let (py_prog, py_prefix) = resolve_python()?;
        let mut c = tokio::process::Command::new(&py_prog);
        for p in py_prefix {
            c.arg(p);
        }
        c.arg("-u");
        c.arg(&script_path);
        for a in &spec.args {
            c.arg(a);
        }
        c
    } else if !spec.argv.is_empty() {
        let (program, args) = validate_argv(&spec.argv)?;
        let resolved = resolve_program(&program);
        let mut c = tokio::process::Command::new(&resolved);
        c.args(&args);
        c
    } else if let Some(raw_cmd) = spec
        .command
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        build_shell_command(
            raw_cmd,
            spec.shell.as_deref(),
            spec.powershell_strict,
            &spec.script_args,
            &temp_root,
            &mut transient_ps1,
        )?
    } else {
        bail!("请提供 command、argv 或 python_code");
    };

    cmd.current_dir(&workdir)
        .envs(&spec.environment)
        .env("PYTHONUTF8", "1")
        .env("PYTHONIOENCODING", "utf-8")
        .stdin(if stdin_data.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    if let Some(ps1) = transient_ps1.as_ref() {
        cmd.env("DH_PS_WRAPPER_PATH", ps1);
    }

    let mut child = cmd.spawn().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            anyhow!("启动命令失败：找不到可执行程序（{err}）")
        } else {
            anyhow!("启动命令失败：{err}")
        }
    })?;

    let pid = child.id();

    if let Some(data) = stdin_data {
        if let Some(mut pipe) = child.stdin.take() {
            tokio::spawn(async move {
                let _ = pipe.write_all(data.as_bytes()).await;
                let _ = pipe.shutdown().await;
            });
        }
    }

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let cb_out = on_chunk.clone();
    let cb_err = on_chunk.clone();
    let out_task = tokio::spawn(async move { read_capped(stdout_pipe, cb_out).await });
    let err_task = tokio::spawn(async move { read_capped(stderr_pipe, cb_err).await });

    let sleep = tokio::time::sleep(Duration::from_secs(timeout_secs));
    tokio::pin!(sleep);

    let (status_tag, exit_code) = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            kill_process_tree(&mut child, pid).await;
            ("cancelled", None)
        }
        _ = &mut sleep => {
            kill_process_tree(&mut child, pid).await;
            ("timeout", None)
        }
        res = child.wait() => {
            match res {
                Ok(status) => {
                    let code = status.code();
                    (if code == Some(0) { "done" } else { "failed" }, code)
                }
                Err(_) => ("failed", None),
            }
        }
    };

    let (out_bytes, out_trunc) = tokio::time::timeout(Duration::from_secs(3), out_task)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    let (err_bytes, err_trunc) = tokio::time::timeout(Duration::from_secs(3), err_task)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();

    let stdout = decode_output(&out_bytes);
    let stderr = decode_output(&err_bytes);
    let error = match status_tag {
        "timeout" => Some(format!("命令执行超过 {timeout_secs} 秒已超时终止")),
        "cancelled" => Some("命令已被主端取消".into()),
        _ => None,
    };

    Ok(ExecOutcome {
        status: status_tag,
        exit_code,
        stdout,
        stderr,
        truncated: out_trunc || err_trunc,
        duration_ms: started.elapsed().as_millis() as u64,
        error,
    })
}

async fn read_capped<R: AsyncRead + Unpin>(
    pipe: Option<R>,
    on_chunk: Arc<dyn Fn(&str) + Send + Sync>,
) -> (Vec<u8>, bool) {
    let Some(mut reader) = pipe else {
        return (Vec::new(), false);
    };
    let mut captured = Vec::new();
    let mut truncated = false;
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let slice = &buf[..n];
                let preview = decode_output(slice);
                on_chunk(&preview);
                if captured.len() + n <= MAX_STREAM_CAPTURE {
                    captured.extend_from_slice(slice);
                } else {
                    truncated = true;
                    // Keep the most recent MAX_STREAM_CAPTURE bytes (tail).
                    if n >= MAX_STREAM_CAPTURE {
                        captured.clear();
                        captured.extend_from_slice(&slice[n - MAX_STREAM_CAPTURE..]);
                    } else {
                        let drop_len = captured.len() + n - MAX_STREAM_CAPTURE;
                        captured.drain(..drop_len);
                        captured.extend_from_slice(slice);
                    }
                }
            }
        }
    }
    (captured, truncated)
}

async fn kill_process_tree(child: &mut tokio::process::Child, pid: Option<u32>) {
    #[cfg(windows)]
    if let Some(pid) = pid {
        let _ = tokio::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
    #[cfg(not(windows))]
    let _ = pid;
    let _ = child.kill().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
}

fn resolve_workdir(
    requested: Option<&str>,
    has_files: bool,
    temp_root: &Path,
) -> Result<PathBuf> {
    if let Some(raw) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        let p = PathBuf::from(raw);
        if !p.is_absolute() {
            bail!("workdir 必须是目标设备上的绝对路径");
        }
        if !p.is_dir() {
            bail!("工作目录不存在：{raw}");
        }
        return Ok(p);
    }
    if has_files {
        return Ok(temp_root.to_path_buf());
    }
    if let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) {
        let desktop = PathBuf::from(&home).join("Desktop");
        if desktop.is_dir() {
            return Ok(desktop);
        }
        let home_path = PathBuf::from(home);
        if home_path.is_dir() {
            return Ok(home_path);
        }
    }
    Ok(std::env::current_dir().unwrap_or_else(|_| temp_root.to_path_buf()))
}

fn materialize_files(workdir: &Path, files: &HashMap<String, Value>) -> Result<()> {
    if files.len() > 16 {
        bail!("files 最多包含 16 个文件");
    }
    for (name, val) in files {
        if name.is_empty()
            || name.len() > 128
            || name == "."
            || name == ".."
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        {
            bail!("files 中的文件名不合法：{name}（仅允许字母、数字、.、-、_）");
        }
        let content = match val {
            Value::String(s) => s.clone(),
            other => serde_json::to_string_pretty(other)?,
        };
        if content.len() > 256 * 1024 {
            bail!("files 中的文件 {name} 超过 256 KiB 上限");
        }
        std::fs::write(workdir.join(name), content.as_bytes())?;
    }
    Ok(())
}

fn normalize_stdin(stdin: Option<&str>) -> Result<Option<String>> {
    let Some(raw) = stdin.filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if raw.len() > MAX_STDIN_BYTES {
        bail!("stdin 最长 {MAX_STDIN_BYTES} 字节");
    }
    Ok(Some(raw.to_string()))
}

fn validate_argv(argv: &[String]) -> Result<(String, Vec<String>)> {
    if argv.len() > MAX_ARGV_ITEMS {
        bail!("argv 最多 {MAX_ARGV_ITEMS} 项");
    }
    let program = argv[0].trim();
    if program.is_empty() {
        bail!("argv 第一项必须是可执行文件名或路径");
    }
    if program.chars().count() > MAX_ARGV_ITEM_CHARS {
        bail!("argv 单项过长");
    }
    if looks_like_unsplit_shell_line(program) {
        bail!("argv 第一项应是程序名，不要把整条命令放进一项");
    }
    let args = argv[1..].to_vec();
    for (i, arg) in args.iter().enumerate() {
        if arg.chars().count() > MAX_ARGV_ITEM_CHARS {
            bail!("argv[{}] 过长", i + 1);
        }
    }
    Ok((program.to_string(), args))
}

fn looks_like_unsplit_shell_line(program: &str) -> bool {
    let program = program.trim();
    if program.contains('|')
        || program.contains("&&")
        || program.contains("||")
        || program.contains(';')
    {
        return true;
    }
    let has_space = program.contains(' ');
    let looks_like_path = program.contains('\\')
        || program.contains('/')
        || program.ends_with(".exe")
        || program.ends_with(".cmd")
        || program.ends_with(".bat");
    has_space && !looks_like_path
}

fn resolve_python() -> Result<(String, Vec<&'static str>)> {
    #[cfg(windows)]
    {
        for name in ["python", "python3"] {
            let resolved = resolve_program(name);
            if resolved != name || search_path(&format!("{name}.exe")).is_some() {
                // Skip Windows Store alias stub if py.exe is available? Only if real file exists.
                if !resolved.to_ascii_lowercase().contains("\\windowsapps\\") {
                    return Ok((resolved, Vec::new()));
                }
            }
        }
        if let Some(py) = search_path("py.exe") {
            return Ok((py, vec!["-3"]));
        }
        for name in ["python", "python3"] {
            let resolved = resolve_program(name);
            if Path::new(&resolved).is_file() {
                return Ok((resolved, Vec::new()));
            }
        }
        bail!("目标设备未找到 Python（已查找 python / python3 / py）");
    }
    #[cfg(not(windows))]
    {
        for name in ["python3", "python"] {
            if let Some(found) = search_path(name) {
                return Ok((found, Vec::new()));
            }
        }
        bail!("目标设备未找到 Python（已查找 python3 / python）");
    }
}

fn resolve_program(program: &str) -> String {
    let path = Path::new(program);
    if path.is_absolute() || program.contains('/') || program.contains('\\') {
        return program.to_string();
    }
    if path.extension().is_some() {
        return search_path(program).unwrap_or_else(|| program.to_string());
    }
    #[cfg(not(windows))]
    if let Some(found) = search_path(program) {
        return found;
    }
    #[cfg(windows)]
    for ext in pathext() {
        if let Some(found) = search_path(&format!("{program}{ext}")) {
            return found;
        }
    }
    program.to_string()
}

#[cfg(windows)]
fn pathext() -> Vec<String> {
    std::env::var("PATHEXT")
        .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string())
        .split(';')
        .map(|ext| ext.trim().to_string())
        .filter(|ext| !ext.is_empty())
        .collect()
}

fn search_path(name: &str) -> Option<String> {
    let path_os = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_os) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

fn build_shell_command(
    command: &str,
    requested_shell: Option<&str>,
    strict: bool,
    script_args: &Value,
    temp_root: &Path,
    transient_ps1: &mut Option<PathBuf>,
) -> Result<tokio::process::Command> {
    #[cfg(not(windows))]
    {
        let _ = (requested_shell, strict, script_args, temp_root, transient_ps1);
        let mut c = tokio::process::Command::new("sh");
        c.args(["-c", command]);
        Ok(c)
    }
    #[cfg(windows)]
    {
        let (kind, body) = resolve_shell(command, requested_shell)?;
        match kind {
            ShellKind::Cmd => {
                let mut c = tokio::process::Command::new("cmd");
                c.args(["/d", "/s", "/c", &format!("chcp 65001 >nul & {body}")]);
                Ok(c)
            }
            ShellKind::PowerShell => {
                let wrapper = powershell_wrapper(&body, strict, script_args)?;
                let encoded = encode_powershell_command(&wrapper);
                let mut c = tokio::process::Command::new("powershell");
                if encoded.len() <= 24_000 {
                    c.args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &encoded]);
                } else {
                    let ps1 = temp_root.join("wrapper.ps1");
                    let mut bytes = vec![0xEF, 0xBB, 0xBF];
                    bytes.extend_from_slice(wrapper.as_bytes());
                    std::fs::write(&ps1, bytes)?;
                    let bootstrap = encode_powershell_command(powershell_file_bootstrap());
                    c.args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &bootstrap]);
                    *transient_ps1 = Some(ps1);
                }
                Ok(c)
            }
        }
    }
}

#[cfg(windows)]
#[derive(Clone, Copy)]
enum ShellKind {
    Cmd,
    PowerShell,
}

#[cfg(windows)]
fn resolve_shell(command: &str, requested: Option<&str>) -> Result<(ShellKind, String)> {
    let req = requested.unwrap_or("auto").trim().to_ascii_lowercase();
    match req.as_str() {
        "cmd" => Ok((ShellKind::Cmd, command.to_string())),
        "powershell" | "pwsh" => Ok((
            ShellKind::PowerShell,
            unwrap_powershell_command(command)
                .unwrap_or(command)
                .to_string(),
        )),
        "auto" | "" => {
            if let Some(script) = unwrap_powershell_command(command) {
                Ok((ShellKind::PowerShell, script.to_string()))
            } else if looks_like_powershell(command) {
                Ok((ShellKind::PowerShell, command.to_string()))
            } else {
                Ok((ShellKind::Cmd, command.to_string()))
            }
        }
        other => bail!("shell 必须是 auto / cmd / powershell，收到：{other}"),
    }
}

#[cfg(windows)]
fn looks_like_powershell(command: &str) -> bool {
    let lower = command.to_ascii_lowercase();
    let starts_with_var = command
        .trim_start()
        .strip_prefix('$')
        .and_then(|tail| tail.find('=').map(|pos| tail[..pos].trim()))
        .is_some_and(|name| {
            !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '?'))
        });
    starts_with_var
        || lower.contains("$_")
        || lower.contains("$psitem")
        || lower.contains("$env:")
        || lower.contains("@(")
        || lower.contains("[system.")
        || lower.contains("[console]::")
        || lower.contains("foreach (")
        || lower.contains("where-object")
        || lower.contains("foreach-object")
        || [
            "get-childitem",
            "get-item",
            "get-content",
            "set-content",
            "test-path",
            "measure-object",
            "select-object",
            "convertto-json",
            "convertfrom-json",
            "write-output",
            "get-process",
            "get-service",
        ]
        .iter()
        .any(|cmdlet| {
            lower
                .split(['|', ';', '\n', '\r'])
                .map(str::trim_start)
                .any(|seg| {
                    seg.strip_prefix(cmdlet)
                        .is_some_and(|tail| tail.is_empty() || tail.starts_with(char::is_whitespace))
                })
        })
}

#[cfg(windows)]
fn unwrap_powershell_command(command: &str) -> Option<&str> {
    let trimmed = command.trim();
    let lower = trimmed.to_ascii_lowercase();
    let rest = ["powershell.exe", "powershell", "pwsh.exe", "pwsh"]
        .into_iter()
        .find_map(|prefix| {
            lower.strip_prefix(prefix).and_then(|_| {
                trimmed
                    .get(prefix.len()..)
                    .filter(|tail| tail.starts_with(char::is_whitespace))
            })
        })?
        .trim_start();
    let lower_rest = rest.to_ascii_lowercase();
    let marker = "-command";
    let start = lower_rest.find(marker)?;
    if start > 0
        && !lower_rest[..start]
            .chars()
            .last()
            .is_some_and(char::is_whitespace)
    {
        return None;
    }
    let after = start + marker.len();
    if lower_rest
        .get(after..)
        .and_then(|s| s.chars().next())
        .is_some_and(|c| !c.is_whitespace())
    {
        return None;
    }
    let script = rest.get(after..)?.trim();
    if script.len() >= 2 {
        let first = script.as_bytes()[0];
        let last = script.as_bytes()[script.len() - 1];
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            return script.get(1..script.len() - 1);
        }
    }
    (!script.is_empty()).then_some(script)
}

#[cfg(windows)]
fn powershell_wrapper(script: &str, strict: bool, script_args: &Value) -> Result<String> {
    let source = base64::engine::general_purpose::STANDARD.encode(script.as_bytes());
    let structured =
        base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(script_args)?);
    Ok(format!(
        r#"$ProgressPreference = 'SilentlyContinue'
$utf8 = [System.Text.UTF8Encoding]::new($false)
[Console]::OutputEncoding = $utf8
$OutputEncoding = $utf8
$ErrorActionPreference = 'Stop'
{strict_mode}
$source = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{source}'))
$argsJson = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{structured}'))
$DHArgs = ConvertFrom-Json -InputObject $argsJson
$tokens = $null
$parseErrors = $null
[void][System.Management.Automation.Language.Parser]::ParseInput($source, [ref]$tokens, [ref]$parseErrors)
if ($parseErrors.Count -gt 0) {{
  foreach ($parseError in $parseErrors) {{
    [Console]::Error.WriteLine(('__DH_PS_PARSE_ERROR__ line={{0}} column={{1}}: {{2}}' -f $parseError.Extent.StartLineNumber, $parseError.Extent.StartColumnNumber, $parseError.Message))
  }}
  exit 2
}}
try {{
  $block = [ScriptBlock]::Create($source)
  $global:LASTEXITCODE = 0
  & $block
  $scriptSucceeded = $?
  $nativeExit = $global:LASTEXITCODE
  if ($nativeExit -ne 0) {{ exit [int]$nativeExit }}
  if (-not $scriptSucceeded) {{ exit 1 }}
}} catch {{
  [Console]::Error.WriteLine(('__DH_PS_RUNTIME_ERROR__ {{0}}' -f $_.Exception.Message))
  if ($_.InvocationInfo -and $_.InvocationInfo.PositionMessage) {{ [Console]::Error.WriteLine($_.InvocationInfo.PositionMessage) }}
  exit 1
}}"#,
        strict_mode = if strict {
            "Set-StrictMode -Version 2.0"
        } else {
            "# StrictMode disabled"
        },
    ))
}

#[cfg(windows)]
fn encode_powershell_command(wrapper: &str) -> String {
    let utf16: Vec<u8> = wrapper
        .encode_utf16()
        .flat_map(|unit| unit.to_le_bytes())
        .collect();
    base64::engine::general_purpose::STANDARD.encode(utf16)
}

#[cfg(windows)]
fn powershell_file_bootstrap() -> &'static str {
    r#"$ErrorActionPreference = 'Stop'
try {
  $wrapper = [IO.File]::ReadAllText($env:DH_PS_WRAPPER_PATH, [Text.Encoding]::UTF8)
  & ([ScriptBlock]::Create($wrapper))
} catch {
  [Console]::Error.WriteLine(('__DH_PS_BOOTSTRAP_ERROR__ {0}' -f $_.Exception.Message))
  exit 1
}"#
}

/// Decode bytes as UTF-8 (stripping BOM), falling back to Windows system ANSI codepage (e.g. GBK/CP936) on Windows.
pub(crate) fn decode_output(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    let slice = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    if let Ok(text) = std::str::from_utf8(slice) {
        return text.to_string();
    }
    #[cfg(windows)]
    {
        // Only fall back to ACP if not simply a mid-character UTF-8 cut.
        let mid_cut = (1..=3usize)
            .any(|n| slice.len() > n + 8 && std::str::from_utf8(&slice[n..]).is_ok());
        if !mid_cut {
            if let Some(decoded) = decode_windows_acp(slice) {
                return decoded;
            }
        }
    }
    String::from_utf8_lossy(slice).into_owned()
}

#[cfg(windows)]
fn decode_windows_acp(bytes: &[u8]) -> Option<String> {
    const CP_ACP: u32 = 0;
    extern "system" {
        fn MultiByteToWideChar(
            code_page: u32,
            flags: u32,
            multi_byte_str: *const u8,
            cb_multi_byte: i32,
            wide_char_str: *mut u16,
            cch_wide_char: i32,
        ) -> i32;
    }
    let len = i32::try_from(bytes.len()).ok()?;
    if len == 0 {
        return Some(String::new());
    }
    let needed = unsafe {
        MultiByteToWideChar(CP_ACP, 0, bytes.as_ptr(), len, std::ptr::null_mut(), 0)
    };
    if needed <= 0 {
        return None;
    }
    let mut wide = vec![0u16; needed as usize];
    let written = unsafe {
        MultiByteToWideChar(
            CP_ACP,
            0,
            bytes.as_ptr(),
            len,
            wide.as_mut_ptr(),
            needed,
        )
    };
    if written <= 0 {
        return None;
    }
    wide.truncate(written as usize);
    Some(String::from_utf16_lossy(&wide))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn executes_shell_argv_and_python_with_stdin_and_files() {
        // 1. Shell command
        let shell_res = execute_spec(
            CommandSpec {
                command: Some("echo hello-relay".into()),
                ..Default::default()
            },
            CancellationToken::new(),
            |_| {},
        )
        .await;
        assert_eq!(shell_res.status, "done");
        assert_eq!(shell_res.exit_code, Some(0));
        assert!(shell_res.stdout.contains("hello-relay"), "stdout={}", shell_res.stdout);

        // 2. Python script with args, stdin, and files
        let py_res = execute_spec(
            CommandSpec {
                python_code: Some(
                    "import sys, json; data = json.load(open('cfg.json', encoding='utf-8')); print(data['k'], sys.argv[1], sys.stdin.read().strip())"
                        .into(),
                ),
                args: vec!["ARG42".into()],
                stdin: Some("FROM_STDIN".into()),
                files: HashMap::from([("cfg.json".into(), json!({"k": "你好世界"}))]),
                ..Default::default()
            },
            CancellationToken::new(),
            |_| {},
        )
        .await;
        assert_eq!(py_res.status, "done", "err={:?} stderr={}", py_res.error, py_res.stderr);
        assert!(py_res.stdout.contains("你好世界 ARG42 FROM_STDIN"), "stdout={}", py_res.stdout);

        // 3. Timeout kills process
        let timeout_res = execute_spec(
            CommandSpec {
                python_code: Some("import time; time.sleep(10)".into()),
                timeout_secs: Some(1),
                ..Default::default()
            },
            CancellationToken::new(),
            |_| {},
        )
        .await;
        assert_eq!(timeout_res.status, "timeout");
    }

    #[tokio::test]
    async fn cancellation_stops_running_process() {
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(250)).await;
            c2.cancel();
        });
        let res = execute_spec(
            CommandSpec {
                python_code: Some("import time; time.sleep(10)".into()),
                timeout_secs: Some(30),
                ..Default::default()
            },
            cancel,
            |_| {},
        )
        .await;
        assert_eq!(res.status, "cancelled");
        assert!(res.duration_ms < 5000);
    }
}
