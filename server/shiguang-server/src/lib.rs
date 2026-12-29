pub mod agent;
pub mod android_release;
pub mod api;
pub mod chat_queue;
pub mod cli_mgr;
pub mod config;
pub mod crypto;
pub mod device_release;
pub mod db_api;
pub mod db_mgr;
mod device_relay;
mod feishu;
pub mod llm;
pub mod scheduler;
pub mod ssh_api;
pub mod ssh_mgr;
pub mod store;
pub mod web_assets;

use crate::agent::AgentRuntime;
use crate::api::{build_router, ServerState};
use crate::cli_mgr::CliManager;
use crate::config::ServerConfig;
use crate::crypto::Vault;
use crate::db_mgr::DbManager;
use crate::scheduler::spawn_server_scheduler;
use crate::ssh_mgr::SshManager;
use crate::store::Store;
use anyhow::Result;
use axum::Router;
use shiguang_protocol::WsServerEvent;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::broadcast;

pub fn build_app(config: ServerConfig, start_scheduler: bool) -> Result<(Router, Arc<ServerState>)> {
    let vault = Vault::new(config.master_key);
    let store = Arc::new(Store::open(&config.data_dir, vault)?);
    let _ = store.materialize_skills();
    let cli = Arc::new(CliManager::new(&config.data_dir));
    let _ = cli.materialize_secrets(&store);
    let (ws_tx, _) = broadcast::channel::<WsServerEvent>(256);
    let ssh = Arc::new(SshManager::new(store.clone(), ws_tx.clone()));
    let db = Arc::new(DbManager::new(store.clone(), ssh.clone(), ws_tx.clone()));
    let agent = Arc::new(AgentRuntime::new(
        store.clone(),
        cli.clone(),
        ssh.clone(),
        db.clone(),
        ws_tx.clone(),
        config.max_concurrent_tasks,
    ));
    // 服务端后台 SSH 任务结束后，自动通过会话队列回流【后台通知】唤醒原会话 AI
    {
        let agent_weak = Arc::downgrade(&agent);
        ssh.set_task_finished_hook(Arc::new(move |session_id, task, tail| {
            if let Some(rt) = agent_weak.upgrade() {
                let short_cmd: String = task.command.chars().take(80).collect();
                let status_cn = match task.status.as_str() {
                    "succeeded" => "执行成功",
                    "timeout" => "执行超时",
                    "failed" => "执行失败",
                    other => other,
                };
                let mut notice = format!(
                    "远程服务器「{}」后台命令{}（task_id={}，命令：`{}`，exit={:?}）",
                    task.server_name, status_cn, task.id, short_cmd, task.exit_code
                );
                if let Some(err) = task.error.as_deref() {
                    if !err.is_empty() {
                        notice.push_str(&format!("\n错误：{err}"));
                    }
                }
                if !tail.trim().is_empty() {
                    notice.push_str(&format!("\n输出尾部：\n```\n{}\n```", tail.trim()));
                }
                rt.post_bg_event(&session_id, notice);
            }
        }));
    }
    if start_scheduler {
        feishu::spawn_listener(agent.clone());
        spawn_server_scheduler(agent.clone());
    }
    let device_relay = device_relay::DeviceRelay::open(&config.data_dir)?;
    let state = Arc::new(ServerState {
        device_relay,
        config,
        store,
        cli,
        ssh,
        db,
        agent,
        ws_tx,
        online_devices: Mutex::new(HashSet::new()),
        started_at: Instant::now(),
    });
    let router = build_router(state.clone());
    Ok((router, state))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use http_body_util::BodyExt;
    use serde_json::{json, Value};
    use shiguang_protocol::*;
    use tower::ServiceExt;

    #[tokio::test]
    async fn end_to_end_sync_encryption_and_schedule_guard() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = ServerConfig::for_test(dir.path().to_path_buf(), "boot_secret_123".into());
        let (app, state) = build_app(cfg, false).unwrap();

        // 1. 注册设备
        let reg_body = serde_json::to_vec(&RegisterDeviceRequest {
            bootstrap_token: "boot_secret_123".into(),
            invite_token: None,
            device_id: "win-pc-01".into(),
            device_name: "主开发机".into(),
            platform: "windows".into(),
            arch: "x86_64".into(),
        })
        .unwrap();
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/register")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(reg_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let reg: RegisterDeviceResponse =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert!(reg.device_token.starts_with("sgdev_"));

        // 2. 推送敏感设置与一条本机定时任务
        let local_job = ScheduledJob {
            id: "job-local-1".into(),
            name: "整理本机桌面".into(),
            description: "".into(),
            prompt: "整理桌面".into(),
            cron_expr: "0 18 * * 5".into(),
            timezone: "Asia/Shanghai".into(),
            execution_target: ExecutionTarget::LocalDevice,
            target_device_id: Some("win-pc-01".into()),
            target_device_name: Some("主开发机".into()),
            required_capabilities: vec!["organizer".into()],
            misfire_policy: MisfirePolicy::RunOnceOnOnline,
            notify_policy: NotifyPolicy::AlwaysDesktop,
            webhook_url: None,
            enabled: true,
            run_count: 0,
            last_run_at: None,
            next_run_at: None,
            created_at: "2026-12-01T10:00:00Z".into(),
            updated_at: "2026-12-01T10:00:00Z".into(),
        };
        let push_body = serde_json::to_vec(&SyncPushRequest {
            device_id: "win-pc-01".into(),
            force_overwrite: false,
            mutations: vec![
                SyncMutation {
                    namespace: SyncNamespace::Settings,
                    entity_id: "api_key".into(),
                    op: SyncOp::Upsert,
                    payload: Some(json!("sk-super-secret-999")),
                    updated_at: "2026-12-01T10:00:00Z".into(),
                },
                SyncMutation {
                    namespace: SyncNamespace::ScheduledJobs,
                    entity_id: local_job.id.clone(),
                    op: SyncOp::Upsert,
                    payload: Some(serde_json::to_value(&local_job).unwrap()),
                    updated_at: "2026-12-01T10:00:00Z".into(),
                },
            ],
        })
        .unwrap();
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/sync/push")
                    .header(header::AUTHORIZATION, format!("Bearer {}", reg.device_token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(push_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let push_res: SyncPushResponse =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(push_res.applied, 2);
        assert_eq!(push_res.latest_rev, 2);

        // 3. 验证数据库磁盘内容确实加密（不出现明文 key）
        let raw_db = std::fs::read(state.store.data_dir().join("shiguang-server.db")).unwrap();
        let raw_str = String::from_utf8_lossy(&raw_db);
        assert!(!raw_str.contains("sk-super-secret-999"));

        // 4. 增量拉取可正确解密还原
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/sync/pull?since_rev=0")
                    .header(header::AUTHORIZATION, format!("Bearer {}", reg.device_token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let pulled: SyncPullResponse =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(pulled.items.len(), 2);
        assert_eq!(pulled.items[0].payload, Some(Value::String("sk-super-secret-999".into())));

        // 5. 验证服务端拒绝直接触发归属本机设备的定时任务
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/schedules/job-local-1/run")
                    .header(header::AUTHORIZATION, format!("Bearer {}", reg.device_token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // 6. 验证签发默认 24 小时有效的短期 Web 登录链接 Token 并可免密登录
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/web-link-token")
                    .header(header::AUTHORIZATION, format!("Bearer {}", reg.device_token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let link_tok: CreateWebLinkTokenResponse =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert!(link_tok.token.starts_with("sgweb_"));
        assert_eq!(link_tok.ttl_hours, 24);

        let login_body = serde_json::to_vec(&WebLoginRequest {
            token: link_tok.token.clone(),
        })
        .unwrap();
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/web-login")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(login_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let login_res: WebLoginResponse =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert!(login_res.expires_at.is_some());

        // 7. 权限隔离：Web 免密令牌既不能签发设备导入链接，也不能直接用于注册新设备
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/device-invite")
                    .header(header::AUTHORIZATION, format!("Bearer {}", link_tok.token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        let bad_reg_body = serde_json::to_vec(&RegisterDeviceRequest {
            bootstrap_token: String::new(),
            invite_token: Some(link_tok.token.clone()),
            device_id: "win-home-02".into(),
            device_name: "家里电脑".into(),
            platform: "windows".into(),
            arch: "x86_64".into(),
        })
        .unwrap();
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/register")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(bad_reg_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // 8. 桌面设备签发一次性导入令牌，新电脑可注册一次且二次复用必被拒
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/device-invite")
                    .header(header::AUTHORIZATION, format!("Bearer {}", reg.device_token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"ttl_minutes":30}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let invite_res: CreateDeviceInviteResponse =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert!(invite_res.invite_token.starts_with("sginv_"));

        let home_reg_body = serde_json::to_vec(&RegisterDeviceRequest {
            bootstrap_token: String::new(),
            invite_token: Some(invite_res.invite_token.clone()),
            device_id: "win-home-02".into(),
            device_name: "家里电脑".into(),
            platform: "windows".into(),
            arch: "x86_64".into(),
        })
        .unwrap();
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/register")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(home_reg_body.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let home_reg: RegisterDeviceResponse =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert!(home_reg.device_token.starts_with("sgdev_"));

        let resp_replay = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/register")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(home_reg_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_replay.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn device_client_download_requires_auth_and_streams_binary() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = ServerConfig::for_test(dir.path().to_path_buf(), "boot_dl_123".into());
        cfg.public_url = Some("https://ai.zhoudw.vip/shiguang".into());
        let (app, _state) = build_app(cfg, false).unwrap();

        // Register a desktop controller device
        let reg_body = serde_json::to_vec(&RegisterDeviceRequest {
            bootstrap_token: "boot_dl_123".into(),
            invite_token: None,
            device_id: "win-ctrl-01".into(),
            device_name: "主控电脑".into(),
            platform: "windows".into(),
            arch: "x86_64".into(),
        })
        .unwrap();
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/register")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(reg_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let reg: RegisterDeviceResponse =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();

        // Anonymous download must be rejected
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/device-relay/client-download")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // Before file upload: client-info reports unavailable, create link returns 404
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/device-relay/client-info")
                    .header(header::AUTHORIZATION, format!("Bearer {}", reg.device_token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let info: Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(info["available"], Value::Bool(false));

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/device-relay/client-download-link")
                    .header(header::AUTHORIZATION, format!("Bearer {}", reg.device_token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"ttl_hours":24}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // Place fake shiguang-device.exe into downloads dir
        let dl_dir = dir.path().join("downloads");
        std::fs::create_dir_all(&dl_dir).unwrap();
        let payload = b"MZ-fake-shiguang-device-binary-payload-1234567890";
        std::fs::write(dl_dir.join("shiguang-device.exe"), payload).unwrap();

        // Issue short-lived download link
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/device-relay/client-download-link")
                    .header(header::AUTHORIZATION, format!("Bearer {}", reg.device_token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"ttl_hours":24}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let link: Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        let path = link["path"].as_str().unwrap();
        let url = link["url"].as_str().unwrap();
        assert!(path.starts_with("/api/v1/device-relay/client-download?token=sgdl_"));
        assert_eq!(url, format!("https://ai.zhoudw.vip/shiguang{path}"));
        assert_eq!(link["size_bytes"].as_u64(), Some(payload.len() as u64));

        // Download with signed token succeeds with attachment header and exact bytes
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::CONTENT_DISPOSITION)
                .and_then(|v| v.to_str().ok()),
            Some("attachment; filename=\"shiguang-device.exe\"")
        );
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(bytes.as_ref(), payload);

        // Bad token is rejected
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/device-relay/client-download?token=sgdl_invalid")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn servers_crud_masking_and_sync_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = ServerConfig::for_test(dir.path().to_path_buf(), "boot_ssh_test".into());
        let (app, state) = build_app(cfg, false).unwrap();

        // 1. 新增服务器（含明文密码）
        let create_req = serde_json::to_vec(&UpsertServerRequest {
            name: "prod-api-01".into(),
            host: "10.0.0.10".into(),
            port: 2222,
            username: "ops".into(),
            group: "prod".into(),
            tags: vec!["api".into()],
            note: "核心接口机".into(),
            auth: "password".into(),
            private_key: "".into(),
            allow_host_key_changes: false,
            secret: Some("super-ssh-pass-987".into()),
            private_key_content: None,
        })
        .unwrap();
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/servers")
                    .header(header::AUTHORIZATION, "Bearer boot_ssh_test")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(create_req))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body_bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let body_str = String::from_utf8_lossy(&body_bytes);
        // 绝不回传明文密码
        assert!(!body_str.contains("super-ssh-pass-987"));
        let created: RemoteServerSummary = serde_json::from_slice(&body_bytes).unwrap();
        assert_eq!(created.name, "prod-api-01");
        assert_eq!(created.port, 2222);
        assert!(created.has_secret);
        assert!(!created.has_private_key);

        // 2. 数据库磁盘必须静态加密（不出现明文密码）
        let raw_db = std::fs::read(state.store.data_dir().join("shiguang-server.db")).unwrap();
        assert!(!String::from_utf8_lossy(&raw_db).contains("super-ssh-pass-987"));

        // 3. 更新服务器但不传 secret → 原密码必须保留
        let upd_req = serde_json::to_vec(&UpsertServerRequest {
            name: "prod-api-01-renamed".into(),
            host: "10.0.0.10".into(),
            port: 2222,
            username: "ops".into(),
            group: "prod".into(),
            tags: vec!["api".into()],
            note: "已更新备注".into(),
            auth: "password".into(),
            private_key: "".into(),
            allow_host_key_changes: false,
            secret: None,
            private_key_content: None,
        })
        .unwrap();
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/v1/servers/{}", created.id))
                    .header(header::AUTHORIZATION, "Bearer boot_ssh_test")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(upd_req))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let updated: RemoteServerSummary =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(updated.name, "prod-api-01-renamed");
        assert!(updated.has_secret);
        let loaded = state.ssh.load_server(&created.id).unwrap();
        assert_eq!(loaded.secret.as_deref(), Some("super-ssh-pass-987"));

        // 4. 信任主机指纹 & 验证 sync/pull 可同步回桌面端
        let trust_body = serde_json::to_vec(&TrustHostKeyRequest {
            fingerprint: "SHA256:testfingerprint123".into(),
        })
        .unwrap();
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/v1/servers/{}/trust-host-key", created.id))
                    .header(header::AUTHORIZATION, "Bearer boot_ssh_test")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(trust_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let trusted: RemoteServerSummary =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(trusted.fingerprint.as_deref(), Some("SHA256:testfingerprint123"));

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/sync/pull?since_rev=0")
                    .header(header::AUTHORIZATION, "Bearer boot_ssh_test")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let pulled: SyncPullResponse =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert!(pulled
            .items
            .iter()
            .any(|i| i.namespace == SyncNamespace::Servers && i.entity_id == created.id));

        // 5. 删除服务器
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/api/v1/servers/{}", created.id))
                    .header(header::AUTHORIZATION, "Bearer boot_ssh_test")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(state.ssh.list_servers().unwrap().is_empty());
    }

    #[tokio::test]
    async fn databases_crud_masking_and_write_guard() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = ServerConfig::for_test(dir.path().to_path_buf(), "boot_db_test".into());
        let (app, state) = build_app(cfg, false).unwrap();

        // 1. 新增数据库连接（含明文密码与只读保护）
        let create_req = serde_json::to_vec(&UpsertDatabaseRequest {
            name: "prod-order-mysql".into(),
            db_type: "mysql".into(),
            env: "prod".into(),
            group: "order".into(),
            host: "127.0.0.1".into(),
            port: 3306,
            database: "orders".into(),
            username: "readonly_user".into(),
            ssl_mode: "preferred".into(),
            ssh_server_id: Some("srv-prod-01".into()),
            read_only: true,
            note: "线上订单库".into(),
            password: Some("db-super-secret-555".into()),
        })
        .unwrap();
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/databases")
                    .header(header::AUTHORIZATION, "Bearer boot_db_test")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(create_req))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        assert!(!String::from_utf8_lossy(&bytes).contains("db-super-secret-555"));
        let created: DatabaseProfileSummary = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(created.name, "prod-order-mysql");
        assert!(created.has_password);
        assert!(created.read_only);
        assert_eq!(created.ssh_server_id.as_deref(), Some("srv-prod-01"));

        // 2. 确认磁盘静态加密
        let raw_db = std::fs::read(state.store.data_dir().join("shiguang-server.db")).unwrap();
        assert!(!String::from_utf8_lossy(&raw_db).contains("db-super-secret-555"));

        // 3. 只读库必须拦截写操作 SQL（在连库之前即被闸门拒绝）
        let write_req = serde_json::to_vec(&DbQueryRequest {
            sql: "UPDATE orders SET status='paid' WHERE id=1".into(),
            database: None,
            max_rows: 100,
            timeout_secs: 10,
            allow_write: true,
            allow_dangerous: false,
        })
        .unwrap();
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/v1/databases/{}/query", created.id))
                    .header(header::AUTHORIZATION, "Bearer boot_db_test")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(write_req))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let err_body = resp.into_body().collect().await.unwrap().to_bytes();
        assert!(String::from_utf8_lossy(&err_body).contains("只读保护"));

        // 4. 删除数据库连接
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/api/v1/databases/{}", created.id))
                    .header(header::AUTHORIZATION, "Bearer boot_db_test")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(state.db.list_databases().unwrap().is_empty());
    }

    #[tokio::test]
    async fn workspaces_overview_enriches_servers_and_databases() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = ServerConfig::for_test(dir.path().to_path_buf(), "boot_ws_test".into());
        let (app, state) = build_app(cfg, false).unwrap();

        // 创建 1 台服务器 + 1 个数据库
        let srv = state
            .ssh
            .create_server(UpsertServerRequest {
                name: "order-api-01".into(),
                host: "10.1.0.5".into(),
                port: 22,
                username: "ops".into(),
                group: "prod".into(),
                auth: "password".into(),
                secret: Some("pass".into()),
                ..Default::default()
            })
            .unwrap();
        let db = state
            .db
            .create_database(UpsertDatabaseRequest {
                name: "order-mysql-prod".into(),
                db_type: "mysql".into(),
                env: "prod".into(),
                host: "127.0.0.1".into(),
                port: 3306,
                database: "orders".into(),
                username: "ro".into(),
                read_only: true,
                ..Default::default()
            })
            .unwrap();

        // 推送关联了这两者的工作区
        let ws = SyncedWorkspace {
            name: "订单中心".into(),
            aliases: vec!["order".into(), "订单".into()],
            summary: "核心订单交易服务".into(),
            deploy: "systemd".into(),
            rules: vec!["改库前必须审批".into()],
            notes: vec![],
            servers: vec![WorkspaceServerLink {
                server_id: srv.id.clone(),
                role: "prod-api".into(),
                service_name: "order-service".into(),
                log_path: "/var/log/order/app.log".into(),
                restart_cmd: "systemctl restart order-service".into(),
            }],
            databases: vec![WorkspaceDatabaseLink {
                database_id: db.id.clone(),
                role: "prod-main".into(),
                note: "主订单库".into(),
            }],
        };
        let push_body = serde_json::to_vec(&SyncPushRequest {
            device_id: "win-pc".into(),
            force_overwrite: true,
            mutations: vec![SyncMutation {
                namespace: SyncNamespace::Workspaces,
                entity_id: ws.name.clone(),
                op: SyncOp::Upsert,
                payload: Some(serde_json::to_value(&ws).unwrap()),
                updated_at: "2026-12-28T10:00:00Z".into(),
            }],
        })
        .unwrap();
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/sync/push")
                    .header(header::AUTHORIZATION, "Bearer boot_ws_test")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(push_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // 查询 GET /api/v1/workspaces，验证富化字段
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/workspaces")
                    .header(header::AUTHORIZATION, "Bearer boot_ws_test")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let list: Vec<WorkspaceOverview> =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "订单中心");
        assert_eq!(list[0].servers[0].server_name, "order-api-01");
        assert_eq!(list[0].servers[0].link.restart_cmd, "systemctl restart order-service");
        assert_eq!(list[0].databases[0].database_name, "order-mysql-prod");
        assert!(list[0].databases[0].read_only);
    }
}
