//! 借助拾光现有 ServerHub（SSH/SFTP）将 `shiguang-server` 一键自部署到个人 Linux 服务器并自动切换至服务端模式。
//! 整个远程部署流程复用同一条 SSH 会话（带 KEX 重试与 64KB 分块 SFTP），避免短时间多次握手触发 sshd 限流或 KEX(-8) 报错。

use crate::cloud::connect_and_switch_mode;
use crate::servers::ServerHub;
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Manager};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeployProbeResult {
    pub server_id: String,
    pub server_name: String,
    pub host: String,
    pub os: String,
    pub arch: String,
    pub mem_total_mb: u64,
    pub has_systemd: bool,
    pub has_cargo: bool,
    pub suggested_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeployServerRequest {
    pub server_id: String,
    #[serde(default = "default_port")]
    pub port: u16,
    /// 可选：公网访问地址（如 https://sg.example.com）；留空则自动用 http://<host>:<port>
    #[serde(default)]
    pub public_url: String,
    /// 可选：本机预编译的 Linux shiguang-server 二进制路径（若提供则通过 SFTP 直传）
    #[serde(default)]
    pub local_binary_path: String,
    /// 可选：远程下载地址（如 GitHub Release URL）；与 local_binary_path 二选一
    #[serde(default)]
    pub download_url: String,
    /// 部署成功后是否自动推送本机配置并切换到服务端模式
    #[serde(default = "default_true")]
    pub auto_switch_mode: bool,
}

fn default_port() -> u16 {
    18790
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeployServerResult {
    pub server_url: String,
    pub bootstrap_token: String,
    pub switched_to_server_mode: bool,
    pub steps_log: Vec<String>,
}

const PROBE_CMD: &str = r#"echo "OS=$(uname -s)"; echo "ARCH=$(uname -m)"; echo "MEM=$(awk '/MemTotal/ {printf "%d", $2/1024}' /proc/meminfo 2>/dev/null || echo 0)"; command -v systemctl >/dev/null 2>&1 && echo "SYSTEMD=1" || echo "SYSTEMD=0"; command -v cargo >/dev/null 2>&1 && echo "CARGO=1" || echo "CARGO=0""#;

fn parse_probe(srv: &crate::servers::Server, stdout: &str) -> DeployProbeResult {
    let mut os = "Linux".to_string();
    let mut arch = "x86_64".to_string();
    let mut mem_total_mb = 0u64;
    let mut has_systemd = false;
    let mut has_cargo = false;
    for line in stdout.lines() {
        if let Some(v) = line.strip_prefix("OS=") { os = v.trim().into(); }
        if let Some(v) = line.strip_prefix("ARCH=") { arch = v.trim().into(); }
        if let Some(v) = line.strip_prefix("MEM=") { mem_total_mb = v.trim().parse().unwrap_or(0); }
        if let Some(v) = line.strip_prefix("SYSTEMD=") { has_systemd = v.trim() == "1"; }
        if let Some(v) = line.strip_prefix("CARGO=") { has_cargo = v.trim() == "1"; }
    }
    DeployProbeResult {
        server_id: srv.id.clone(),
        server_name: srv.name.clone(),
        suggested_url: format!("http://{}:18790", srv.host),
        host: srv.host.clone(),
        os,
        arch,
        mem_total_mb,
        has_systemd,
        has_cargo,
    }
}

pub async fn probe_deploy_target(app: &AppHandle, server_id: &str) -> Result<DeployProbeResult> {
    let app_clone = app.clone();
    let sid = server_id.to_string();
    tokio::task::spawn_blocking(move || {
        let state = app_clone.state::<crate::AppState>();
        let srv = state.servers.get_server_info(&sid)?;
        let (code, stdout, stderr) = state.servers.exec_blocking(&sid, PROBE_CMD)?;
        if code != 0 {
            anyhow::bail!("探测目标服务器失败 (exit {code}): {stderr}");
        }
        Ok(parse_probe(&srv, &stdout))
    })
    .await?
}

fn ssh_must_ok(session: &ssh2::Session, cmd: &str) -> Result<String> {
    let (code, stdout, stderr) = ServerHub::session_exec(session, cmd)?;
    if code != 0 {
        anyhow::bail!(
            "SSH 命令失败 (exit {code}): {}",
            if stderr.trim().is_empty() {
                stdout.trim().to_string()
            } else {
                stderr.trim().to_string()
            }
        );
    }
    Ok(stdout.trim().to_string())
}

pub async fn deploy_server_to_host(
    app: &AppHandle,
    req: DeployServerRequest,
) -> Result<DeployServerResult> {
    let local_bytes = if !req.local_binary_path.trim().is_empty() {
        Some(
            tokio::fs::read(req.local_binary_path.trim())
                .await
                .map_err(|e| anyhow!("读取本机 Linux 服务端二进制失败: {e}"))?,
        )
    } else {
        None
    };

    let master_key = random_hex_64();
    let bootstrap_token = format!("sg_{}", &random_hex_64()[..40]);
    let port = req.port;
    let app_c = app.clone();
    let req_c = req.clone();
    let mk_c = master_key.clone();
    let bt_c = bootstrap_token.clone();

    // 复用单条 SSH 会话完成全部远程步骤，彻底避免短时间多次握手触发 Session(-8) KEX 错误
    let (server_url, effective_token, mut logs) = tokio::task::spawn_blocking(move || -> Result<(String, String, Vec<String>)> {
        let state = app_c.state::<crate::AppState>();
        let srv = state.servers.get_server_info(&req_c.server_id)?;
        state.servers.with_deploy_session(&req_c.server_id, |session| {
            let mut logs = Vec::new();
            let probe_out = ssh_must_ok(session, PROBE_CMD)?;
            let probe = parse_probe(&srv, &probe_out);
            if probe.os.to_lowercase() != "linux" {
                anyhow::bail!("自部署目标必须是 Linux 服务器，当前检测到: {}", probe.os);
            }
            logs.push(format!(
                "探测通过（单会话复用）：{} ({} / {} / {} MB 内存 / systemd={})",
                probe.host, probe.os, probe.arch, probe.mem_total_mb, probe.has_systemd
            ));

            let server_url = if req_c.public_url.trim().is_empty() {
                format!("http://{}:{}", probe.host, port)
            } else {
                req_c.public_url.trim().trim_end_matches('/').to_string()
            };

            // 1. 初始化目录
            ssh_must_ok(
                session,
                "mkdir -p /opt/shiguang/bin /opt/shiguang/data /etc/shiguang && chmod 700 /etc/shiguang /opt/shiguang/data",
            )?;
            logs.push("已初始化远程目录 /opt/shiguang 与 /etc/shiguang".into());

            // 2. 分发二进制
            if let Some(bytes) = local_bytes {
                ServerHub::session_upload_bytes(
                    session,
                    "/opt/shiguang/bin/shiguang-server.new",
                    &bytes,
                )?;
                ssh_must_ok(
                    session,
                    "mv /opt/shiguang/bin/shiguang-server.new /opt/shiguang/bin/shiguang-server && chmod +x /opt/shiguang/bin/shiguang-server",
                )?;
                logs.push(format!(
                    "已通过 SFTP 分块上传 /opt/shiguang/bin/shiguang-server ({:.2} MB)",
                    bytes.len() as f64 / (1024.0 * 1024.0)
                ));
            } else if !req_c.download_url.trim().is_empty() {
                let dl_cmd = format!(
                    "curl -fsSL '{}' -o /opt/shiguang/bin/shiguang-server.new && mv /opt/shiguang/bin/shiguang-server.new /opt/shiguang/bin/shiguang-server && chmod +x /opt/shiguang/bin/shiguang-server",
                    req_c.download_url.trim().replace('\'', "'\"'\"'")
                );
                ssh_must_ok(session, &dl_cmd)?;
                logs.push(format!("已从 {} 下载服务端二进制", req_c.download_url.trim()));
            } else {
                // 兼容复用已有二进制（/opt/shiguang/bin/shiguang-server 或 /opt/shiguang/shiguang-server）
                let existing = ssh_must_ok(
                    session,
                    "if [ -x /opt/shiguang/bin/shiguang-server ]; then echo BIN; elif [ -x /opt/shiguang/shiguang-server ]; then cp /opt/shiguang/shiguang-server /opt/shiguang/bin/shiguang-server && chmod +x /opt/shiguang/bin/shiguang-server && echo ROOT; else echo NONE; fi",
                )?;
                if existing == "NONE" {
                    anyhow::bail!("请提供本机 Linux 二进制路径 (local_binary_path) 或远程下载地址 (download_url)");
                }
                logs.push("已复用服务器上现有的 shiguang-server 二进制".into());
            }

            // 3. 写入环境变量（保留已有主密钥与 Token，兼容 data/.bootstrap.token）
            let env_cmd = format!(
                r#"if [ ! -f /etc/shiguang/server.env ]; then
EXISTING_MK=""
EXISTING_BT=""
[ -f /opt/shiguang/data/.master.key ] && EXISTING_MK=$(tr -d '\r\n' < /opt/shiguang/data/.master.key)
[ -f /opt/shiguang/data/.bootstrap.token ] && EXISTING_BT=$(tr -d '\r\n' < /opt/shiguang/data/.bootstrap.token)
MK="${{EXISTING_MK:-{mk_c}}}"
BT="${{EXISTING_BT:-{bt_c}}}"
cat > /etc/shiguang/server.env <<EOF
TZ=Asia/Shanghai
SHIGUANG_BIND=0.0.0.0:{port}
SHIGUANG_DATA_DIR=/opt/shiguang/data
SHIGUANG_MASTER_KEY=$MK
SHIGUANG_BOOTSTRAP_TOKEN=$BT
SHIGUANG_WORKERS=2
SHIGUANG_MAX_CONCURRENT_TASKS=3
EOF
chmod 600 /etc/shiguang/server.env
echo "$BT"
else
grep -E '^SHIGUANG_BOOTSTRAP_TOKEN=' /etc/shiguang/server.env | cut -d= -f2-
fi"#
            );
            let env_out = ssh_must_ok(session, &env_cmd)?;
            let effective_token = env_out
                .lines()
                .last()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&bt_c)
                .to_string();
            logs.push("已写入 /etc/shiguang/server.env (0600)".into());

            // 4. 配置低内存 systemd 服务并启动
            if probe.has_systemd {
                let unit_cmd = r#"cat > /etc/systemd/system/shiguang-server.service <<'EOF'
[Unit]
Description=ShiGuang Personal AI Server
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
EnvironmentFile=/etc/shiguang/server.env
ExecStart=/opt/shiguang/bin/shiguang-server
WorkingDirectory=/opt/shiguang/data
Restart=always
RestartSec=3
MemoryHigh=128M
MemoryMax=256M
NoNewPrivileges=true

[Install]
WantedBy=multi-user.target
EOF
systemctl daemon-reload && systemctl enable shiguang-server && systemctl restart shiguang-server"#;
                ssh_must_ok(session, unit_cmd)?;
                logs.push("已安装并启动 systemd 服务 shiguang-server（MemoryHigh=128M / MemoryMax=256M）".into());
            } else {
                let bg_cmd = r#"pkill -f 'shiguang-server' || true
set -a && . /etc/shiguang/server.env && set +a
nohup /opt/shiguang/bin/shiguang-server >/opt/shiguang/data/server.log 2>&1 &"#;
                ssh_must_ok(session, bg_cmd)?;
                logs.push("目标主机无 systemd，已通过 nohup 后台启动 shiguang-server".into());
            }

            // 5. 在远程本机验收健康接口
            let health_cmd = format!(
                "for i in 1 2 3 4 5; do curl -fsS http://127.0.0.1:{port}/api/v1/health && exit 0; sleep 1; done; exit 1"
            );
            let health_out = ssh_must_ok(session, &health_cmd)?;
            logs.push(format!("远程健康检查通过：{health_out}"));

            Ok((server_url, effective_token, logs))
        })
    })
    .await??;

    // 6. 自动注册设备、推送初始数据并切至服务端模式
    let mut switched = false;
    if req.auto_switch_mode {
        match connect_and_switch_mode(app, &server_url, &effective_token, None, "push_local").await {
            Ok(_) => {
                switched = true;
                logs.push(format!(
                    "已自动注册本机、完成首次配置推送并切换至服务端模式（{server_url}）"
                ));
            }
            Err(e) => {
                logs.push(format!(
                    "服务端已就绪，但从本机直连 {server_url} 失败（请检查安全组/防火墙端口 {port}）：{e}"
                ));
            }
        }
    }

    Ok(DeployServerResult {
        server_url,
        bootstrap_token: effective_token,
        switched_to_server_mode: switched,
        steps_log: logs,
    })
}

fn random_hex_64() -> String {
    let a = uuid::Uuid::new_v4();
    let b = uuid::Uuid::new_v4();
    let mut h = Sha256::new();
    h.update(a.as_bytes());
    h.update(b.as_bytes());
    hex::encode(h.finalize())
}
