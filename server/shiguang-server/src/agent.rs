use crate::cli_mgr::CliManager;
use crate::crypto::sha256_hex;
use crate::db_mgr::DbManager;
use crate::feishu::context::FeishuTurnPlan;
use crate::llm::{resolve_llm_config, stream_chat_completion};
use crate::ssh_mgr::SshManager;
use crate::store::{now_iso, Store};
use anyhow::Result;
use serde_json::{json, Value};
use shiguang_protocol::*;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, Semaphore};
use tokio_util::sync::CancellationToken;

pub(crate) const DIRECT_CHAT_MAX_TOOL_ROUNDS: usize = 64;

pub(crate) struct FeishuTurnOutput {
    pub answer: String,
    pub assistant_chat_msg_id: i64,
    pub paused_for_continue: bool,
}

pub struct AgentRuntime {
    pub store: Arc<Store>,
    pub cli: Arc<CliManager>,
    pub ssh: Arc<SshManager>,
    pub db: Arc<DbManager>,
    pub http: reqwest::Client,
    llm_http: reqwest::Client,
    pub ws_tx: broadcast::Sender<WsServerEvent>,
    pub(crate) feishu_replies: broadcast::Sender<(String, String)>,
    pending_feishu_asks: Mutex<HashSet<String>>,
    slots: Arc<Semaphore>,
    cancels: Mutex<HashMap<String, CancellationToken>>,
}

