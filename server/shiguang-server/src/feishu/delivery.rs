use super::{context, lark, AgentRuntime, Incoming};
use anyhow::{ensure, Context, Result};
use chrono::Utc;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use tokio::{
    sync::{watch, Semaphore},
    time::{sleep, Duration, Instant},
};

mod markdown;

struct Reply<'a> {
    rt: &'a AgentRuntime,
    message: &'a str,
    env: BTreeMap<String, String>,
}

// IDs used as URL segments must not introduce query strings or additional paths.
fn id(value: &str) -> Result<&str> {
    ensure!(
        !value.is_empty()
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
        "飞书返回无效 ID"
    );
    Ok(value)
}

fn post(text: &str) -> Value {
    json!({"zh_cn":{"content":[[{"tag":"md","text":text}]]}})
}

impl Reply<'_> {
    async fn api(&self, method: &str, path: &str, data: Value) -> Result<Value> {
        let mut env = self.env.clone();
        env.insert("SG_API".into(), format!("/open-apis/{path}"));
        env.insert("SG_METHOD".into(), method.into());
        env.insert("SG_BODY".into(), data.to_string());
        let cmd = match (cfg!(windows), data.is_null()) {
            (true, true) => "lark-cli api $env:SG_METHOD $env:SG_API --as bot",
            (true, false) => {
                "$env:SG_BODY | lark-cli api $env:SG_METHOD $env:SG_API --as bot --data -"
            }
            (false, true) => r#"lark-cli api "$SG_METHOD" "$SG_API" --as bot"#,
            (false, false) => {
                r#"printf '%s' "$SG_BODY" | lark-cli api "$SG_METHOD" "$SG_API" --as bot --data -"#
            }
        };
        // A stalled progress request must not hold up the answer for the shell's 120s timeout.
        let result = tokio::time::timeout(Duration::from_secs(10), lark(self.rt, &env, cmd))
            .await
            .context("飞书消息接口超时")??;
        Ok(result["data"].clone())
    }

    async fn send(&self, kind: &str, content: Value, key: &str) -> Result<Value> {
        let uuid = crate::crypto::sha256_hex(format!("{}:{key}", self.message).as_bytes());
        self.api(
            "POST",
            &format!("im/v1/messages/{}/reply", self.message),
            json!({
                "msg_type":kind,"content":content.to_string(),"uuid":&uuid[..40]
            }),
        )
        .await
    }

    async fn mark(&self) -> Result<String> {
        let v = self
            .api(
                "POST",
                &format!("im/v1/messages/{}/reactions", self.message),
                json!({"reaction_type":{"emoji_type":"THINKING"}}),
            )
            .await?;
        // Feishu uses padded URL-safe Base64. Preserve the padding in the DELETE path.
        let reaction = v["reaction_id"].as_str().context("无表情 ID")?;
        id(reaction.trim_end_matches('='))?;
        Ok(reaction.into())
    }

    async fn deliver(&self, answer: &str, progress: Option<Progress>) -> Result<Vec<String>> {
        let parts = markdown::split(answer);
        let mut start = 0;
        let mut sent_ids = Vec::new();
        if let Some(mut p) = progress {
            let first = if parts.len() > 1 {
                "回复较长，完整内容见下方分段消息。"
            } else {
                answer
            };
            match p.update(self, first).await {
                Ok(()) if parts.len() == 1 => {
                    start = 1;
                    if let Some(mid) = p.message_id() {
                        sent_ids.push(mid.to_string());
                    }
                }
                Ok(()) => {
                    if let Some(mid) = p.message_id() {
                        sent_ids.push(mid.to_string());
                    }
                }
                Err(e) => tracing::warn!("更新飞书最终答复失败，另发消息：{e}"),
            }
            p.close(self).await;
        }
        for (i, part) in parts.iter().enumerate().skip(start) {
            let key = format!("answer-{i}");
            let sent = match self.send("post", post(part), &key).await {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!("飞书富文本发送失败，改用普通文本：{e}");
                    self.send("text", json!({"text":part}), &key).await?
                }
            };
            if let Some(mid) = sent["message_id"].as_str().filter(|s| !s.is_empty()) {
                sent_ids.push(mid.to_string());
            }
        }
        Ok(sent_ids)
    }
}

enum Progress {
    Card {
        card: String,
        sequence: u32,
        message_id: Option<String>,
    },
    Post(String),
}

