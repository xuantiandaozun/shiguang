use crate::store::{FeishuSegment, Store};
use anyhow::Result;
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use shiguang_protocol::ServerChatMessage;

pub const DEFAULT_HOT_WINDOW_MINS: i64 = 30;
const CURRENT_SEGMENT_MSG_LIMIT: usize = 24;
const PARENT_SEGMENT_MSG_LIMIT: usize = 12;

pub fn feishu_timezone() -> Tz {
    std::env::var("SHIGUANG_TZ")
        .ok()
        .and_then(|raw| raw.trim().parse::<Tz>().ok())
        .unwrap_or(chrono_tz::Asia::Shanghai)
}

pub fn hot_window_secs() -> i64 {
    std::env::var("SHIGUANG_FEISHU_HOT_WINDOW_MINS")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|&m| m >= 1 && m <= 24 * 60)
        .unwrap_or(DEFAULT_HOT_WINDOW_MINS)
        * 60
}

pub fn day_key_for(now: DateTime<Utc>, tz: Tz) -> String {
    now.with_timezone(&tz).format("%Y-%m-%d").to_string()
}

pub fn format_hm(iso: &str, tz: Tz) -> String {
    DateTime::parse_from_rfc3339(iso)
        .map(|dt| dt.with_timezone(&tz).format("%H:%M").to_string())
        .unwrap_or_else(|_| "--:--".to_string())
}

pub fn daily_session_id(user_hash: &str, day_key: &str) -> String {
    format!("feishu_{user_hash}_{day_key}")
}

pub fn daily_session_title(day_key: &str) -> String {
    format!("飞书私信 · {day_key}")
}

#[derive(Debug)]
pub enum FeishuAction {
    /// 显式控制指令直接回复，无需调用大模型
    InstantReply(String),
    /// 携带解析好的分段上下文进入大模型对话
    RunTurn(FeishuTurnPlan),
}

#[derive(Debug, Clone)]
pub struct FeishuTurnPlan {
    pub user_hash: String,
    pub day_key: String,
    pub session_id: String,
    pub segment: FeishuSegment,
    /// 真正送给大模型的历史对话（若通过跨天引用或 /continue 衔接，前面会附带父段摘要/尾部消息）
    pub history_messages: Vec<ServerChatMessage>,
    /// 跨段/跨天父片段尾部消息（如果有）
    pub parent_messages: Vec<ServerChatMessage>,
    /// 附加到 System Prompt 的时间、今日更早话题目录与历史召回说明
    pub system_addon: String,
    /// 实际传给模型的本轮用户问题（若引用了历史消息会附带轻量引用锚点）
    pub model_question: String,
    /// 落库保存的原始用户提问文本
    pub raw_question: String,
}

enum CommandKind<'a> {
    NewTopic,
    Continue { trailing: &'a str },
    Status,
    None,
}

fn parse_command(text: &str) -> CommandKind<'_> {
    let trimmed = text.trim();
    let lower = trimmed.to_lowercase();
    if matches!(
        lower.as_str(),
        "/new" | "/reset" | "新话题" | "开启新话题" | "重新开始"
    ) {
        return CommandKind::NewTopic;
    }
    if matches!(lower.as_str(), "/context" | "/status" | "查看上下文") {
        return CommandKind::Status;
    }
    if lower == "/continue" {
        return CommandKind::Continue { trailing: "" };
    }
    if let Some(rest) = trimmed
        .strip_prefix("/continue ")
        .or_else(|| trimmed.strip_prefix("/CONTINUE "))
    {
        return CommandKind::Continue {
            trailing: rest.trim(),
        };
    }
    CommandKind::None
}

fn is_within_hot_window(last_active_at: &str, now: DateTime<Utc>, window_secs: i64) -> bool {
    let Ok(last) = DateTime::parse_from_rfc3339(last_active_at) else {
        return false;
    };
    let elapsed = now.signed_duration_since(last.with_timezone(&Utc)).num_seconds();
    elapsed >= 0 && elapsed <= window_secs
}