impl AgentRuntime {
    pub fn new(
        store: Arc<Store>,
        cli: Arc<CliManager>,
        ssh: Arc<SshManager>,
        db: Arc<DbManager>,
        ws_tx: broadcast::Sender<WsServerEvent>,
        max_concurrent_tasks: usize,
    ) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(15))
            .timeout(std::time::Duration::from_secs(60))
            .build()
            .expect("init reqwest client");
        // 流式大模型请求不能用整请求硬超时（长思考/长输出容易超 180s），改用空闲读超时。
        let llm_http = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(20))
            .read_timeout(std::time::Duration::from_secs(180))
            .build()
            .expect("init llm reqwest client");
        Self {
            store,
            cli,
            ssh,
            db,
            http,
            llm_http,
            ws_tx,
            feishu_replies: broadcast::channel(32).0,
            pending_feishu_asks: Mutex::new(HashSet::new()),
            slots: Arc::new(Semaphore::new(max_concurrent_tasks)),
            cancels: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn register_feishu_ask(&self, msg_id: String) {
        self.pending_feishu_asks.lock().unwrap().insert(msg_id);
    }

    pub(crate) fn unregister_feishu_ask(&self, msg_id: &str) {
        self.pending_feishu_asks.lock().unwrap().remove(msg_id);
    }

    pub(crate) fn is_pending_feishu_ask(&self, msg_id: &str) -> bool {
        self.pending_feishu_asks.lock().unwrap().contains(msg_id)
    }

    pub fn active_task_count(&self) -> usize {
        self.cancels.lock().unwrap().len()
    }

    pub fn cancel_task(&self, task_id: &str) -> bool {
        if let Some(tok) = self.cancels.lock().unwrap().remove(task_id) {
            tok.cancel();
            let _ = self.store.save_task_state(
                task_id,
                "cancelled",
                None,
                Some("任务已被用户取消"),
                None,
                None,
            );
            true
        } else {
            false
        }
    }

    pub fn spawn_delegated_task(self: &Arc<Self>, task_id: String) {
        let rt = self.clone();
        let cancel = CancellationToken::new();
        self.cancels
            .lock()
            .unwrap()
            .insert(task_id.clone(), cancel.clone());
        tokio::spawn(async move {
            let permit = tokio::select! {
                _ = cancel.cancelled() => return,
                p = rt.slots.clone().acquire_owned() => p.ok(),
            };
            let Some(_permit) = permit else {
                rt.cancels.lock().unwrap().remove(&task_id);
                return;
            };
            if let Err(e) = rt.run_delegated_task(&task_id, &cancel).await {
                if !cancel.is_cancelled() {
                    let msg = e.to_string();
                    let _ = rt.store.save_task_state(
                        &task_id,
                        "error",
                        None,
                        Some(&msg),
                        None,
                        None,
                    );
                    let _ = rt
                        .store
                        .append_task_message(&task_id, "system", &format!("执行失败：{msg}"), "{}");
                    if let Ok((task, _, _, _, _)) = rt.store.load_task_runtime(&task_id) {
                        let _ = rt.ws_tx.send(WsServerEvent::TaskUpdated {
                            task_id: task.id,
                            origin_device_id: task.origin_device_id,
                            origin_session_id: task.origin_session_id,
                            status: "error".into(),
                            summary: msg,
                        });
                    }
                }
            }
            rt.cancels.lock().unwrap().remove(&task_id);
        });
    }

    async fn run_delegated_task(&self, task_id: &str, cancel: &CancellationToken) -> Result<()> {
        let (task, snapshot, policy, model_override, mut model_msgs) =
            self.store.load_task_runtime(task_id)?;
        let llm_cfg = resolve_llm_config(
            &self.store,
            if model_override.is_empty() {
                None
            } else {
                Some(model_override.as_str())
            },
        )?;

        self.store
            .save_task_state(task_id, "running", None, None, None, None)?;
        let _ = self.ws_tx.send(WsServerEvent::TaskUpdated {
            task_id: task.id.clone(),
            origin_device_id: task.origin_device_id.clone(),
            origin_session_id: task.origin_session_id,
            status: "running".into(),
            summary: format!("开始执行：{}", task.title),
        });

        if model_msgs.is_empty() {
            model_msgs.push(json!({
                "role": "system",
                "content": self.build_system_prompt(true, snapshot.as_ref())
            }));
            if let Some(ref snap) = snapshot {
                model_msgs.push(json!({
                    "role": "user",
                    "content": render_context_snapshot(snap, &task.goal)
                }));
            } else {
                model_msgs.push(json!({
                    "role": "user",
                    "content": format!("任务目标：\n{}", task.goal)
                }));
            }
        }

        let tools = server_tool_definitions(true, false, &policy);
        let max_rounds = policy.max_rounds.clamp(1, 64);

        for _round in 0..max_rounds {
            if cancel.is_cancelled() {
                return Ok(());
            }
            let ws_tx = self.ws_tx.clone();
            let tid = task_id.to_string();
            let resp = stream_chat_completion(
                &self.llm_http,
                &llm_cfg,
                &model_msgs,
                Some(&tools),
                |kind, text| {
                    let _ = ws_tx.send(WsServerEvent::TaskStreamDelta {
                        task_id: tid.clone(),
                        kind: kind.to_string(),
                        text: text.to_string(),
                    });
                },
            )
            .await?;

            if cancel.is_cancelled() {
                return Ok(());
            }

            if resp.tool_calls.is_empty() {
                let final_text = resp.content.trim().to_string();
                let mut msg = json!({ "role": "assistant", "content": final_text });
                if !resp.reasoning.is_empty() {
                    msg["reasoning_content"] = json!(resp.reasoning);
                }
                model_msgs.push(msg);
                self.store
                    .append_task_message(task_id, "assistant", &final_text, "{}")?;
                self.store.save_task_state(
                    task_id,
                    "complete",
                    None,
                    Some(&final_text),
                    None,
                    Some(&model_msgs),
                )?;
                let _ = self.ws_tx.send(WsServerEvent::TaskUpdated {
                    task_id: task.id.clone(),
                    origin_device_id: task.origin_device_id.clone(),
                    origin_session_id: task.origin_session_id,
                    status: "complete".into(),
                    summary: final_text.chars().take(400).collect(),
                });
                return Ok(());
            }

            let tc_json: Vec<Value> = resp
                .tool_calls
                .iter()
                .map(|c| {
                    json!({
                        "id": c.id,
                        "type": "function",
                        "function": { "name": c.name, "arguments": c.arguments }
                    })
                })
                .collect();
            let mut assistant_msg = json!({
                "role": "assistant",
                "content": resp.content,
                "tool_calls": tc_json
            });
            if !resp.reasoning.is_empty() {
                assistant_msg["reasoning_content"] = json!(resp.reasoning);
            }
            model_msgs.push(assistant_msg);

            for call in &resp.tool_calls {
                let args: Value = serde_json::from_str(&call.arguments).unwrap_or_else(|_| json!({}));
                // 检查点或向本地追问：暂停任务并通知桌面端与 Web 端
                if call.name == "ask_peer" || call.name == "report_checkpoint" {
                    let question = args
                        .get("question")
                        .or_else(|| args.get("summary"))
                        .and_then(Value::as_str)
                        .unwrap_or("需要你确认后继续")
                        .to_string();
                    self.store.append_task_message(
                        task_id,
                        "assistant",
                        &format!("[等待回复] {question}"),
                        &json!({ "tool": call.name, "call_id": call.id }).to_string(),
                    )?;
                    self.store.save_task_state(
                        task_id,
                        "waiting_peer",
                        Some(&question),
                        None,
                        Some(&args),
                        Some(&model_msgs),
                    )?;
                    let _ = self.ws_tx.send(WsServerEvent::TaskNeedsPeer {
                        task_id: task.id.clone(),
                        origin_device_id: task.origin_device_id.clone(),
                        origin_session_id: task.origin_session_id,
                        question: question.clone(),
                        checkpoint: Some(args),
                    });
                    return Ok(());
                }

                let _ = self.ws_tx.send(WsServerEvent::TaskStreamDelta {
                    task_id: task_id.to_string(),
                    kind: "tool".into(),
                    text: format!("调用工具: {}", call.name),
                });
                let result_str = self.execute_server_tool(&call.name, &args).await;
                self.store.append_task_message(
                    task_id,
                    "tool",
                    &result_str.chars().take(2000).collect::<String>(),
                    &json!({ "tool": call.name }).to_string(),
                )?;
                model_msgs.push(json!({
                    "role": "tool",
                    "tool_call_id": call.id,
                    "content": result_str
                }));
            }

            self.store
                .save_task_state(task_id, "running", None, None, None, Some(&model_msgs))?;
        }

        let summary = "已达到服务端最大工具轮次，请查看中间过程或补充指令继续。";
        self.store.save_task_state(
            task_id,
            "blocked",
            Some(summary),
            Some(summary),
            None,
            Some(&model_msgs),
        )?;
        let _ = self.ws_tx.send(WsServerEvent::TaskUpdated {
            task_id: task.id,
            origin_device_id: task.origin_device_id,
            origin_session_id: task.origin_session_id,
            status: "blocked".into(),
            summary: summary.into(),
        });
        Ok(())
    }

    /// 收到桌面端或 Web 端对 `waiting_peer` 任务的回复后，将回复（含可选增量消息）塞回模型对话并重新拉起执行。
    pub fn resume_delegated_task(self: &Arc<Self>, task_id: &str, req: &ReplyServerTaskRequest) -> Result<()> {
        let (task, _, _, _, mut model_msgs) = self.store.load_task_runtime(task_id)?;
        let mut combined_reply = String::new();
        if !req.delta_messages.is_empty() {
            combined_reply.push_str("【原会话新增上下文】\n");
            let mut max_id = task.last_msg_id;
            for m in &req.delta_messages {
                if m.msg_id > max_id {
                    max_id = m.msg_id;
                }
                combined_reply.push_str(&format!("- {}: {}\n", m.role, m.content));
            }
            let _ = self.store.update_task_last_msg_id(task_id, max_id);
            combined_reply.push('\n');
        }
        if let Some(approved) = req.approve_checkpoint {
            combined_reply.push_str(if approved {
                "【检查点已批准】\n"
            } else {
                "【检查点被驳回/需调整】\n"
            });
        }
        combined_reply.push_str(req.message.trim());

        // 若上一条 assistant 挂着未回应的 ask_peer / report_checkpoint tool_call，则用 tool 角色闭合
        let pending_call_id = model_msgs
            .last()
            .and_then(|m| m.get("tool_calls"))
            .and_then(Value::as_array)
            .and_then(|arr| arr.last())
            .and_then(|c| c.get("id"))
            .and_then(Value::as_str)
            .map(str::to_string);
        if let Some(call_id) = pending_call_id {
            model_msgs.push(json!({
                "role": "tool",
                "tool_call_id": call_id,
                "content": combined_reply
            }));
        } else {
            model_msgs.push(json!({
                "role": "user",
                "content": combined_reply
            }));
        }

        self.store
            .append_task_message(task_id, "user", &combined_reply, "{}")?;
        self.store.save_task_state(
            task_id,
            "queued",
            None,
            None,
            None,
            Some(&model_msgs),
        )?;
        self.spawn_delegated_task(task_id.to_string());
        Ok(())
    }

    /// Web 和飞书共享服务端会话；Web 通过 channel 接收 SSE，飞书直接使用最终答复。
    pub async fn run_direct_chat(
        &self,
        session_id: &str,
        user_content: &str,
        model_override: Option<&str>,
        sse_tx: tokio::sync::mpsc::Sender<Value>,
    ) -> Result<String> {
        self.store.append_chat_message(session_id, "user", user_content, "")?;
        let history = self.store.load_chat_messages(session_id, 40)?;
        let mut model_msgs = vec![json!({
            "role": "system",
            "content": self.build_system_prompt(false, None)
        })];
        for m in history {
            model_msgs.push(json!({
                "role": m.role,
                "content": m.content
            }));
        }
        let (content, reasoning, _paused) = self
            .run_chat_loop(model_msgs, model_override, Some(&sse_tx), None, None)
            .await?;
        self.store.append_chat_message(session_id, "assistant", &content, &reasoning)?;
        let _ = sse_tx.send(json!({ "type": "done", "content": content })).await;
        Ok(content)
    }

    pub(crate) async fn feishu_turn(
        &self,
        plan: &FeishuTurnPlan,
        user_msg_id: &str,
        progress: &tokio::sync::watch::Sender<String>,
    ) -> Result<FeishuTurnOutput> {
        let mut system_prompt = self.build_system_prompt(false, None);
        system_prompt.push_str(&plan.system_addon);
        let mut model_msgs = vec![json!({
            "role": "system",
            "content": system_prompt
        })];

        if !plan.parent_messages.is_empty() {
            model_msgs.push(json!({
                "role": "system",
                "content": "以下是用户明确衔接/引用的更早片段对话记录，仅作为本次续接背景："
            }));
            for m in &plan.parent_messages {
                model_msgs.push(json!({
                    "role": m.role,
                    "content": m.content
                }));
            }
            model_msgs.push(json!({
                "role": "system",
                "content": "以上为衔接背景，以下为当前话题片段对话："
            }));
        }

        for m in &plan.history_messages {
            model_msgs.push(json!({
                "role": m.role,
                "content": m.content
            }));
        }
        model_msgs.push(json!({
            "role": "user",
            "content": plan.model_question
        }));

        let recall_ctx = (plan.user_hash.as_str(), plan.day_key.as_str());
        let (answer, reasoning, paused_for_continue) = self
            .run_chat_loop(model_msgs, None, None, Some(progress), Some(recall_ctx))
            .await?;
        anyhow::ensure!(!answer.trim().is_empty(), "未生成最终答复");
        let now = now_iso();
        let (_user_row_id, assistant_chat_msg_id) = self.store.save_feishu_segment_turn(
            &plan.session_id,
            plan.segment.id,
            user_msg_id,
            &plan.raw_question,
            &answer,
            &reasoning,
            paused_for_continue,
            &now,
        )?;
        Ok(FeishuTurnOutput {
            answer,
            assistant_chat_msg_id,
            paused_for_continue,
        })
    }

    async fn run_chat_loop(
        &self,
        mut model_msgs: Vec<Value>,
        model_override: Option<&str>,
        sse_tx: Option<&tokio::sync::mpsc::Sender<Value>>,
        progress: Option<&tokio::sync::watch::Sender<String>>,
        feishu_recall_ctx: Option<(&str, &str)>,
    ) -> Result<(String, String, bool)> {
        let llm_cfg = resolve_llm_config(&self.store, model_override)?;
        let policy = ServerExecutionPolicy::default();
        let tools = server_tool_definitions(false, feishu_recall_ctx.is_some(), &policy);
        let mut final_content = String::new();
        let mut final_reasoning = String::new();
        let mut hit_round_limit = true;
        let mut executed_tools: Vec<String> = Vec::new();

        for round in 0..DIRECT_CHAT_MAX_TOOL_ROUNDS {
            if round >= 4 {
                prune_old_tool_results(&mut model_msgs);
            }
            let resp = stream_chat_completion(
                &self.llm_http,
                &llm_cfg,
                &model_msgs,
                Some(&tools),
                |kind, text| {
                    if let Some(tx) = sse_tx {
                        let _ = tx.try_send(json!({ "type": kind, "text": text }));
                    }
                    if let Some(p) = progress {
                        if kind == "token" {
                            p.send_modify(|buf| buf.push_str(text));
                        }
                    }
                },
            )
            .await?;

            if !resp.reasoning.is_empty() {
                final_reasoning.push_str(&resp.reasoning);
            }
            if resp.tool_calls.is_empty() {
                final_content = resp.content;
                hit_round_limit = false;
                break;
            }

            let tc_json: Vec<Value> = resp
                .tool_calls
                .iter()
                .map(|c| {
                    json!({
                        "id": c.id,
                        "type": "function",
                        "function": { "name": c.name, "arguments": c.arguments }
                    })
                })
                .collect();
            let mut assistant_msg = json!({
                "role": "assistant",
                "content": resp.content,
                "tool_calls": tc_json
            });
            if !resp.reasoning.is_empty() {
                assistant_msg["reasoning_content"] = json!(resp.reasoning);
            }
            model_msgs.push(assistant_msg);

            for call in &resp.tool_calls {
                executed_tools.push(call.name.clone());
                if let Some(tx) = sse_tx {
                    let _ = tx.send(json!({ "type": "tool", "name": call.name, "status": "running" })).await;
                }
                if let Some(p) = progress {
                    let label = crate::feishu::tool_status(&call.name).trim_end_matches('…');
                    p.send_replace(format!(
                        "{label}（第 {}/{} 步）…",
                        round + 1,
                        DIRECT_CHAT_MAX_TOOL_ROUNDS
                    ));
                }
                let args: Value =
                    serde_json::from_str(&call.arguments).unwrap_or_else(|_| json!({}));
                let res = if call.name == "recall_feishu_history" {
                    if let Some((user_hash, day_key)) = feishu_recall_ctx {
                        let date = args.get("date").and_then(Value::as_str);
                        let segment_seq = args.get("segment_seq").and_then(Value::as_i64);
                        let keyword = args.get("keyword").and_then(Value::as_str);
                        let limit = args
                            .get("limit")
                            .and_then(Value::as_u64)
                            .unwrap_or(12) as usize;
                        self.store
                            .recall_feishu_history(user_hash, day_key, date, segment_seq, keyword, limit)
                            .unwrap_or_else(|e| format!("检索飞书历史失败: {e}"))
                    } else {
                        "当前会话不支持飞书历史检索".into()
                    }
                } else {
                    self.execute_server_tool(&call.name, &args).await
                };
                if let Some(tx) = sse_tx {
                    let _ = tx.send(json!({
                        "type": "tool", "name": call.name, "status": "done",
                        "preview": res.chars().take(240).collect::<String>()
                    })).await;
                }
                if let Some(p) = progress {
                    p.send_replace(String::new());
                }
                model_msgs.push(json!({
                    "role": "tool",
                    "tool_call_id": call.id,
                    "content": res
                }));
            }
        }

        // 达到 64 轮上限仍未结束：发起一次无工具的纯文本收尾总结，并明确询问用户是否继续。
        let mut paused_for_continue = false;
        if hit_round_limit && final_content.trim().is_empty() {
            paused_for_continue = true;
            if let Some(p) = progress {
                p.send_replace("已达到本轮最大步数，正在整理阶段性进展…".into());
            }
            prune_old_tool_results(&mut model_msgs);
            model_msgs.push(json!({
                "role": "user",
                "content": format!(
                    "系统提示：本次任务已达到单轮最大工具调用步数（{} 轮），请立即停止继续执行，直接用简洁中文向用户汇报：\n\
                     1. 已完成的操作与关键结果（如涉及文件写入、命令变更或外部接口提交，请明确列出状态）；\n\
                     2. 尚未完成的部分与下一步计划；\n\
                     3. 询问用户是否需要接着继续执行。",
                    DIRECT_CHAT_MAX_TOOL_ROUNDS
                )
            }));
            match stream_chat_completion(
                &self.llm_http,
                &llm_cfg,
                &model_msgs,
                None,
                |kind, text| {
                    if let Some(tx) = sse_tx {
                        let _ = tx.try_send(json!({ "type": kind, "text": text }));
                    }
                    if let Some(p) = progress {
                        if kind == "token" {
                            p.send_modify(|buf| buf.push_str(text));
                        }
                    }
                },
            )
            .await
            {
                Ok(summary_resp) => {
                    if !summary_resp.reasoning.is_empty() {
                        final_reasoning.push_str(&summary_resp.reasoning);
                    }
                    let mut text = summary_resp.content.trim().to_string();
                    if text.is_empty() {
                        text = build_round_limit_fallback(&executed_tools);
                    } else if !text.contains("继续") {
                        text.push_str(&format!(
                            "\n\n---\n已达到单轮最大执行步数（{} 轮）。是否需要我接着继续执行？请直接回复「继续」（或引用本条消息回复）。",
                            DIRECT_CHAT_MAX_TOOL_ROUNDS
                        ));
                    }
                    final_content = text;
                }
                Err(e) => {
                    tracing::warn!("达到工具轮次上限后生成收尾总结失败：{e:#}");
                    final_content = build_round_limit_fallback(&executed_tools);
                }
            }
        }

        Ok((final_content, final_reasoning, paused_for_continue))
    }

    /// 供服务端 7×24 定时任务调度器调用
    pub async fn run_scheduled_prompt(&self, job: &ScheduledJob, run: &JobRunRecord) -> (String, String, String) {
        let llm_cfg = match resolve_llm_config(&self.store, None) {
            Ok(c) => c,
            Err(e) => return ("error".into(), e.to_string(), e.to_string()),
        };
        let mut model_msgs = vec![
            json!({
                "role": "system",
                "content": self.build_system_prompt(false, None) + crate::feishu::INSTRUCTIONS
            }),
            json!({
                "role": "user",
                "content": format!(
                    "【服务端定时任务触发】\n任务名：{}\n说明：{}\n请直接执行并输出简明中文结果摘要：\n{}",
                    job.name, job.description, job.prompt
                )
            }),
        ];
        let policy = ServerExecutionPolicy::default();
        let mut tools = server_tool_definitions(false, false, &policy);
        if let Value::Array(defs) = &mut tools {
            defs.push(crate::feishu::tool());
        }
        let mut transcript = Vec::new();

        for round in 0..32 {
            if round >= 4 {
                prune_old_tool_results(&mut model_msgs);
            }
            let resp = match stream_chat_completion(
                &self.llm_http,
                &llm_cfg,
                &model_msgs,
                Some(&tools),
                |_, _| {},
            )
            .await
            {
                Ok(r) => r,
                Err(e) => {
                    let msg = e.to_string();
                    return ("error".into(), msg.clone(), msg);
                }
            };
            if resp.tool_calls.is_empty() {
                let text = resp.content.trim().to_string();
                let summary: String = text.chars().take(320).collect();
                transcript.push(text.clone());
                return ("success".into(), summary, transcript.join("\n\n"));
            }
            let tc_json: Vec<Value> = resp
                .tool_calls
                .iter()
                .map(|c| {
                    json!({
                        "id": c.id,
                        "type": "function",
                        "function": { "name": c.name, "arguments": c.arguments }
                    })
                })
                .collect();
            let mut assistant = json!({
                "role": "assistant",
                "content": resp.content,
                "tool_calls": tc_json
            });
            if !resp.reasoning.is_empty() {
                assistant["reasoning_content"] = json!(resp.reasoning);
            }
            model_msgs.push(assistant);
            let asking = resp.tool_calls.iter().any(|c| c.name == "ask_feishu");
            for call in &resp.tool_calls {
                let args: Value =
                    serde_json::from_str(&call.arguments).unwrap_or_else(|_| json!({}));
                let res = if asking && resp.tool_calls.len() != 1 {
                    "本轮未执行，请合并问题单独调用 ask_feishu，确认后再继续。".into()
                } else if asking {
                    let question = args["question"].as_str().unwrap_or_default().trim();
                    match crate::feishu::ask(self, run, question).await {
                        Ok(answer) => json!({"question":question,"reply":answer}).to_string(),
                        Err(e) => {
                            let msg = format!("{e:#}。待确认：{question}");
                            transcript.push(msg.clone());
                            return ("error".into(), msg, transcript.join("\n\n"));
                        }
                    }
                } else {
                    self.execute_server_tool(&call.name, &args).await
                };
                transcript.push(format!(
                    "[工具 {}]\n{}",
                    call.name,
                    res.chars().take(1200).collect::<String>()
                ));
                model_msgs.push(json!({
                    "role": "tool",
                    "tool_call_id": call.id,
                    "content": res
                }));
            }
        }
        (
            "error".into(),
            "定时任务超出最大工具轮次".into(),
            transcript.join("\n\n"),
        )
    }

    fn build_system_prompt(&self, is_delegation: bool, snapshot: Option<&SessionContextSnapshot>) -> String {
        let mut prompt = String::from(
            "你是「拾光（ShiGuang）」服务端常驻 AI 助手，运行在用户自部署的个人服务器上。\n\
             你能直接使用用户同步到服务端的模型配置、Skills、服务器清单与外部 CLI 工具（如 aliyun / lark-cli / ve / gh 等）。\n\
             工作原则：\n\
             1. 回复简洁、结构化、先给结论再给细节；\n\
             2. 调用外部 CLI 时直接通过 `server_shell` 执行，服务端已自动注入同步后的 PATH 与加密凭据环境变量；\n\
             3. 沉淀可复用经验时可用 `create_skill`，它会自动同步回用户的本地拾光。\n",
        );
        if is_delegation {
            prompt.push_str(
                "\n当前处于【委托执行模式】：你正在执行来自用户桌面拾光的委托任务，并已继承原会话上下文。\n\
                 如遇高风险操作（删除线上数据/付费变更）或缺少仅存在于用户本机的信息，请调用 `ask_peer` 或 `report_checkpoint` 暂停并向用户/桌面拾光询问，不要猜测。\n",
            );
        }

        // 注入可用外部 Skills 目录
        if let Ok(rows) = self.store.list_namespace_active(SyncNamespace::Skills) {
            let enabled: Vec<String> = rows
                .into_iter()
                .filter_map(|(_, v, _)| serde_json::from_value::<SkillSyncManifest>(v).ok())
                .filter(|m| m.enabled && !m.internal_only)
                .map(|m| m.name)
                .collect();
            if !enabled.is_empty() {
                prompt.push_str(&format!(
                    "\n已同步的可用 Skills（需要时用 `load_skill` 读取正文）：{}\n",
                    enabled.join("、")
                ));
            }
        }

        // 注入服务端 CLI 状态摘要
        if let Ok(statuses) = self.store.list_cli_status() {
            let server_clis: Vec<String> = statuses
                .into_iter()
                .filter(|s| s.host_kind == "server" && s.installed)
                .map(|s| {
                    format!(
                        "{}({})",
                        s.tool_id,
                        if s.auth_ok { "已鉴权" } else { "未鉴权" }
                    )
                })
                .collect();
            if !server_clis.is_empty() {
                prompt.push_str(&format!(
                    "服务端已就绪的外部 CLI：{}\n",
                    server_clis.join("、")
                ));
            }
        }

        // 注入已同步服务器摘要
        let srv_summary = self.ssh.prompt_summary();
        if !srv_summary.is_empty() {
            prompt.push_str(&srv_summary);
        }

        // 注入已同步数据库摘要
        let db_summary = self.db.prompt_summary();
        if !db_summary.is_empty() {
            prompt.push_str(&db_summary);
        }

        // 注入已同步的项目工作区运维地图（项目 -> 关联服务器 & 数据库）
        let ws_list = crate::api::build_workspace_overviews(&self.store, &self.ssh, &self.db);
        if !ws_list.is_empty() {
            prompt.push_str(
                "\n已关联的项目工作区（用户提到项目名或别名排查问题时，优先按对应关联的服务器与数据库进行只读排查；若需重启服务或修改数据库数据，先给出原因与精确命令/SQL，待用户确认后再执行）：\n",
            );
            for ws in ws_list.iter().take(20) {
                let alias_str = if ws.aliases.is_empty() {
                    String::new()
                } else {
                    format!("（别名：{}）", ws.aliases.join("、"))
                };
                prompt.push_str(&format!("- {}{}", ws.name, alias_str));
                if !ws.summary.is_empty() {
                    prompt.push_str(&format!("：{}", ws.summary));
                }
                prompt.push('\n');
                for s in &ws.servers {
                    let mut parts = vec![format!("{} (server_id={})", s.server_name, s.link.server_id)];
                    if !s.link.role.is_empty() {
                        parts.push(format!("角色={}", s.link.role));
                    }
                    if !s.link.service_name.is_empty() {
                        parts.push(format!("服务={}", s.link.service_name));
                    }
                    if !s.link.log_path.is_empty() {
                        parts.push(format!("日志={}", s.link.log_path));
                    }
                    if !s.link.restart_cmd.is_empty() {
                        parts.push(format!("重启={}", s.link.restart_cmd));
                    }
                    prompt.push_str(&format!("    · 服务器：{}\n", parts.join("，")));
                }
                for d in &ws.databases {
                    let mut parts = vec![format!(
                        "{} (database_id={}, {}, {})",
                        d.database_name, d.link.database_id, d.db_type, d.env
                    )];
                    if !d.link.role.is_empty() {
                        parts.push(format!("角色={}", d.link.role));
                    }
                    if d.read_only {
                        parts.push("只读".into());
                    }
                    if !d.link.note.is_empty() {
                        parts.push(d.link.note.clone());
                    }
                    prompt.push_str(&format!("    · 数据库：{}\n", parts.join("，")));
                }
            }
        }

        if let Some(snap) = snapshot {
            if !snap.active_skills.is_empty() {
                prompt.push_str(&format!(
                    "原会话推荐关注的 Skills：{}\n",
                    snap.active_skills.join("、")
                ));
            }
        }

        prompt
    }

    async fn execute_server_tool(&self, name: &str, args: &Value) -> String {
        match name {
            "server_shell" => {
                let cmd = args.get("command").and_then(Value::as_str).unwrap_or("").trim();
                if cmd.is_empty() {
                    return "错误：command 不能为空".into();
                }
                let envs = self.cli.materialize_secrets(&self.store).unwrap_or_default();
                let (ok, stdout, stderr) = self.cli.run_shell(cmd, &envs).await;
                let mut out = format!("exit_ok: {ok}\n");
                if !stdout.trim().is_empty() {
                    out.push_str("stdout:\n");
                    out.push_str(&stdout.chars().take(6000).collect::<String>());
                    out.push('\n');
                }
                if !stderr.trim().is_empty() {
                    out.push_str("stderr:\n");
                    out.push_str(&stderr.chars().take(2000).collect::<String>());
                }
                out
            }
            "web_fetch" => {
                let url = args.get("url").and_then(Value::as_str).unwrap_or("").trim();
                if !url.starts_with("http://") && !url.starts_with("https://") {
                    return "错误：url 必须以 http:// 或 https:// 开头".into();
                }
                match self.http.get(url).send().await {
                    Ok(resp) => {
                        let status = resp.status();
                        let text = resp.text().await.unwrap_or_default();
                        let stripped = strip_html_tags(&text);
                        format!(
                            "HTTP {status}\n{}",
                            stripped.chars().take(8000).collect::<String>()
                        )
                    }
                    Err(e) => format!("抓取失败: {e}"),
                }
            }
            "load_skill" => {
                let skill_name = args.get("name").and_then(Value::as_str).unwrap_or("").trim();
                if skill_name.is_empty() || skill_name.contains("..") || skill_name.contains('/') {
                    return "错误：无效的技能名称".into();
                }
                let _ = self.store.materialize_skills();
                let path = self.store.data_dir().join("skills").join(skill_name).join("SKILL.md");
                match std::fs::read_to_string(&path) {
                    Ok(content) => format!("<skill_content name=\"{skill_name}\">\n{content}\n</skill_content>"),
                    Err(_) => format!("未找到已同步的技能 `{skill_name}`"),
                }
            }
            "create_skill" => {
                let skill_name = args.get("name").and_then(Value::as_str).unwrap_or("").trim();
                let content = args.get("content").and_then(Value::as_str).unwrap_or("");
                if skill_name.is_empty() || skill_name.contains("..") || skill_name.contains('/') {
                    return "错误：技能名称不合法".into();
                }
                let bytes = content.as_bytes();
                let hash = sha256_hex(bytes);
                if let Err(e) = self.store.put_blob(&hash, bytes) {
                    return format!("写入技能文件失败: {e}");
                }
                let now = now_iso();
                let manifest = SkillSyncManifest {
                    name: skill_name.to_string(),
                    enabled: true,
                    synced_from: "server".into(),
                    internal_only: false,
                    files: vec![SkillFileEntry {
                        rel_path: "SKILL.md".into(),
                        sha256: hash,
                        size: bytes.len() as u64,
                    }],
                    updated_at: now.clone(),
                };
                let push_req = SyncPushRequest {
                    device_id: "server".into(),
                    force_overwrite: true,
                    mutations: vec![SyncMutation {
                        namespace: SyncNamespace::Skills,
                        entity_id: skill_name.to_string(),
                        op: SyncOp::Upsert,
                        payload: serde_json::to_value(&manifest).ok(),
                        updated_at: now,
                    }],
                };
                match self.store.push_mutations(&push_req) {
                    Ok((resp, dirty)) => {
                        let _ = self.store.materialize_skills();
                        let _ = self.ws_tx.send(WsServerEvent::SyncDirty {
                            latest_rev: resp.latest_rev,
                            namespaces: dirty,
                            source_device_id: "server".into(),
                        });
                        format!("已创建技能 `{skill_name}` 并自动加入同步队列（rev={}）", resp.latest_rev)
                    }
                    Err(e) => format!("同步新技能失败: {e}"),
                }
            }
            "list_cli_tools" => {
                let specs = self.cli.load_specs(&self.store);
                let statuses = self.store.list_cli_status().unwrap_or_default();
                let rows: Vec<Value> = specs
                    .into_iter()
                    .map(|s| {
                        let st = statuses
                            .iter()
                            .find(|x| x.tool_id == s.id && x.host_kind == "server");
                        json!({
                            "id": s.id,
                            "name": s.name,
                            "binary": s.binary,
                            "installed": st.map(|x| x.installed).unwrap_or(false),
                            "auth_ok": st.map(|x| x.auth_ok).unwrap_or(false),
                            "version": st.map(|x| x.version.clone()).unwrap_or_default(),
                        })
                    })
                    .collect();
                serde_json::to_string_pretty(&rows).unwrap_or_else(|_| "[]".into())
            }
            "install_cli_tool" => {
                let tool_id = args.get("tool_id").and_then(Value::as_str).unwrap_or("").trim();
                match self.cli.install_tool(&self.store, tool_id).await {
                    Ok(res) => {
                        let _ = self.ws_tx.send(WsServerEvent::CliStatusUpdated {
                            status: res.status.clone(),
                        });
                        serde_json::to_string_pretty(&res).unwrap_or_default()
                    }
                    Err(e) => format!("安装 CLI 失败: {e}"),
                }
            }
            "list_synced_servers" => match self.ssh.list_servers() {
                Ok(list) => serde_json::to_string_pretty(&list).unwrap_or_else(|_| "[]".into()),
                Err(e) => format!("读取服务器列表失败: {e}"),
            },
            "ssh_exec" => {
                let server_id = args
                    .get("server_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let command = args
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if server_id.is_empty() || command.is_empty() {
                    return "错误：server_id 和 command 不能为空".into();
                }
                let workdir = args
                    .get("workdir")
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let timeout_secs = args
                    .get("timeout_secs")
                    .and_then(Value::as_u64)
                    .unwrap_or(120)
                    .clamp(5, 3600);
                let req = SshExecRequest {
                    command: command.to_string(),
                    workdir,
                    timeout_secs,
                    wait_ms: 25_000,
                };
                match self.ssh.start_exec(server_id, req).await {
                    Ok(res) => {
                        let out: String = res.output.chars().take(8000).collect();
                        serde_json::to_string_pretty(&json!({
                            "task_id": res.task.id,
                            "status": res.task.status,
                            "exit_code": res.task.exit_code,
                            "error": res.task.error,
                            "output": out,
                            "next_offset": res.next_offset,
                            "has_more": res.has_more,
                        }))
                        .unwrap_or_default()
                    }
                    Err(e) => format!("SSH 执行失败: {e}"),
                }
            }
            "ssh_task_output" => {
                let task_id = args
                    .get("task_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if task_id.is_empty() {
                    return "错误：task_id 不能为空".into();
                }
                let offset = args.get("offset").and_then(Value::as_u64);
                match self.ssh.get_task_output(task_id, offset, 16 * 1024) {
                    Ok(res) => serde_json::to_string_pretty(&res).unwrap_or_default(),
                    Err(e) => format!("读取任务输出失败: {e}"),
                }
            }
            "sftp_list" => {
                let server_id = args
                    .get("server_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
                if server_id.is_empty() {
                    return "错误：server_id 不能为空".into();
                }
                match self.ssh.sftp_list(server_id, path).await {
                    Ok(mut res) => {
                        if res.entries.len() > 200 {
                            res.entries.truncate(200);
                            res.truncated = true;
                        }
                        serde_json::to_string_pretty(&res).unwrap_or_default()
                    }
                    Err(e) => format!("SFTP 列出目录失败: {e}"),
                }
            }
            "sftp_read_text" => {
                let server_id = args
                    .get("server_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let path = args
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if server_id.is_empty() || path.is_empty() {
                    return "错误：server_id 和 path 不能为空".into();
                }
                let max_bytes = args
                    .get("max_bytes")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize)
                    .or(Some(32 * 1024));
                let from_tail = args
                    .get("from_tail")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                match self
                    .ssh
                    .sftp_read_text(server_id, path, max_bytes, from_tail)
                    .await
                {
                    Ok(res) => serde_json::to_string_pretty(&res).unwrap_or_default(),
                    Err(e) => format!("SFTP 读取文件失败: {e}"),
                }
            }
            "db_list" => match self.db.list_databases() {
                Ok(list) => serde_json::to_string_pretty(&list).unwrap_or_else(|_| "[]".into()),
                Err(e) => format!("读取数据库列表失败: {e}"),
            },
            "workspace_list" => {
                let list = crate::api::build_workspace_overviews(&self.store, &self.ssh, &self.db);
                serde_json::to_string_pretty(&list).unwrap_or_else(|_| "[]".into())
            }
            "db_tables" => {
                let db_id = args
                    .get("database_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if db_id.is_empty() {
                    return "错误：database_id 不能为空".into();
                }
                let database = args
                    .get("database")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                match self.db.list_tables(db_id, database).await {
                    Ok(mut res) => {
                        if res.tables.len() > 200 {
                            res.tables.truncate(200);
                        }
                        serde_json::to_string_pretty(&res).unwrap_or_default()
                    }
                    Err(e) => format!("查询表列表失败: {e}"),
                }
            }
            "db_schema" => {
                let db_id = args
                    .get("database_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let table = args
                    .get("table")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if db_id.is_empty() || table.is_empty() {
                    return "错误：database_id 和 table 不能为空".into();
                }
                let schema = args
                    .get("schema")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                match self.db.get_table_schema(db_id, table, schema).await {
                    Ok(res) => serde_json::to_string_pretty(&res).unwrap_or_default(),
                    Err(e) => format!("查询表结构失败: {e}"),
                }
            }
            "db_query" => {
                let db_id = args
                    .get("database_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let sql = args
                    .get("sql")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if db_id.is_empty() || sql.is_empty() {
                    return "错误：database_id 和 sql 不能为空".into();
                }
                let req = DbQueryRequest {
                    sql: sql.to_string(),
                    database: args
                        .get("database")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty()),
                    max_rows: args
                        .get("max_rows")
                        .and_then(Value::as_u64)
                        .map(|v| v as usize)
                        .unwrap_or(100)
                        .clamp(1, 500),
                    timeout_secs: args
                        .get("timeout_secs")
                        .and_then(Value::as_u64)
                        .unwrap_or(15)
                        .clamp(1, 60),
                    allow_write: false,
                    allow_dangerous: false,
                };
                match self.db.execute_sql(db_id, req).await {
                    Ok(res) => serde_json::to_string_pretty(&res).unwrap_or_default(),
                    Err(e) => format!("SQL 只读查询失败: {e}"),
                }
            }
            "db_execute" => {
                let db_id = args
                    .get("database_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let sql = args
                    .get("sql")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let user_approved = args
                    .get("user_approved")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if db_id.is_empty() || sql.is_empty() {
                    return "错误：database_id 和 sql 不能为空".into();
                }
                if !user_approved {
                    return "拒绝执行：写操作 SQL 必须先向用户展示精确 SQL 与影响范围，待用户明确同意后才能传入 user_approved=true 执行".into();
                }
                let req = DbQueryRequest {
                    sql: sql.to_string(),
                    database: args
                        .get("database")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty()),
                    max_rows: 100,
                    timeout_secs: 30,
                    allow_write: true,
                    allow_dangerous: false,
                };
                match self.db.execute_sql(db_id, req).await {
                    Ok(res) => serde_json::to_string_pretty(&res).unwrap_or_default(),
                    Err(e) => format!("SQL 写操作失败: {e}"),
                }
            }
            other => format!("未知服务端工具: {other}"),
        }
    }
}

fn render_context_snapshot(snap: &SessionContextSnapshot, goal: &str) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "【来自设备 {} · 会话 #{}（{}）的上下文继承】\n",
        snap.origin_device_id, snap.origin_session_id, snap.session_title
    ));
    if let Some(ref summary) = snap.compacted_summary {
        if !summary.trim().is_empty() {
            out.push_str("\n## 历史压缩摘要\n");
            out.push_str(summary.trim());
            out.push('\n');
        }
    }
    if let Some(ref ws) = snap.workspace_hint {
        out.push_str(&format!("\n## 关联项目说明（{}）\n{}\n", ws.name, ws.summary));
    }
    if !snap.recent_messages.is_empty() {
        out.push_str("\n## 近期对话记录\n");
        for m in &snap.recent_messages {
            out.push_str(&format!("- [{}] {}\n", m.role, m.content));
            if let Some(ref ts) = m.tool_summary {
                if !ts.trim().is_empty() {
                    out.push_str(&format!("  (工具过程摘要: {})\n", ts.trim()));
                }
            }
        }
    }
    if !snap.attachments.is_empty() {
        out.push_str("\n## 附带文本资料\n");
        for a in &snap.attachments {
            if let Some(ref t) = a.text_content {
                out.push_str(&format!("### {}\n{}\n", a.name, t.chars().take(4000).collect::<String>()));
            }
        }
    }
    out.push_str("\n## 本次委托目标\n");
    out.push_str(goal);
    out
}

