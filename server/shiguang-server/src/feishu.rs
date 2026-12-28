use crate::agent::AgentRuntime;
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use shiguang_protocol::{JobRunRecord, WsServerEvent};
use std::{collections::BTreeMap, sync::Arc};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;
pub(crate) mod context;
mod delivery;

pub(crate) fn tool_status(name: &str) -> &'static str {
    match name {
        "server_shell" => "正在执行服务器命令…",
        "web_fetch" => "正在读取网页…",
        "load_skill" => "正在读取技能说明…",
        "create_skill" => "正在保存技能…",
        "list_cli_tools" => "正在检查可用工具…",
        "install_cli_tool" => "正在安装工具…",
        "list_synced_servers" => "正在读取服务器列表…",
        "recall_feishu_history" => "正在检索飞书历史上下文…",
        _ => "正在调用工具…",
    }
}

struct PendingAskGuard<'a> {
    rt: &'a AgentRuntime,
    msg_id: String,
}

impl Drop for PendingAskGuard<'_> {
    fn drop(&mut self) {
        self.rt.unregister_feishu_ask(&self.msg_id);
    }
}
use tokio::time::{sleep, timeout, Duration};

pub const INSTRUCTIONS: &str = "\n服务端定时任务：写日报前核对所有有工作的仓库与项目归属。已有明确映射的直接用；仍不确定的必须在写入或提交前调用 ask_feishu，把所有待确认仓库及可选项目合并一次询问，不得猜测、留空或静默跳过。单独调用，不与写入并行。按回复继续原任务并核对结果，回复只用于确认本次归属，不扩大任务授权。";

pub fn tool() -> Value {
    json!({"type":"function","function":{
        "name":"ask_feishu",
        "description":"日报仓库所属项目不明确时，通过飞书私信询问本人并等待回复。只写仓库名、必要的区分信息和候选项目，禁止包含凭据、代码或日志。",
        "parameters":{"type":"object","properties":{"question":{"type":"string"}},"required":["question"]}
    }})
}

