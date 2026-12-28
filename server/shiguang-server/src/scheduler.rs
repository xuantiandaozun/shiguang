use crate::agent::AgentRuntime;
use crate::store::now_iso;
use chrono::{DateTime, Utc};
use serde_json::json;
use shiguang_protocol::*;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::time::{interval, Duration};

/// 服务端 7×24 定时任务调度器：严格只执行 `execution_target == ExecutionTarget::Server` 的任务，
/// 绝不抢跑绑定到指定本机设备（`LocalDevice`）的任务。
pub fn spawn_server_scheduler(runtime: Arc<AgentRuntime>) {
    let running: Arc<Mutex<HashMap<String, bool>>> = Arc::new(Mutex::new(HashMap::new()));
    tokio::spawn(async move {
        let mut ticker = interval(Duration::from_secs(20));
        loop {
            ticker.tick().await;
            if let Err(e) = tick_once(&runtime, &running).await {
                tracing::warn!("服务端定时调度轮询失败: {e}");
            }
        }
    });
}

async fn tick_once(
    runtime: &Arc<AgentRuntime>,
    running: &Arc<Mutex<HashMap<String, bool>>>,
) -> anyhow::Result<()> {
    let now = Utc::now();
    let rows = runtime
        .store
        .list_namespace_active(SyncNamespace::ScheduledJobs)?;
    for (_id, val, _ts) in rows {
        let Ok(mut job) = serde_json::from_value::<ScheduledJob>(val) else {
            continue;
        };
        if !job.enabled || job.execution_target != ExecutionTarget::Server {
            continue;
        }
        let next_dt = job
            .next_run_at
            .as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&Utc));

        let Some(due_dt) = next_dt else {
            // 首次初始化 next_run_at
            if let Ok(next) = next_cron_run_utc(&job.cron_expr, &job.timezone, now) {
                job.next_run_at = Some(next.to_rfc3339());
                job.updated_at = now_iso();
                persist_job_update(runtime, &job);
            }
            continue;
        };

        if due_dt > now {
            continue;
        }
        {
            let mut lock = running.lock().unwrap();
            if lock.contains_key(&job.id) {
                continue;
            }
            lock.insert(job.id.clone(), true);
        }

        // 先推进下一次运行时间，避免重复触发
        if let Ok(next) = next_cron_run_utc(&job.cron_expr, &job.timezone, now) {
            job.next_run_at = Some(next.to_rfc3339());
        }
        job.last_run_at = Some(now_iso());
        job.run_count += 1;
        job.updated_at = now_iso();
        persist_job_update(runtime, &job);

        let rt = runtime.clone();
        let running_ref = running.clone();
        tokio::spawn(async move {
            let run_id = format!("run_{}", uuid::Uuid::new_v4().simple());
            let started = now_iso();
            let mut rec = JobRunRecord {
                id: run_id.clone(),
                job_id: job.id.clone(),
                job_name: job.name.clone(),
                runner_type: "server".into(),
                device_id: "server".into(),
                status: "running".into(),
                summary: "执行中...".into(),
                output: String::new(),
                started_at: started,
                finished_at: None,
            };
            let _ = rt.store.record_job_run(&rec);

            let (status, summary, output) = rt.run_scheduled_prompt(&job, &rec).await;
            rec.status = status;
            rec.summary = summary;
            rec.output = output;
            rec.finished_at = Some(now_iso());
            let _ = rt.store.record_job_run(&rec);
            let _ = rt.ws_tx.send(WsServerEvent::JobRunReported {
                run: rec.clone(),
            });

            if matches!(job.notify_policy, NotifyPolicy::Webhook)
                || (matches!(job.notify_policy, NotifyPolicy::OnFailure) && rec.status != "success")
            {
                if let Some(ref url) = job.webhook_url {
                    if url.starts_with("http://") || url.starts_with("https://") {
                        let payload = json!({
                            "msg_type": "text",
                            "content": { "text": format!("【拾光服务端定时任务】{}\n状态：{}\n摘要：{}", job.name, rec.status, rec.summary) },
                            "job_id": job.id,
                            "job_name": job.name,
                            "status": rec.status,
                            "summary": rec.summary
                        });
                        let _ = rt.http.post(url).json(&payload).send().await;
                    }
                }
            }

            running_ref.lock().unwrap().remove(&job.id);
        });
    }
    Ok(())
}

pub fn trigger_server_job_now(runtime: Arc<AgentRuntime>, job: ScheduledJob) -> String {
    let run_id = format!("run_{}", uuid::Uuid::new_v4().simple());
    let started = now_iso();
    let rec = JobRunRecord {
        id: run_id.clone(),
        job_id: job.id.clone(),
        job_name: job.name.clone(),
        runner_type: "server".into(),
        device_id: "server".into(),
        status: "running".into(),
        summary: "手动触发执行中...".into(),
        output: String::new(),
        started_at: started,
        finished_at: None,
    };
    let _ = runtime.store.record_job_run(&rec);
    let rt = runtime.clone();
    tokio::spawn(async move {
        let mut r = rec;
        let (status, summary, output) = rt.run_scheduled_prompt(&job, &r).await;
        r.status = status;
        r.summary = summary;
        r.output = output;
        r.finished_at = Some(now_iso());
        let _ = rt.store.record_job_run(&r);
        let _ = rt.ws_tx.send(WsServerEvent::JobRunReported { run: r });
    });
    run_id
}

fn persist_job_update(runtime: &Arc<AgentRuntime>, job: &ScheduledJob) {
    let req = SyncPushRequest {
        device_id: "server".into(),
        force_overwrite: true,
        mutations: vec![SyncMutation {
            namespace: SyncNamespace::ScheduledJobs,
            entity_id: job.id.clone(),
            op: SyncOp::Upsert,
            payload: serde_json::to_value(job).ok(),
            updated_at: job.updated_at.clone(),
        }],
    };
    if let Ok((resp, dirty)) = runtime.store.push_mutations(&req) {
        let _ = runtime.ws_tx.send(WsServerEvent::SyncDirty {
            latest_rev: resp.latest_rev,
            namespaces: dirty,
            source_device_id: "server".into(),
        });
    }
}
