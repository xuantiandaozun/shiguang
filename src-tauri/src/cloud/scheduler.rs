//! 桌面端定时任务调度器：
//! - 严格只调度 `execution_target == ExecutionTarget::LocalDevice` 且绑定本机 `device_id` 的任务；
//! - `execution_target == ExecutionTarget::Server` 的任务由服务端 7×24 执行，本地绝不抢跑；
//! - 支持 IANA 时区（默认 Asia/Shanghai）与漏跑补偿策略（skip / run_once_on_online / notify_missed）；
//! - 本机执行结果摘要同时上报服务端（处于服务端模式时），便于 Web 端统一查看。

use crate::cloud::sync::{enqueue_mutation, now_iso};
use crate::cloud::{is_server_mode, load_config, normalize_server_url};
use anyhow::{anyhow, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use shiguang_protocol::*;
use tauri::{AppHandle, Emitter, Manager};
use tokio::time::{interval, Duration};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduledJobsView {
    pub current_device_id: String,
    pub current_device_name: String,
    pub app_mode: String,
    pub jobs: Vec<ScheduledJob>,
    pub runs: Vec<JobRunRecord>,
}

pub fn spawn_local_scheduler(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let mut ticker = interval(Duration::from_secs(20));
        loop {
            ticker.tick().await;
            if let Err(e) = tick_local(&app).await {
                log::warn!("本机定时任务调度异常: {e}");
            }
        }
    });
}

async fn tick_local(app: &AppHandle) -> Result<()> {
    let now = Utc::now();
    let (my_device_id, jobs) = {
        let state = app.state::<crate::AppState>();
        let cfg = load_config(&state.db);
        let jobs: Vec<ScheduledJob> = state
            .db
            .list_cloud_scheduled_jobs()?
            .into_iter()
            .filter_map(|(_, raw, _)| serde_json::from_str::<ScheduledJob>(&raw).ok())
            .collect();
        (cfg.device_id, jobs)
    };

    for mut job in jobs {
        // 关键隔离：归属服务端的任务本机永不执行
        if !job.enabled || job.execution_target != ExecutionTarget::LocalDevice {
            continue;
        }
        if let Some(ref target) = job.target_device_id {
            if !target.trim().is_empty() && target != &my_device_id {
                continue;
            }
        }

        let next_dt = job
            .next_run_at
            .as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&Utc));

        let Some(due_dt) = next_dt else {
            if let Ok(next) = next_cron_run_utc(&job.cron_expr, &job.timezone, now) {
                job.next_run_at = Some(next.to_rfc3339());
                job.updated_at = now_iso();
                persist_job_local_and_sync(app, &job)?;
            }
            continue;
        };

        if due_dt > now {
            continue;
        }

        // 超过 5 分钟视作关机/离线漏跑，按 misfire_policy 处理
        let overdue_secs = (now - due_dt).num_seconds();
        if let Ok(next) = next_cron_run_utc(&job.cron_expr, &job.timezone, now) {
            job.next_run_at = Some(next.to_rfc3339());
        }

        if overdue_secs > 300 {
            match job.misfire_policy {
                MisfirePolicy::Skip => {
                    job.updated_at = now_iso();
                    persist_job_local_and_sync(app, &job)?;
                    continue;
                }
                MisfirePolicy::NotifyMissed => {
                    job.updated_at = now_iso();
                    persist_job_local_and_sync(app, &job)?;
                    let run = JobRunRecord {
                        id: format!("run_{}", uuid::Uuid::new_v4().simple()),
                        job_id: job.id.clone(),
                        job_name: job.name.clone(),
                        runner_type: "local_device".into(),
                        device_id: my_device_id.clone(),
                        status: "missed".into(),
                        summary: format!("本机离线错过了预定触发时间（{}）", due_dt.to_rfc3339()),
                        output: String::new(),
                        started_at: now_iso(),
                        finished_at: Some(now_iso()),
                    };
                    record_and_report_run(app, &run).await;
                    crate::notify_user(app, "拾光定时任务已错过", &format!("「{}」因本机未运行而错过执行", job.name));
                    continue;
                }
                MisfirePolicy::RunOnceOnOnline => { /* 继续补跑一次 */ }
            }
        }

        job.last_run_at = Some(now_iso());
        job.run_count += 1;
        job.updated_at = now_iso();
        persist_job_local_and_sync(app, &job)?;

        execute_local_job(app, &job, &my_device_id).await;
    }

    Ok(())
}

