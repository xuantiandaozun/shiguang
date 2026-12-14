use crate::commands::load_settings;
use crate::db::{ChatMsg, ToolCallReplay};
use crate::llm::{client, prompts, tools};
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use tauri::{AppHandle, Emitter, Manager};

/// 单次请求最多直接嵌入的图片数，避免撑爆请求体。
const MAX_NATIVE_IMAGES: usize = 8;
/// 先加载足够多的历史，再由 token 预算和持久化检查点裁剪；不能用固定 30 条
/// 代替上下文管理，否则短消息会在尚未触发摘要前静默丢失。
const MAX_HISTORY_MESSAGES: usize = 200;
const NATIVE_VISION_NOTICE: &str = "\n当前对话模型原生支持看图：用户附件和工具截图中的图片会直接嵌入消息，请直接观察画面布局、视觉元素与文字；无需为此降级使用 OCR。";

/// 单次任务的工具调用轮次初始预算。快用完时按进度续：有进展每次加
/// EXTEND_TOOL_ROUNDS，最多到 HARD_MAX_TOOL_ROUNDS；原地打转则按时收尾。
const BASE_TOOL_ROUNDS: usize = 50;
const EXTEND_TOOL_ROUNDS: usize = 30;
const HARD_MAX_TOOL_ROUNDS: usize = 150;
/// 倒数第几轮时判断是否续轮（不续则注入收尾提醒）
const WARN_BEFORE_END: usize = 3;

/// 一个预算窗口内的进展信号。
#[derive(Debug, Default, Clone, PartialEq)]
struct ProgressWindow {
    /// 窗口内进度清单新完成的项数
    todo_completed_delta: usize,
    calls: usize,
    failures: usize,
    /// 重复调用提醒次数（同一工具+相同参数反复调用）
    repeat_reminders: usize,
}

/// 本轮推荐技能的提示：放在对话末尾，不改动前面的技能目录（保持前缀缓存）。
fn skill_relevance_note(name: &str, description: &str) -> String {
    let description: String = description.chars().take(120).collect();
    format!(
        "<skill_relevance>\n本轮请求很可能适用技能 `{name}`（{description}）。动手前先 load_skill 读它，按其中步骤和注意事项做；读完发现不适用就按实际情况处理。\n</skill_relevance>"
    )
}

/// 是否续轮：进度清单有新完成项就续；否则要求失败少、没有原地重复，
/// 且（配置了 Jev 并有把握时）Jev 评估至少"有一些进展"。
fn should_extend(window: &ProgressWindow, jev: Option<(f64, f64)>, min_confidence: f64) -> bool {
    if window.todo_completed_delta > 0 {
        return true;
    }
    if window.calls == 0 {
        return false;
    }
    let healthy = window.repeat_reminders == 0 && window.failures as f64 <= window.calls as f64 * 0.3;
    match jev {
        Some((score, confidence)) if confidence >= min_confidence => healthy && score >= 1.0,
        _ => healthy,
    }
}

/// 模型可能以纯文本形式输出工具调用的标记对（DeepSeek 特殊 token / DSML / XML 风格）。
/// 无工具请求（收尾总结）时模型尤其容易把这些写进正文，需过滤。
const TOOL_TEXT_MARKERS: &[(&str, &str)] = &[
    ("<｜tool▁calls▁begin｜>", "<｜tool▁calls▁end｜>"),
    ("<｜tool▁call▁begin｜>", "<｜tool▁call▁end｜>"),
    ("<tool_call>", "</tool_call>"),
    // DeepSeek DSML 格式：invoke 标记不带结尾 >，因为后面跟着 name 属性
    ("<｜｜DSML｜｜tool_calls>", "</｜｜DSML｜｜tool_calls>"),
    ("<｜｜DSML｜｜invoke", "</｜｜DSML｜｜invoke>"),
];

/// 模型把工具调用写成正文时，提醒改用标准格式重试的上限（防死循环）
const MAX_TEXT_CALL_RETRIES: usize = 3;

struct WindowTurnGuard {
    app: AppHandle,
    session_id: i64,
}

impl Drop for WindowTurnGuard {
    fn drop(&mut self) {
        if let Some(state) = self.app.try_state::<crate::AppState>() {
            state.chat_windows.set_turn_finished(self.session_id);
        }
        let _ = self.app.emit("chat-windows-changed", ());
    }
}