pub fn resolve_feishu_action(
    store: &Store,
    user_hash: &str,
    now: DateTime<Utc>,
    tz: Tz,
    window_secs: i64,
    reply_to: Option<&str>,
    content: &str,
) -> Result<FeishuAction> {
    let day_key = day_key_for(now, tz);
    let session_id = daily_session_id(user_hash, &day_key);
    let now_str = now.to_rfc3339();
    store.ensure_feishu_session(&session_id, &daily_session_title(&day_key), &now_str)?;

    // 1. 显式控制指令（未引用特定消息时生效）
    if reply_to.map(str::trim).filter(|s| !s.is_empty()).is_none() {
        match parse_command(content) {
            CommandKind::NewTopic => {
                store.close_feishu_segments_for_day(user_hash, &day_key)?;
                return Ok(FeishuAction::InstantReply(
                    "已开启新话题，接下来的消息将从全新上下文开始（如需回顾今日更早内容可直接提及，或引用历史消息回复）。".into(),
                ));
            }
            CommandKind::Status => {
                let segs = store.list_feishu_segments_for_day(user_hash, &day_key)?;
                let mut lines = vec![format!(
                    "当前飞书会话：{}（换日：00:00，热窗口：{} 分钟）",
                    day_key,
                    window_secs / 60
                )];
                if segs.is_empty() {
                    lines.push("今日暂无历史话题，下一条消息将开启话题 #1。".into());
                } else {
                    if let Some(last) = segs.last() {
                        let active = !last.closed
                            && is_within_hot_window(&last.last_active_at, now, window_secs);
                        if active {
                            lines.push(format!(
                                "当前活跃话题：#{}「{}」（{}轮，活跃至 {}）",
                                last.seq,
                                display_title(last),
                                (last.msg_count / 2).max(1),
                                format_hm(&last.last_active_at, tz)
                            ));
                        } else {
                            lines.push(
                                "当前无活跃热窗口话题，下一条消息将自动开启新话题（发 `/continue` 可续接上一个话题）。"
                                    .into(),
                            );
                        }
                    }
                    lines.push(String::new());
                    lines.push("今日话题列表：".into());
                    for s in &segs {
                        let mark = if !s.closed
                            && is_within_hot_window(&s.last_active_at, now, window_secs)
                        {
                            "活跃"
                        } else {
                            "已切分"
                        };
                        lines.push(format!(
                            "- #{} ({}~{}, {}轮, {}) {}",
                            s.seq,
                            format_hm(&s.started_at, tz),
                            format_hm(&s.last_active_at, tz),
                            (s.msg_count / 2).max(1),
                            mark,
                            display_title(s)
                        ));
                    }
                }
                lines.push(String::new());
                lines.push("指令：`/new` 强制开新话题 · `/continue` 续接上一段 · 直接引用历史消息可精准接续对应上下文。".into());
                return Ok(FeishuAction::InstantReply(lines.join("\n")));
            }
            CommandKind::Continue { trailing } => {
                let Some(prev) = store.latest_non_empty_feishu_segment(user_hash)? else {
                    return Ok(FeishuAction::InstantReply(
                        "目前还没有可续接的历史话题，直接发送你的需求即可开始。".into(),
                    ));
                };
                let target_seg = if prev.day_key == day_key {
                    store.reactivate_feishu_segment(prev.id, &now_str)?;
                    store
                        .get_feishu_segment(prev.id)?
                        .unwrap_or_else(|| prev.clone())
                } else {
                    store.create_feishu_segment(
                        &session_id,
                        user_hash,
                        &day_key,
                        Some(prev.id),
                        &now_str,
                    )?
                };
                if trailing.is_empty() {
                    let hint = if target_seg.parent_segment_id.is_some() {
                        format!(
                            "已衔接 {} 的话题「{}」到今日话题 #{}，请继续发送你的指令。",
                            prev.day_key,
                            display_title(&prev),
                            target_seg.seq
                        )
                    } else {
                        format!(
                            "已重新激活今日话题 #{}「{}」，请继续发送你的指令。",
                            target_seg.seq,
                            display_title(&target_seg)
                        )
                    };
                    return Ok(FeishuAction::InstantReply(hint));
                }
                return build_turn_plan(
                    store,
                    user_hash,
                    &day_key,
                    &session_id,
                    target_seg,
                    now,
                    tz,
                    trailing,
                    None,
                );
            }
            CommandKind::None => {}
        }
    }

    // 2. 飞书引用回复：优先定位被引用消息所属的片段（同天直连 / 跨天继承）
    let mut quoted_anchor: Option<(String, String)> = None;
    if let Some(parent_mid) = reply_to.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(link) = store.lookup_feishu_msg_link(parent_mid)? {
            if let Some(preview) = link.content_preview.clone().filter(|s| !s.is_empty()) {
                quoted_anchor = Some((link.role.clone(), preview));
            }
            if let Some(ref_seg) = store.get_feishu_segment(link.segment_id)? {
                let seg = if ref_seg.day_key == day_key {
                    store.reactivate_feishu_segment(ref_seg.id, &now_str)?;
                    store.get_feishu_segment(ref_seg.id)?.unwrap_or(ref_seg)
                } else {
                    // 跨天引用：保持按天归档，同时把被引用片段挂为父上下文
                    store.create_feishu_segment(
                        &session_id,
                        user_hash,
                        &day_key,
                        Some(ref_seg.id),
                        &now_str,
                    )?
                };
                return build_turn_plan(
                    store,
                    user_hash,
                    &day_key,
                    &session_id,
                    seg,
                    now,
                    tz,
                    content,
                    quoted_anchor,
                );
            }
        }
    }

    // 3. 普通消息：按当天 + 30 分钟热窗口决定沿用或新建片段
    let seg = match store.latest_feishu_segment_for_day(user_hash, &day_key)? {
        Some(latest)
            if !latest.closed && is_within_hot_window(&latest.last_active_at, now, window_secs) =>
        {
            latest
        }
        _ => store.create_feishu_segment(&session_id, user_hash, &day_key, None, &now_str)?,
    };

    build_turn_plan(
        store,
        user_hash,
        &day_key,
        &session_id,
        seg,
        now,
        tz,
        content,
        quoted_anchor,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_turn_plan(
    store: &Store,
    user_hash: &str,
    day_key: &str,
    session_id: &str,
    segment: FeishuSegment,
    now: DateTime<Utc>,
    tz: Tz,
    question: &str,
    quoted_anchor: Option<(String, String)>,
) -> Result<FeishuAction> {
    let history_messages = store.load_segment_messages(segment.id, CURRENT_SEGMENT_MSG_LIMIT)?;
    let parent_messages = match segment.parent_segment_id {
        Some(pid) => store.load_segment_messages(pid, PARENT_SEGMENT_MSG_LIMIT)?,
        None => Vec::new(),
    };

    // 仅注入【今天】的其他更早话题目录（不含当前片段自身）；更早日期由 recall_feishu_history 工具按需查
    let today_segments = store.list_feishu_segments_for_day(user_hash, day_key)?;
    let other_today: Vec<&FeishuSegment> = today_segments
        .iter()
        .filter(|s| s.id != segment.id && s.msg_count > 0)
        .collect();

    let local_now = now.with_timezone(&tz);
    let mut system_addon = format!(
        "\n【飞书私信上下文规则】\n当前时间：{}（{}，今日会话 {} · 话题 #{}）。\n\
         - 本次对话默认只在当前话题片段内保持上下文，避免与更早无关任务串台。\n\
         - 若用户提及今天更早的话题、昨天或更早日期的飞书记录，请先调用 `recall_feishu_history` 查阅对应记录后再回答，切勿凭空猜测。\n",
        local_now.format("%Y-%m-%d %H:%M"),
        tz,
        day_key,
        segment.seq
    );

    if !other_today.is_empty() {
        system_addon.push_str(
            "\n【今日更早话题索引（默认与当前无关，仅当用户明确指代/要求续接时再调用 `recall_feishu_history` 查看详情）】\n",
        );
        for s in other_today {
            let turns = (s.msg_count / 2).max(1);
            let sum = if s.summary.is_empty() {
                "（无摘要）"
            } else {
                s.summary.as_str()
            };
            system_addon.push_str(&format!(
                "- #{} ({}~{}, {}轮) 主题：{} | 摘要：{}\n",
                s.seq,
                format_hm(&s.started_at, tz),
                format_hm(&s.last_active_at, tz),
                turns,
                display_title(s),
                sum
            ));
        }
    }

    let model_question = if let Some((role, preview)) = quoted_anchor {
        let who = if role == "assistant" { "你之前的回复" } else { "我之前的消息" };
        format!("（用户引用了{who}：「{preview}」）\n{question}")
    } else {
        question.to_string()
    };

    Ok(FeishuAction::RunTurn(FeishuTurnPlan {
        user_hash: user_hash.to_string(),
        day_key: day_key.to_string(),
        session_id: session_id.to_string(),
        segment,
        history_messages,
        parent_messages,
        system_addon,
        model_question,
        raw_question: question.to_string(),
    }))
}

fn display_title(seg: &FeishuSegment) -> &str {
    if seg.title.trim().is_empty() {
        "未命名话题"
    } else {
        seg.title.as_str()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::Vault;
    use chrono::TimeZone;

    fn shanghai(y: i32, m: u32, d: u32, hh: u32, mm: u32) -> DateTime<Utc> {
        chrono_tz::Asia::Shanghai
            .with_ymd_and_hms(y, m, d, hh, mm, 0)
            .single()
            .unwrap()
            .with_timezone(&Utc)
    }

    fn temp_store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), Vault::new([9u8; 32])).unwrap();
        (dir, store)
    }

    #[test]
    fn splits_by_standard_midnight_and_30min_gap_with_today_index() {
        let (_dir, store) = temp_store();
        let tz = chrono_tz::Asia::Shanghai;
        let user_hash = "user_abc";
        let win = 30 * 60;

        // 09:00 第一轮 -> 开启今日 #1
        let t1 = shanghai(2026, 12, 18, 9, 0);
        let FeishuAction::RunTurn(p1) =
            resolve_feishu_action(&store, user_hash, t1, tz, win, None, "排查 nginx 502").unwrap()
        else {
            panic!("expected RunTurn");
        };
        assert_eq!(p1.day_key, "2026-12-18");
        assert_eq!(p1.segment.seq, 1);
        assert!(p1.history_messages.is_empty());
        let (_u1, a1) = store
            .save_feishu_segment_turn(
                &p1.session_id,
                p1.segment.id,
                "om_u1",
                "排查 nginx 502",
                "已定位到 upstream 超时。",
                "",
                false,
                &t1.to_rfc3339(),
            )
            .unwrap();
        store
            .link_feishu_messages(&p1.session_id, p1.segment.id, Some(a1), "assistant", &["om_b1".into()])
            .unwrap();

        // 09:29（29分钟内）-> 沿用 #1 并带入上下文
        let t2 = shanghai(2026, 12, 18, 9, 29);
        let FeishuAction::RunTurn(p2) =
            resolve_feishu_action(&store, user_hash, t2, tz, win, None, "怎么改配置？").unwrap()
        else {
            panic!("expected RunTurn");
        };
        assert_eq!(p2.segment.id, p1.segment.id);
        assert_eq!(p2.history_messages.len(), 2);
        assert!(!p2.system_addon.contains("今日更早话题索引"));
        store
            .save_feishu_segment_turn(
                &p2.session_id,
                p2.segment.id,
                "om_u2",
                "怎么改配置？",
                "调大 proxy_read_timeout 即可。",
                "",
                false,
                &t2.to_rfc3339(),
            )
            .unwrap();

        // 10:00（距 09:29 超过 30 分钟）-> 开启 #2，历史清空，但今日索引列出 #1
        let t3 = shanghai(2026, 12, 18, 10, 0);
        let FeishuAction::RunTurn(p3) =
            resolve_feishu_action(&store, user_hash, t3, tz, win, None, "查一下天气").unwrap()
        else {
            panic!("expected RunTurn");
        };
        assert_eq!(p3.segment.seq, 2);
        assert!(p3.history_messages.is_empty());
        assert!(p3.system_addon.contains("今日更早话题索引"));
        assert!(p3.system_addon.contains("排查 nginx 502"));
        store
            .save_feishu_segment_turn(
                &p3.session_id,
                p3.segment.id,
                "om_u3",
                "查一下天气",
                "今天晴朗 18 度。",
                "",
                false,
                &t3.to_rfc3339(),
            )
            .unwrap();

        // 23:55 发消息，次日 00:05（虽仅隔 10 分钟但已跨 00:00）-> 必须独立按天切分，且不含昨日目录
        let t_late = shanghai(2026, 12, 18, 23, 55);
        let FeishuAction::RunTurn(p_late) =
            resolve_feishu_action(&store, user_hash, t_late, tz, win, None, "睡前记个事").unwrap()
        else {
            panic!("expected RunTurn");
        };
        store
            .save_feishu_segment_turn(
                &p_late.session_id,
                p_late.segment.id,
                "om_late",
                "睡前记个事",
                "记好了。",
                "",
                false,
                &t_late.to_rfc3339(),
            )
            .unwrap();

        let t_next = shanghai(2026, 12, 19, 0, 5);
        let FeishuAction::RunTurn(p_next) =
            resolve_feishu_action(&store, user_hash, t_next, tz, win, None, "早安").unwrap()
        else {
            panic!("expected RunTurn");
        };
        assert_eq!(p_next.day_key, "2026-12-19");
        assert_eq!(p_next.segment.seq, 1);
        assert!(p_next.history_messages.is_empty());
        assert!(!p_next.system_addon.contains("今日更早话题索引"));
        assert!(!p_next.system_addon.contains("睡前记个事"));

        // 跨天依然可通过 recall_feishu_history 查回昨日内容
        let recalled_day = store
            .recall_feishu_history(user_hash, "2026-12-19", Some("2026-12-18"), None, None, 10)
            .unwrap();
        assert!(recalled_day.contains("排查 nginx 502"));
        let recalled_kw = store
            .recall_feishu_history(user_hash, "2026-12-19", None, None, Some("proxy_read_timeout"), 10)
            .unwrap();
        assert!(recalled_kw.contains("2026-12-18 #1"));
    }

    #[test]
    fn quote_reply_and_commands_bridge_context() {
        let (_dir, store) = temp_store();
        let tz = chrono_tz::Asia::Shanghai;
        let user_hash = "user_xyz";
        let win = 30 * 60;

        let t1 = shanghai(2026, 12, 18, 10, 0);
        let FeishuAction::RunTurn(p1) =
            resolve_feishu_action(&store, user_hash, t1, tz, win, None, "整理日报").unwrap()
        else {
            panic!("expected RunTurn");
        };
        let (_u1, a1) = store
            .save_feishu_segment_turn(
                &p1.session_id,
                p1.segment.id,
                "om_q1",
                "整理日报",
                "已整理 3 个仓库，是否继续补齐第 4 个？",
                "",
                true,
                &t1.to_rfc3339(),
            )
            .unwrap();
        store
            .link_feishu_messages(&p1.session_id, p1.segment.id, Some(a1), "assistant", &["om_a1".into()])
            .unwrap();

        // /new 强制切段
        let t2 = shanghai(2026, 12, 18, 10, 5);
        let act = resolve_feishu_action(&store, user_hash, t2, tz, win, None, "/new").unwrap();
        assert!(matches!(act, FeishuAction::InstantReply(_)));

        // 切段后发普通消息 -> 进 #2 且无 #1 正文
        let t3 = shanghai(2026, 12, 18, 10, 6);
        let FeishuAction::RunTurn(p2) =
            resolve_feishu_action(&store, user_hash, t3, tz, win, None, "聊点别的").unwrap()
        else {
            panic!("expected RunTurn");
        };
        assert_eq!(p2.segment.seq, 2);
        assert!(p2.history_messages.is_empty());

        // 3 小时后引用 #1 的机器人消息 -> 精准切回 #1 并带回上下文与引用锚点
        let t4 = shanghai(2026, 12, 18, 13, 30);
        let FeishuAction::RunTurn(p_quote) =
            resolve_feishu_action(&store, user_hash, t4, tz, win, Some("om_a1"), "继续").unwrap()
        else {
            panic!("expected RunTurn");
        };
        assert_eq!(p_quote.segment.id, p1.segment.id);
        assert_eq!(p_quote.history_messages.len(), 2);
        assert!(p_quote.model_question.contains("已整理 3 个仓库"));

        // 次日引用昨天的消息 -> 留在次日会话新建 #1，同时 parent_messages 继承昨日片段
        let t_next = shanghai(2026, 12, 19, 9, 0);
        let FeishuAction::RunTurn(p_cross) =
            resolve_feishu_action(&store, user_hash, t_next, tz, win, Some("om_a1"), "按昨天这个发一份")
                .unwrap()
        else {
            panic!("expected RunTurn");
        };
        assert_eq!(p_cross.day_key, "2026-12-19");
        assert_eq!(p_cross.segment.parent_segment_id, Some(p1.segment.id));
        assert_eq!(p_cross.parent_messages.len(), 2);

        // 跨天 /continue 带指令也能继承上一段
        let t_cont = shanghai(2026, 12, 20, 9, 0);
        let FeishuAction::RunTurn(p_cont) =
            resolve_feishu_action(&store, user_hash, t_cont, tz, win, None, "/continue 补发给我")
                .unwrap()
        else {
            panic!("expected RunTurn");
        };
        assert_eq!(p_cont.day_key, "2026-12-20");
        assert_eq!(p_cont.raw_question, "补发给我");
        assert_eq!(p_cont.parent_messages.len(), 2);
    }
}