fn strip_html_tags(raw: &str) -> String {
    let re = regex::Regex::new(r"(?is)<(script|style)[^>]*>.*?</(script|style)>|<[^>]+>").unwrap();
    let cleaned = re.replace_all(raw, " ");
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn build_round_limit_fallback(executed_tools: &[String]) -> String {
    let recent: Vec<&str> = executed_tools
        .iter()
        .rev()
        .take(6)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let tools_note = if recent.is_empty() {
        String::new()
    } else {
        format!("最近执行的工具：{}。\n", recent.join(" → "))
    };
    format!(
        "本次任务已执行满 {} 轮工具调用，暂未自动收尾。\n{}若涉及文件写入或外部变更，请先核实当前状态；如需我接着往下执行，请直接回复「继续」（或引用本条消息回复）。",
        DIRECT_CHAT_MAX_TOOL_ROUNDS, tools_note
    )
}

/// 保留末尾近期消息完整，对更早的超大工具返回做首尾裁剪，防止长任务 64 轮循环撑爆上下文窗口。
fn prune_old_tool_results(model_msgs: &mut [Value]) {
    const KEEP_TAIL: usize = 6;
    const MAX_OLD_TOOL_CHARS: usize = 1600;
    if model_msgs.len() <= KEEP_TAIL {
        return;
    }
    let cutoff = model_msgs.len() - KEEP_TAIL;
    for msg in &mut model_msgs[..cutoff] {
        if msg.get("role").and_then(Value::as_str) != Some("tool") {
            continue;
        }
        let Some(content) = msg.get("content").and_then(Value::as_str) else {
            continue;
        };
        let char_count = content.chars().count();
        if char_count <= MAX_OLD_TOOL_CHARS {
            continue;
        }
        let head: String = content.chars().take(1000).collect();
        let tail: String = content
            .chars()
            .skip(char_count.saturating_sub(400))
            .collect();
        msg["content"] = json!(format!(
            "{head}\n...[较早工具输出已裁剪，原长 {char_count} 字符]...\n{tail}"
        ));
    }
}

fn server_tool_definitions(
    is_delegation: bool,
    include_feishu_recall: bool,
    policy: &ServerExecutionPolicy,
) -> Value {
    let mut tools = Vec::new();
    if policy.allow_shell {
        tools.push(json!({
            "type": "function",
            "function": {
                "name": "server_shell",
                "description": "在服务端执行 Shell 命令（已自动注入同步的 CLI PATH 与凭据环境变量，如 aliyun/lark-cli/ve/gh）",
                "parameters": {
                    "type": "object",
                    "properties": { "command": { "type": "string", "description": "要执行的命令" } },
                    "required": ["command"]
                }
            }
        }));
    }
    if policy.allow_web {
        tools.push(json!({
            "type": "function",
            "function": {
                "name": "web_fetch",
                "description": "抓取指定网页或接口的文本内容",
                "parameters": {
                    "type": "object",
                    "properties": { "url": { "type": "string" } },
                    "required": ["url"]
                }
            }
        }));
    }
    if policy.allow_skills {
        tools.push(json!({
            "type": "function",
            "function": {
                "name": "load_skill",
                "description": "读取已同步的外部 Skill 正文",
                "parameters": {
                    "type": "object",
                    "properties": { "name": { "type": "string" } },
                    "required": ["name"]
                }
            }
        }));
        tools.push(json!({
            "type": "function",
            "function": {
                "name": "create_skill",
                "description": "创建或更新外部 Skill（会自动同步回所有桌面端拾光）",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "name": { "type": "string" },
                        "content": { "type": "string", "description": "完整 SKILL.md 内容" }
                    },
                    "required": ["name", "content"]
                }
            }
        }));
    }
    if policy.allow_cli_tools {
        tools.push(json!({
            "type": "function",
            "function": {
                "name": "list_cli_tools",
                "description": "查看服务端外部 CLI 工具清单与安装/鉴权状态",
                "parameters": { "type": "object", "properties": {} }
            }
        }));
        tools.push(json!({
            "type": "function",
            "function": {
                "name": "install_cli_tool",
                "description": "在服务端隔离目录安装指定外部 CLI 工具（如 aliyun / feishu / ve / gh）",
                "parameters": {
                    "type": "object",
                    "properties": { "tool_id": { "type": "string" } },
                    "required": ["tool_id"]
                }
            }
        }));
    }
    tools.push(json!({
        "type": "function",
        "function": {
            "name": "list_synced_servers",
            "description": "查看已同步的服务器清单（脱敏，不含密码）",
            "parameters": { "type": "object", "properties": {} }
        }
    }));
    if policy.allow_shell {
        tools.push(json!({
            "type": "function",
            "function": {
                "name": "ssh_exec",
                "description": "通过服务端 SSH 在指定目标服务器上执行命令（默认等待最多 25 秒返回输出；耗时任务会返回 task_id 供 ssh_task_output 继续读取）",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "server_id": { "type": "string", "description": "目标服务器 ID" },
                        "command": { "type": "string", "description": "要在远程服务器执行的 POSIX Shell 命令" },
                        "workdir": { "type": "string", "description": "可选工作目录" },
                        "timeout_secs": { "type": "integer", "description": "超时秒数，默认 120" }
                    },
                    "required": ["server_id", "command"]
                }
            }
        }));
        tools.push(json!({
            "type": "function",
            "function": {
                "name": "ssh_task_output",
                "description": "读取尚未结束的远程 SSH 命令任务的最新状态和增量输出",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "task_id": { "type": "string", "description": "ssh_exec 返回的任务 ID" },
                        "offset": { "type": "integer", "description": "可选读取字节偏移，省略则读取尾部" }
                    },
                    "required": ["task_id"]
                }
            }
        }));
        tools.push(json!({
            "type": "function",
            "function": {
                "name": "sftp_list",
                "description": "通过 SFTP 列出目标服务器指定目录的文件和子目录",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "server_id": { "type": "string", "description": "目标服务器 ID" },
                        "path": { "type": "string", "description": "远程目录路径，默认当前用户主目录" }
                    },
                    "required": ["server_id"]
                }
            }
        }));
        tools.push(json!({
            "type": "function",
            "function": {
                "name": "sftp_read_text",
                "description": "通过 SFTP 读取目标服务器上的文本配置文件或日志（大日志建议传 from_tail=true 读取尾部）",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "server_id": { "type": "string", "description": "目标服务器 ID" },
                        "path": { "type": "string", "description": "远程文件绝对路径" },
                        "max_bytes": { "type": "integer", "description": "最大读取字节数，默认 32768" },
                        "from_tail": { "type": "boolean", "description": "是否从文件末尾读取（适合查日志尾部）" }
                    },
                    "required": ["server_id", "path"]
                }
            }
        }));
    }
    tools.push(json!({
        "type": "function",
        "function": {
            "name": "workspace_list",
            "description": "查看已同步的项目工作区清单及其关联的服务器、数据库、日志路径、重启命令与项目规则",
            "parameters": { "type": "object", "properties": {} }
        }
    }));
    tools.push(json!({
        "type": "function",
        "function": {
            "name": "db_list",
            "description": "查看已同步的数据库连接清单（脱敏，不含密码；支持 MySQL / PostgreSQL 及 SSH 隧道）",
            "parameters": { "type": "object", "properties": {} }
        }
    }));
    tools.push(json!({
        "type": "function",
        "function": {
            "name": "db_tables",
            "description": "列出指定数据库的表、视图与估算行数",
            "parameters": {
                "type": "object",
                "properties": {
                    "database_id": { "type": "string", "description": "数据库连接 ID" },
                    "database": { "type": "string", "description": "可选，覆盖默认数据库名" }
                },
                "required": ["database_id"]
            }
        }
    }));
    tools.push(json!({
        "type": "function",
        "function": {
            "name": "db_schema",
            "description": "查询指定表的字段定义、主键、默认值、注释与索引信息",
            "parameters": {
                "type": "object",
                "properties": {
                    "database_id": { "type": "string", "description": "数据库连接 ID" },
                    "table": { "type": "string", "description": "表名" },
                    "schema": { "type": "string", "description": "可选 schema / 数据库名" }
                },
                "required": ["database_id", "table"]
            }
        }
    }));
    tools.push(json!({
        "type": "function",
        "function": {
            "name": "db_query",
            "description": "对指定数据库执行只读 SQL 查询（仅限 SELECT/SHOW/DESCRIBE/EXPLAIN，自动限行与超时保护）",
            "parameters": {
                "type": "object",
                "properties": {
                    "database_id": { "type": "string", "description": "数据库连接 ID" },
                    "sql": { "type": "string", "description": "只读 SQL 语句" },
                    "database": { "type": "string", "description": "可选覆盖默认数据库名" },
                    "max_rows": { "type": "integer", "description": "最大返回行数，默认 100，上限 500" }
                },
                "required": ["database_id", "sql"]
            }
        }
    }));
    tools.push(json!({
        "type": "function",
        "function": {
            "name": "db_execute",
            "description": "对指定数据库执行带 WHERE 条件的写操作 SQL（INSERT/UPDATE/DELETE）。严禁未经用户明确同意擅自调用；必须先展示精确 SQL 并获得用户批准后再传 user_approved=true",
            "parameters": {
                "type": "object",
                "properties": {
                    "database_id": { "type": "string", "description": "数据库连接 ID" },
                    "sql": { "type": "string", "description": "要执行的写操作 SQL（UPDATE/DELETE 必须含 WHERE）" },
                    "database": { "type": "string", "description": "可选覆盖默认数据库名" },
                    "user_approved": { "type": "boolean", "description": "用户是否已明确审批同意此 SQL" }
                },
                "required": ["database_id", "sql", "user_approved"]
            }
        }
    }));
    if include_feishu_recall {
        tools.push(json!({
            "type": "function",
            "function": {
                "name": "recall_feishu_history",
                "description": "按需检索当前用户的飞书历史对话记录。可查今日更早话题详情（传 segment_seq）、查昨天或指定日期的话题列表/详情（传 date，格式 YYYY-MM-DD）、或跨天按关键词搜索（传 keyword）。仅在用户提及更早内容或要求续接时调用。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "date": { "type": "string", "description": "可选，日期 YYYY-MM-DD，默认今天" },
                        "segment_seq": { "type": "integer", "description": "可选，指定日期内的话题序号（如 1、2）" },
                        "keyword": { "type": "string", "description": "可选，按关键词模糊搜索飞书历史消息" },
                        "limit": { "type": "integer", "description": "可选，返回条数上限（默认 12，最大 30）" }
                    }
                }
            }
        }));
    }
    if is_delegation {
        tools.push(json!({
            "type": "function",
            "function": {
                "name": "ask_peer",
                "description": "向本地拾光或用户提问/请求补充本机信息并暂停等待回复",
                "parameters": {
                    "type": "object",
                    "properties": { "question": { "type": "string" } },
                    "required": ["question"]
                }
            }
        }));
        tools.push(json!({
            "type": "function",
            "function": {
                "name": "report_checkpoint",
                "description": "高风险操作前或到达关键节点时提交检查点并暂停等待确认",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "summary": { "type": "string" },
                        "next_step": { "type": "string" }
                    },
                    "required": ["summary"]
                }
            }
        }));
    }
    Value::Array(tools)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prunes_old_large_tool_outputs_but_keeps_recent_tail() {
        let big = "a".repeat(3000);
        let mut msgs = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "tool", "tool_call_id": "c1", "content": big}),
            json!({"role": "assistant", "content": "ok1"}),
            json!({"role": "tool", "tool_call_id": "c2", "content": "short"}),
            json!({"role": "assistant", "content": "ok2"}),
            json!({"role": "user", "content": "u1"}),
            json!({"role": "assistant", "content": "ok3"}),
            json!({"role": "tool", "tool_call_id": "c3", "content": big}),
        ];
        prune_old_tool_results(&mut msgs);
        let old = msgs[1]["content"].as_str().unwrap();
        assert!(old.contains("较早工具输出已裁剪"));
        assert!(old.chars().count() < 1600);
        // 末尾 6 条中的超大 tool 输出必须完整保留
        assert_eq!(msgs[7]["content"].as_str().unwrap().len(), 3000);
    }

    #[test]
    fn round_limit_fallback_mentions_64_and_continue() {
        let text = build_round_limit_fallback(&["server_shell".into(), "web_fetch".into()]);
        assert!(text.contains("64"));
        assert!(text.contains("继续"));
        assert!(text.contains("server_shell → web_fetch"));
    }
}
