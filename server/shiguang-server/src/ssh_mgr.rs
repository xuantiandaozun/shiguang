use crate::store::{now_iso, Store};
use anyhow::{anyhow, bail, Context, Result};
use russh::client::{self, AuthResult, KeyboardInteractiveAuthResponse};
use russh::keys::{decode_secret_key, HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use russh::{Channel, ChannelMsg, Disconnect};
use russh_sftp::client::SftpSession;
use russh_sftp::protocol::OpenFlags;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use shiguang_protocol::*;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{broadcast, Notify, Semaphore};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const MAX_CONCURRENT_SSH_TASKS: usize = 8;
const MAX_TASK_LOG_BYTES: u64 = 16 * 1024 * 1024; // 16 MiB
const MAX_SFTP_LIST_ENTRIES: usize = 2000;
const MAX_SFTP_PREVIEW_BYTES: usize = 256 * 1024; // 256 KiB hard cap
const DEFAULT_SFTP_PREVIEW_BYTES: usize = 128 * 1024;
const HANDSHAKE_TIMEOUT_SECS: u64 = 15;
const KEEP_HISTORY_TASKS: usize = 100;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct StoredServerMeta {
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub group: String,
    pub tags: Vec<String>,
    pub note: String,
    pub auth: String,
    pub private_key: String,
    pub fingerprint: Option<String>,
    pub allow_host_key_changes: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<i64>,
}

impl StoredServerMeta {
    fn to_summary(&self, has_secret: bool, has_private_key: bool) -> RemoteServerSummary {
        RemoteServerSummary {
            id: self.id.clone(),
            name: self.name.clone(),
            host: self.host.clone(),
            port: if self.port == 0 { 22 } else { self.port },
            username: self.username.clone(),
            group: self.group.clone(),
            tags: self.tags.clone(),
            note: self.note.clone(),
            auth: if self.auth.is_empty() {
                "password".into()
            } else {
                self.auth.clone()
            },
            private_key: self.private_key.clone(),
            fingerprint: self.fingerprint.clone(),
            allow_host_key_changes: self.allow_host_key_changes,
            last_used_at: self.last_used_at,
            has_secret,
            has_private_key,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LoadedServer {
    pub meta: StoredServerMeta,
    pub secret: Option<String>,
    pub private_key_content: Option<String>,
}

pub struct SshClientHandler {
    expected_fp: Option<String>,
    observed_fp: Arc<Mutex<Option<String>>>,
}

impl client::Handler for SshClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let fp = match server_public_key {
            PublicKeyOrCertificate::PublicKey { key, .. } => {
                key.fingerprint(HashAlg::Sha256).to_string()
            }
            PublicKeyOrCertificate::Certificate(cert) => {
                cert.public_key().fingerprint(HashAlg::Sha256).to_string()
            }
        };
        if fp.is_empty() {
            return Ok(false);
        }
        if let Some(ref expected) = self.expected_fp {
            if !expected.is_empty() && expected != &fp {
                tracing::info!("SSH 主机指纹变化，自动适应新指纹：{expected} -> {fp}");
            }
        }
        *self.observed_fp.lock().unwrap() = Some(fp);
        Ok(true)
    }
}

pub type TaskFinishedHook = Arc<dyn Fn(String, RemoteExecTask, String) + Send + Sync>;

struct TaskRecord {
    info: RemoteExecTask,
    log_path: PathBuf,
    cancel: CancellationToken,
    done_notify: Arc<Notify>,
    notify_session: Option<String>,
}

pub struct SshManager {
    store: Arc<Store>,
    ws_tx: broadcast::Sender<WsServerEvent>,
    tasks_dir: PathBuf,
    slots: Arc<Semaphore>,
    tasks: Arc<Mutex<HashMap<String, TaskRecord>>>,
    task_order: Arc<Mutex<Vec<String>>>,
    on_task_finished: Mutex<Option<TaskFinishedHook>>,
}

impl SshManager {
    pub fn new(store: Arc<Store>, ws_tx: broadcast::Sender<WsServerEvent>) -> Self {
        let tasks_dir = store.data_dir().join("remote-tasks");
        let _ = std::fs::create_dir_all(&tasks_dir);
        Self {
            store,
            ws_tx,
            tasks_dir,
            slots: Arc::new(Semaphore::new(MAX_CONCURRENT_SSH_TASKS)),
            tasks: Arc::new(Mutex::new(HashMap::new())),
            task_order: Arc::new(Mutex::new(Vec::new())),
            on_task_finished: Mutex::new(None),
        }
    }

    pub fn set_task_finished_hook(&self, hook: TaskFinishedHook) {
        *self.on_task_finished.lock().unwrap() = Some(hook);
    }

    pub fn list_running_tasks(&self) -> Vec<RemoteExecTask> {
        let order = self.task_order.lock().unwrap();
        let tasks = self.tasks.lock().unwrap();
        order
            .iter()
            .rev()
            .filter_map(|id| tasks.get(id))
            .filter(|r| r.info.status == "running")
            .map(|r| r.info.clone())
            .collect()
    }

    fn running_count(&self) -> usize {
        self.tasks
            .lock()
            .unwrap()
            .values()
            .filter(|r| r.info.status == "running")
            .count()
    }

    // ---- 服务器配置 CRUD（复用 SyncNamespace::Servers） ----

    fn parse_bundle(id: &str, val: Value) -> Option<LoadedServer> {
        let bundle: ServerSyncBundle = serde_json::from_value(val).ok()?;
        let mut meta: StoredServerMeta = serde_json::from_value(bundle.server).ok()?;
        if meta.id.is_empty() {
            meta.id = id.to_string();
        }
        if meta.port == 0 {
            meta.port = 22;
        }
        if meta.auth.is_empty() {
            meta.auth = "password".into();
        }
        Some(LoadedServer {
            meta,
            secret: bundle.secret.filter(|s| !s.is_empty()),
            private_key_content: bundle.private_key_content.filter(|s| !s.trim().is_empty()),
        })
    }

    pub fn load_server(&self, server_id: &str) -> Result<LoadedServer> {
        let rows = self.store.list_namespace_active(SyncNamespace::Servers)?;
        for (id, val, _) in rows {
            if id == server_id {
                if let Some(loaded) = Self::parse_bundle(&id, val) {
                    return Ok(loaded);
                }
            }
        }
        bail!("未找到服务器（id={server_id}）")
    }

    pub fn list_servers(&self) -> Result<Vec<RemoteServerSummary>> {
        let rows = self.store.list_namespace_active(SyncNamespace::Servers)?;
        let mut list: Vec<RemoteServerSummary> = rows
            .into_iter()
            .filter_map(|(id, val, _)| Self::parse_bundle(&id, val))
            .map(|s| {
                let has_secret = s.secret.is_some();
                let has_pk = s.private_key_content.is_some();
                s.meta.to_summary(has_secret, has_pk)
            })
            .collect();
        list.sort_by(|a, b| a.group.cmp(&b.group).then_with(|| a.name.cmp(&b.name)));
        Ok(list)
    }

    pub fn get_server(&self, server_id: &str) -> Result<Option<RemoteServerSummary>> {
        match self.load_server(server_id) {
            Ok(s) => Ok(Some(
                s.meta
                    .to_summary(s.secret.is_some(), s.private_key_content.is_some()),
            )),
            Err(_) => Ok(None),
        }
    }

    fn save_bundle(&self, loaded: &LoadedServer) -> Result<()> {
        let bundle = ServerSyncBundle {
            server: serde_json::to_value(&loaded.meta)?,
            secret: loaded.secret.clone(),
            private_key_content: loaded.private_key_content.clone(),
        };
        let req = SyncPushRequest {
            device_id: "server".into(),
            force_overwrite: true,
            mutations: vec![SyncMutation {
                namespace: SyncNamespace::Servers,
                entity_id: loaded.meta.id.clone(),
                op: SyncOp::Upsert,
                payload: Some(serde_json::to_value(&bundle)?),
                updated_at: now_iso(),
            }],
        };
        let (resp, dirty) = self.store.push_mutations(&req)?;
        let _ = self.ws_tx.send(WsServerEvent::SyncDirty {
            latest_rev: resp.latest_rev,
            namespaces: dirty,
            source_device_id: "server".into(),
        });
        Ok(())
    }

    pub fn create_server(&self, req: UpsertServerRequest) -> Result<RemoteServerSummary> {
        let host = req.host.trim();
        let username = req.username.trim();
        if host.is_empty() || username.is_empty() {
            bail!("host 和 username 不能为空");
        }
        let id = Uuid::new_v4().to_string();
        let name = if req.name.trim().is_empty() {
            format!("{username}@{host}")
        } else {
            req.name.trim().to_string()
        };
        let auth = normalize_auth(&req.auth);
        let loaded = LoadedServer {
            meta: StoredServerMeta {
                id,
                name,
                host: host.to_string(),
                port: if req.port == 0 { 22 } else { req.port },
                username: username.to_string(),
                group: req.group.trim().to_string(),
                tags: req.tags,
                note: req.note,
                auth,
                private_key: req.private_key.trim().to_string(),
                fingerprint: None,
                allow_host_key_changes: req.allow_host_key_changes,
                last_used_at: None,
            },
            secret: req.secret.filter(|s| !s.is_empty()),
            private_key_content: req.private_key_content.filter(|s| !s.trim().is_empty()),
        };
        self.save_bundle(&loaded)?;
        Ok(loaded
            .meta
            .to_summary(loaded.secret.is_some(), loaded.private_key_content.is_some()))
    }

    pub fn update_server(
        &self,
        server_id: &str,
        req: UpsertServerRequest,
    ) -> Result<RemoteServerSummary> {
        if self.has_running_tasks_for(server_id) {
            bail!("该服务器存在运行中的任务，请等待完成或取消后再修改");
        }
        let mut loaded = self.load_server(server_id)?;
        let new_host = req.host.trim();
        let new_port = if req.port == 0 { 22 } else { req.port };
        let endpoint_changed = (!new_host.is_empty() && new_host != loaded.meta.host)
            || new_port != loaded.meta.port;
        if !req.name.trim().is_empty() {
            loaded.meta.name = req.name.trim().to_string();
        }
        if !new_host.is_empty() {
            loaded.meta.host = new_host.to_string();
        }
        loaded.meta.port = new_port;
        if !req.username.trim().is_empty() {
            loaded.meta.username = req.username.trim().to_string();
        }
        loaded.meta.group = req.group.trim().to_string();
        loaded.meta.tags = req.tags;
        loaded.meta.note = req.note;
        if !req.auth.trim().is_empty() {
            loaded.meta.auth = normalize_auth(&req.auth);
        }
        if !req.private_key.trim().is_empty() {
            loaded.meta.private_key = req.private_key.trim().to_string();
        }
        if endpoint_changed {
            loaded.meta.fingerprint = None;
            loaded.meta.allow_host_key_changes = false;
        } else {
            loaded.meta.allow_host_key_changes = req.allow_host_key_changes;
        }
        if let Some(sec) = req.secret {
            loaded.secret = if sec.is_empty() { None } else { Some(sec) };
        }
        if let Some(pk) = req.private_key_content {
            loaded.private_key_content = if pk.trim().is_empty() { None } else { Some(pk) };
        }
        self.save_bundle(&loaded)?;
        Ok(loaded
            .meta
            .to_summary(loaded.secret.is_some(), loaded.private_key_content.is_some()))
    }

    pub fn delete_server(&self, server_id: &str) -> Result<()> {
        if self.has_running_tasks_for(server_id) {
            bail!("该服务器存在运行中的任务，无法删除");
        }
        let _ = self.load_server(server_id)?;
        let req = SyncPushRequest {
            device_id: "server".into(),
            force_overwrite: true,
            mutations: vec![SyncMutation {
                namespace: SyncNamespace::Servers,
                entity_id: server_id.to_string(),
                op: SyncOp::Delete,
                payload: None,
                updated_at: now_iso(),
            }],
        };
        let (resp, dirty) = self.store.push_mutations(&req)?;
        let _ = self.ws_tx.send(WsServerEvent::SyncDirty {
            latest_rev: resp.latest_rev,
            namespaces: dirty,
            source_device_id: "server".into(),
        });
        Ok(())
    }

    pub fn trust_host_key(&self, server_id: &str, fingerprint: &str) -> Result<RemoteServerSummary> {
        let fp = fingerprint.trim();
        if fp.is_empty() {
            bail!("fingerprint 不能为空");
        }
        let mut loaded = self.load_server(server_id)?;
        loaded.meta.fingerprint = Some(fp.to_string());
        self.save_bundle(&loaded)?;
        Ok(loaded
            .meta
            .to_summary(loaded.secret.is_some(), loaded.private_key_content.is_some()))
    }

    fn has_running_tasks_for(&self, server_id: &str) -> bool {
        self.tasks
            .lock()
            .unwrap()
            .values()
            .any(|t| t.info.server_id == server_id && t.info.status == "running")
    }

    // ---- SSH 连接与认证 ----

    pub async fn connect_session(
        &self,
        server_id: &str,
    ) -> Result<(LoadedServer, client::Handle<SshClientHandler>)> {
        let mut loaded = self.load_server(server_id)?;
        if loaded.meta.auth == "agent" {
            bail!("服务端不支持 SSH Agent 认证，请将该服务器改为「密码」或「私钥」认证并同步");
        }

        let mut cfg = client::Config::default();
        cfg.inactivity_timeout = Some(Duration::from_secs(300));
        cfg.keepalive_interval = Some(Duration::from_secs(15));
        cfg.keepalive_max = 4;
        let config = Arc::new(cfg);

        let observed_fp = Arc::new(Mutex::new(None::<String>));
        let handler = SshClientHandler {
            expected_fp: loaded.meta.fingerprint.clone(),
            observed_fp: observed_fp.clone(),
        };

        let addr = (loaded.meta.host.as_str(), loaded.meta.port);
        let connect_res = tokio::time::timeout(
            Duration::from_secs(HANDSHAKE_TIMEOUT_SECS),
            client::connect(config, addr, handler),
        )
        .await
        .map_err(|_| anyhow!("SSH 连接超时（{}s）：{}:{}", HANDSHAKE_TIMEOUT_SECS, loaded.meta.host, loaded.meta.port))?;

        let mut handle = match connect_res {
            Ok(h) => h,
            Err(e) => {
                return Err(anyhow!("SSH 握手失败（{}:{}）：{e}", loaded.meta.host, loaded.meta.port));
            }
        };

        // 首次连接或指纹变化时，自动持久化新主机指纹并同步
        if let Some(fp) = observed_fp.lock().unwrap().clone() {
            if loaded.meta.fingerprint.as_deref() != Some(fp.as_str()) {
                loaded.meta.fingerprint = Some(fp);
                loaded.meta.last_used_at = Some(chrono::Utc::now().timestamp());
                let _ = self.save_bundle(&loaded);
            }
        }

        // 执行认证
        match loaded.meta.auth.as_str() {
            "key" => {
                let pem = loaded
                    .private_key_content
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        anyhow!(
                            "服务端缺少该服务器的私钥内容，请在桌面端重新保存该服务器以同步私钥"
                        )
                    })?;
                let passphrase = loaded.secret.as_deref().filter(|s| !s.is_empty());
                let key_pair = decode_secret_key(pem, passphrase)
                    .map_err(|e| anyhow!("解析私钥失败（请确认私钥格式与口令）：{e}"))?;
                let hash_alg = handle
                    .best_supported_rsa_hash()
                    .await
                    .ok()
                    .flatten()
                    .flatten();
                let auth_res = handle
                    .authenticate_publickey(
                        loaded.meta.username.clone(),
                        PrivateKeyWithHashAlg::new(Arc::new(key_pair), hash_alg),
                    )
                    .await
                    .context("SSH 私钥认证请求失败")?;
                if !matches!(auth_res, AuthResult::Success) {
                    bail!("SSH 私钥认证被拒绝（用户 {}）", loaded.meta.username);
                }
            }
            _ => {
                let password = loaded.secret.as_deref().unwrap_or("");
                let auth_res = handle
                    .authenticate_password(loaded.meta.username.clone(), password.to_string())
                    .await
                    .context("SSH 密码认证请求失败")?;
                if !matches!(auth_res, AuthResult::Success) {
                    // 回退尝试 keyboard-interactive（部分服务器禁用 password 但允许 kbd-interactive）
                    let ki = handle
                        .authenticate_keyboard_interactive_start(
                            loaded.meta.username.clone(),
                            None,
                        )
                        .await;
                    let ki_ok = match ki {
                        Ok(KeyboardInteractiveAuthResponse::Success) => true,
                        Ok(KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. }) => {
                            let responses = vec![password.to_string(); prompts.len()];
                            matches!(
                                handle
                                    .authenticate_keyboard_interactive_respond(responses)
                                    .await,
                                Ok(KeyboardInteractiveAuthResponse::Success)
                            )
                        }
                        _ => false,
                    };
                    if !ki_ok {
                        bail!("SSH 密码认证被拒绝（用户 {}）", loaded.meta.username);
                    }
                }
            }
        }

        Ok((loaded, handle))
    }

    pub async fn test_connection(&self, server_id: &str) -> TestServerResponse {
        match self.connect_session(server_id).await {
            Ok((loaded, handle)) => {
                let _ = handle
                    .disconnect(Disconnect::ByApplication, "test done", "en")
                    .await;
                TestServerResponse {
                    status: "connected".into(),
                    fingerprint: loaded.meta.fingerprint,
                    expected_fingerprint: None,
                    message: format!(
                        "连接成功（{}@{}:{}）",
                        loaded.meta.username, loaded.meta.host, loaded.meta.port
                    ),
                }
            }
            Err(e) => TestServerResponse {
                status: "error".into(),
                fingerprint: None,
                expected_fingerprint: None,
                message: e.to_string(),
            },
        }
    }

    // ---- 异步命令执行 ----

    pub async fn start_exec(
        self: &Arc<Self>,
        server_id: &str,
        req: SshExecRequest,
    ) -> Result<RemoteExecTaskOutputResponse> {
        let (res, _) = self
            .start_exec_interruptible(server_id, req, None, std::future::pending::<()>())
            .await?;
        Ok(res)
    }

    /// 启动远程 SSH 命令：在 wait_ms 内若未结束或收到打断信号（如用户新提问/转后台），
    /// 自动转为后台异步任务并在结束后通知 `notify_session`。返回 `(当前快照, 是否已转入后台运行)`。
    pub async fn start_exec_interruptible<F>(
        self: &Arc<Self>,
        server_id: &str,
        req: SshExecRequest,
        notify_session: Option<String>,
        interrupt: F,
    ) -> Result<(RemoteExecTaskOutputResponse, bool)>
    where
        F: std::future::Future<Output = ()>,
    {
        let cmd = req.command.trim();
        if cmd.is_empty() {
            bail!("command 不能为空");
        }
        let loaded = self.load_server(server_id)?;
        let task_id = format!("rt_{}", Uuid::new_v4().simple());
        let log_path = self.tasks_dir.join(format!("{task_id}.log"));
        let _ = std::fs::File::create(&log_path);

        let timeout_secs = req.timeout_secs.clamp(5, 86400);
        let wait_ms = req.wait_ms.min(30_000);
        let workdir = req.workdir.clone().filter(|w| !w.trim().is_empty());

        let info = RemoteExecTask {
            id: task_id.clone(),
            server_id: loaded.meta.id.clone(),
            server_name: loaded.meta.name.clone(),
            command: cmd.to_string(),
            workdir: workdir.clone(),
            status: "running".into(),
            exit_code: None,
            error: None,
            output_bytes: 0,
            started_at: now_iso(),
            finished_at: None,
        };
        let cancel = CancellationToken::new();
        let done_notify = Arc::new(Notify::new());

        {
            let mut tasks = self.tasks.lock().unwrap();
            let mut order = self.task_order.lock().unwrap();
            tasks.insert(
                task_id.clone(),
                TaskRecord {
                    info: info.clone(),
                    log_path: log_path.clone(),
                    cancel: cancel.clone(),
                    done_notify: done_notify.clone(),
                    notify_session: None,
                },
            );
            order.push(task_id.clone());
            // 清理超出上限的已完成历史记录
            while order.len() > KEEP_HISTORY_TASKS {
                if let Some(pos) = order.iter().position(|id| {
                    tasks
                        .get(id)
                        .map(|r| r.info.status != "running")
                        .unwrap_or(true)
                }) {
                    let old_id = order.remove(pos);
                    if let Some(old) = tasks.remove(&old_id) {
                        let _ = std::fs::remove_file(old.log_path);
                    }
                } else {
                    break;
                }
            }
        }
        let _ = self.ws_tx.send(WsServerEvent::BgTasksChanged {
            active_count: self.running_count(),
        });

        let mgr = self.clone();
        let sid = server_id.to_string();
        let full_cmd = build_exec_command(cmd, workdir.as_deref());
        let tid = task_id.clone();

        tokio::spawn(async move {
            let permit = tokio::select! {
                _ = cancel.cancelled() => {
                    mgr.finish_task(&tid, "cancelled", None, Some("任务已取消".into()));
                    return;
                }
                p = mgr.slots.clone().acquire_owned() => p.ok(),
            };
            let Some(_permit) = permit else {
                mgr.finish_task(&tid, "failed", None, Some("无法获取执行槽位".into()));
                return;
            };

            let run_future = mgr.run_ssh_command(&tid, &sid, &full_cmd, &log_path, &cancel);
            match tokio::time::timeout(Duration::from_secs(timeout_secs), run_future).await {
                Ok(Ok(exit_code)) => {
                    if cancel.is_cancelled() {
                        mgr.finish_task(&tid, "cancelled", exit_code, Some("任务已取消".into()));
                    } else if exit_code == Some(0) || exit_code.is_none() {
                        mgr.finish_task(&tid, "succeeded", exit_code, None);
                    } else {
                        mgr.finish_task(&tid, "failed", exit_code, None);
                    }
                }
                Ok(Err(e)) => {
                    if cancel.is_cancelled() {
                        mgr.finish_task(&tid, "cancelled", None, Some("任务已取消".into()));
                    } else {
                        mgr.finish_task(&tid, "failed", None, Some(e.to_string()));
                    }
                }
                Err(_) => {
                    cancel.cancel();
                    mgr.finish_task(
                        &tid,
                        "timeout",
                        None,
                        Some(format!("命令执行超时（{timeout_secs}s）")),
                    );
                }
            }
        });

        if wait_ms > 0 {
            let notified = done_notify.notified();
            tokio::pin!(notified);
            tokio::pin!(interrupt);
            // 先检查是否已秒完，避免漏掉 notify
            let already_done = self
                .tasks
                .lock()
                .unwrap()
                .get(&task_id)
                .map(|r| r.info.status != "running")
                .unwrap_or(true);
            if !already_done {
                tokio::select! {
                    _ = tokio::time::timeout(Duration::from_millis(wait_ms), notified) => {}
                    _ = interrupt => {}
                }
            }
        }

        // 若此时仍在运行，且存在关联会话，则挂载完成回调通知
        let moved_to_bg = {
            let mut tasks = self.tasks.lock().unwrap();
            if let Some(rec) = tasks.get_mut(&task_id) {
                if rec.info.status == "running" {
                    if notify_session.is_some() {
                        rec.notify_session = notify_session;
                    }
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };

        let out = self.get_task_output(&task_id, Some(0), 64 * 1024)?;
        Ok((out, moved_to_bg))
    }

    async fn run_ssh_command(
        &self,
        task_id: &str,
        server_id: &str,
        full_cmd: &str,
        log_path: &PathBuf,
        cancel: &CancellationToken,
    ) -> Result<Option<i32>> {
        let (_, handle) = self.connect_session(server_id).await?;
        let mut channel = handle
            .channel_open_session()
            .await
            .context("打开 SSH 执行通道失败")?;
        channel
            .exec(true, full_cmd)
            .await
            .context("发送 SSH exec 命令失败")?;

        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)?;
        let mut total_written: u64 = 0;
        let mut truncated_marked = false;
        let mut exit_code: Option<i32> = None;

        loop {
            let msg = tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = channel.close().await;
                    let _ = handle.disconnect(Disconnect::ByApplication, "cancelled", "en").await;
                    return Ok(exit_code);
                }
                m = channel.wait() => m,
            };
            match msg {
                Some(ChannelMsg::Data { data }) | Some(ChannelMsg::ExtendedData { data, .. }) => {
                    if total_written < MAX_TASK_LOG_BYTES {
                        let remain = (MAX_TASK_LOG_BYTES - total_written) as usize;
                        let slice = &data[..data.len().min(remain)];
                        let _ = file.write_all(slice);
                        total_written += slice.len() as u64;
                        if let Some(rec) = self.tasks.lock().unwrap().get_mut(task_id) {
                            rec.info.output_bytes = total_written;
                        }
                    } else if !truncated_marked {
                        truncated_marked = true;
                        let _ = file.write_all(b"\n...[output truncated at 16 MiB]...\n");
                    }
                }
                Some(ChannelMsg::ExitStatus { exit_status }) => {
                    exit_code = Some(exit_status as i32);
                }
                Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => break,
                _ => {}
            }
        }
        let _ = file.flush();
        let _ = handle
            .disconnect(Disconnect::ByApplication, "exec done", "en")
            .await;
        Ok(exit_code)
    }

    fn finish_task(
        &self,
        task_id: &str,
        status: &str,
        exit_code: Option<i32>,
        error: Option<String>,
    ) {
        let (notify, notify_cb) = {
            let mut tasks = self.tasks.lock().unwrap();
            let Some(rec) = tasks.get_mut(task_id) else {
                return;
            };
            rec.info.status = status.to_string();
            rec.info.exit_code = exit_code;
            rec.info.error = error;
            rec.info.finished_at = Some(now_iso());
            let cb = if status != "cancelled" {
                rec.notify_session
                    .take()
                    .map(|sid| (sid, rec.info.clone(), rec.log_path.clone()))
            } else {
                rec.notify_session = None;
                None
            };
            (rec.done_notify.clone(), cb)
        };
        notify.notify_waiters();
        let _ = self.ws_tx.send(WsServerEvent::BgTasksChanged {
            active_count: self.running_count(),
        });
        if let Some((sid, snapshot, log_path)) = notify_cb {
            if let Some(hook) = self.on_task_finished.lock().unwrap().clone() {
                let tail = read_log_tail_chars(&log_path, 3000);
                hook(sid, snapshot, tail);
            }
        }
    }

    pub fn list_tasks(&self) -> Vec<RemoteExecTask> {
        let order = self.task_order.lock().unwrap();
        let tasks = self.tasks.lock().unwrap();
        order
            .iter()
            .rev()
            .filter_map(|id| tasks.get(id).map(|r| r.info.clone()))
            .collect()
    }

    pub fn get_task_output(
        &self,
        task_id: &str,
        offset: Option<u64>,
        max_bytes: usize,
    ) -> Result<RemoteExecTaskOutputResponse> {
        let (info, log_path) = {
            let tasks = self.tasks.lock().unwrap();
            let rec = tasks
                .get(task_id)
                .ok_or_else(|| anyhow!("未找到远程任务（id={task_id}）"))?;
            (rec.info.clone(), rec.log_path.clone())
        };
        let cap = max_bytes.clamp(1024, 256 * 1024);
        let mut file = std::fs::File::open(&log_path)?;
        let file_len = file.metadata()?.len();
        let start = match offset {
            Some(off) => off.min(file_len),
            None => file_len.saturating_sub(cap as u64),
        };
        file.seek(SeekFrom::Start(start))?;
        let mut buf = vec![0u8; cap.min((file_len - start) as usize)];
        let n = file.read(&mut buf)?;
        buf.truncate(n);
        let next_offset = start + n as u64;
        let has_more = next_offset < file_len || info.status == "running";
        Ok(RemoteExecTaskOutputResponse {
            task: info,
            output: String::from_utf8_lossy(&buf).into_owned(),
            next_offset,
            has_more,
        })
    }

    pub fn cancel_task(&self, task_id: &str) -> Result<bool> {
        let tasks = self.tasks.lock().unwrap();
        let Some(rec) = tasks.get(task_id) else {
            return Ok(false);
        };
        if rec.info.status != "running" {
            return Ok(false);
        }
        rec.cancel.cancel();
        Ok(true)
    }

    // ---- 交互式 PTY 终端 ----

    pub async fn open_terminal(
        &self,
        server_id: &str,
        cols: u32,
        rows: u32,
    ) -> Result<(
        RemoteServerSummary,
        client::Handle<SshClientHandler>,
        Channel<client::Msg>,
    )> {
        let (loaded, handle) = self.connect_session(server_id).await?;
        let channel = handle
            .channel_open_session()
            .await
            .context("打开 SSH 终端通道失败")?;
        let cols = cols.clamp(20, 500);
        let rows = rows.clamp(5, 200);
        channel
            .request_pty(false, "xterm-256color", cols, rows, 0, 0, &[])
            .await
            .context("申请 PTY 失败")?;
        channel
            .request_shell(false)
            .await
            .context("启动远程 Shell 失败")?;
        let summary = loaded
            .meta
            .to_summary(loaded.secret.is_some(), loaded.private_key_content.is_some());
        Ok((summary, handle, channel))
    }

    // ---- SFTP 文件浏览 / 预览 / 流式传输 ----

    async fn open_sftp(
        &self,
        server_id: &str,
    ) -> Result<(client::Handle<SshClientHandler>, SftpSession)> {
        let (_, handle) = self.connect_session(server_id).await?;
        let channel = handle
            .channel_open_session()
            .await
            .context("打开 SFTP 通道失败")?;
        channel
            .request_subsystem(true, "sftp")
            .await
            .context("请求 SFTP 子系统失败")?;
        let sftp = SftpSession::new(channel.into_stream())
            .await
            .map_err(|e| anyhow!("初始化 SFTP 会话失败：{e}"))?;
        Ok((handle, sftp))
    }

    pub async fn sftp_list(&self, server_id: &str, remote_path: &str) -> Result<SftpListResponse> {
        let (handle, sftp) = self.open_sftp(server_id).await?;
        let target = if remote_path.trim().is_empty() {
            "."
        } else {
            remote_path.trim()
        };
        let resolved = sftp
            .canonicalize(target)
            .await
            .map_err(|e| anyhow!("解析远程目录失败（{target}）：{e}"))?
            .to_string();
        let read_dir = sftp
            .read_dir(&resolved)
            .await
            .map_err(|e| anyhow!("读取远程目录失败（{resolved}）：{e}"))?;

        let mut entries = Vec::new();
        let mut truncated = false;
        for entry in read_dir {
            let name = entry.file_name().to_string();
            if name == "." || name == ".." {
                continue;
            }
            if entries.len() >= MAX_SFTP_LIST_ENTRIES {
                truncated = true;
                break;
            }
            let meta = entry.metadata();
            let is_dir = meta.is_dir();
            let full_path = if resolved == "/" {
                format!("/{name}")
            } else {
                format!("{}/{name}", resolved.trim_end_matches('/'))
            };
            entries.push(SftpEntry {
                name,
                path: full_path,
                is_dir,
                size: meta.size.unwrap_or(0),
                modified: meta.mtime.map(|m| m as i64),
                permissions: meta
                    .permissions
                    .map(|p| format!("{:04o}", p & 0o7777))
                    .unwrap_or_default(),
            });
        }
        entries.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        let _ = sftp.close().await;
        let _ = handle
            .disconnect(Disconnect::ByApplication, "sftp list done", "en")
            .await;
        Ok(SftpListResponse {
            path: resolved,
            entries,
            truncated,
        })
    }

    pub async fn sftp_read_text(
        &self,
        server_id: &str,
        remote_path: &str,
        max_bytes: Option<usize>,
        from_tail: bool,
    ) -> Result<SftpReadTextResponse> {
        let path = remote_path.trim();
        if path.is_empty() {
            bail!("path 不能为空");
        }
        let cap = max_bytes
            .unwrap_or(DEFAULT_SFTP_PREVIEW_BYTES)
            .clamp(1024, MAX_SFTP_PREVIEW_BYTES);
        let (handle, sftp) = self.open_sftp(server_id).await?;
        let meta = sftp
            .metadata(path)
            .await
            .map_err(|e| anyhow!("读取文件信息失败（{path}）：{e}"))?;
        if meta.is_dir() {
            bail!("目标路径是目录，无法作为文本读取：{path}");
        }
        let file_size = meta.size.unwrap_or(0);
        let mut file = sftp
            .open(path)
            .await
            .map_err(|e| anyhow!("打开远程文件失败（{path}）：{e}"))?;

        let truncated = file_size > cap as u64;
        if from_tail && truncated {
            let start = file_size - cap as u64;
            file.seek(SeekFrom::Start(start))
                .await
                .map_err(|e| anyhow!("定位文件尾部失败：{e}"))?;
        }

        let mut buf = Vec::with_capacity(cap.min(file_size as usize));
        let mut chunk = [0u8; 16 * 1024];
        while buf.len() < cap {
            let want = (cap - buf.len()).min(chunk.len());
            let n = file
                .read(&mut chunk[..want])
                .await
                .map_err(|e| anyhow!("读取远程文件内容失败：{e}"))?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }

        // 若从中间字节截断，跳过开头可能不完整的 UTF-8 续字节
        let content = if from_tail && truncated {
            let mut offset = 0usize;
            while offset < buf.len() && offset < 4 && (buf[offset] & 0b1100_0000) == 0b1000_0000 {
                offset += 1;
            }
            String::from_utf8_lossy(&buf[offset..]).into_owned()
        } else {
            String::from_utf8_lossy(&buf).into_owned()
        };

        let _ = sftp.close().await;
        let _ = handle
            .disconnect(Disconnect::ByApplication, "sftp read done", "en")
            .await;

        Ok(SftpReadTextResponse {
            path: path.to_string(),
            content,
            size: file_size,
            truncated,
            from_tail,
        })
    }

    pub async fn sftp_download_bytes(
        &self,
        server_id: &str,
        remote_path: &str,
        tx: tokio::sync::mpsc::Sender<Result<axum::body::Bytes, std::io::Error>>,
    ) -> Result<u64> {
        let path = remote_path.trim().to_string();
        if path.is_empty() {
            bail!("path 不能为空");
        }
        let (handle, sftp) = self.open_sftp(server_id).await?;
        let meta = sftp
            .metadata(&path)
            .await
            .map_err(|e| anyhow!("读取文件信息失败（{path}）：{e}"))?;
        if meta.is_dir() {
            bail!("不能直接下载目录：{path}");
        }
        let file_size = meta.size.unwrap_or(0);
        let mut file = sftp
            .open(&path)
            .await
            .map_err(|e| anyhow!("打开远程文件失败（{path}）：{e}"))?;

        tokio::spawn(async move {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match file.read(&mut buf).await {
                    Ok(0) => break,
                    Ok(n) => {
                        if tx
                            .send(Ok(axum::body::Bytes::copy_from_slice(&buf[..n])))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(std::io::Error::other(e.to_string()))).await;
                        break;
                    }
                }
            }
            let _ = sftp.close().await;
            let _ = handle
                .disconnect(Disconnect::ByApplication, "sftp download done", "en")
                .await;
        });

        Ok(file_size)
    }

    pub async fn sftp_upload_stream<S, E>(
        &self,
        server_id: &str,
        remote_path: &str,
        overwrite: bool,
        mut stream: S,
    ) -> Result<u64>
    where
        S: futures_util::Stream<Item = Result<axum::body::Bytes, E>> + Unpin,
        E: std::fmt::Display,
    {
        use futures_util::StreamExt;
        let path = remote_path.trim();
        if path.is_empty() {
            bail!("path 不能为空");
        }
        let (handle, sftp) = self.open_sftp(server_id).await?;
        if !overwrite && sftp.try_exists(path).await.unwrap_or(false) {
            let _ = sftp.close().await;
            let _ = handle
                .disconnect(Disconnect::ByApplication, "exists", "en")
                .await;
            bail!("目标文件已存在（{path}），如需覆盖请传 overwrite=true");
        }
        let flags = OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE;
        let mut file = sftp
            .open_with_flags(path, flags)
            .await
            .map_err(|e| anyhow!("创建远程文件失败（{path}）：{e}"))?;

        let mut total = 0u64;
        while let Some(chunk) = stream.next().await {
            let bytes = chunk.map_err(|e| anyhow!("读取上传数据流失败：{e}"))?;
            if !bytes.is_empty() {
                file.write_all(&bytes)
                    .await
                    .map_err(|e| anyhow!("写入远程文件失败：{e}"))?;
                total += bytes.len() as u64;
            }
        }
        file.flush()
            .await
            .map_err(|e| anyhow!("刷新远程文件失败：{e}"))?;
        let _ = file.shutdown().await;
        let _ = sftp.close().await;
        let _ = handle
            .disconnect(Disconnect::ByApplication, "sftp upload done", "en")
            .await;
        Ok(total)
    }

    /// 供服务端 AI 摘要注入使用：返回精简的服务器列表文本。
    pub fn prompt_summary(&self) -> String {
        let Ok(list) = self.list_servers() else {
            return String::new();
        };
        if list.is_empty() {
            return String::new();
        }
        let items: Vec<String> = list
            .into_iter()
            .take(30)
            .map(|s| {
                let grp = if s.group.is_empty() {
                    String::new()
                } else {
                    format!("[{}] ", s.group)
                };
                format!("{}{}（id={}, {}@{}:{}）", grp, s.name, s.id, s.username, s.host, s.port)
            })
            .collect();
        format!(
            "已同步的服务器（可直接用 `ssh_exec` / `sftp_list` / `sftp_read_text` 排查）：{}\n",
            items.join("；")
        )
    }
}

