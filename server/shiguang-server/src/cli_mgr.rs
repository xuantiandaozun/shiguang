use crate::config::set_owner_only_perm;
use crate::store::{now_iso, Store};
use anyhow::{anyhow, Result};
use shiguang_protocol::*;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use tokio::process::Command;

pub struct CliManager {
    tools_dir: PathBuf,
    bin_dir: PathBuf,
    home_dir: PathBuf,
    npm_dir: PathBuf,
    uv_dir: PathBuf,
}

impl CliManager {
    pub fn new(data_dir: &Path) -> Self {
        let tools_dir = data_dir.join("tools");
        let bin_dir = tools_dir.join("bin");
        let home_dir = tools_dir.join("home");
        let npm_dir = tools_dir.join("npm");
        let uv_dir = tools_dir.join("uv");
        let _ = std::fs::create_dir_all(&bin_dir);
        let _ = std::fs::create_dir_all(&home_dir);
        let _ = std::fs::create_dir_all(&npm_dir);
        let _ = std::fs::create_dir_all(&uv_dir);
        Self {
            tools_dir,
            bin_dir,
            home_dir,
            npm_dir,
            uv_dir,
        }
    }

    pub fn build_path_env(&self) -> String {
        let existing = std::env::var("PATH").unwrap_or_default();
        let npm_bin = self.npm_dir.join("bin");
        let uv_bin = self.uv_dir.join("bin");
        let sep = if cfg!(windows) { ";" } else { ":" };
        format!(
            "{}{sep}{}{sep}{}{sep}{existing}",
            self.bin_dir.display(),
            npm_bin.display(),
            uv_bin.display()
        )
    }

    /// 将所有已同步的 CLI 配置文件落盘到隔离的 `tools/home`（权限 0600），并返回汇总的环境变量表。
    pub fn materialize_secrets(&self, store: &Store) -> Result<BTreeMap<String, String>> {
        let mut merged_env = BTreeMap::new();
        let specs = self.load_specs(store);
        let spec_map: BTreeMap<String, CliToolSpec> =
            specs.into_iter().map(|s| (s.id.clone(), s)).collect();

        for (tool_id, val, _ts) in store.list_namespace_active(SyncNamespace::CliSecrets)? {
            let Ok(secret) = serde_json::from_value::<CliToolSecrets>(val) else {
                continue;
            };
            for (k, v) in secret.env_values {
                if !k.trim().is_empty() && !v.is_empty() {
                    merged_env.insert(k, v);
                }
            }
            if let Some(spec) = spec_map.get(&tool_id) {
                for mapping in &spec.config_files {
                    if let Some(content) = secret.config_files.get(&mapping.key) {
                        if let Some(dest) = self.resolve_isolated_path(&mapping.linux_path) {
                            if let Some(parent) = dest.parent() {
                                let _ = std::fs::create_dir_all(parent);
                            }
                            let _ = std::fs::write(&dest, content);
                            set_owner_only_perm(&dest);
                        }
                    }
                }
            }
        }
        Ok(merged_env)
    }

    fn resolve_isolated_path(&self, raw_linux_path: &str) -> Option<PathBuf> {
        let trimmed = raw_linux_path.trim();
        if trimmed.contains("..") {
            return None;
        }
        if let Some(rel) = trimmed.strip_prefix("~/") {
            return Some(self.home_dir.join(rel));
        }
        if let Some(rel) = trimmed.strip_prefix("$HOME/") {
            return Some(self.home_dir.join(rel));
        }
        None
    }

    pub fn load_specs(&self, store: &Store) -> Vec<CliToolSpec> {
        let mut map: BTreeMap<String, CliToolSpec> = builtin_cli_recipes()
            .into_iter()
            .map(|r| (r.id.clone(), r))
            .collect();
        if let Ok(rows) = store.list_namespace_active(SyncNamespace::CliTools) {
            for (_id, val, _ts) in rows {
                if let Ok(spec) = serde_json::from_value::<CliToolSpec>(val) {
                    map.insert(spec.id.clone(), spec);
                }
            }
        }
        map.into_values().collect()
    }