impl Progress {
    fn message_id(&self) -> Option<&str> {
        match self {
            Self::Card { message_id, .. } => message_id.as_deref(),
            Self::Post(mid) => Some(mid.as_str()),
        }
    }

    async fn card(reply: &Reply<'_>, text: &str) -> Result<Self> {
        let body = json!({"schema":"2.0","config":{"streaming_mode":true,"update_multi":true},
            "body":{"elements":[{"tag":"markdown","element_id":"answer","content":text}]}});
        let data = reply
            .api(
                "POST",
                "cardkit/v1/cards",
                json!({"type":"card_json","data":body.to_string()}),
            )
            .await?;
        let card = id(data["card_id"].as_str().context("无卡片 ID")?)?.to_string();
        let sent = reply
            .send(
                "interactive",
                json!({"type":"card","data":{"card_id":card}}),
                "progress",
            )
            .await?;
        let message_id = sent["message_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Ok(Self::Card {
            card,
            sequence: 0,
            message_id,
        })
    }

    async fn open(reply: &Reply<'_>, text: &str) -> Result<Self> {
        match Self::card(reply, text).await {
            Ok(card) => Ok(card),
            Err(e) => {
                tracing::warn!("飞书流式卡片不可用，改用富文本：{e}");
                let v = reply.send("post", post(text), "progress").await?;
                Ok(Self::Post(
                    id(v["message_id"].as_str().context("无进度消息 ID")?)?.into(),
                ))
            }
        }
    }

    async fn update(&mut self, reply: &Reply<'_>, text: &str) -> Result<()> {
        match self {
            Self::Card { card, sequence, .. } => {
                *sequence += 1;
                reply
                    .api(
                        "PUT",
                        &format!("cardkit/v1/cards/{card}/elements/answer/content"),
                        json!({"sequence":*sequence,"content":text}),
                    )
                    .await?;
            }
            Self::Post(message) => {
                reply
                    .api(
                        "PUT",
                        &format!("im/v1/messages/{message}"),
                        json!({"msg_type":"post","content":post(text).to_string()}),
                    )
                    .await?;
            }
        }
        Ok(())
    }

    async fn close(&mut self, reply: &Reply<'_>) {
        if let Self::Card { card, sequence, .. } = self {
            let settings = json!({"config":{"streaming_mode":false}});
            if let Err(e) = reply
                .api(
                    "PATCH",
                    &format!("cardkit/v1/cards/{card}/settings"),
                    json!({"sequence":*sequence+1,"settings":settings.to_string()}),
                )
                .await
            {
                tracing::warn!("关闭飞书卡片流式模式失败：{e}");
            }
        }
    }
}

// The model writes only public text and tool labels to a latest-value channel.
// Slow API calls coalesce updates rather than blocking generation or accumulating tokens.
async fn show_progress(reply: &Reply<'_>, mut rx: watch::Receiver<String>) -> Option<Progress> {
    let started = Instant::now();
    let mut current = None;
    let mut last = String::new();
    let mut edits = 0;
    let mut delay = Duration::from_secs(3);
    loop {
        let tick = sleep(delay);
        tokio::pin!(tick);
        loop {
            tokio::select! {
                changed = rx.changed() => if changed.is_err() {return current;},
                _ = &mut tick => break,
            }
        }
        if rx.has_changed().is_err() {
            return current;
        }
        if started.elapsed() >= Duration::from_secs(540) {
            if let Some(mut p) = current {
                let _ = p
                    .update(reply, "任务仍在后台执行，完成后会另发结果。")
                    .await;
                p.close(reply).await;
            }
            return None;
        }
        let mut text = rx.borrow_and_update().clone();
        if text.is_empty() {
            text = "正在处理…".into();
        }
        if text.len() > 12000 {
            text = "正在整理长回复…".into();
        }
        delay = Duration::from_millis(1200);
        if text == last {
            continue;
        }
        match &mut current {
            None => match Progress::open(reply, &text).await {
                Ok(p) => current = Some(p),
                Err(e) => {
                    tracing::warn!("飞书进度提示失败：{e}");
                    return None;
                }
            },
            Some(p) => {
                if matches!(p, Progress::Post(_)) {
                    // Reserve edits for completion and avoid displaying partial markup on legacy posts.
                    if edits >= 15 || !text.ends_with('…') {
                        continue;
                    }
                }
                if let Err(e) = p.update(reply, &text).await {
                    tracing::warn!("飞书进度更新失败：{e}");
                    return current;
                }
                edits += 1;
            }
        }
        last = text;
    }
}