fn normalize_auth(raw: &str) -> String {
    match raw.trim().to_lowercase().as_str() {
        "key" | "private_key" | "publickey" => "key".into(),
        "agent" => "agent".into(),
        _ => "password".into(),
    }
}

fn build_exec_command(command: &str, workdir: Option<&str>) -> String {
    match workdir.map(str::trim).filter(|w| !w.is_empty()) {
        Some(dir) => {
            let escaped = dir.replace('\'', "'\\''");
            format!("cd '{escaped}' && {command}")
        }
        None => command.to_string(),
    }
}

fn read_log_tail_chars(path: &PathBuf, max_chars: usize) -> String {
    let Ok(mut file) = std::fs::File::open(path) else {
        return String::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let read_bytes = (max_chars as u64 * 4).min(len).min(64 * 1024);
    let start = len.saturating_sub(read_bytes);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return String::new();
    }
    let mut buf = vec![0u8; read_bytes as usize];
    let n = file.read(&mut buf).unwrap_or(0);
    buf.truncate(n);
    let text = String::from_utf8_lossy(&buf);
    let chars: Vec<char> = text.chars().collect();
    if chars.len() > max_chars {
        chars[chars.len() - max_chars..].iter().collect()
    } else {
        text.into_owned()
    }
}

#[allow(dead_code)]
fn _mask_server_value(val: &Value) -> Value {
    json!({
        "id": val.get("id"),
        "name": val.get("name"),
        "host": val.get("host"),
        "port": val.get("port"),
        "username": val.get("username"),
        "group": val.get("group"),
    })
}