pub async fn run_chat(
    app: AppHandle,
    session_id: i64,
    mut request_message_id: i64,
    cancel: tokio_util::sync::CancellationToken,
) -> Result<()> {
    let _window_guard = WindowTurnGuard {
        app: app.clone(),
        session_id,
    };
    // 本轮处理过的用户消息（开头那条 + 中途追问），最终回复要关联到全部。
    let mut request_ids = vec![request_message_id];
    let mut settings = {
        let state = app.state::<crate::AppState>();
        load_settings(&state.db)
    };
    settings.temp_path = crate::tempfs::temp_path_display(&app);
    if let Err(error) = crate::commands::ensure_profile_usable(&settings, &settings.active_llm_profile_id) {
        let message = error.to_string();
        let _ = app.state::<crate::AppState>().db.save_chat(session_id,"assistant",&message);
        let _ = app.emit("llm-error", json!({ "session_id": session_id, "message": message }));
        return Ok(());
    }

    if settings.api_key.trim().is_empty() {
        let msg = "尚未配置大模型 API Key。请打开主窗口 →「设置」页填写 Base URL / API Key / 模型后再试。";
        let state = app.state::<crate::AppState>();
        let _ = state.db.save_chat(session_id, "assistant", msg);
        let _ = app.emit("llm-error", json!({ "session_id": session_id, "message": msg }));
        return Ok(());
    }

    let (
        history,
        profile_block,
        replay_calls,
        skills_block,
        lookup_block,
        stored_compact,
        user_goal,
        workspace_list,
    ) = {
        let state = app.state::<crate::AppState>();
        let mut history = state.db.load_chat(session_id, MAX_HISTORY_MESSAGES)?;
        let stored_compact = state.db.get_session_compact(session_id).ok().flatten();
        if let Some((cover_until, _)) = &stored_compact {
            history.retain(|m| m.id > *cover_until);
        }
        let latest_user = history
            .iter()
            .rev()
            .find(|m| m.role == "user")
            .map(|m| m.content.clone())
            .unwrap_or_default();
        let request_ids: Vec<i64> = history
            .iter()
            .filter(|m| m.role == "user")
            .map(|m| m.id)
            .collect();
        let mut replay_calls = state
            .db
            .load_tool_calls_for_messages(session_id, &request_ids)?;
        if stored_compact.is_some() {
            let keep: HashSet<i64> = request_ids.iter().copied().collect();
            replay_calls.retain(|c| keep.contains(&c.request_message_id));
        }
        // 个人信息按需注入：命中求职/发帖等场景或用户主动要求时才加载
        let profile = if crate::llm::profile::should_inject(&latest_user) {
            let entries = state.db.pf_list().unwrap_or_default();
            crate::llm::profile::injection_block(&settings, &entries)
        } else {
            None
        };
        let skills_block = state.skills.catalog_reminder();
        let lookup_block = state.lookup_cache.catalog_block();
        let workspace_list = state.db.workspace_list().unwrap_or_default();
        (
            history,
            profile,
            replay_calls,
            skills_block,
            lookup_block,
            stored_compact,
            latest_user,
            workspace_list,
        )
    };

    // 上下文缓存：系统提示必须逐字节稳定；Skills 目录紧随其后（启用集不变则同样稳定）。
    // 当前时间插在历史之后、本轮工具轮之前：同一轮只往后面追加 assistant/tool，
    // 才能走 DeepSeek「A+B → A+B+C」前缀命中；不要每轮把时间挪到最后。
    let sys = prompts::system_prompt(&settings);
    let mut messages: Vec<Value> = vec![json!({
        "role": "system",
        "content": sys,
    })];
    if let Some(catalog) = &skills_block {
        messages.push(json!({
            "role": "system",
            "content": catalog,
        }));
    }
    // 工作区目录同样按稳定顺序紧随其后，集合不变则前缀缓存不变。
    if let Some(catalog) = crate::workspaces::catalog_block(&workspace_list) {
        messages.push(json!({
            "role": "system",
            "content": catalog,
        }));
    }
    if let Some((_, summary)) = &stored_compact {
        messages.push(crate::compact::checkpoint_message(summary));
    }
    messages.extend(history_with_tool_replay(&history, &replay_calls));
    let cfg = client::LlmConfig::new(&settings.base_url, &settings.api_key, &settings.model);
    let native_vision = settings.model_supports_vision;
    let mut tail = format!(
        "当前时间：{}",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S %A")
    );
    if let Some(pb) = &profile_block {
        tail.push_str(pb);
    }
    if let Some(lb) = &lookup_block {
        tail.push_str(lb);
    }
    if native_vision {
        tail.push_str(NATIVE_VISION_NOTICE);
    }
    // 上一轮因轮数用完停下时带过来的进度：作为检查点，继续时不必翻历史重建状态。
    let carried = app.state::<crate::AppState>().session_todos.take_carried(session_id);
    if let Some(todos) = &carried {
        tail.push_str("\n\n");
        tail.push_str(&crate::session_todo::carry_over_note(todos));
    }
    if user_goal.starts_with(crate::chat_queue::EVENT_PREFIX) {
        tail.push_str("\n\n");
        tail.push_str(&callback_context_note(&app));
    } else {
        // 用户主动发新消息时，若此前有同批暂存或空闲合并窗口内的后台完成事件，顺手带入上下文，避免再额外触发一轮打断。
        let state = app.state::<crate::AppState>();
        let held = state.chat_queue.take_held_events(session_id);
        let pending_ev = state.chat_queue.take_pending_events(session_id);
        if !held.is_empty() || !pending_ev.is_empty() {
            tail.push_str("\n\n<background_updates>\n以下后台任务在你回复前已结束（仅供参考，优先响应用户刚刚的新消息，相关时一并带过即可）：\n");
            for ev in held {
                tail.push_str("- ");
                tail.push_str(ev.text.trim());
                tail.push('\n');
            }
            for ev in pending_ev {
                let body = ev.content.strip_prefix(crate::chat_queue::EVENT_PREFIX).unwrap_or(&ev.content);
                tail.push_str("- ");
                tail.push_str(body.trim());
                tail.push('\n');
            }
            tail.push_str("</background_updates>");
        }
    }
    {
        let state = app.state::<crate::AppState>();
        state.chat_windows.set_turn_started(session_id, &user_goal, None);
    }
    let _ = app.emit("chat-windows-changed", ());
    if let Some(peer_note) = {
        let state = app.state::<crate::AppState>();
        state.chat_windows.peer_context_note(session_id, &state.db)
    } {
        tail.push_str("\n\n");
        tail.push_str(&peer_note);
    }
    // 本轮已完成的工具调用清单（名称+参数+结果摘要），中断时随内容入库，
    // 让下一轮对话能看到已收集的资料而不是从零开始
    let mut tool_log: Vec<String> = Vec::new();

    let http = reqwest::Client::new();
    let mut text_call_retries = 0usize;
    let mut repeat_guard = crate::repeat_guard::RepeatGuard::new();
    let mut jev_workspace: Option<String> = None;
    let mut routed_categories: Vec<String> = if crate::system_one::configured(&settings) {
        let (cards, skill_cards) = {
            let state = app.state::<crate::AppState>();
            // 对话里已经加载过的技能不再推荐。
            let loaded = |name: &str| {
                let tag = format!("<skill_content name=\"{name}\">");
                messages.iter().any(|m| m.get("content").and_then(Value::as_str).is_some_and(|c| c.contains(&tag)))
            };
            let skills: Vec<crate::system_one::SkillCard> = state
                .skills
                .list()
                .into_iter()
                .filter(|s| s.enabled && !loaded(&s.name))
                .map(|s| crate::system_one::SkillCard { name: s.name, description: s.description })
                .collect();
            (tools::registry_category_cards(&state.db), skills)
        };
        let workspace_cards: Vec<crate::system_one::SkillCard> = workspace_list
            .iter()
            .map(|w| {
                let aliases = crate::workspaces::list(w, "aliases").join("、");
                crate::system_one::SkillCard {
                    name: w.name.clone(),
                    description: format!("{} 别名：{aliases}", crate::workspaces::text(w, "summary")),
                }
            })
            .collect();
        let excerpt = |name: &str| {
            let state = app.state::<crate::AppState>();
            let raw = state.skills.read_raw(name).ok()?;
            Some(crate::skills::body_excerpt(&raw, 700))
        };
        let plan = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                finalize_cancelled(&app, session_id, request_message_id, "", &tool_log).await?;
                return Ok(());
            }
            result = crate::system_one::plan_turn(Some(&app), &http, &settings, &user_goal, cards, &skill_cards, excerpt, &workspace_cards) => result,
        };
        match plan {
            Ok(plan) => {
                jev_workspace = plan.workspace.clone();
                if let Some(name) = &plan.skill {
                    let description = skill_cards.iter().find(|s| &s.name == name).map(|s| s.description.as_str()).unwrap_or("");
                    tail.push_str("\n\n");
                    tail.push_str(&skill_relevance_note(name, description));
                }
                match plan.route {
                    Some(route)
                        if route.confidence >= settings.system_one_min_confidence
                            && route.choice != "multi_or_uncertain" =>
                    {
                        vec![route.choice]
                    }
                    _ => Vec::new(),
                }
            }
            Err(e) => {
                log::warn!("System One 工具路由失败，回退完整工具目录: {e}");
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };
    // 工作区：用户消息里点名（名称/别名）优先，其次 Jev 判断，再沿用会话已绑定的。
    let bound_workspace = {
        let state = app.state::<crate::AppState>();
        let named = crate::workspaces::match_in_text(&workspace_list, &user_goal).or_else(|| {
            let name = jev_workspace.as_deref()?;
            workspace_list.iter().find(|w| w.name == name).map(|w| w.id)
        });
        if let Some(id) = named {
            let _ = state.db.set_session_workspace(session_id, Some(id));
            let _ = state.db.workspace_touch(id);
        }
        crate::workspaces::current(&state.db, session_id)
    };
    if let Some(ws) = &bound_workspace {
        app.state::<crate::AppState>()
            .chat_windows
            .set_session_workspace(session_id, ws.name.clone(), ws.root.clone());
        let _ = app.emit("chat-windows-changed", ());
        tail.push_str("\n\n");
        tail.push_str(&crate::workspaces::brief(ws));
        // 路由精简了类别时，保证工作区与外派工具可用。
        if !routed_categories.is_empty() {
            for category in ["workspaces", "agents", "commands", "files"] {
                if !routed_categories.iter().any(|c| c == category) {
                    routed_categories.push(category.to_string());
                }
            }
        }
    }
    // 把本轮动态上下文（时间、后台事件、推荐技能、工作区简报）合并为单条消息插在历史之后，
    // 既保护前面历史的前缀缓存，也避免在末尾堆叠多条分散的 system 消息。
    messages.push(json!({
        "role": "system",
        "content": tail,
    }));

    let mut budget = BASE_TOOL_ROUNDS;
    let mut window = ProgressWindow::default();
    let mut window_todo_base = app.state::<crate::AppState>().session_todos.completed_count(session_id);
    let mut next_round = 0usize;
    while next_round < budget {
        let round = next_round;
        next_round += 1;
        crate::commands::ensure_profile_usable(&settings, &settings.active_llm_profile_id)?;
        if cancel.is_cancelled() {
            finalize_cancelled(&app, session_id, request_message_id, "", &tool_log).await?;
            return Ok(());
        }
        // 用户在 AI 工作时追加的消息、后台事件通知：此刻入库并带进对话。
        // 之后的工具调用挂到最新这条消息下，重放历史时顺序与模型所见一致。
        if round > 0 {
            if let Some(id) = absorb_queued(&app, session_id, &mut messages) {
                request_message_id = id;
                request_ids.push(id);
            }
        }
        if round + WARN_BEFORE_END == budget {
            let completed = app.state::<crate::AppState>().session_todos.completed_count(session_id);
            window.todo_completed_delta = completed.saturating_sub(window_todo_base);
            let jev = if budget < HARD_MAX_TOOL_ROUNDS && crate::system_one::configured(&settings) {
                let todos = json!(app.state::<crate::AppState>().session_todos.list(session_id));
                let recent = json!(tool_log.iter().rev().take(12).collect::<Vec<_>>());
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        finalize_cancelled(&app, session_id, request_message_id, "", &tool_log).await?;
                        return Ok(());
                    }
                    result = crate::system_one::assess_progress(Some(&app), &http, &settings, &user_goal, &todos, &recent) => {
                        result.map_err(|e| log::warn!("Jev 进度评估失败，按本地信号判断: {e}")).ok()
                    }
                }
            } else {
                None
            };
            if budget < HARD_MAX_TOOL_ROUNDS && should_extend(&window, jev, settings.system_one_min_confidence) {
                budget = (budget + EXTEND_TOOL_ROUNDS).min(HARD_MAX_TOOL_ROUNDS);
                log::info!("任务仍在推进，工具轮数预算延长到 {budget}（{window:?}，Jev={jev:?}）");
                window = ProgressWindow::default();
                window_todo_base = completed;
            } else {
                messages.push(json!({
                    "role": "system",
                    "content": "注意：本轮对话的工具调用预算即将用完，请优先收尾，用最少的步骤完成任务；没做完的部分用 todo_write 记下进度，下一轮继续。",
                }));
            }
        }
        trim_context(&app, &mut messages, settings.context_window);
        let compacted = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                finalize_cancelled(&app, session_id, request_message_id, "", &tool_log).await?;
                return Ok(());
            }
            result = crate::compact::compact_if_needed(&app, &http, &cfg, &settings, &mut messages, &cancel) => result,
        };
        if let Ok(true) = compacted {
            let cover_until = history
                .iter()
                .map(|m| m.id)
                .filter(|&id| id < request_message_id)
                .max()
                .unwrap_or(0);
            crate::compact::persist_cover(&app, session_id, cover_until, &messages);
        }
        let tool_definitions = {
            let state = app.state::<crate::AppState>();
            tools::registry_definitions_for_categories(&state.db, &routed_categories, native_vision)
        };
        let body = request_body_with_tools(&cfg, &settings, &messages, tool_definitions, true);

        let resp = stream_filtered(&http, &cfg, &body, &cancel, &app, session_id).await?;

        if resp.interrupted {
            finalize_cancelled(
                &app,
                session_id,
                request_message_id,
                &resp.content,
                &tool_log,
            )
            .await?;
            return Ok(());
        }

        if resp.tool_calls.is_empty() {
            let cleaned = strip_tool_call_text(&resp.content);
            // 模型把工具调用写成了正文：本意是继续调工具而非收尾。
            // 清理后的正文放回对话并提醒改用标准格式，给重试机会（限次数防死循环）
            if contains_tool_call_text(&resp.content) && text_call_retries < MAX_TEXT_CALL_RETRIES {
                text_call_retries += 1;
                log::warn!(
                    "模型以文本形式输出工具调用，提醒改用标准格式（第 {text_call_retries} 次）"
                );
                if !cleaned.is_empty() {
                    messages.push(json!({ "role": "assistant", "content": cleaned }));
                }
                messages.push(json!({
                    "role": "system",
                    "content": "注意：你刚才把工具调用以纯文本形式写进了回复正文，工具并未真正执行。如需使用工具，必须通过标准工具调用机制发起，正文里不要出现任何调用语法（包括 <｜｜DSML｜｜tool_calls>、<tool_call> 或调用形态的 JSON）。",
                }));
                continue;
            }
            if cleaned.is_empty() {
                // 正文整体跑偏成了文本形式的工具调用，没有可展示的内容
                let _ = app.emit(
                    "llm-error",
                    json!({ "session_id": session_id, "message": "模型输出异常（未产生有效内容），请重试。" }),
                );
                return Ok(());
            }
            let state = app.state::<crate::AppState>();
            let response_message_id = state.db.save_chat(session_id, "assistant", &cleaned)?;
            for id in &request_ids {
                state.db.link_tool_calls_response(session_id, *id, response_message_id)?;
            }
            let _ = app.emit(
                "llm-message-done",
                json!({ "session_id": session_id, "content": cleaned, "db_id": response_message_id }),
            );
            let _ = app.emit("sessions-changed", ());
            drop(state);
            return Ok(());
        }

        let tool_calls_json: Vec<Value> = resp
            .tool_calls
            .iter()
            .map(|t| {
                json!({
                    "id": t.id,
                    "type": "function",
                    "function": { "name": t.name, "arguments": t.arguments },
                })
            })
            .collect();
        // DeepSeek 思考模式要求：工具调用轮次的思维链必须随 assistant 消息回传，否则下轮请求 400
        let clean_content = strip_tool_call_text(&resp.content);
        let mut assistant_msg = json!({
            "role": "assistant",
            "content": if clean_content.is_empty() { Value::Null } else { json!(clean_content) },
            "tool_calls": tool_calls_json,
        });
        if !resp.reasoning_content.is_empty() {
            assistant_msg["reasoning_content"] = json!(resp.reasoning_content);
        }
        messages.push(assistant_msg);

        let mut round_reminders = Vec::new();
        for (call_index, call) in resp.tool_calls.iter().enumerate() {
            if cancel.is_cancelled() {
                finalize_cancelled(
                    &app,
                    session_id,
                    request_message_id,
                    &resp.content,
                    &tool_log,
                )
                .await?;
                return Ok(());
            }
            // 先落 running 记录再执行，避免有副作用的动作成功后却无调用轨迹。
            let tool_record_id = {
                let state = app.state::<crate::AppState>();
                state.db.start_tool_call(
                    session_id,
                    request_message_id,
                    round,
                    call_index,
                    &call.id,
                    &call.name,
                    &call.arguments,
                    &clean_content,
                    &resp.reasoning_content,
                )?
            };
            let _ = app.emit(
                "tool-status",
                json!({ "session_id": session_id, "name": call.name, "status": "running" }),
            );
            app.state::<crate::AppState>()
                .chat_windows
                .set_current_tool(session_id, Some(call.name.clone()));
            let _ = app.emit("chat-windows-changed", ());
            let parsed_args: Value =
                serde_json::from_str(&call.arguments).unwrap_or_else(|_| json!({}));
            if call.name == "discover_capabilities" {
                for category in parsed_args
                    .get("categories")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    if !routed_categories.iter().any(|item| item == category) {
                        routed_categories.push(category.to_string());
                    }
                }
            }
            // 多窗口防冲突：独占型共享资源（浏览器操控、桌面窗口与键鼠操控、同一工作区直接编辑、桌面整理）
            // 同一时刻仅允许一个运行中的会话持有；若另一窗口正占用则直接返回结构化冲突说明，不抢焦点/不覆盖状态。
            let resource_conflict = crate::chat_windows::required_resource(
                &call.name,
                &parsed_args,
                bound_workspace.as_ref().map(|w| w.root.as_str()),
            )
            .and_then(|res| {
                let state = app.state::<crate::AppState>();
                match state.chat_windows.claim_resource(session_id, res) {
                    Ok(()) => {
                        let _ = app.emit("chat-windows-changed", ());
                        None
                    }
                    Err(conflict) => Some(conflict.to_tool_result()),
                }
            });
            // Jev/System One 不是主模型的替代品。主模型在复杂页面上负责补充候选和
            // 参数，Jev 始终作为快速复核层参与；只有服务未配置/不可用时保持旧链路。
            // 复核和实际执行必须处于同一个取消作用域，不能先等待复核请求结束。
            let execution = async {
                if let Some(conflict_val) = resource_conflict {
                    return Ok(conflict_val);
                }
                let system_one_review = if call.name.starts_with("browser_")
                    && call.name != "browser_status"
                    && settings.system_one_browser_assist
                    && crate::system_one::configured(&settings)
                {
                    match crate::system_one::review_browser_action(
                        &app,
                        &http,
                        &settings,
                        &user_goal,
                        &call.name,
                        &parsed_args,
                    )
                    .await
                    {
                        Ok(review)
                            if review.choice != "execute"
                                && review.confidence >= settings.system_one_min_confidence =>
                        {
                            Some(json!({
                                "error": "System One 建议先修正或补充证据，浏览器动作尚未执行",
                                "system_one": {
                                    "decision": review.choice,
                                    "confidence": review.confidence,
                                    "probabilities": review.probabilities,
                                    "guidance": "请继续观察页面、提出更明确的候选动作后重试；不要绕过 Jev 复核。"
                                }
                            }))
                        }
                        Ok(_) => None,
                        Err(e) => {
                            log::warn!("System One 浏览器复核失败，沿用现有安全链路: {e}");
                            None
                        }
                    }
                } else {
                    None
                };
                if let Some(review) = system_one_review {
                    Ok(review)
                } else {
                    tools::execute(&app, &call.name, &parsed_args, &cancel, session_id).await
                }
            };
            // 等待类工具可被用户追问打断：停止等待（任务本身不停），先回应用户。
            let interruptible = INTERRUPTIBLE_WAITS.contains(&call.name.as_str());
            let user_wake = async {
                if interruptible {
                    app.state::<crate::AppState>().chat_queue.user_message_arrived(session_id).await
                } else {
                    std::future::pending::<()>().await
                }
            };
            let result = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    let cancelled = json!({ "status": "cancelled", "error": "用户已中断" });
                    let content = model_tool_content(&app, &call.name, &call.id, &cancelled, settings.context_window);
                    {
                        let state = app.state::<crate::AppState>();
                        state.db.finish_tool_call(tool_record_id, "cancelled", &content)?;
                    }
                    let _ = app.emit(
                        "tool-status",
                        json!({ "session_id": session_id, "name": call.name, "status": "cancelled", "result": cancelled }),
                    );
                    finalize_cancelled(
                        &app,
                        session_id,
                        request_message_id,
                        &resp.content,
                        &tool_log,
                    )
                    .await?;
                    return Ok(());
                }
                _ = user_wake => interrupted_wait_result(&app, session_id, &call.name),
                result = execution => match result {
                    Ok(v) => v,
                    Err(e) => json!({ "error": e.to_string() }),
                },
            };
            // 若工具内部因 cancel 返回了错误/状态且与外层 select 同时就绪，立即按取消收尾，不记为工具报错或继续下一轮。
            if cancel.is_cancelled() {
                let cancelled = json!({ "status": "cancelled", "error": "用户已中断" });
                let content = model_tool_content(&app, &call.name, &call.id, &cancelled, settings.context_window);
                {
                    let state = app.state::<crate::AppState>();
                    let _ = state.db.finish_tool_call(tool_record_id, "cancelled", &content);
                }
                let _ = app.emit(
                    "tool-status",
                    json!({ "session_id": session_id, "name": call.name, "status": "cancelled", "result": cancelled }),
                );
                finalize_cancelled(
                    &app,
                    session_id,
                    request_message_id,
                    &resp.content,
                    &tool_log,
                )
                .await?;
                return Ok(());
            }
            app.state::<crate::AppState>()
                .chat_windows
                .set_current_tool(session_id, None);
            let _ = app.emit("chat-windows-changed", ());
            let tool_status = if is_failed_tool_result(&result) {
                "error"
            } else {
                "done"
            };
            window.calls += 1;
            if tool_status == "error" {
                window.failures += 1;
            }
            let content = model_tool_content(&app, &call.name, &call.id, &result, settings.context_window);
            {
                let state = app.state::<crate::AppState>();
                state
                    .db
                    .finish_tool_call(tool_record_id, tool_status, &content)?;
            }
            push_tool_log(&mut tool_log, &call.name, &call.arguments, &result);
            let emit_result = if crate::retention::is_bounded(&content) {
                json!({
                    "truncated": true,
                    "ok": result.get("ok"),
                    "error": result.get("error"),
                    "status": result.get("status"),
                })
            } else {
                result.clone()
            };
            let _ = app.emit(
                "tool-status",
                json!({ "session_id": session_id, "name": call.name, "status": tool_status, "result": emit_result }),
            );
            messages.push(json!({
                "role": "tool",
                "tool_call_id": call.id,
                "content": content,
            }));
            if let Some(reminder) = repeat_guard.observe(&call.name, &call.arguments) {
                window.repeat_reminders += 1;
                round_reminders.push(reminder);
            }
        }
        // 一条 assistant.tool_calls 后必须先给出全部对应的 tool 消息。
        // 系统提醒若插在同组工具结果之间，兼容接口会拒绝下一轮请求。
        for reminder in round_reminders {
            messages.push(crate::repeat_guard::reminder_message(&reminder));
        }
    }

    // 预算用完而停下：未完成的进度带到下一轮，用户说"继续"时直接接上。
    if app.state::<crate::AppState>().session_todos.mark_unfinished(session_id) {
        log::info!("工具轮数用完，未完成进度已带到下一轮");
    }
    finalize_with_summary(
        &app,
        &http,
        &cfg,
        &settings,
        session_id,
        request_message_id,
        messages,
        &cancel,
        &tool_log,
    )
    .await
}