async fn execute_local_job(app: &AppHandle, job: &ScheduledJob, device_id: &str) {
    let run_id = format!("run_{}", uuid::Uuid::new_v4().simple());
    let started = now_iso();
    let msg = format!(
        "【本机定时任务触发】{}\n{}\n\n请在本机执行并给出简明结果：\n{}",
        job.name, job.description, job.prompt
    );

    let session_id = {
        let state = app.state::<crate::AppState>();
        state
            .db
            .get_setting("current_session_id")
            .ok()
            .flatten()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(1)
    };

    crate::chat_queue::post_event(app, session_id, &msg);
    if matches!(job.notify_policy, NotifyPolicy::AlwaysDesktop) {
        crate::notify_user(app, "本机定时任务已触发", &format!("正在执行「{}」", job.name));
    }

    let run = JobRunRecord {
        id: run_id,
        job_id: job.id.clone(),
        job_name: job.name.clone(),
        runner_type: "local_device".into(),
        device_id: device_id.to_string(),
        status: "success".into(),
        summary: format!("已投递至本机会话 #{session_id} 执行"),
        output: msg,
        started_at: started,
        finished_at: Some(now_iso()),
    };
    record_and_report_run(app, &run).await;
}

async fn record_and_report_run(app: &AppHandle, run: &JobRunRecord) {
    let (cfg, client) = {
        let state = app.state::<crate::AppState>();
        if let Ok(raw) = serde_json::to_string(run) {
            let _ = state
                .db
                .save_cloud_job_run(&run.id, &run.job_id, &raw, &run.started_at);
        }
        (load_config(&state.db), state.cloud.http.clone())
    };
    let _ = app.emit("cloud-schedules-changed", ());

    if cfg.app_mode == "server" && !cfg.server_url.is_empty() && !cfg.device_token.is_empty() {
        let url = normalize_server_url(&cfg.server_url);
        let _ = client
            .post(format!("{url}/api/v1/schedules/runs"))
            .bearer_auth(&cfg.device_token)
            .json(run)
            .send()
            .await;
    }
}

pub async fn list_jobs_and_runs(app: &AppHandle) -> Result<ScheduledJobsView> {
    let (cfg, jobs, mut runs, client) = {
        let state = app.state::<crate::AppState>();
        let cfg = load_config(&state.db);
        let jobs: Vec<ScheduledJob> = state
            .db
            .list_cloud_scheduled_jobs()?
            .into_iter()
            .filter_map(|(_, raw, _)| serde_json::from_str::<ScheduledJob>(&raw).ok())
            .collect();
        let runs: Vec<JobRunRecord> = state
            .db
            .list_cloud_job_runs(None, 40)?
            .into_iter()
            .filter_map(|raw| serde_json::from_str::<JobRunRecord>(&raw).ok())
            .collect();
        (cfg, jobs, runs, state.cloud.http.clone())
    };

    if cfg.app_mode == "server" && !cfg.server_url.is_empty() && !cfg.device_token.is_empty() {
        let url = normalize_server_url(&cfg.server_url);
        if let Ok(resp) = client
            .get(format!("{url}/api/v1/schedules/runs?limit=40"))
            .bearer_auth(&cfg.device_token)
            .send()
            .await
        {
            if let Ok(remote_runs) = resp.json::<Vec<JobRunRecord>>().await {
                let mut seen: std::collections::HashSet<String> =
                    runs.iter().map(|r| r.id.clone()).collect();
                for rr in remote_runs {
                    if seen.insert(rr.id.clone()) {
                        runs.push(rr);
                    }
                }
                runs.sort_by(|a, b| b.started_at.cmp(&a.started_at));
                runs.truncate(50);
            }
        }
    }

    Ok(ScheduledJobsView {
        current_device_id: cfg.device_id,
        current_device_name: cfg.device_name,
        app_mode: cfg.app_mode,
        jobs,
        runs,
    })
}