    pub async fn probe_tool(&self, store: &Store, spec: &CliToolSpec) -> CliRuntimeStatus {
        let envs = self.materialize_secrets(store).unwrap_or_default();
        let verify = if spec.verify_cmd.trim().is_empty() {
            format!("{} --version", spec.binary)
        } else {
            spec.verify_cmd.clone()
        };
        let (ok, stdout, stderr) = self.run_shell(&verify, &envs).await;
        let version = stdout
            .lines()
            .chain(stderr.lines())
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim()
            .chars()
            .take(120)
            .collect::<String>();

        let mut auth_ok = false;
        let mut message = if ok {
            "已安装".to_string()
        } else {
            format!("未安装或不可执行: {}", stderr.trim().chars().take(120).collect::<String>())
        };

        if ok {
            let has_secret_env = spec.env_keys.iter().any(|k| envs.contains_key(k));
            let has_config_file = spec.config_files.iter().any(|m| {
                self.resolve_isolated_path(&m.linux_path)
                    .map(|p| p.exists())
                    .unwrap_or(false)
            });
            if !spec.auth_check_cmd.trim().is_empty() && spec.auth_check_cmd != verify {
                let (aok, aout, aerr) = self.run_shell(&spec.auth_check_cmd, &envs).await;
                auth_ok = aok && (has_secret_env || has_config_file || spec.auth_mode == CliAuthMode::None);
                if aok && auth_ok {
                    message = "已安装且鉴权就绪".into();
                } else if aok && !has_secret_env && !has_config_file {
                    // 某些 CLI configure list 没凭据也返回 0
                    auth_ok = !aout.trim().is_empty() && !aout.contains("default | invalid");
                    message = if auth_ok {
                        "已安装且鉴权就绪".into()
                    } else {
                        "已安装，尚未同步凭据".into()
                    };
                } else {
                    message = format!(
                        "已安装，鉴权未通过: {}",
                        aerr.trim().chars().take(120).collect::<String>()
                    );
                }
            } else {
                auth_ok = spec.auth_mode == CliAuthMode::None || has_secret_env || has_config_file;
                message = if auth_ok {
                    "已安装且凭据就绪".into()
                } else {
                    "已安装，等待同步环境变量或配置文件".into()
                };
            }
        }

        let status = CliRuntimeStatus {
            tool_id: spec.id.clone(),
            host_kind: "server".into(),
            installed: ok,
            version,
            auth_ok,
            message,
            checked_at: now_iso(),
        };
        let _ = store.save_cli_status(&status);
        status
    }

    pub async fn install_tool(&self, store: &Store, tool_id: &str) -> Result<CliInstallResult> {
        let specs = self.load_specs(store);
        let spec = specs
            .into_iter()
            .find(|s| s.id == tool_id)
            .ok_or_else(|| anyhow!("未找到 CLI 配方: {tool_id}"))?;
        let envs = self.materialize_secrets(store).unwrap_or_default();
        let script = self.build_install_command(&spec)?;
        let (ok, stdout, stderr) = self.run_shell(&script, &envs).await;
        let status = self.probe_tool(store, &spec).await;
        Ok(CliInstallResult {
            tool_id: spec.id,
            success: ok && status.installed,
            stdout: stdout.chars().take(4000).collect(),
            stderr: stderr.chars().take(4000).collect(),
            status,
        })
    }