/// 用户追问时由主循环直接打断的等待类工具（非后台任务，仅 ask_user）。
/// 其余耗时/等待类工具（run_command、run_command_background、await_task、delegate_to_agent、
/// agent_reply、await_agent、run_subagent、await_subagent、wait_remote_task）在工具内部监听
/// chat_queue::wait_interrupted，被打断时自动切为后台异步运行并开启完成通知，避免漏通知。
const INTERRUPTIBLE_WAITS: &[&str] = &["ask_user"];

fn interrupted_wait_result(app: &AppHandle, session_id: i64, tool: &str) -> Value {
    if tool == "ask_user" {
        let state = app.state::<crate::AppState>();
        state.ask_user.dismiss(session_id);
        let value = json!({
            "session_id": session_id,
            "status": "dismissed",
            "note": "用户没有点选项，而是直接发了新消息（见下一条用户消息），按新消息处理。",
        });
        let _ = app.emit("ask-user-settled", &value);
        return value;
    }
    json!({
        "status": "interrupted_by_user",
        "note": "用户发来了新消息，等待已暂停，被等待的任务仍在后台运行。先回应用户；之后需要结果时再次调用同一个等待工具，或用 await_task 的 mode=notify 改为结束后自动通知。",
    })
}

/// 取走排队消息并入库，追加到本轮对话。返回最后一条用户消息的 id。
fn absorb_queued(app: &AppHandle, session_id: i64, messages: &mut Vec<Value>) -> Option<i64> {
    let state = app.state::<crate::AppState>();
    let batch = state.chat_queue.take(session_id);
    if batch.is_empty() {
        return None;
    }
    let mut last = None;
    let mut has_user = false;
    for item in &batch {
        match crate::chat_queue::persist(app, item, true) {
            Ok(id) => last = Some(id),
            Err(e) => log::warn!("排队消息入库失败: {e}"),
        }
        has_user |= !item.event;
        messages.push(json!({ "role": "user", "content": item.content }));
    }
    let note = if has_user {
        "用户在你工作期间发来了上面的新消息。先在本次回复正文里简短回应（一两句即可），然后结合新消息继续原任务；如果用户要求停下、改方向或补充了条件，照做。".to_string()
    } else {
        callback_context_note(app)
    };
    messages.push(json!({ "role": "system", "content": note }));
    last
}