pub async fn save_scheduled_job(app: &AppHandle, mut job: ScheduledJob) -> Result<ScheduledJob> {
    if job.name.trim().is_empty() || job.prompt.trim().is_empty() {
        anyhow::bail!("定时任务名称和执行提示词不能为空");
    }
    if job.timezone.trim().is_empty() {
        job.timezone = "Asia/Shanghai".into();
    }
    // 校验 Cron 表达式并计算下一次触发时间
    let next = next_cron_run_utc(&job.cron_expr, &job.timezone, Utc::now())
        .map_err(|e| anyhow!("Cron 表达式无效: {e}"))?;
    job.next_run_at = Some(next.to_rfc3339());

    let cfg = {
        let state = app.state::<crate::AppState>();
        load_config(&state.db)
    };
    if job.id.trim().is_empty() {
        job.id = format!("job_{}", uuid::Uuid::new_v4().simple());
        job.created_at = now_iso();
    }
    if job.execution_target == ExecutionTarget::LocalDevice
        && job.target_device_id.as_deref().unwrap_or("").trim().is_empty()
    {
        job.target_device_id = Some(cfg.device_id);
        job.target_device_name = Some(cfg.device_name);
    }
    job.updated_at = now_iso();

    persist_job_local_and_sync(app, &job)?;
    let _ = crate::cloud::sync::flush_outbox(app).await;
    Ok(job)
}

pub async fn delete_scheduled_job(app: &AppHandle, job_id: &str) -> Result<()> {
    {
        let state = app.state::<crate::AppState>();
        state.db.delete_cloud_scheduled_job(job_id)?;
    }
    enqueue_mutation(app, SyncNamespace::ScheduledJobs, job_id, SyncOp::Delete, None);
    let _ = crate::cloud::sync::flush_outbox(app).await;
    let _ = app.emit("cloud-schedules-changed", ());
    Ok(())
}

pub async fn run_job_now(app: &AppHandle, job_id: &str) -> Result<String> {
    let (job, cfg, client) = {
        let state = app.state::<crate::AppState>();
        let job = state
            .db
            .list_cloud_scheduled_jobs()?
            .into_iter()
            .filter_map(|(_, raw, _)| serde_json::from_str::<ScheduledJob>(&raw).ok())
            .find(|j| j.id == job_id)
            .ok_or_else(|| anyhow!("定时任务不存在"))?;
        (job, load_config(&state.db), state.cloud.http.clone())
    };

    match job.execution_target {
        ExecutionTarget::Server => {
            if !is_server_mode(&app.state::<crate::AppState>().db) {
                anyhow::bail!("该任务归属服务端执行，当前未处于服务端模式");
            }
            let url = normalize_server_url(&cfg.server_url);
            let resp = client
                .post(format!("{url}/api/v1/schedules/{job_id}/run"))
                .bearer_auth(&cfg.device_token)
                .send()
                .await?;
            if !resp.status().is_success() {
                let text = resp.text().await.unwrap_or_default();
                anyhow::bail!("服务端触发失败: {text}");
            }
            let v: serde_json::Value = resp.json().await?;
            Ok(v.get("run_id")
                .and_then(|x| x.as_str())
                .unwrap_or("ok")
                .to_string())
        }
        ExecutionTarget::LocalDevice => {
            execute_local_job(app, &job, &cfg.device_id).await;
            Ok("local-triggered".into())
        }
    }
}

fn persist_job_local_and_sync(app: &AppHandle, job: &ScheduledJob) -> Result<()> {
    let val = serde_json::to_value(job)?;
    {
        let state = app.state::<crate::AppState>();
        state
            .db
            .save_cloud_scheduled_job(&job.id, &val.to_string(), &job.updated_at)?;
    }
    enqueue_mutation(
        app,
        SyncNamespace::ScheduledJobs,
        &job.id,
        SyncOp::Upsert,
        Some(&val),
    );
    let _ = app.emit("cloud-schedules-changed", ());
    Ok(())
}
