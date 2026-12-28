pub mod agent;
pub mod api;
pub mod cli_mgr;
pub mod config;
pub mod crypto;
mod device_relay;
mod feishu;
pub mod llm;
pub mod scheduler;
pub mod store;
pub mod web_assets;

use crate::agent::AgentRuntime;
use crate::api::{build_router, ServerState};
use crate::cli_mgr::CliManager;
use crate::config::ServerConfig;
use crate::crypto::Vault;
use crate::scheduler::spawn_server_scheduler;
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
    let agent = Arc::new(AgentRuntime::new(
        store.clone(),
        cli.clone(),
        ws_tx.clone(),
        config.max_concurrent_tasks,
    ));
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
}