/// 构造后台回调轮次的上下文决策提示：让 AI 对照当前聊天实际情况与剩余后台任务，避免对旧任务/重复任务逐条长篇分析。
fn callback_context_note(app: &AppHandle) -> String {
    let running = crate::chat_queue::running_background_labels(app);
    let running_line = if running.is_empty() {
        "当前已无其他运行中的后台任务。".to_string()
    } else {
        format!(
            "当前仍有 {} 个后台任务在运行：{}。",
            running.len(),
            running.join("、")
        )
    };
    format!(
        "上面是后台任务结束时系统自动发来的【后台通知】，不是用户本人说的。{running_line}\n\
         处理原则：\n\
         1. 先核对最近的聊天上下文：如果该任务已被更新的任务取代、结论在最新对话里已经给过、或用户已经切换到新话题，只用 1–2 句话简短同步状态即可，不要展开长篇分析，不要打断当前聊天主线；\n\
         2. 如果同批还有其他后台任务在运行，先简短记录本条进展并告知剩余任务，等全部完成后再统一汇总分析；\n\
         3. 如果后台任务失败，说明根因并给出替代方案请用户确认，不要擅自反复自动重建或连续重试同一个失败任务。"
    )
}

/// 工具协议层成功返回并不等于业务动作成功；命令非零退出等情况也要让界面显示失败。
fn is_failed_tool_result(result: &Value) -> bool {
    if result.get("ok").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    if result.get("error").is_some() {
        return true;
    }
    matches!(
        result.get("status").and_then(Value::as_str),
        Some("failed" | "timeout" | "cancelled")
    )
}

/// 构造请求体。工具定义在同一次请求里保持稳定，避免中途增删打断前缀缓存。
/// 原生视觉模型通过 read_image 打开本地图片，附件仍直接嵌入。
/// 收尾轮次仍带上同一份 tools，只用 tool_choice=none 禁止再调。
/// DeepSeek 思考模式参数只对 DeepSeek 接口附加，其它兼容服务收到未知字段可能 400。
fn request_body(
    cfg: &client::LlmConfig,
    settings: &crate::commands::Settings,
    messages: &[Value],
    allow_tools: bool,
) -> Value {
    let native_vision = settings.model_supports_vision;
    request_body_with_tools(
        cfg,
        settings,
        messages,
        tools::chat_definitions(native_vision),
        allow_tools,
    )
}

fn request_body_with_tools(
    cfg: &client::LlmConfig,
    settings: &crate::commands::Settings,
    messages: &[Value],
    tool_definitions: Value,
    allow_tools: bool,
) -> Value {
    let native_vision = settings.model_supports_vision;
    let api_messages = if native_vision {
        prepare_messages_for_api(messages)
    } else {
        messages.to_vec()
    };
    let tool_definitions = if settings.read_image_enabled {
        tool_definitions
    } else {
        Value::Array(tool_definitions.as_array().into_iter().flatten()
            .filter(|tool| tool.pointer("/function/name").and_then(Value::as_str) != Some("read_image"))
            .cloned().collect())
    };
    let mut body = json!({
        "model": cfg.model,
        "messages": api_messages,
        "stream": true,
        "stream_options": { "include_usage": true },
        "tools": tool_definitions,
        "tool_choice": if allow_tools { json!("auto") } else { json!("none") },
    });
    if cfg.base_url.contains("deepseek") {
        if settings.thinking_enabled {
            body["thinking"] = json!({ "type": "enabled" });
            body["reasoning_effort"] = json!(settings.reasoning_effort);
        } else {
            body["thinking"] = json!({ "type": "disabled" });
            body["temperature"] = json!(0.3);
        }
    } else {
        body["temperature"] = json!(0.3);
    }
    crate::llm::provider_headers::sanitize_agentrouter_body(&mut body, &cfg.base_url, &cfg.model);
    body
}

/// 用户中断：部分内容 + 本轮已完成的工具调用摘要一起入库（标注中断），
/// 后续「继续」时模型能直接基于已收集的资料推进，而不是从头再来。
/// 通知前端收尾。被中断的路径不做工作流提炼，也不计工作流使用次数。
async fn finalize_cancelled(
    app: &AppHandle,
    session_id: i64,
    request_message_id: i64,
    partial: &str,
    tool_log: &[String],
) -> Result<()> {
    let cleaned = strip_tool_call_text(partial);
    // 工具参数/结果已在 chat_tool_calls，不要写进可见正文，否则加载历史会把调用参数渲染出来。
    let saved = if cleaned.is_empty() && !tool_log.is_empty() {
        "（已中断）".to_string()
    } else {
        cleaned.clone()
    };
    if !saved.is_empty() {
        let state = app.state::<crate::AppState>();
        // 持久化失败不能吞掉中断通知，让界面永远停在“中断中”。
        let persisted = state.db.save_chat(session_id, "assistant", &saved)
            .and_then(|response_message_id| state.db.link_tool_calls_response(
                session_id, request_message_id, response_message_id));
        if let Err(error) = persisted {
            log::error!("保存中断回复失败: {error}");
        }
    }
    let _ = app.emit("llm-cancelled", json!({ "session_id": session_id, "content": cleaned }));
    let _ = app.emit("sessions-changed", ());
    Ok(())
}

/// 记录一次工具调用的简要信息（参数 160 字符、结果 500 字符封顶）
fn push_tool_log(log: &mut Vec<String>, name: &str, args: &str, result: &Value) {
    log.push(format!(
        "- {}({}) → {}",
        name,
        brief(args, 160),
        brief(&result.to_string(), 500)
    ));
}

fn brief(s: &str, n: usize) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > n {
        format!("{}…", flat.chars().take(n).collect::<String>())
    } else {
        flat
    }
}

/// 工具预算耗尽：不再给工具，让模型基于已有信息做阶段性收尾。
/// 收尾内容会存入聊天记录，用户说「继续」时模型能看到进展，而不是从零开始。
async fn finalize_with_summary(
    app: &AppHandle,
    http: &reqwest::Client,
    cfg: &client::LlmConfig,
    settings: &crate::commands::Settings,
    session_id: i64,
    request_message_id: i64,
    mut messages: Vec<Value>,
    cancel: &tokio_util::sync::CancellationToken,
    tool_log: &[String],
) -> Result<()> {
    messages.push(json!({
        "role": "system",
        "content": "工具调用轮次已用完。请基于已获得的信息，直接用自然语言给出阶段性回答：1) 已完成的部分；2) 卡在什么地方；3) 如果用户说「继续」，你接下来打算怎么做。不要声称完成了并未完成的步骤。严禁输出任何工具调用语法（例如 <tool_call>…</tool_call>、<｜tool▁call▁begin｜>…、<｜｜DSML｜｜tool_calls>…</｜｜DSML｜｜tool_calls>、或带 \"name\"/\"arguments\" 字段的 JSON 代码块），只能输出给用户看的自然语言。",
    }));
    trim_context(app, &mut messages, settings.context_window);
    let body = request_body(cfg, settings, &messages, false);
    let resp = stream_filtered(http, cfg, &body, cancel, app, session_id).await;
    match resp {
        Ok(r) if r.interrupted => {
            finalize_cancelled(app, session_id, request_message_id, &r.content, tool_log).await?;
        }
        Ok(r) => {
            let cleaned = strip_tool_call_text(&r.content);
            // 工具结果已在 chat_tool_calls 回放，不要把参数摘要写进聊天正文。
            let display = if cleaned.is_empty() {
                "（工具调用轮次已用完，本轮进展已保存。说「继续」即可接着推进。）".to_string()
            } else {
                cleaned
            };
            let state = app.state::<crate::AppState>();
            let response_message_id = state.db.save_chat(session_id, "assistant", &display)?;
            state.db.link_tool_calls_response(
                session_id,
                request_message_id,
                response_message_id,
            )?;
            let _ = app.emit(
                "llm-message-done",
                json!({ "session_id": session_id, "content": display, "db_id": response_message_id }),
            );
            let _ = app.emit("sessions-changed", ());
        }
        Err(e) => {
            let _ = app.emit(
                "llm-error",
                json!({ "session_id": session_id, "message": format!("工具调用轮次已用完，收尾总结失败: {}。可直接说「继续」重试。", e) }),
            );
        }
    }
    Ok(())
}