    fn build_install_command(&self, spec: &CliToolSpec) -> Result<String> {
        if cfg!(windows) {
            if !spec.custom_win_cmd.trim().is_empty() {
                return Ok(spec.custom_win_cmd.clone());
            }
            match spec.install_strategy {
                CliInstallStrategy::Npm => {
                    return Ok(format!(
                        "npm install -g --prefix \"{}\" {}",
                        self.npm_dir.display(),
                        spec.package_name
                    ));
                }
                _ => anyhow::bail!("Windows 测试模式下请配置 custom_win_cmd 或使用 Linux 服务端安装"),
            }
        }

        let bin = self.bin_dir.display();
        let npm = self.npm_dir.display();
        let uv = self.uv_dir.display();

        match spec.install_strategy {
            CliInstallStrategy::BuiltinRecipe => match spec.recipe.as_str() {
                "aliyun-cli" => Ok(format!(
                    r#"set -e
ARCH=$(uname -m)
case "$ARCH" in x86_64|amd64) A=amd64 ;; aarch64|arm64) A=arm64 ;; *) echo "Unsupported arch: $ARCH" >&2; exit 1 ;; esac
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
curl -fsSL "https://aliyuncli.alicdn.com/aliyun-cli-linux-latest-$A.tgz" -o "$TMP/aliyun.tgz"
tar -xzf "$TMP/aliyun.tgz" -C "$TMP"
install -m 755 "$TMP/aliyun" "{bin}/aliyun"
"{bin}/aliyun" version"#
                )),
                "volcengine-cli" => Ok(format!(
                    r#"set -e
ARCH=$(uname -m)
case "$ARCH" in x86_64|amd64) A=amd64 ;; aarch64|arm64) A=arm64 ;; *) echo "Unsupported arch: $ARCH" >&2; exit 1 ;; esac
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
URL=$(curl -fsSL https://api.github.com/repos/volcengine/volcengine-cli/releases/latest | grep -oE "https://[^\"]+linux[_-]$A[^\"]*\.(tar\.gz|tgz)" | head -n 1)
test -n "$URL" || (echo "未找到匹配的火山 CLI 安装包" >&2; exit 1)
curl -fsSL "$URL" -o "$TMP/ve.tgz"
tar -xzf "$TMP/ve.tgz" -C "$TMP"
BIN=$(find "$TMP" -type f -name "ve" | head -n 1)
install -m 755 "$BIN" "{bin}/ve"
"{bin}/ve" version"#
                )),
                _ if !spec.custom_linux_cmd.trim().is_empty() => Ok(spec.custom_linux_cmd.clone()),
                other => anyhow::bail!("未知内置配方: {other}"),
            },
            CliInstallStrategy::GithubRelease => {
                if spec.github_repo.trim().is_empty() {
                    anyhow::bail!("github_repo 不能为空");
                }
                Ok(format!(
                    r#"set -e
ARCH=$(uname -m)
case "$ARCH" in x86_64|amd64) A="amd64|x86_64" ;; aarch64|arm64) A="arm64|aarch64" ;; *) echo "Unsupported arch: $ARCH" >&2; exit 1 ;; esac
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
URL=$(curl -fsSL "https://api.github.com/repos/{repo}/releases/latest" | grep -oE "https://[^\"]+linux[^\"]*($A)[^\"]*\.(tar\.gz|tgz)" | head -n 1)
test -n "$URL" || (echo "未找到匹配的 GitHub Release 资源" >&2; exit 1)
curl -fsSL "$URL" -o "$TMP/pkg.tgz"
tar -xzf "$TMP/pkg.tgz" -C "$TMP"
BIN=$(find "$TMP" -type f -name "{binary}" | head -n 1)
test -n "$BIN" || (echo "压缩包内未找到可执行文件 {binary}" >&2; exit 1)
install -m 755 "$BIN" "{bin}/{binary}""#,
                    repo = spec.github_repo,
                    binary = spec.binary
                ))
            }
            CliInstallStrategy::Npm => {
                if spec.package_name.trim().is_empty() {
                    anyhow::bail!("npm package_name 不能为空");
                }
                Ok(format!(
                    r#"set -e
command -v npm >/dev/null 2>&1 || (echo "服务端未安装 Node.js/npm，请先安装 nodejs" >&2; exit 1)
npm install -g --prefix "{npm}" "{pkg}""#,
                    pkg = spec.package_name
                ))
            }
            CliInstallStrategy::UvTool => {
                if spec.package_name.trim().is_empty() {
                    anyhow::bail!("Python package_name 不能为空");
                }
                Ok(format!(
                    r#"set -e
if command -v uv >/dev/null 2>&1; then
  UV_TOOL_DIR="{uv}/tools" UV_TOOL_BIN_DIR="{uv}/bin" uv tool install --force "{pkg}"
elif command -v pipx >/dev/null 2>&1; then
  PIPX_HOME="{uv}/pipx" PIPX_BIN_DIR="{uv}/bin" pipx install --force "{pkg}"
else
  python3 -m venv "{uv}/venv-{id}"
  "{uv}/venv-{id}/bin/pip" install --upgrade "{pkg}"
  ln -sf "{uv}/venv-{id}/bin/{binary}" "{bin}/{binary}"
fi"#,
                    pkg = spec.package_name,
                    id = spec.id,
                    binary = spec.binary
                ))
            }
            CliInstallStrategy::CustomScript => {
                if spec.custom_linux_cmd.trim().is_empty() {
                    anyhow::bail!("custom_linux_cmd 不能为空");
                }
                Ok(spec.custom_linux_cmd.clone())
            }
        }
    }

    /// Keep stdin open: an unbounded lark-cli consumer stops on EOF.
    pub(crate) fn feishu_events(&self, store: &Store) -> Result<tokio::process::Child> {
        use std::process::Stdio;
        let mut command = Command::new(if cfg!(windows) { "lark-cli.cmd" } else { "lark-cli" });
        command.args(["event", "consume", "im.message.receive_v1", "--as", "bot", "--quiet"])
            .envs(self.materialize_secrets(store)?)
            .env_remove("SHIGUANG_OSS_ACCESS_KEY_ID")
            .env_remove("SHIGUANG_OSS_ACCESS_KEY_SECRET")
            .env("PATH", self.build_path_env())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        if !cfg!(windows) {
            command.env("HOME", &self.home_dir);
        }
        Ok(command.spawn()?)
    }

    pub fn build_shell_command(
        &self,
        cmd: &str,
        extra_env: &BTreeMap<String, String>,
    ) -> Command {
        let mut command = if cfg!(windows) {
            let mut c = Command::new("powershell");
            c.args(["-NoProfile", "-Command", cmd]);
            c
        } else {
            let mut c = Command::new("bash");
            c.args(["-lc", cmd]);
            c
        };
        command
            .env("PATH", self.build_path_env())
            .env("SHIGUANG_TOOLS_HOME", &self.home_dir)
            .env("SHIGUANG_TOOLS_DIR", &self.tools_dir);
        if !cfg!(windows) {
            command.env("HOME", &self.home_dir);
        }
        for (k, v) in extra_env {
            command.env(k, v);
        }
        command
            .env_remove("SHIGUANG_OSS_ACCESS_KEY_ID")
            .env_remove("SHIGUANG_OSS_ACCESS_KEY_SECRET");
        command
    }

    pub async fn run_shell(
        &self,
        cmd: &str,
        extra_env: &BTreeMap<String, String>,
    ) -> (bool, String, String) {
        let mut command = self.build_shell_command(cmd, extra_env);
        let res = tokio::time::timeout(std::time::Duration::from_secs(120), command.output()).await;
        match res {
            Ok(Ok(out)) => (
                out.status.success(),
                String::from_utf8_lossy(&out.stdout).to_string(),
                String::from_utf8_lossy(&out.stderr).to_string(),
            ),
            Ok(Err(e)) => (false, String::new(), format!("命令启动失败: {e}")),
            Err(_) => (false, String::new(), "命令执行超时 (120s)".into()),
        }
    }
}