fn format_feishu_error(err: &anyhow::Error) -> String {
    let raw = format!("{err:#}");
    let lower = raw.to_lowercase();
    if raw.contains("API Key") || raw.contains("尚未同步大模型") {
        return "服务端尚未配置或同步可用的大模型 API Key，请先在桌面端配置并同步后再试。".into();
    }
    if lower.contains("timed out") || lower.contains("timeout") || raw.contains("超时") {
        return "模型响应超时，未能生成完整答复。若任务涉及写入，请先核实执行结果再重试（或发送「继续」）。".into();
    }
    if raw.contains("大模型接口返回") {
        return "上游大模型接口返回异常（可能是限流、服务抖动或上下文过长），未能生成完整答复。若任务涉及写入，请先核实执行结果再重试。".into();
    }
    "未能生成完整答复。若任务涉及写入，请先核实执行结果再重试。".into()
}

pub(super) async fn chat(
    rt: &AgentRuntime,
    user_hash: &str,
    msg: Incoming,
    slots: &Semaphore,
) -> Result<()> {
    let message = id(&msg.message_id)?;
    let now = Utc::now();
    let tz = context::feishu_timezone();
    let day_key = context::day_key_for(now, tz);
    let session_id = context::daily_session_id(user_hash, &day_key);
    let session_title = context::daily_session_title(&day_key);
    if !rt
        .store
        .claim_feishu_message_with_title(&session_id, &session_title, message)?
    {
        return Ok(());
    }
    let mut env = rt.cli.materialize_secrets(&rt.store)?;
    env.insert("SG_CLI_PATH".into(), rt.cli.build_path_env());
    let reply = Reply { rt, message, env };

    let action = context::resolve_feishu_action(
        &rt.store,
        user_hash,
        now,
        tz,
        context::hot_window_secs(),
        msg.reply_to.as_deref(),
        &msg.content,
    )?;

    let plan = match action {
        context::FeishuAction::InstantReply(text) => {
            reply.deliver(&text, None).await?;
            return Ok(());
        }
        context::FeishuAction::RunTurn(plan) => plan,
    };

    let (tx, rx) = watch::channel("正在排队…".to_owned());
    let run = async {
        let _permit = slots
            .acquire()
            .await
            .expect("listener semaphore remains open");
        tx.send_replace(String::new());
        let result = rt.feishu_turn(&plan, message, &tx).await;
        drop(tx);
        result
    };
    let respond = async {
        let (turn_result, progress) = tokio::join!(run, show_progress(&reply, rx));
        match turn_result {
            Ok(output) => {
                if output.paused_for_continue {
                    tracing::info!(
                        "飞书长任务已达单轮步数上限并询问用户是否继续 (msg={}, session={}, seg=#{})",
                        message,
                        plan.session_id,
                        plan.segment.seq
                    );
                }
                let bot_ids = reply.deliver(&output.answer, progress).await?;
                if let Err(e) = rt.store.link_feishu_messages(
                    &plan.session_id,
                    plan.segment.id,
                    Some(output.assistant_chat_msg_id),
                    "assistant",
                    &bot_ids,
                ) {
                    tracing::warn!("绑定飞书回复消息上下文映射失败：{e}");
                }
                Ok(())
            }
            Err(e) => {
                tracing::warn!(
                    "飞书对话执行失败 (msg={}, session={}, seg=#{}): {e:#}",
                    message,
                    plan.session_id,
                    plan.segment.seq
                );
                let hint = format_feishu_error(&e);
                let _ = reply.deliver(&hint, progress).await?;
                Ok(())
            }
        }
    };
    // Sending a reply never waits on the optional reaction API.
    let (mark, result) = tokio::join!(reply.mark(), respond);
    match mark {
        Ok(reaction) => {
            if let Err(e) = reply
                .api(
                    "DELETE",
                    &format!("im/v1/messages/{message}/reactions/{reaction}"),
                    Value::Null,
                )
                .await
            {
                tracing::warn!("移除飞书思考表情失败：{e}");
            }
        }
        Err(e) => tracing::warn!("飞书思考表情不可用：{e}"),
    }
    result
}