fn body_has_images(body: &Value) -> bool {
    body.get("messages").and_then(Value::as_array).is_some_and(|ms| {
        ms.iter().any(|m| {
            m.get("content").and_then(Value::as_array).is_some_and(|parts| {
                parts.iter().any(|p| p.get("type").and_then(Value::as_str) == Some("image_url"))
            })
        })
    })
}

/// 去掉请求里的图片块，只留文字（图片本身仍在磁盘上，路径在文字里）
fn strip_images(body: &Value) -> Value {
    let mut out = body.clone();
    if let Some(ms) = out.get_mut("messages").and_then(Value::as_array_mut) {
        for m in ms.iter_mut() {
            let Some(parts) = m.get("content").and_then(Value::as_array) else { continue };
            if !parts.iter().any(|p| p.get("type").and_then(Value::as_str) == Some("image_url")) {
                continue;
            }
            let mut text: Vec<String> = parts
                .iter()
                .filter(|p| p.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|p| p.get("text").and_then(Value::as_str).map(str::to_string))
                .collect();
            text.push("（图片没有随这次请求发送。需要了解画面时用 ocr_image 提取文字。）".to_string());
            m["content"] = json!(text.join("\n"));
        }
    }
    out
}

/// 带图片的请求被拒（4xx，排除鉴权和限流）：去掉图片还能继续，避免会话卡死
fn is_image_rejection(e: &anyhow::Error) -> bool {
    let msg = e.to_string();
    let Some(rest) = msg.strip_prefix("LLM API 返回 ") else { return false };
    let code: u16 = rest.chars().take_while(char::is_ascii_digit).collect::<String>().parse().unwrap_or(0);
    (400..500).contains(&code) && !matches!(code, 401 | 403 | 404 | 408 | 429)
}

/// 发起一轮流式请求：正文增量先经 ToolTextFilter（剔除文本形式的工具调用）再透传前端，
/// 思维链增量直接透传；流结束后把过滤器里残留的正常文本尾巴补发出去。
/// 带图片的请求被接口拒绝时，去掉图片重试一次（只影响这一次请求）。
async fn stream_filtered(
    http: &reqwest::Client,
    cfg: &client::LlmConfig,
    body: &Value,
    cancel: &tokio_util::sync::CancellationToken,
    app: &AppHandle,
    session_id: i64,
) -> Result<client::AssistantResp> {
    match stream_filtered_once(http, cfg, body, cancel, app, session_id).await {
        Err(e) if body_has_images(body) && is_image_rejection(&e) => {
            log::warn!("带图片的请求被 {} 拒绝，去掉图片重试：{e:#}", cfg.model);
            let _ = app.emit(
                "llm-reasoning",
                json!({
                    "session_id": session_id,
                    "delta": format!("（带图片的请求被拒绝：{e}。已去掉图片重试。）\n")
                }),
            );
            stream_filtered_once(http, cfg, &strip_images(body), cancel, app, session_id).await
        }
        other => other,
    }
}

async fn stream_filtered_once(
    http: &reqwest::Client,
    cfg: &client::LlmConfig,
    body: &Value,
    cancel: &tokio_util::sync::CancellationToken,
    app: &AppHandle,
    session_id: i64,
) -> Result<client::AssistantResp> {
    let filter = std::sync::Arc::new(std::sync::Mutex::new(ToolTextFilter::new()));
    let filter_cb = filter.clone();
    let app_text = app.clone();
    let app_reasoning = app.clone();
    let resp = client::stream_chat(
        http,
        cfg,
        body,
        cancel,
        move |delta| {
            if let Ok(mut f) = filter_cb.lock() {
                let pass = f.feed(delta);
                if !pass.is_empty() {
                    let _ = app_text.emit(
                        "llm-token",
                        json!({ "session_id": session_id, "delta": pass }),
                    );
                }
            }
        },
        move |delta| {
            let _ = app_reasoning.emit(
                "llm-reasoning",
                json!({ "session_id": session_id, "delta": delta }),
            );
        },
    )
    .await?;
    crate::llm::persist_usage(app, "chat", &cfg.model, &resp.usage);
    if let Ok(mut f) = filter.lock() {
        let tail = f.flush();
        if !tail.is_empty() {
            let _ = app.emit(
                "llm-token",
                json!({ "session_id": session_id, "delta": tail }),
            );
        }
    }
    Ok(resp)
}

/// 流式文本过滤器：在增量文本透传给前端前，实时剔除文本形式的工具调用。
/// 标记可能随 SSE 分片到达，尾部与标记前缀重叠的部分暂缓透传，等后续片段拼全再判定。
struct ToolTextFilter {
    pending: String,
    /// 已进入工具调用块时，等待的结束标记
    suppress_end: Option<&'static str>,
}

impl ToolTextFilter {
    fn new() -> Self {
        Self {
            pending: String::new(),
            suppress_end: None,
        }
    }

    /// 追加一段增量，返回可立即透传的部分
    fn feed(&mut self, delta: &str) -> String {
        self.pending.push_str(delta);
        let mut out = String::new();
        loop {
            if let Some(end) = self.suppress_end {
                match self.pending.find(end) {
                    Some(i) => {
                        self.pending.drain(..i + end.len());
                        self.suppress_end = None;
                    }
                    None => {
                        // 结束标记可能分片：只保留尾部与其前缀重叠的部分，其余吞掉
                        let keep = suffix_prefix_overlap(&self.pending, end);
                        let cut = self.pending.len() - keep;
                        self.pending.drain(..cut);
                        break;
                    }
                }
            } else {
                let hit = TOOL_TEXT_MARKERS
                    .iter()
                    .filter_map(|&(s, e)| self.pending.find(s).map(|i| (i, e)))
                    .min_by_key(|&(i, _)| i);
                match hit {
                    Some((i, end)) => {
                        out.push_str(&self.pending[..i]);
                        self.pending.drain(..i);
                        self.suppress_end = Some(end);
                    }
                    None => {
                        let keep = TOOL_TEXT_MARKERS
                            .iter()
                            .map(|&(s, _)| suffix_prefix_overlap(&self.pending, s))
                            .max()
                            .unwrap_or(0);
                        let cut = self.pending.len() - keep;
                        out.push_str(&self.pending[..cut]);
                        self.pending.drain(..cut);
                        break;
                    }
                }
            }
        }
        out
    }

    /// 流结束：正常文本的尾巴补发；仍在工具块内的残留直接丢弃
    fn flush(&mut self) -> String {
        if self.suppress_end.is_some() {
            self.pending.clear();
            String::new()
        } else {
            std::mem::take(&mut self.pending)
        }
    }
}

/// s 的后缀与 marker 前缀的最长重叠字节数（结果总落在字符边界上）
fn suffix_prefix_overlap(s: &str, marker: &str) -> usize {
    let mut best = 0;
    for (i, _) in s.char_indices() {
        let tail = &s[i..];
        if tail.len() > best && tail.len() < marker.len() && marker.starts_with(tail) {
            best = tail.len();
        }
    }
    best
}

/// 判断正文是否包含文本形式的工具调用（特殊标记对 / 调用形态 JSON）。
/// 用于识别模型"想调工具却写成正文"的情况，提醒它改用标准格式重试。
fn contains_tool_call_text(content: &str) -> bool {
    TOOL_TEXT_MARKERS.iter().any(|(s, _)| content.contains(s))
        || strip_json_tool_blocks(content) != content
        || strip_bare_json_lines(content) != content
}

/// 剔除正文里以纯文本形式写出的工具调用：特殊 token / XML 标记对、疑似调用的 JSON
/// 代码块、裸写的调用 JSON 行。用于入库与 llm-message-done 回显前的最终清理。
pub(crate) fn strip_tool_call_text(content: &str) -> String {
    let mut out = content.to_string();
    for &(start, end) in TOOL_TEXT_MARKERS {
        while let Some(s) = out.find(start) {
            let e = out[s..]
                .find(end)
                .map(|i| s + i + end.len())
                .unwrap_or(out.len());
            out.replace_range(s..e, "");
        }
    }
    let out = strip_json_tool_blocks(&out);
    let out = strip_bare_json_lines(&out);
    let mut cleaned = out.trim().to_string();
    while cleaned.contains("\n\n\n") {
        cleaned = cleaned.replace("\n\n\n", "\n\n");
    }
    cleaned
}