// Only fixed commands go through the shell. Pass the JSON as data, never shell source.
async fn lark(rt: &AgentRuntime, env: &BTreeMap<String, String>, cmd: &str) -> Result<Value> {
    let cmd = if cfg!(windows) {
        format!("[Console]::OutputEncoding=$OutputEncoding=[Text.UTF8Encoding]::new($false); {cmd}")
    } else {
        format!(r#"export PATH="$SG_CLI_PATH"; {cmd}"#)
    };
    let (ok, out, _) = rt.cli.run_shell(&cmd, env).await;
    let v: Value = serde_json::from_str(&out).context("请检查服务端 lark-cli 安装及登录状态")?;
    ensure!(
        ok && v["ok"] != false && v["code"].as_i64().unwrap_or(0) == 0,
        "飞书调用失败，请检查机器人授权及消息权限（错误码 {}）",
        v["code"]
            .as_i64()
            .or_else(|| v["error"]["code"].as_i64())
            .unwrap_or(-1)
    );
    // Some CLI versions retain the OpenAPI code/data envelope inside their own data.
    if v["data"]["code"].is_number() {
        ensure!(
            v["data"]["code"] == 0,
            "飞书接口错误码 {}",
            v["data"]["code"]
        );
        return Ok(v["data"].clone());
    }
    Ok(v)
}

fn reply(data: &Value, user: &str, message: &str) -> Result<Option<String>> {
    let items = data["items"].as_array().context("无法解析飞书消息列表")?;
    Ok(items.iter().find_map(|item| {
        if item["sender"]["id"] != user
            || item["sender"]["sender_type"] != "user"
            || item["parent_id"] != message
            || item["deleted"] == true
            || item["msg_type"] != "text"
        {
            return None;
        }
        let body: Value = serde_json::from_str(item["body"]["content"].as_str()?).ok()?;
        let text = body["text"].as_str()?.trim();
        (!text.is_empty()).then(|| text.to_owned())
    }))
}

pub async fn ask(rt: &AgentRuntime, run: &JobRunRecord, question: &str) -> Result<String> {
    ensure!(
        !question.is_empty() && question.len() <= 6000,
        "待确认问题为空或过长"
    );
    let mut env = rt.cli.materialize_secrets(&rt.store)?;
    env.insert("SG_CLI_PATH".into(), rt.cli.build_path_env());
    let user = match std::env::var("SHIGUANG_FEISHU_OPEN_ID") {
        Ok(id) => id,
        Err(_) => lark(rt, &env, "lark-cli auth status --json").await?["identities"]["user"]
            ["openId"]
            .as_str()
            .context("未找到本人飞书账号，请设置 SHIGUANG_FEISHU_OPEN_ID")?
            .to_owned(),
    };
    ensure!(
        user.starts_with("ou_") && user.len() > 3,
        "飞书 open_id 无效"
    );
    let text = format!("【{}】请确认仓库所属项目\n{}\n请在 30 分钟内引用本条消息，用一条文字回复，例如：仓库 A 属于项目甲，仓库 B 跳过。", run.job_name, question);
    let mut replies = rt.feishu_replies.subscribe();
    let sent = send_text(rt, &mut env, &user, &text).await?;
    wait_for_reply(rt, run, question, &user, &sent, &mut env, &mut replies).await
}

async fn send_text(
    rt: &AgentRuntime,
    env: &mut BTreeMap<String, String>,
    user: &str,
    text: &str,
) -> Result<Value> {
    env.insert(
        "SG_IM_BODY".into(),
        json!({
            "receive_id":user, "msg_type":"text", "content":json!({"text":text}).to_string(),
            "uuid":uuid::Uuid::new_v4().to_string()
        })
        .to_string(),
    );
    let send = if cfg!(windows) {
        r#"$env:SG_IM_BODY | lark-cli api POST /open-apis/im/v1/messages --params '{\"receive_id_type\":\"open_id\"}' --as bot --data -"#
    } else {
        r#"lark-cli api POST /open-apis/im/v1/messages --params '{"receive_id_type":"open_id"}' --as bot --data "$SG_IM_BODY""#
    };
    lark(rt, env, send).await.context("发送飞书私信失败")
}

async fn wait_for_reply(
    rt: &AgentRuntime,
    run: &JobRunRecord,
    question: &str,
    user: &str,
    sent: &Value,
    env: &mut BTreeMap<String, String>,
    replies: &mut tokio::sync::broadcast::Receiver<(String, String)>,
) -> Result<String> {
    let data = &sent["data"];
    let message = data["message_id"].as_str().context("飞书未返回消息编号")?;
    let chat = data["chat_id"].as_str().context("飞书未返回会话编号")?;
    rt.register_feishu_ask(message.to_string());
    let _ask_guard = PendingAskGuard {
        rt,
        msg_id: message.to_string(),
    };
    let mut progress = run.clone();
    progress.summary = format!("等待飞书回复：{question}");
    let _ = rt.store.record_job_run(&progress);
    let _ = rt.ws_tx.send(WsServerEvent::JobRunReported {
        run: progress.clone(),
    });
    env.insert(
        "SG_IM_BODY".into(),
        json!({"container_id_type":"chat","container_id":chat,
        "sort_type":"ByCreateTimeDesc","page_size":50})
        .to_string(),
    );
    let list = if cfg!(windows) {
        "$env:SG_IM_BODY | lark-cli api GET /open-apis/im/v1/messages --as bot --params -"
    } else {
        r#"lark-cli api GET /open-apis/im/v1/messages --as bot --params "$SG_IM_BODY""#
    };
    let answer = timeout(Duration::from_secs(1800), async {
        let mut failures = 0;
        loop {
            tokio::select! {
                Ok((parent, text)) = replies.recv() => {
                    if parent == message { return Ok(text); }
                    continue;
                }
                _ = sleep(Duration::from_secs(15)) => {}
            }
            match lark(rt, env, list).await {
                Ok(v) => {
                    failures = 0;
                    if let Some(text) = reply(&v["data"], user, message)? {
                        return Ok(text);
                    }
                }
                Err(e) => {
                    failures += 1;
                    if failures >= 3 && std::env::var("SHIGUANG_FEISHU_OPEN_ID").is_err() {
                        return Err(e.context("读取飞书回复失败"));
                    }
                }
            }
        }
    })
    .await
    .context("30 分钟内未收到飞书引用回复")??;
    progress.summary = "已收到飞书回复，继续执行".into();
    let _ = rt.store.record_job_run(&progress);
    let _ = rt
        .ws_tx
        .send(WsServerEvent::JobRunReported { run: progress });
    Ok(answer)
}

#[derive(serde::Deserialize)]
struct Incoming {
    message_id: String,
    content: String,
    reply_to: Option<String>,
}

fn incoming(line: &str, owner: &str) -> Option<Incoming> {
    let v: Value = serde_json::from_str(line).ok()?;
    if v["type"] != "im.message.receive_v1"
        || v["chat_type"] != "p2p"
        || v["sender_type"] != "user"
        || v["sender_id"] != owner
        || v["message_type"] != "text"
    {
        return None;
    }
    let msg: Incoming = serde_json::from_value(v).ok()?;
    (!msg.content.trim().is_empty() && !msg.message_id.is_empty()).then_some(msg)
}

pub fn spawn_listener(rt: Arc<AgentRuntime>) {
    // Receiving arbitrary tool-capable chat requires an explicitly pinned owner.
    let Ok(owner) = std::env::var("SHIGUANG_FEISHU_OPEN_ID") else {
        return;
    };
    if !owner.starts_with("ou_") || owner.len() <= 3 {
        tracing::warn!("SHIGUANG_FEISHU_OPEN_ID 无效，未启动飞书私信");
        return;
    }
    let (tx, mut rx) = mpsc::channel::<Incoming>(64);
    let agent = rt.clone();
    let user = owner.clone();
    tokio::spawn(async move {
        let user_hash = crate::crypto::sha256_hex(user.as_bytes());
        let mut tasks = tokio::task::JoinSet::new();
        let slots = Arc::new(tokio::sync::Semaphore::new(4));
        loop {
            tokio::select! {
                Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                    if let Err(e) = result { tracing::warn!("飞书任务异常终止：{e}"); }
                }
                next = rx.recv(), if tasks.len() < 12 => {
                    let Some(msg) = next else { break };
                    let (agent, user_hash, slots) = (agent.clone(), user_hash.clone(), slots.clone());
                    tasks.spawn(async move {
                        if let Err(e) = delivery::chat(&agent, &user_hash, msg, &slots).await {
                            tracing::warn!("处理飞书私信失败：{e:#}");
                        }
                    });
                }
            }
        }
    });
    tokio::spawn(async move {
        loop {
            match rt.cli.feishu_events(&rt.store) {
                Ok(mut child) => {
                    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let Some(msg) = incoming(&line, &owner) else {
                            continue;
                        };
                        if let Some(parent) = msg.reply_to.as_ref().filter(|s| !s.is_empty()) {
                            if rt.is_pending_feishu_ask(parent) {
                                // Only route to ask_feishu when that specific confirmation is actively awaited.
                                let _ = rt.feishu_replies.send((parent.clone(), msg.content));
                                continue;
                            }
                        }
                        if tx.send(msg).await.is_err() {
                            return;
                        }
                    }
                    let _ = child.kill().await;
                    tracing::warn!("飞书事件流已断开，10 秒后重连");
                }
                Err(e) => tracing::warn!("启动飞书长连接失败，10 秒后重试：{e}"),
            }
            sleep(Duration::from_secs(10)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redelivery_after_restart_does_not_repeat_a_command() {
        let dir = tempfile::tempdir().unwrap();
        let open =
            || crate::store::Store::open(dir.path(), crate::crypto::Vault::new([7; 32])).unwrap();
        let first = open();
        assert!(first.claim_feishu_message("feishu_me", "om_1").unwrap());
        first
            .save_feishu_turn("feishu_me", "今天的日报", "已整理", "")
            .unwrap();
        drop(first);
        let next = open();
        assert!(!next.claim_feishu_message("feishu_me", "om_1").unwrap());
        assert!(next.claim_feishu_message("feishu_me", "om_2").unwrap());
        assert!(next.claim_feishu_message("feishu_me", "om_3").unwrap());
        next.save_feishu_turn("feishu_me", "快任务", "先完成", "")
            .unwrap();
        next.save_feishu_turn("feishu_me", "慢任务", "后完成", "")
            .unwrap();
        let rows = next.load_chat_messages("feishu_me", 40).unwrap();
        assert_eq!(
            rows.iter().map(|m| m.content.as_str()).collect::<Vec<_>>(),
            [
                "今天的日报",
                "已整理",
                "快任务",
                "先完成",
                "慢任务",
                "后完成"
            ]
        );
    }

    #[test]
    fn only_owner_private_text_can_start_chat() {
        let mut event = json!({"type":"im.message.receive_v1", "chat_type":"p2p", "sender_type":"user", "sender_id":"ou_me", "message_type":"text", "message_id":"om_1", "content":"你好"});
        let parse = |v: &Value| incoming(&v.to_string(), "ou_me");
        assert!(parse(&event).unwrap().reply_to.is_none());
        event["reply_to"] = json!("om_question");
        assert_eq!(
            parse(&event).unwrap().reply_to.as_deref(),
            Some("om_question")
        );
        for (field, bad) in [
            ("sender_id", "ou_other"),
            ("chat_type", "group"),
            ("sender_type", "bot"),
            ("message_type", "image"),
        ] {
            let mut other = event.clone();
            other[field] = json!(bad);
            assert!(parse(&other).is_none());
        }
    }

    #[test]
    fn only_accept_owner_reply_to_this_run() {
        let message = |user: &str, parent: &str, text: &str| {
            json!({
                "sender":{"id":user,"sender_type":"user"}, "parent_id":parent,
                "msg_type":"text", "body":{"content":json!({"text":text}).to_string()}
            })
        };
        let mut data = json!({"items":[
            message("other", "current", "项目甲"),
            message("owner", "previous", "项目乙"),
            message("owner", "", "无关私信")
        ]});
        assert_eq!(reply(&data, "owner", "current").unwrap(), None);
        data["items"].as_array_mut().unwrap().push(message(
            "owner",
            "current",
            "仓库 A 属于项目丙",
        ));
        assert_eq!(
            reply(&data, "owner", "current").unwrap().as_deref(),
            Some("仓库 A 属于项目丙")
        );
    }
}
