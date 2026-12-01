//! 通用后台异步工具任务管理：
//! 耗时较长的内置工具（如全盘索引汇总/搜索、NTFS 索引重建等）先在前台短暂等待；
//! 若很快结束就直接返回结果；若超过宽限时间、用户发来新消息或点击「转后台」，
//! 则自动脱离当前对话在后台继续跑，跑完后通过 chat_queue::post_event 自动发【后台通知】唤醒 AI。
//! 若用户点击「停止」且任务尚未脱离，则立即触发 CancellationToken（含 SQLite InterruptHandle）。

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Result};
use serde::Serialize;
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Serialize)]
pub struct BgJobInfo {
    pub id: String,
    pub label: String,
    pub status: String,
    pub started_at: String,
}

struct BgJobEntry {
    info: BgJobInfo,
    cancel: CancellationToken,
    detached: Arc<AtomicBool>,
    session_id: i64,
    origin_turn_seq: u64,
    dedup_key: Option<String>,
}

pub struct BgJobHub {
    seq: AtomicU64,
    jobs: Arc<Mutex<HashMap<String, BgJobEntry>>>,
}

impl Default for BgJobHub {
    fn default() -> Self {
        Self::new()
    }
}

impl BgJobHub {
    pub fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            jobs: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, BgJobEntry>> {
        self.jobs.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn list_running(&self) -> Vec<BgJobInfo> {
        let mut out: Vec<BgJobInfo> = self
            .lock()
            .values()
            .filter(|e| e.info.status == "running")
            .map(|e| e.info.clone())
            .collect();
        out.sort_by(|a, b| b.started_at.cmp(&a.started_at));
        out
    }

    /// 停止所有尚未脱离的（前台等待中）任务，不影响已转入后台异步运行的任务。
    pub fn cancel_attached(&self) {
        for entry in self.lock().values() {
            if !entry.detached.load(Ordering::SeqCst) {
                entry.cancel.cancel();
            }
        }
    }

    /// 仅停止指定会话中尚未脱离的（前台等待中）任务，避免多窗口互相打断。
    pub fn cancel_attached_for_session(&self, session_id: i64) {
        for entry in self.lock().values() {
            if entry.session_id == session_id && !entry.detached.load(Ordering::SeqCst) {
                entry.cancel.cancel();
            }
        }
    }

    pub fn stop(&self, app: &AppHandle, id: &str) -> Result<()> {
        let entry = {
            let jobs = self.lock();
            jobs.get(id)
                .map(|e| e.cancel.clone())
                .ok_or_else(|| anyhow!("后台任务不存在: {id}"))?
        };
        entry.cancel();
        let _ = app.emit("bg-jobs-changed", ());
        Ok(())
    }

    pub fn count_running_in_turn(&self, session_id: i64, turn_seq: u64, exclude_id: &str) -> usize {
        self.lock()
            .iter()
            .filter(|(id, e)| {
                id.as_str() != exclude_id
                    && e.info.status == "running"
                    && e.detached.load(Ordering::SeqCst)
                    && e.session_id == session_id
                    && e.origin_turn_seq == turn_seq
            })
            .count()
    }

    /// 执行一个可能耗时的异步工具任务：
    /// - 若同会话已有相同 `dedup_key` 的在跑任务，自动取消并取代旧任务，避免旧任务晚到触发重复回调；
    /// - 在 `grace_secs` 内完成：直接返回原工具结果；
    /// - 期间用户点击停止：立刻取消 `job_cancel` 并返回错误；
    /// - 期间用户发来新消息、点击「转后台」，或超过 `grace_secs`（仅聊天会话 `session_id > 0`）：
    ///   立刻脱离并转为后台异步运行，完成后自动发【后台通知】唤醒 AI（同批其他任务在跑时自动合并）。
    pub async fn run_or_background<F, Fut, N>(
        &self,
        app: &AppHandle,
        session_id: i64,
        label: String,
        dedup_key: Option<String>,
        grace_secs: u64,
        parent_cancel: &CancellationToken,
        work: F,
        format_notice: N,
    ) -> Result<Value>
    where
        F: FnOnce(CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = Result<Value>> + Send + 'static,
        N: FnOnce(&Result<Value>) -> String + Send + 'static,
    {
        let origin_turn_seq = app
            .state::<crate::AppState>()
            .chat_queue
            .user_turn_seq(session_id);
        // 取代同会话里相同 dedup_key 的旧任务（如重复发起同盘汇总或 MFT 重建），旧任务被取消且不再回调。
        if let Some(ref key) = dedup_key {
            let to_cancel: Vec<CancellationToken> = {
                let mut map = self.lock();
                let ids: Vec<String> = map
                    .iter()
                    .filter(|(_, e)| {
                        e.session_id == session_id
                            && e.dedup_key.as_deref() == Some(key.as_str())
                    })
                    .map(|(k, _)| k.clone())
                    .collect();
                ids.into_iter()
                    .filter_map(|k| map.remove(&k).map(|e| e.cancel))
                    .collect()
            };
            for c in to_cancel {
                c.cancel();
            }
        }

        let id = format!("bg-{}", self.seq.fetch_add(1, Ordering::SeqCst) + 1);
        let job_cancel = CancellationToken::new();
        let detached = Arc::new(AtomicBool::new(false));
        let notify_session = Arc::new(Mutex::new(None::<i64>));
        let info = BgJobInfo {
            id: id.clone(),
            label: label.clone(),
            status: "running".into(),
            started_at: crate::db::now_str(),
        };
        self.lock().insert(
            id.clone(),
            BgJobEntry {
                info,
                cancel: job_cancel.clone(),
                detached: detached.clone(),
                session_id,
                origin_turn_seq,
                dedup_key,
            },
        );
        let _ = app.emit("bg-jobs-changed", ());

        let (tx, mut rx) = oneshot::channel::<Result<Value>>();
        let jobs_map = Arc::clone(&self.jobs);
        let app_bg = app.clone();
        let id_bg = id.clone();
        let cancel_bg = job_cancel.clone();
        let detached_bg = detached.clone();
        let notify_bg = notify_session.clone();
        tauri::async_runtime::spawn(async move {
            let res = work(cancel_bg.clone()).await;
            let was_cancelled = cancel_bg.is_cancelled();
            let sid = {
                let mut map = jobs_map.lock().unwrap_or_else(|e| e.into_inner());
                let still_present = map.remove(&id_bg).is_some();
                if still_present && detached_bg.load(Ordering::SeqCst) && !was_cancelled {
                    notify_bg.lock().unwrap_or_else(|e| e.into_inner()).take()
                } else {
                    None
                }
            };
            let _ = app_bg.emit("bg-jobs-changed", ());
            if let Some(sid) = sid {
                let urgent = res.is_err();
                let siblings_running = crate::chat_queue::count_running_siblings(
                    &app_bg,
                    sid,
                    origin_turn_seq,
                    &id_bg,
                );
                let notice = format_notice(&res);
                crate::chat_queue::post_event_with_meta(
                    &app_bg,
                    crate::chat_queue::BgEvent {
                        session_id: sid,
                        origin_turn_seq,
                        urgent,
                        siblings_running,
                        text: notice,
                    },
                );
            } else {
                let _ = tx.send(res);
            }
        });

        let detach_base = app.state::<crate::AppState>().chat_queue.detach_seq(session_id);
        let auto_grace = async {
            if session_id > 0 && grace_secs > 0 {
                tokio::time::sleep(std::time::Duration::from_secs(grace_secs)).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let state = app.state::<crate::AppState>();
        tokio::select! {
            biased;
            _ = parent_cancel.cancelled() => {
                job_cancel.cancel();
                self.lock().remove(&id);
                let _ = app.emit("bg-jobs-changed", ());
                Err(anyhow!("已中断"))
            }
            res = &mut rx => {
                match res {
                    Ok(v) => v,
                    Err(_) => Err(anyhow!("后台任务意外退出")),
                }
            }
            reason = state.chat_queue.wait_interrupted(session_id, detach_base) => {
                if let Some(res) = rx.try_recv().ok() {
                    return res;
                }
                *notify_session.lock().unwrap_or_else(|e| e.into_inner()) = Some(session_id);
                detached.store(true, Ordering::SeqCst);
                let _ = app.emit("bg-jobs-changed", ());
                let note = match reason {
                    crate::chat_queue::WaitInterrupt::Detached => format!(
                        "用户已将「{label}」（{id}）切到后台异步运行，完成后系统会自动发来【后台通知】并附带结果唤醒你。不要再重复调用；请简短告知用户任务已在后台继续、完成后会自动通知，然后结束本次回复。"
                    ),
                    crate::chat_queue::WaitInterrupt::UserMessage => format!(
                        "用户发来了新消息，耗时任务「{label}」（{id}）已自动转入后台异步运行，完成后系统会自动发来【后台通知】并附带结果唤醒你。不要再重复调用它，先直接回应用户的新消息即可。"
                    ),
                };
                Ok(json!({
                    "ok": true,
                    "job_id": id,
                    "label": label,
                    "status": "running",
                    "backgrounded": true,
                    "notify": true,
                    "note": note,
                }))
            }
            _ = auto_grace => {
                if let Some(res) = rx.try_recv().ok() {
                    return res;
                }
                *notify_session.lock().unwrap_or_else(|e| e.into_inner()) = Some(session_id);
                detached.store(true, Ordering::SeqCst);
                let _ = app.emit("bg-jobs-changed", ());
                Ok(json!({
                    "ok": true,
                    "job_id": id,
                    "label": label,
                    "status": "running",
                    "backgrounded": true,
                    "notify": true,
                    "note": format!(
                        "「{label}」（{id}）耗时较长，已自动转入后台异步运行（不阻塞当前对话）。完成后系统会自动发来【后台通知】并附带结果唤醒你继续分析。现在简短告诉用户任务已在后台运行、完成后会自动通知，然后立即结束本次回复，不要再重复调用或等待。"
                    ),
                }))
            }
        }
    }
}