/// 剔除内容像工具调用的 ``` 代码块（{"name": …, "arguments"/"parameters": …}）
fn strip_json_tool_blocks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(s) = rest.find("```") {
        out.push_str(&rest[..s]);
        let after_open = &rest[s + 3..];
        match after_open.find("```") {
            Some(close) => {
                let block = &after_open[..close];
                if !looks_like_tool_json(block) {
                    out.push_str("```");
                    out.push_str(block);
                    out.push_str("```");
                }
                rest = &after_open[close + 3..];
            }
            None => {
                if !looks_like_tool_json(after_open) {
                    out.push_str(&rest[s..]);
                }
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// 剔除整行就是一个裸调用 JSON 的行
fn strip_bare_json_lines(text: &str) -> String {
    text.lines()
        .filter(|line| {
            let t = line.trim();
            !(t.starts_with('{') && t.ends_with('}') && looks_like_tool_json(t))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 判断一段文本（代码块或单行）是否解析为工具调用形态：对象或数组，
/// 含 name 字段且带 arguments / parameters 字段。
fn looks_like_tool_json(block: &str) -> bool {
    let trimmed = block.trim();
    let body = if trimmed.starts_with('{') || trimmed.starts_with('[') {
        trimmed
    } else {
        // 剥掉首行语言标记（如 ```json 的 json）
        match trimmed.find('\n') {
            Some(i) => trimmed[i + 1..].trim(),
            None => return false,
        }
    };
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    let is_call = |o: &serde_json::Map<String, Value>| {
        o.contains_key("name") && (o.contains_key("arguments") || o.contains_key("parameters"))
    };
    match &v {
        Value::Object(o) => is_call(o),
        Value::Array(a) => a.iter().filter_map(Value::as_object).any(is_call),
        _ => false,
    }
}

/// 把持久化的工具调用按 OpenAI 协议插回 user 与最终 assistant 之间，
/// 这样下一轮既看得到已做的事，也能接上上一轮请求的缓存前缀。
fn history_with_tool_replay(history: &[ChatMsg], tool_calls: &[ToolCallReplay]) -> Vec<Value> {
    let mut by_request: BTreeMap<i64, Vec<&ToolCallReplay>> = BTreeMap::new();
    for call in tool_calls {
        by_request
            .entry(call.request_message_id)
            .or_default()
            .push(call);
    }
    let mut messages = Vec::new();
    for msg in history {
        if msg.role == "user" {
            messages.push(json!({ "role": "user", "content": msg.content }));
            if let Some(calls) = by_request.get(&msg.id) {
                append_replayed_tool_rounds(&mut messages, calls);
            }
            continue;
        }
        let content = strip_persisted_tool_digest(&msg.content);
        if content.is_empty() {
            continue;
        }
        messages.push(json!({ "role": "assistant", "content": content }));
    }
    messages
}

fn append_replayed_tool_rounds(messages: &mut Vec<Value>, calls: &[&ToolCallReplay]) {
    let mut i = 0;
    while i < calls.len() {
        let round = calls[i].round_index;
        let mut round_calls = Vec::new();
        while i < calls.len() && calls[i].round_index == round {
            round_calls.push(calls[i]);
            i += 1;
        }
        let first = round_calls[0];
        let tool_calls_json: Vec<Value> = round_calls
            .iter()
            .map(|c| {
                json!({
                    "id": c.tool_call_id,
                    "type": "function",
                    "function": { "name": c.tool_name, "arguments": c.arguments_json },
                })
            })
            .collect();
        let content = first.assistant_content.trim();
        let mut assistant_msg = json!({
            "role": "assistant",
            "content": if content.is_empty() { Value::Null } else { json!(content) },
            "tool_calls": tool_calls_json,
        });
        if !first.reasoning_content.is_empty() {
            assistant_msg["reasoning_content"] = json!(first.reasoning_content);
        }
        messages.push(assistant_msg);
        for c in round_calls {
            let content = match c.result_json.as_deref() {
                Some(result) if !result.is_empty() => result.to_string(),
                _ if c.status == "running" => "（调用未完成）".to_string(),
                _ => "{}".to_string(),
            };
            messages.push(json!({
                "role": "tool",
                "tool_call_id": c.tool_call_id,
                "content": content,
            }));
        }
    }
}

/// 入库时为中断/预算耗尽附带的工具摘要，回放真实 tool 记录后不再送给模型，避免重复。
fn strip_persisted_tool_digest(content: &str) -> String {
    const MARKERS: &[&str] = &[
        "【中断前已完成的工具调用与结果】",
        "【工具预算耗尽前已完成的工具调用与结果】",
    ];
    let mut cut = content.len();
    for marker in MARKERS {
        if let Some(i) = content.find(marker) {
            cut = cut.min(i);
        }
    }
    content[..cut].trim_end().to_string()
}

const MODEL_ONLY_FOOTERS: &[&str] = &[
    "（回复被用户中断；以上资料已收集完毕，继续时请直接基于它们推进，不要重复收集）",
    "（以上资料已收集完毕，用户说「继续」时请直接基于它们推进，不要重复收集）",
];

/// 给界面看的助手正文：去掉内部工具摘要和写给模型的续跑说明。
pub(crate) fn visible_assistant_content(content: &str) -> String {
    let mut text = strip_persisted_tool_digest(content);
    for footer in MODEL_ONLY_FOOTERS {
        if let Some(i) = text.find(footer) {
            text = text[..i].trim_end().to_string();
        }
    }
    if text.is_empty()
        && (content.contains("【中断前已完成的工具调用与结果】")
            || content.contains("回复被用户中断"))
    {
        return "（已中断）".to_string();
    }
    text
}

fn model_tool_content(
    app: &AppHandle,
    name: &str,
    call_id: &str,
    result: &Value,
    context_window: usize,
) -> String {
    let dir = crate::tempfs::tool_spill_dir(app).ok();
    crate::retention::bound_and_spill(
        dir.as_deref(),
        name,
        call_id,
        &result.to_string(),
        crate::retention::fresh_for_window(context_window),
    )
}

/// 对话过长时压缩较早的工具结果：保留头尾，全文落到 temp/tool-spills。
fn trim_context(app: &AppHandle, messages: &mut [Value], context_window: usize) {
    // 先折叠被更新观察取代的旧结果（按内容是否过时），再按窗口预算压缩剩下的较早结果。
    let folded = crate::retention::fold_superseded(
        messages,
        crate::retention::fold_min_batch_for_window(context_window),
    );
    if folded > 0 {
        log::info!("折叠了 {folded} 条被更新观察取代的旧工具结果");
    }
    let dir = crate::tempfs::tool_spill_dir(app).ok();
    crate::retention::trim_old_tool_messages_with_budget(
        messages,
        dir.as_deref(),
        crate::retention::trim_bytes_for_window(context_window),
    );
}

/// 主模型能看图时，把用户附件和工具截图编成 OpenAI 兼容的 image_url 块。
/// 历史仍以纯文本入库；只在发给接口前展开，避免摘要/裁剪被 base64 撑爆。
/// 超过 MAX_NATIVE_IMAGES 时优先保留最新出现的图片（逆序选满名额），避免长会话后期新截图被静默丢弃。
pub(crate) fn prepare_messages_for_api(messages: &[Value]) -> Vec<Value> {
    let mut selected: std::collections::HashMap<(usize, String), Value> =
        std::collections::HashMap::new();
    let mut seen: HashSet<String> = HashSet::new();

    // 第一遍：从最新消息往前收集最多 MAX_NATIVE_IMAGES 张唯一且可编码的图片。
    'scan: for (idx, m) in messages.iter().enumerate().rev() {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "user" {
            let Some(content) = m.get("content").and_then(Value::as_str) else {
                continue;
            };
            for path in crate::llm::models::image_paths_in_user_text(content)
                .into_iter()
                .rev()
            {
                if selected.len() >= MAX_NATIVE_IMAGES {
                    break 'scan;
                }
                if !seen.insert(path.clone()) {
                    continue;
                }
                if let Some(part) = encode_image_part(&path) {
                    selected.insert((idx, path), part);
                } else {
                    seen.remove(&path);
                }
            }
        } else if role == "tool" {
            if selected.len() >= MAX_NATIVE_IMAGES {
                break 'scan;
            }
            let Some(path) = crate::llm::models::image_path_from_tool_content(
                m.get("content").unwrap_or(&Value::Null),
            ) else {
                continue;
            };
            if !seen.insert(path.clone()) {
                continue;
            }
            if let Some(part) = encode_image_part(&path) {
                selected.insert((idx, path), part);
            } else {
                seen.remove(&path);
            }
        }
    }

    // 第二遍：按原顺序输出消息，只把选中的最新图片嵌入对应位置。
    let mut out = Vec::with_capacity(messages.len() + 4);
    // 同一轮可能并行调用多个工具：assistant 的 tool_calls 后面必须连续跟完所有 tool 结果，
    // 截图生成的图片消息要等这一串 tool 结果结束后再插入，否则接口返回 400。
    let mut pending: Vec<Value> = Vec::new();
    for (idx, m) in messages.iter().enumerate() {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("");
        if role != "tool" {
            out.append(&mut pending);
        }
        if role == "user" {
            out.push(expand_user_message(idx, m, &mut selected));
            continue;
        }
        out.push(m.clone());
        if role != "tool" {
            continue;
        }
        let Some(path) = crate::llm::models::image_path_from_tool_content(
            m.get("content").unwrap_or(&Value::Null),
        ) else {
            continue;
        };
        if let Some(part) = selected.remove(&(idx, path.clone())) {
            pending.push(native_image_user_message_from_part(&path, part));
        }
    }
    out.append(&mut pending);
    out
}

fn expand_user_message(
    idx: usize,
    msg: &Value,
    selected: &mut std::collections::HashMap<(usize, String), Value>,
) -> Value {
    let Some(content) = msg.get("content").and_then(Value::as_str) else {
        return msg.clone();
    };
    let paths = crate::llm::models::image_paths_in_user_text(content);
    if paths.is_empty() {
        return msg.clone();
    }
    let mut parts = vec![json!({ "type": "text", "text": content })];
    for path in paths {
        if let Some(part) = selected.remove(&(idx, path)) {
            parts.push(part);
        }
    }
    if parts.len() == 1 {
        return msg.clone();
    }
    let mut next = msg.clone();
    next["content"] = Value::Array(parts);
    next
}

fn encode_image_part(path: &str) -> Option<Value> {
    let uri = crate::llm::vision::encode_image_data_uri(
        Path::new(path),
        crate::llm::vision::MAX_NATIVE_IMAGE_BYTES,
    )
    .ok()?;
    Some(json!({
        "type": "image_url",
        "image_url": { "url": uri }
    }))
}

fn native_image_user_message_from_part(path: &str, part: Value) -> Value {
    json!({
        "role": "user",
        "content": [
            { "type": "text", "text": format!("（系统附上图片，请直接查看）\n{path}") },
            part
        ]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_budget_extends_only_on_progress() {
        let progress = ProgressWindow { todo_completed_delta: 1, calls: 40, failures: 30, repeat_reminders: 3 };
        assert!(should_extend(&progress, Some((0.1, 0.99)), 0.75), "进度清单有新完成项就续");
        let healthy = ProgressWindow { todo_completed_delta: 0, calls: 40, failures: 5, repeat_reminders: 0 };
        assert!(should_extend(&healthy, None, 0.75));
        assert!(should_extend(&healthy, Some((1.4, 0.9)), 0.75));
        assert!(!should_extend(&healthy, Some((0.3, 0.9)), 0.75), "Jev 有把握地判为原地打转");
        assert!(should_extend(&healthy, Some((0.3, 0.4)), 0.75), "Jev 没把握时只看本地信号");
        let looping = ProgressWindow { todo_completed_delta: 0, calls: 40, failures: 2, repeat_reminders: 2 };
        assert!(!should_extend(&looping, None, 0.75));
        let failing = ProgressWindow { todo_completed_delta: 0, calls: 40, failures: 20, repeat_reminders: 0 };
        assert!(!should_extend(&failing, None, 0.75));
        assert!(!should_extend(&ProgressWindow::default(), None, 0.75));
    }

    #[test]
    fn skill_relevance_note_names_the_skill() {
        let note = skill_relevance_note("toutiao-publish-zh", "头条号发文章");
        assert!(note.contains("`toutiao-publish-zh`") && note.contains("load_skill"));
        assert_eq!(crate::skills::body_excerpt("---\nname: a\ndescription: b\n---\n\n# 步骤\n正文", 5), "# 步骤\n");
        assert_eq!(crate::skills::body_excerpt("没有 frontmatter", 100), "没有 frontmatter");
    }

    #[test]
    fn tool_result_distinguishes_failure_from_intentional_stop() {
        assert!(is_failed_tool_result(&json!({
            "ok": false,
            "status": "failed",
            "exit_code": 1
        })));
        assert!(is_failed_tool_result(&json!({ "error": "boom" })));
        assert!(!is_failed_tool_result(&json!({
            "ok": true,
            "status": "cancelled"
        })));
        assert!(!is_failed_tool_result(&json!({ "status": "done" })));
    }

    fn chat_msg(id: i64, role: &str, content: &str) -> ChatMsg {
        ChatMsg {
            id,
            role: role.to_string(),
            content: content.to_string(),
            created_at: String::new(),
            meta_json: "{}".to_string(),
        }
    }

    fn replay_call(
        request_message_id: i64,
        round_index: i64,
        call_index: i64,
        tool_call_id: &str,
        tool_name: &str,
        arguments_json: &str,
        result_json: &str,
        assistant_content: &str,
        reasoning_content: &str,
    ) -> ToolCallReplay {
        ToolCallReplay {
            request_message_id,
            round_index,
            call_index,
            tool_call_id: tool_call_id.to_string(),
            tool_name: tool_name.to_string(),
            arguments_json: arguments_json.to_string(),
            result_json: Some(result_json.to_string()),
            status: "done".to_string(),
            assistant_content: assistant_content.to_string(),
            reasoning_content: reasoning_content.to_string(),
        }
    }

    #[test]
    fn history_replays_tool_rounds_between_user_and_final_assistant() {
        let history = vec![
            chat_msg(1, "user", "打开网页"),
            chat_msg(
                2,
                "assistant",
                "已完成。\n\n【中断前已完成的工具调用与结果】\n- browser_snapshot",
            ),
            chat_msg(3, "user", "继续"),
        ];
        let calls = vec![
            replay_call(
                1,
                0,
                0,
                "call-1",
                "browser_snapshot",
                "{}",
                r#"{"ok":true}"#,
                "先看页面",
                "观察 DOM",
            ),
            replay_call(
                1,
                0,
                1,
                "call-2",
                "browser_click",
                r#"{"ref":1}"#,
                "{}",
                "",
                "",
            ),
        ];
        let messages = history_with_tool_replay(&history, &calls);
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["content"], "先看页面");
        assert_eq!(messages[1]["reasoning_content"], "观察 DOM");
        assert_eq!(messages[1]["tool_calls"].as_array().unwrap().len(), 2);
        assert_eq!(messages[2]["role"], "tool");
        assert_eq!(messages[2]["tool_call_id"], "call-1");
        assert_eq!(messages[3]["role"], "tool");
        assert_eq!(messages[3]["tool_call_id"], "call-2");
        assert_eq!(messages[4]["role"], "assistant");
        assert_eq!(messages[4]["content"], "已完成。");
        assert_eq!(messages[5]["role"], "user");
        assert_eq!(messages[5]["content"], "继续");
    }

    #[test]
    fn request_body_keeps_full_tools_even_when_choice_is_none() {
        let settings = crate::commands::Settings {
            base_url: "https://api.openai.com/v1".into(),
            api_key: String::new(),
            model: "test".into(),
            organize_root: String::new(),
            auto_organize: false,
            autostart: false,
            desktop_path: String::new(),
            thinking_enabled: false,
            reasoning_effort: "low".into(),
            read_image_enabled: true,
            subagent_thinking_enabled: false,
            subagent_reasoning_effort: "low".into(),
            subagent_model: String::new(),
            subagent_roles: crate::commands::default_subagent_roles(),
            compact_model: String::new(),
            context_window: 128_000,
            model_supports_vision: false,
            system_one_enabled: false,
            system_one_base_url: "https://api.typesafe.ai/v1".into(),
            system_one_api_key: String::new(),
            system_one_model: "jev-latest".into(),
            system_one_min_confidence: 0.75,
            system_one_browser_assist: true,
            system_one_context_assist: true,
            command_tools_enabled: true,
            permission_level: "balanced".into(),
            llm_profiles: vec![],
            active_llm_profile_id: String::new(),
            profile_name: String::new(),
            profile_alias: String::new(),
            profile_gender: String::new(),
            profile_birth: String::new(),
            profile_phone: String::new(),
            profile_email: String::new(),
            profile_city: String::new(),
            temp_path: String::new(),
            deepseek_safety_check: false,
            deepseek_search_for_agent: true,
            deepseek_tts_voice: "stella".into(),
            deepseek_tts_filter_markdown: true,
        };
        let cfg = client::LlmConfig {
            base_url: settings.base_url.clone(),
            api_key: String::new(),
            model: "test".into(),
        };
        let auto = request_body(&cfg, &settings, &[], true);
        let none = request_body(&cfg, &settings, &[], false);
        assert_eq!(auto["tools"], tools::definitions());
        assert_eq!(none["tools"], tools::definitions());
        assert_eq!(auto["tool_choice"], "auto");
        assert_eq!(none["tool_choice"], "none");
        assert_eq!(auto["tools"], none["tools"]);
    }

    fn tool_names(body: &Value) -> Vec<String> {
        body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["function"]["name"].as_str().map(|s| s.to_string()))
            .collect()
    }

    fn sample_settings(model: &str) -> crate::commands::Settings {
        crate::commands::Settings {
            base_url: "https://api.deepseek.com/v1".into(),
            api_key: String::new(),
            model: model.into(),
            organize_root: String::new(),
            auto_organize: false,
            autostart: false,
            desktop_path: String::new(),
            thinking_enabled: false,
            reasoning_effort: "low".into(),
            read_image_enabled: true,
            subagent_thinking_enabled: false,
            subagent_reasoning_effort: "low".into(),
            subagent_model: String::new(),
            subagent_roles: crate::commands::default_subagent_roles(),
            compact_model: String::new(),
            context_window: 128_000,
            model_supports_vision: crate::llm::models::supports_vision(model),
            system_one_enabled: false,
            system_one_base_url: "https://api.typesafe.ai/v1".into(),
            system_one_api_key: String::new(),
            system_one_model: "jev-latest".into(),
            system_one_min_confidence: 0.75,
            system_one_browser_assist: true,
            system_one_context_assist: true,
            command_tools_enabled: true,
            permission_level: "balanced".into(),
            llm_profiles: vec![],
            active_llm_profile_id: String::new(),
            profile_name: String::new(),
            profile_alias: String::new(),
            profile_gender: String::new(),
            profile_birth: String::new(),
            profile_phone: String::new(),
            profile_email: String::new(),
            profile_city: String::new(),
            temp_path: String::new(),
            deepseek_safety_check: false,
            deepseek_search_for_agent: true,
            deepseek_tts_voice: "stella".into(),
            deepseek_tts_filter_markdown: true,
        }
    }

    #[test]
    fn deepseek_pro_keeps_read_image_and_does_not_switch_model() {
        let settings = sample_settings("deepseek-v4-pro");
        let cfg = client::LlmConfig {
            base_url: settings.base_url.clone(),
            api_key: String::new(),
            model: settings.model.clone(),
        };
        let body = request_body(
            &cfg,
            &settings,
            &[json!({
                "role": "user",
                "content": "看图\n\n【用户附带的文件】\n1. C:/tmp/a.png（图片）\n"
            })],
            true,
        );
        assert_eq!(body["model"], "deepseek-v4-pro");
        assert!(tool_names(&body).iter().any(|n| n == "read_image"));
        assert!(tool_names(&body).iter().any(|n| n == "ocr_image"));
        assert!(body["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("a.png"));
    }

    #[test]
    fn vision_exp_embeds_images_and_keeps_read_image() {
        let settings = sample_settings("deepseek-v4-flash-vision-exp");
        let cfg = client::LlmConfig {
            base_url: settings.base_url.clone(),
            api_key: String::new(),
            model: settings.model.clone(),
        };
        let body = request_body(
            &cfg,
            &settings,
            &[json!({
                "role": "user",
                "content": "看图\n\n【用户附带的文件】\n1. C:/tmp/missing.png（图片）\n"
            })],
            true,
        );
        assert_eq!(body["model"], "deepseek-v4-flash-vision-exp");
        assert!(tool_names(&body).iter().any(|n| n == "read_image"));
        assert!(tool_names(&body).iter().any(|n| n == "ocr_image"));
        // 文件不存在时仍发文本，不把损坏的 image_url 塞进请求
        assert!(body["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("missing.png"));
    }

    #[test]
    fn prepare_messages_embeds_user_and_screenshot_images() {
        let png: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
            0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08,
            0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x05, 0xFE,
            0xD4, 0xEF, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        let dir = std::env::temp_dir();
        let user_img = dir.join(format!("shiguang-user-{}.png", uuid::Uuid::new_v4()));
        let shot_img = dir.join(format!("shiguang-shot-{}.png", uuid::Uuid::new_v4()));
        std::fs::write(&user_img, png).unwrap();
        std::fs::write(&shot_img, png).unwrap();
        let user_path = user_img.to_string_lossy().replace('\\', "/");
        let shot_path = shot_img.to_string_lossy().replace('\\', "/");
        let messages = vec![
            json!({
                "role": "user",
                "content": format!("看这张\n\n【用户附带的文件】\n1. {user_path}（图片：已直接附上）\n")
            }),
            json!({
                "role": "tool",
                "tool_call_id": "c1",
                "content": json!({ "saved": shot_path, "hint": "截图已保存" }).to_string()
            }),
        ];
        let expanded = prepare_messages_for_api(&messages);
        assert_eq!(expanded[0]["content"][0]["type"], "text");
        assert_eq!(expanded[0]["content"][1]["type"], "image_url");
        let body = json!({ "messages": expanded.clone() });
        assert!(body_has_images(&body));
        let stripped = strip_images(&body);
        assert!(!body_has_images(&stripped));
        assert!(stripped["messages"][0]["content"].as_str().unwrap().contains("图片没有随这次请求发送"));
        assert!(is_image_rejection(&anyhow::anyhow!("LLM API 返回 400: unsupported image_url")));
        assert!(!is_image_rejection(&anyhow::anyhow!("LLM API 返回 429: rate limit")));
        assert!(!is_image_rejection(&anyhow::anyhow!("请求 LLM 失败: timeout")));
        assert_eq!(expanded[1]["role"], "tool");
        assert_eq!(expanded[2]["role"], "user");
        assert_eq!(expanded[2]["content"][1]["type"], "image_url");

        // 同一轮并行调用「截图 + 读正文」：图片消息不能插在两个 tool 结果中间
        let parallel = vec![
            json!({"role": "assistant", "content": "", "tool_calls": [
                {"id": "a", "type": "function", "function": {"name": "browser_screenshot", "arguments": "{}"}},
                {"id": "b", "type": "function", "function": {"name": "browser_read", "arguments": "{}"}},
            ]}),
            json!({"role": "tool", "tool_call_id": "a", "content": json!({ "saved": shot_path }).to_string()}),
            json!({"role": "tool", "tool_call_id": "b", "content": "正文"}),
            json!({"role": "assistant", "content": "好的"}),
        ];
        let expanded = prepare_messages_for_api(&parallel);
        let roles: Vec<&str> = expanded.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, ["assistant", "tool", "tool", "user", "assistant"]);
        assert_eq!(expanded[3]["content"][1]["type"], "image_url");
        // 结尾是 tool 结果时，图片也追加在最后
        let expanded = prepare_messages_for_api(&parallel[..3]);
        let roles: Vec<&str> = expanded.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, ["assistant", "tool", "tool", "user"]);
        let _ = std::fs::remove_file(&user_img);
        let _ = std::fs::remove_file(&shot_img);
    }

    #[test]
    fn prepare_messages_keeps_most_recent_native_images() {
        let tmp = std::env::temp_dir();
        let mut files = Vec::new();
        let mut msgs = Vec::new();
        for i in 0..10 {
            let p = tmp.join(format!("sg-recent-img-{}-{i}.png", uuid::Uuid::new_v4()));
            std::fs::write(&p, [137u8, 80, 78, 71, i as u8]).unwrap();
            let s = p.to_string_lossy().replace('\\', "/");
            msgs.push(json!({"role": "tool", "tool_call_id": format!("t{i}"), "content": json!({"path": s, "native_image": true}).to_string()}));
            msgs.push(json!({"role": "assistant", "content": format!("ok {i}")}));
            files.push((p, s));
        }
        let expanded = prepare_messages_for_api(&msgs);
        let attached: Vec<String> = expanded
            .iter()
            .filter(|m| m["role"] == "user" && m["content"].is_array())
            .filter_map(|m| m["content"][0]["text"].as_str().map(str::to_string))
            .collect();
        assert_eq!(attached.len(), MAX_NATIVE_IMAGES);
        assert!(!attached.iter().any(|t| t.contains(&files[0].1)));
        assert!(!attached.iter().any(|t| t.contains(&files[1].1)));
        assert!(attached.last().unwrap().contains(&files[9].1));
        for (p, _) in files {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn filter_passes_plain_text() {
        let mut f = ToolTextFilter::new();
        assert_eq!(f.feed("你好，世界"), "你好，世界");
        assert_eq!(f.flush(), "");
    }

    #[test]
    fn filter_strips_whole_marker_pair() {
        let mut f = ToolTextFilter::new();
        assert_eq!(f.feed("前面<tool_call>{\"name\":\"x\"}"), "前面");
        assert_eq!(f.feed("</tool_call>后面"), "后面");
        assert_eq!(f.flush(), "");
        // 一整段一次性到达也能正确处理
        let mut f2 = ToolTextFilter::new();
        assert_eq!(
            f2.feed("前面<tool_call>{\"name\":\"x\"}</tool_call>后面"),
            "前面后面"
        );
    }

    #[test]
    fn filter_handles_fragmented_deepseek_marker() {
        let mut f = ToolTextFilter::new();
        // DeepSeek 特殊 token 分片到达
        assert_eq!(f.feed("结果如下<｜tool▁cal"), "结果如下");
        assert_eq!(f.feed("l▁begin｜>{\"name\":\"browser_click\"}"), "");
        assert_eq!(f.feed("<｜tool▁call▁end｜>收尾"), "收尾");
        assert_eq!(f.flush(), "");
    }

    #[test]
    fn filter_unclosed_block_swallows_to_end() {
        let mut f = ToolTextFilter::new();
        assert_eq!(f.feed("说一半<tool_call>{\"name\":"), "说一半");
        assert_eq!(f.feed("\"x\",\"arguments\":{}}"), "");
        assert_eq!(f.flush(), "");
    }

    #[test]
    fn filter_keeps_partial_prefix_at_flush() {
        let mut f = ToolTextFilter::new();
        assert_eq!(f.feed("结尾有个小于号 <"), "结尾有个小于号 ");
        assert_eq!(f.flush(), "<");
    }

    #[test]
    fn strip_removes_marker_pairs_and_unclosed() {
        let s = "完成。<｜tool▁call▁begin｜>{\"name\":\"x\"}<｜tool▁call▁end｜>";
        assert_eq!(strip_tool_call_text(s), "完成。");
        let s2 = "部分完成\n<tool_call>{\"name\":\"x\",\"arguments\":{}}";
        assert_eq!(strip_tool_call_text(s2), "部分完成");
    }

    #[test]
    fn strip_removes_json_code_block_but_keeps_normal_json() {
        let s = "进度：\n```json\n{\"name\": \"browser_click\", \"arguments\": {\"id\": 3}}\n```\n以上。";
        assert_eq!(strip_tool_call_text(s), "进度：\n\n以上。");
        let keep = "```json\n{\"title\": \"你好\", \"count\": 2}\n```";
        assert_eq!(strip_tool_call_text(keep), keep);
    }

    #[test]
    fn strip_removes_bare_json_line() {
        let s = "下一步：\n{\"name\": \"scan_desktop\", \"arguments\": {}}\n稍等";
        assert_eq!(strip_tool_call_text(s), "下一步：\n稍等");
    }

    #[test]
    fn filter_strips_dsml_block_fragmented() {
        let mut f = ToolTextFilter::new();
        // DSML 标记分片到达
        assert_eq!(f.feed("→ 打开网页\n<｜｜DSML｜｜tool_ca"), "→ 打开网页\n");
        assert_eq!(
            f.feed("lls><｜｜DSML｜｜invoke name=\"browser_evaluate\">"),
            ""
        );
        assert_eq!(f.feed("(() => 1)()</｜｜DSML｜｜parameter>"), "");
        assert_eq!(
            f.feed("</｜｜DSML｜｜invoke></｜｜DSML｜｜tool_calls>收尾"),
            "收尾"
        );
        assert_eq!(f.flush(), "");
    }

    #[test]
    fn strip_removes_dsml_pair_and_unclosed() {
        let s = "打开网页<｜｜DSML｜｜tool_calls><｜｜DSML｜｜invoke name=\"x\"><｜｜DSML｜｜parameter name=\"e\" string=\"true\">1</｜｜DSML｜｜parameter></｜｜DSML｜｜invoke></｜｜DSML｜｜tool_calls>";
        assert_eq!(strip_tool_call_text(s), "打开网页");
        // 未闭合的 DSML 块截断到结尾
        let s2 = "部分完成\n<｜｜DSML｜｜tool_calls><｜｜DSML｜｜invoke name=\"x\"";
        assert_eq!(strip_tool_call_text(s2), "部分完成");
        // 单独出现的 invoke 也能清理
        let s3 = "试试\n<｜｜DSML｜｜invoke name=\"x\">…</｜｜DSML｜｜invoke>";
        assert_eq!(strip_tool_call_text(s3), "试试");
    }

    #[test]
    fn detects_text_form_tool_calls() {
        assert!(contains_tool_call_text(
            "看看<｜｜DSML｜｜tool_calls><｜｜DSML｜｜invoke name=\"x\">"
        ));
        assert!(contains_tool_call_text(
            "<tool_call>{\"name\":\"x\"}</tool_call>"
        ));
        assert!(contains_tool_call_text("{\"name\":\"x\",\"arguments\":{}}"));
        assert!(contains_tool_call_text(
            "说明：\n```json\n{\"name\":\"x\",\"arguments\":{}}\n```"
        ));
        assert!(!contains_tool_call_text("这是正常回答。"));
        assert!(!contains_tool_call_text(
            "```json\n{\"title\":\"你好\"}\n```"
        ));
    }

    #[test]
    fn visible_assistant_content_hides_tool_digest() {
        let raw = "日报已写好。\n\n【工具预算耗尽前已完成的工具调用与结果】\n- run_command({\"argv\":[\"lark-cli\",\"base\",\"+record-list\"]}) → {\"ok\":true}\n（以上资料已收集完毕，用户说「继续」时请直接基于它们推进，不要重复收集）";
        assert_eq!(visible_assistant_content(raw), "日报已写好。");

        let interrupted =
            "【中断前已完成的工具调用与结果】\n- load_skill({\"name\":\"windows-cli\"}) → {}";
        assert_eq!(visible_assistant_content(interrupted), "（已中断）");

        assert_eq!(visible_assistant_content("普通回复"), "普通回复");
    }
}
