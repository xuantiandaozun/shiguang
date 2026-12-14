//! 拾光自己新增/修改用户插件的流程：暂存 → 校验 → 确认（可先预览）→ 存版本快照 → 生效。
//! 内置插件只读；任何修改都能回滚到之前的版本。
use super::{build_snapshot, Dirs, PLUGIN_FILE};
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use tauri::{AppHandle, Emitter};
use tokio_util::sync::CancellationToken;

const MAX_FILE_BYTES: usize = 512 * 1024;
const MAX_FILES: usize = 200;
const KEEP_VERSIONS: usize = 20;
const MAX_DIAG_EVENTS: usize = 50;

/// 会话级插件写入授权：(session_id, plugin_id) -> 已授权的 permissions 集合。
/// 首次同意后，同一会话继续修改该插件且未新增权限时不再反复弹窗确认。
static SESSION_WRITE_GRANTS: LazyLock<Mutex<HashMap<(i64, String), HashSet<String>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Default, Clone)]
struct PluginDiagStore {
    events: VecDeque<Value>,
    latest_dom: Option<Value>,
}

/// 插件 iframe 运行时诊断缓冲（JS 报错、CSP 拦截、console.error、DOM 摘要）。
static PLUGIN_DIAGNOSTICS: LazyLock<Mutex<HashMap<String, PluginDiagStore>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn new_permissions_requiring_confirm(
    granted: Option<&HashSet<String>>,
    requested: &HashSet<String>,
) -> Option<Vec<String>> {
    let Some(existing) = granted else {
        return Some(Vec::new());
    };
    let mut added: Vec<String> = requested.difference(existing).cloned().collect();
    added.sort();
    if added.is_empty() {
        None
    } else {
        Some(added)
    }
}

pub fn record_diagnostics(plugin_id: &str, slot: &str, payload: Value) {
    let id = plugin_id.trim();
    if id.is_empty() {
        return;
    }
    let mut map = PLUGIN_DIAGNOSTICS.lock().unwrap_or_else(|e| e.into_inner());
    let store = map.entry(id.to_string()).or_default();
    let is_dom = payload.get("kind").and_then(Value::as_str) == Some("dom");
    let mut entry = payload;
    if let Some(obj) = entry.as_object_mut() {
        obj.insert("slot".into(), json!(slot));
        obj.insert("at".into(), json!(crate::db::now_str()));
    }
    if is_dom {
        store.latest_dom = Some(entry);
        return;
    }
    store.events.push_back(entry);
    while store.events.len() > MAX_DIAG_EVENTS {
        store.events.pop_front();
    }
}

pub fn diagnostics(args: &Value) -> Result<Value> {
    let id = args.get("plugin_id").and_then(Value::as_str).unwrap_or("").trim();
    let clear = args.get("clear").and_then(Value::as_bool).unwrap_or(false);
    let mut map = PLUGIN_DIAGNOSTICS.lock().unwrap_or_else(|e| e.into_inner());
    if id.is_empty() {
        let out: Vec<Value> = map
            .iter()
            .map(|(pid, st)| {
                json!({
                    "plugin_id": pid,
                    "error_count": st.events.len(),
                    "events": st.events.iter().cloned().collect::<Vec<_>>(),
                    "latest_dom": st.latest_dom,
                })
            })
            .collect();
        if clear {
            map.clear();
        }
        return Ok(json!({ "plugins": out }));
    }
    let snapshot = map.get(id).cloned().unwrap_or_default();
    if clear {
        map.remove(id);
    }
    Ok(json!({
        "plugin_id": id,
        "error_count": snapshot.events.len(),
        "events": snapshot.events.into_iter().collect::<Vec<_>>(),
        "latest_dom": snapshot.latest_dom,
        "hint": if snapshot.latest_dom.is_none() {
            "暂未收到该插件界面的运行上报，请先用 applet_open 打开对应窗口后再检查。"
        } else {
            "events 包含最近捕获的 JS 报错、未处理 Promise 拒绝、CSP 拦截（securitypolicyviolation）与 console.error；latest_dom 为页面最近一次渲染与图片加载摘要。"
        }
    }))
}

fn user_root() -> Result<PathBuf> {
    super::host().dirs().user.ok_or_else(|| anyhow!("用户插件目录尚未初始化"))
}

fn history_root(id: &str) -> Result<PathBuf> {
    Ok(user_root()?.join(".history").join(id))
}

fn ensure_editable(id: &str) -> Result<()> {
    if !super::valid_plugin_id(id) {
        bail!("插件 id 只能包含小写字母、数字、- 和 _");
    }
    if let Some(builtin) = super::host().dirs().builtin {
        if builtin.join(id).join(PLUGIN_FILE).is_file() {
            bail!("{id} 是内置插件，只读。请新建一个用户插件（换一个 id）来扩展或替代它。");
        }
    }
    Ok(())
}

fn check_rel(rel: &str) -> Result<()> {
    let p = Path::new(rel);
    if rel.is_empty() || p.is_absolute() || rel.contains(':') || rel.contains('\\') {
        bail!("文件路径必须是插件内的相对路径（用 /）：{rel}");
    }
    if p.components().any(|c| !matches!(c, std::path::Component::Normal(_))) {
        bail!("文件路径不能包含 .. 或 .：{rel}");
    }
    if rel.split('/').any(|seg| seg.starts_with('.')) {
        bail!("不能写隐藏文件：{rel}");
    }
    Ok(())
}

pub fn copy_dir(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

fn list_files(root: &Path, dir: &Path, out: &mut Vec<Value>) -> Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let rel = path.strip_prefix(root).unwrap_or(&path).to_string_lossy().replace('\\', "/");
        if path.is_dir() {
            list_files(root, &path, out)?;
        } else {
            out.push(json!({"path": rel, "bytes": entry.metadata().map(|m| m.len()).unwrap_or(0)}));
        }
    }
    Ok(())
}

/// 校验一个插件目录：清单、工具、脚本语法、界面入口。返回问题列表（空表示通过）。
pub fn validate(dir: &Path, expected_id: &str) -> Vec<String> {
    let mut problems = Vec::new();
    let root = match dir.parent() {
        Some(root) => root.to_path_buf(),
        None => return vec!["目录不合法".into()],
    };
    let builtin = super::host().dirs().builtin;
    let snapshot = build_snapshot(&Dirs { builtin: builtin.clone(), user: Some(root) }, &Default::default(), false, 0);
    let Some(plugin) = snapshot.plugin(expected_id).filter(|p| !p.builtin) else {
        let mut found = false;
        for e in &snapshot.errors {
            if e.path.starts_with(&dir.display().to_string()) || e.plugin == expected_id {
                problems.push(e.message.clone());
                found = true;
            }
        }
        if !found {
            problems.push(format!("{PLUGIN_FILE} 缺失，或其中的 id 不是 {expected_id}"));
        }
        return problems;
    };
    for e in snapshot.errors.iter().filter(|e| e.plugin == expected_id) {
        problems.push(format!("{}: {}", e.path, e.message));
    }
    let manifest = &plugin.manifest;
    // 脚本：hooks 与 script 执行器引用的文件必须存在且能通过语法检查。
    let mut scripts: Vec<String> = manifest.hooks.iter().map(|h| h.script.clone()).collect();
    for tool in snapshot.tools.iter().filter(|t| t.plugin == expected_id) {
        if tool.executor_kind() == "script" {
            if let Some(file) = tool.executor.get("file").and_then(Value::as_str) {
                scripts.push(file.to_string());
            }
        }
    }
    scripts.sort();
    scripts.dedup();
    for file in scripts {
        match super::script::read_script(plugin, &file) {
            Ok(source) => {
                if let Err(e) = syntax_check(&source) {
                    problems.push(format!("{file} 语法错误：{e}"));
                }
            }
            Err(e) => problems.push(format!("{e:#}")),
        }
    }
    // 界面入口：entry 文件存在，view 是合法 JSON。
    for (slot, item) in ui_items(&manifest.ui) {
        for (field, must_json) in [("entry", false), ("view", true)] {
            let Some(rel) = item.get(field).and_then(Value::as_str) else { continue };
            let rel = rel.split(['?', '#']).next().unwrap_or(rel);
            match super::resolve_inside(&plugin.dir, rel, false) {
                Ok(path) if path.is_file() => {
                    if must_json {
                        if let Err(e) = std::fs::read_to_string(&path).map_err(anyhow::Error::from).and_then(|t| serde_json::from_str::<Value>(&t).map_err(Into::into)) {
                            problems.push(format!("ui.{slot} 的 {rel} 不是合法 JSON：{e}"));
                        }
                    } else if matches!(
                        path.extension().and_then(|e| e.to_str()).map(|s| s.to_ascii_lowercase()).as_deref(),
                        Some("html" | "htm")
                    ) {
                        if let Ok(html) = std::fs::read_to_string(&path) {
                            for (idx, script) in extract_inline_scripts(&html).into_iter().enumerate() {
                                if let Err(e) = html_script_syntax_check(&script) {
                                    problems.push(format!(
                                        "ui.{slot} 的 {rel} 第 {} 个内联 <script> 存在语法错误：{e}",
                                        idx + 1
                                    ));
                                }
                            }
                        }
                    }
                }
                Ok(_) => problems.push(format!("ui.{slot} 引用的 {rel} 不存在")),
                Err(e) => problems.push(e.to_string()),
            }
            if item.get("component").is_some() {
                problems.push(format!("ui.{slot} 的 component 只供内置插件使用，用户插件请用 entry 或 view"));
            }
        }
    }
    if let Some(rel) = &manifest.settings {
        if let Err(e) = snapshot.read_json(expected_id, rel) {
            problems.push(format!("settings：{e:#}"));
        }
    }
    problems
}

/// ui 里所有带 entry/view/component 的挂载项：(挂载点, 配置)。
pub fn ui_items(ui: &Value) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    let Some(obj) = ui.as_object() else { return out };
    for (slot, value) in obj {
        let items: Vec<Value> = match value {
            Value::Array(items) => items.clone(),
            Value::Object(_) => vec![value.clone()],
            _ => continue,
        };
        for item in items {
            if item.get("entry").is_some() || item.get("view").is_some() || item.get("component").is_some() {
                out.push((slot.clone(), item));
            }
        }
    }
    out
}

fn syntax_check(source: &str) -> Result<()> {
    let rt = rquickjs::Runtime::new().map_err(|e| anyhow!("{e}"))?;
    let ctx = rquickjs::Context::full(&rt).map_err(|e| anyhow!("{e}"))?;
    ctx.with(|js| {
        use rquickjs::CatchResultExt;
        js.globals().set("__src", source.to_string()).map_err(|e| anyhow!("{e}"))?;
        js.eval::<(), _>("new Function('module','exports','sg', __src)").catch(&js).map_err(|e| anyhow!("{e}"))
    })
}

/// 从 HTML 中提取不含 src、非纯数据类型的内联 `<script>...</script>` 正文。
fn extract_inline_scripts(html: &str) -> Vec<String> {
    let mut out = Vec::new();
    let lower = html.to_ascii_lowercase();
    let mut pos = 0usize;
    while let Some(rel_start) = lower[pos..].find("<script") {
        let tag_start = pos + rel_start;
        let after_name = tag_start + "<script".len();
        let next_ch = lower.as_bytes().get(after_name).copied();
        if !matches!(next_ch, Some(b'>' | b' ' | b'\t' | b'\r' | b'\n' | b'/')) {
            pos = after_name;
            continue;
        }
        let Some(rel_gt) = lower[after_name..].find('>') else { break };
        let open_end = after_name + rel_gt + 1;
        let attrs = &lower[after_name..after_name + rel_gt];
        let Some(rel_close) = lower[open_end..].find("</script>") else { break };
        let body = &html[open_end..open_end + rel_close];
        pos = open_end + rel_close + "</script>".len();

        let has_src = attrs.contains("src=");
        let is_non_js = attrs.contains("application/json")
            || attrs.contains("application/ld+json")
            || attrs.contains("text/template")
            || attrs.contains("text/plain")
            || attrs.contains("type=\"module\"")
            || attrs.contains("type='module'");
        if !has_src && !is_non_js && !body.trim().is_empty() {
            out.push(body.to_string());
        }
    }
    out
}

fn html_script_syntax_check(source: &str) -> Result<()> {
    let rt = rquickjs::Runtime::new().map_err(|e| anyhow!("{e}"))?;
    let ctx = rquickjs::Context::full(&rt).map_err(|e| anyhow!("{e}"))?;
    ctx.with(|js| {
        use rquickjs::CatchResultExt;
        js.globals().set("__src", source.to_string()).map_err(|e| anyhow!("{e}"))?;
        js.eval::<(), _>("new Function(__src)").catch(&js).map_err(|e| anyhow!("{e}"))
    })
}

fn timestamp() -> String {
    chrono::Local::now().format("%Y%m%d-%H%M%S%3f").to_string()
}

/// 把当前版本存进历史，返回版本号。插件不存在时返回 None。
fn snapshot_version(id: &str, reason: &str) -> Result<Option<String>> {
    let live = user_root()?.join(id);
    if !live.join(PLUGIN_FILE).is_file() {
        return Ok(None);
    }
    let version = timestamp();
    let dst = history_root(id)?.join(&version);
    copy_dir(&live, &dst)?;
    std::fs::write(dst.join(".version.json"), json!({"reason": reason, "at": crate::db::now_str()}).to_string())?;
    prune_history(id)?;
    Ok(Some(version))
}

fn prune_history(id: &str) -> Result<()> {
    let root = history_root(id)?;
    let mut versions = list_versions_raw(&root);
    while versions.len() > KEEP_VERSIONS {
        let oldest = versions.remove(0);
        let _ = std::fs::remove_dir_all(root.join(oldest));
    }
    Ok(())
}

fn list_versions_raw(root: &Path) -> Vec<String> {
    let mut versions: Vec<String> = std::fs::read_dir(root)
        .map(|it| it.flatten().filter(|e| e.path().is_dir()).filter_map(|e| e.file_name().to_str().map(str::to_string)).collect())
        .unwrap_or_default();
    versions.sort();
    versions
}

fn replace_live(id: &str, from: &Path) -> Result<()> {
    let live = user_root()?.join(id);
    if live.exists() {
        std::fs::remove_dir_all(&live).with_context(|| format!("清理旧版本 {}", live.display()))?;
    }
    copy_dir(from, &live)
}

async fn confirm(app: &AppHandle, session_id: i64, cancel: &CancellationToken, header: &str, question: String, details: String, options: &[&str]) -> Result<(String, String)> {
    let prompt = json!({"questions":[{
        "id": "plugin",
        "header": header,
        "question": question,
        "details": details,
        "options": options.iter().map(|o| json!({"label": o})).collect::<Vec<_>>(),
    }]});
    let outcome = crate::ask_user::execute(app, session_id, &prompt, cancel).await?;
    let answer = outcome.pointer("/answers/0");
    let selected = answer
        .and_then(|a| a.get("selected"))
        .and_then(Value::as_array)
        .and_then(|s| s.first())
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let remark = answer.and_then(|a| a.get("custom")).and_then(Value::as_str).unwrap_or("").to_string();
    Ok((selected, remark))
}

fn emit_preview(app: &AppHandle, id: &str) {
    // 若插件只有 ui.applets（没有 ui.tabs），直接弹出独立小程序窗口预览
    let snapshot = super::snapshot();
    if let Some(plugin) = snapshot.plugin(id) {
        let has_tabs = plugin
            .manifest
            .ui
            .get("tabs")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
        let first_applet = plugin
            .manifest
            .ui
            .get("applets")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(|item| item.get("id").or_else(|| item.get("route")).and_then(Value::as_str))
            .map(str::to_string);
        if !has_tabs {
            if let Some(item_id) = first_applet {
                let handle = app.clone();
                let pid = id.to_string();
                tauri::async_runtime::spawn(async move {
                    let _ = crate::applets::open_applet_impl(&handle, &pid, &item_id, Some("applet"), None, false).await;
                });
                return;
            }
        }
    }
    crate::windows::open_main(app);
    let _ = app.emit("plugin-preview", json!({"id": id}));
}

/// 校验暂存目录、按会话授权决定是否弹确认卡，最后保存版本快照并热重载生效。
async fn apply_staged(
    app: &AppHandle,
    session_id: i64,
    id: &str,
    summary: &str,
    live: &Path,
    stage: &Path,
    changes: &[String],
    cancel: &CancellationToken,
) -> Result<Value> {
    let mut all = Vec::new();
    list_files(stage, stage, &mut all)?;
    if all.len() > MAX_FILES {
        bail!("插件文件超过 {MAX_FILES} 个");
    }
    if changes.is_empty() {
        return Ok(json!({"applied": false, "note": "内容与现有版本相同，没有变化。"}));
    }
    let problems = validate(stage, id);
    if !problems.is_empty() {
        return Ok(json!({"applied": false, "valid": false, "problems": problems, "note": "校验没通过，插件没有改动。修正后重新提交。规范见 docs/PLUGINS.md，或用 plugin_read 读取 core 插件的 PLUGIN_GUIDE.md。"}));
    }
    let manifest: Value = serde_json::from_str(&std::fs::read_to_string(stage.join(PLUGIN_FILE))?)?;
    let name = manifest["name"].as_str().unwrap_or(id).to_string();
    let perm_vec: Vec<String> = manifest["permissions"]
        .as_array()
        .map(|p| p.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    let perm_set: HashSet<String> = perm_vec.iter().cloned().collect();
    let permissions = perm_vec.join("、");
    let has_ui = manifest.get("ui").is_some_and(|ui| !ui.is_null());
    let verb = if live.is_dir() { "修改" } else { "新增" };

    // 检查本会话是否已对该插件授权且未新增权限。
    let needs_confirm = if session_id > 0 {
        let grants = SESSION_WRITE_GRANTS.lock().unwrap_or_else(|e| e.into_inner());
        new_permissions_requiring_confirm(grants.get(&(session_id, id.to_string())), &perm_set)
    } else {
        Some(Vec::new())
    };

    let mut remark = String::new();
    let mut auto_approved = false;
    let mut preview_after_apply = false;
    let mut remember_grant = false;

    let mut details = format!(
        "{summary}\n\n权限：{}\n改动：\n- {}",
        if permissions.is_empty() { "无".to_string() } else { permissions },
        changes.join("\n- ")
    );

    if let Some(added_perms) = needs_confirm {
        if !added_perms.is_empty() {
            details = format!(
                "{summary}\n\n新增权限：{}\n全部权限：{}\n改动：\n- {}",
                added_perms.join("、"),
                if perm_vec.is_empty() { "无".to_string() } else { perm_vec.join("、") },
                changes.join("\n- ")
            );
        }
        let mut options = vec!["应用（本会话免确认）", "仅本次应用", "放弃"];
        if has_ui {
            options.insert(1, "先预览再决定");
        }
        let (choice, r) = confirm(
            app,
            session_id,
            cancel,
            "插件",
            format!("{verb}插件「{name}」（{id}）？"),
            details.clone(),
            &options,
        )
        .await?;
        remark = r;
        match choice.as_str() {
            "应用（本会话免确认）" | "应用" => {
                remember_grant = true;
            }
            "仅本次应用" => {}
            "先预览再决定" => {
                preview_after_apply = true;
                remember_grant = true;
            }
            _ => {
                return Ok(json!({"applied": false, "user_remark": remark, "note": "用户没有同意。按备注调整后可再提交，不要重复弹同样的内容。"}));
            }
        }
    } else {
        auto_approved = true;
    }

    let version = snapshot_version(id, &format!("{verb}前：{summary}"))?;
    replace_live(id, stage)?;
    super::host().reload();
    if preview_after_apply {
        emit_preview(app, id);
        let (keep, remark2) = confirm(
            app,
            session_id,
            cancel,
            "插件预览",
            format!("已在主窗口打开「{name}」预览，保留这次改动吗？"),
            details,
            &["保留", "撤销"],
        )
        .await?;
        if keep != "保留" {
            let root = user_root()?;
            match &version {
                Some(v) => restore(id, v)?,
                None => {
                    std::fs::remove_dir_all(root.join(id))?;
                }
            }
            super::host().reload();
            return Ok(json!({"applied": false, "reverted": true, "user_remark": remark2, "note": "用户预览后撤销了改动，已恢复原样。"}));
        }
    }
    if remember_grant && session_id > 0 {
        let mut grants = SESSION_WRITE_GRANTS.lock().unwrap_or_else(|e| e.into_inner());
        let entry = grants.entry((session_id, id.to_string())).or_default();
        entry.extend(perm_set);
    }
    let snapshot = super::snapshot();
    let errors: Vec<_> = snapshot.errors.iter().filter(|e| e.plugin == id).map(|e| e.message.clone()).collect();
    if id == crate::context_menu::PLUGIN_ID {
        crate::context_menu::sync(app);
    }
    crate::cloud::sync::notify_local_change(app);
    Ok(json!({
        "applied": true,
        "auto_approved": auto_approved,
        "plugin_id": id,
        "previous_version": version,
        "user_remark": remark,
        "tools": snapshot.tools.iter().filter(|t| t.plugin == id).map(|t| t.name.clone()).collect::<Vec<_>>(),
        "load_errors": errors,
        "note": if auto_approved {
            "已按本会话授权直接生效（工具从下一轮起可用，界面已刷新）。如需撤销用 plugin_rollback。"
        } else {
            "已生效（工具从下一轮起可用，界面已刷新）。如需撤销用 plugin_rollback。"
        }
    }))
}

/// plugin_write：files 为 {相对路径: 内容 | null(删除)}。
pub async fn write(app: &AppHandle, session_id: i64, args: &Value, cancel: &CancellationToken) -> Result<Value> {
    let id = args.get("plugin_id").and_then(Value::as_str).unwrap_or_default().trim().to_string();
    ensure_editable(&id)?;
    let summary = args.get("summary").and_then(Value::as_str).unwrap_or("").trim().to_string();
    let files = args.get("files").and_then(Value::as_object).ok_or_else(|| anyhow!("files 必须是 {{路径: 内容}} 对象"))?;
    if files.is_empty() {
        bail!("files 不能为空");
    }
    let root = user_root()?;
    let live = root.join(&id);
    let stage_root = root.join(".staging").join(uuid::Uuid::new_v4().to_string());
    let stage = stage_root.join(&id);
    let result = async {
        if live.is_dir() {
            copy_dir(&live, &stage)?;
        } else {
            std::fs::create_dir_all(&stage)?;
        }
        let mut changes = Vec::new();
        for (rel, content) in files {
            check_rel(rel)?;
            let path = stage.join(rel);
            match content {
                Value::Null => {
                    if path.is_file() {
                        std::fs::remove_file(&path)?;
                        changes.push(format!("删除 {rel}"));
                    }
                }
                Value::String(text) => {
                    if text.len() > MAX_FILE_BYTES {
                        bail!("{rel} 超过 512KB");
                    }
                    let existed = path.is_file();
                    let same = existed && std::fs::read_to_string(&path).ok().as_deref() == Some(text.as_str());
                    if let Some(parent) = path.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    std::fs::write(&path, text)?;
                    if !same {
                        changes.push(format!("{} {rel}（{} 字节）", if existed { "修改" } else { "新增" }, text.len()));
                    }
                }
                _ => bail!("{rel} 的内容必须是字符串或 null"),
            }
        }
        apply_staged(app, session_id, &id, &summary, &live, &stage, &changes, cancel).await
    }
    .await;
    let _ = std::fs::remove_dir_all(&stage_root);
    result
}

/// plugin_edit：对现有用户插件里的单个文本文件做精准局部替换，无需重传整份大文件。
pub async fn edit(app: &AppHandle, session_id: i64, args: &Value, cancel: &CancellationToken) -> Result<Value> {
    let id = args.get("plugin_id").and_then(Value::as_str).unwrap_or_default().trim().to_string();
    ensure_editable(&id)?;
    let rel = args.get("path").and_then(Value::as_str).unwrap_or_default().trim().to_string();
    check_rel(&rel)?;
    let old_text = args.get("old_text").and_then(Value::as_str).ok_or_else(|| anyhow!("缺少 old_text"))?;
    let new_text = args.get("new_text").and_then(Value::as_str).ok_or_else(|| anyhow!("缺少 new_text"))?;
    if old_text.is_empty() {
        bail!("old_text 不能为空");
    }
    let replace_all = args.get("all").and_then(Value::as_bool).unwrap_or(false);
    let summary = args
        .get("summary")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("局部修改 {rel}"));

    let root = user_root()?;
    let live = root.join(&id);
    if !live.is_dir() {
        bail!("用户插件 {id} 不存在，新建插件请先用 plugin_write");
    }
    let stage_root = root.join(".staging").join(uuid::Uuid::new_v4().to_string());
    let stage = stage_root.join(&id);
    let result = async {
        copy_dir(&live, &stage)?;
        let path = stage.join(&rel);
        if !path.is_file() {
            bail!("插件 {id} 中不存在文件 {rel}");
        }
        let original = std::fs::read_to_string(&path).with_context(|| format!("读取 {rel}"))?;
        let count = original.matches(old_text).count();
        if count == 0 {
            bail!("{rel} 中未找到要替换的 old_text，请先用 plugin_read 核对原文");
        }
        if !replace_all && count > 1 {
            bail!("{rel} 中找到 {count} 处匹配，请提供更多上下文确保唯一，或传 all=true 全部替换");
        }
        let updated = if replace_all {
            original.replace(old_text, new_text)
        } else {
            original.replacen(old_text, new_text, 1)
        };
        if updated.len() > MAX_FILE_BYTES {
            bail!("{rel} 修改后超过 512KB");
        }
        if updated == original {
            return Ok(json!({"applied": false, "note": "替换前后内容一致，没有变化。"}));
        }
        std::fs::write(&path, &updated)?;
        let changes = vec![format!("局部修改 {rel}（替换 {count} 处，{} 字节）", updated.len())];
        apply_staged(app, session_id, &id, &summary, &live, &stage, &changes, cancel).await
    }
    .await;
    let _ = std::fs::remove_dir_all(&stage_root);
    result
}

fn restore(id: &str, version: &str) -> Result<()> {
    let src = history_root(id)?.join(version);
    if !src.join(PLUGIN_FILE).is_file() {
        bail!("版本 {version} 不存在");
    }
    let tmp = user_root()?.join(".staging").join(uuid::Uuid::new_v4().to_string());
    copy_dir(&src, &tmp)?;
    let _ = std::fs::remove_file(tmp.join(".version.json"));
    let result = replace_live(id, &tmp);
    let _ = std::fs::remove_dir_all(&tmp);
    result
}

pub fn versions(id: &str) -> Result<Vec<Value>> {
    let root = history_root(id)?;
    Ok(list_versions_raw(&root)
        .into_iter()
        .rev()
        .map(|v| {
            let meta: Value = std::fs::read_to_string(root.join(&v).join(".version.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
            json!({"version": v, "reason": meta["reason"], "at": meta["at"]})
        })
        .collect())
}

pub async fn rollback(app: &AppHandle, session_id: i64, args: &Value, cancel: &CancellationToken) -> Result<Value> {
    let id = args.get("plugin_id").and_then(Value::as_str).unwrap_or_default().to_string();
    ensure_editable(&id)?;
    let Some(version) = args.get("version").and_then(Value::as_str) else {
        return Ok(json!({"plugin_id": id, "versions": versions(&id)?, "note": "指定 version 才会回滚。"}));
    };
    let (choice, remark) = confirm(app, session_id, cancel, "插件", format!("把插件 {id} 回滚到 {version}？"), "当前版本会先存进历史，之后还能再恢复。".into(), &["回滚", "先不要"]).await?;
    if choice != "回滚" {
        return Ok(json!({"rolled_back": false, "user_remark": remark}));
    }
    let saved = snapshot_version(&id, &format!("回滚到 {version} 前"))?;
    restore(&id, version)?;
    super::host().reload();
    crate::cloud::sync::notify_local_change(app);
    Ok(json!({"rolled_back": true, "plugin_id": id, "version": version, "saved_current_as": saved}))
}

/// 界面里用户本人点的回滚，不再确认。
pub fn rollback_direct(id: &str, version: &str) -> Result<Value> {
    ensure_editable(id)?;
    let saved = snapshot_version(id, &format!("回滚到 {version} 前"))?;
    restore(id, version)?;
    super::host().reload();
    Ok(json!({"rolled_back": true, "plugin_id": id, "version": version, "saved_current_as": saved}))
}

pub async fn delete(app: &AppHandle, session_id: i64, args: &Value, cancel: &CancellationToken) -> Result<Value> {
    let id = args.get("plugin_id").and_then(Value::as_str).unwrap_or_default().to_string();
    ensure_editable(&id)?;
    let live = user_root()?.join(&id);
    if !live.is_dir() {
        bail!("用户插件 {id} 不存在");
    }
    let (choice, remark) = confirm(app, session_id, cancel, "插件", format!("删除插件 {id}？"), "删除前会存进历史，可用 plugin_rollback 恢复。".into(), &["删除", "先不要"]).await?;
    if choice != "删除" {
        return Ok(json!({"deleted": false, "user_remark": remark}));
    }
    let saved = snapshot_version(&id, "删除前")?;
    std::fs::remove_dir_all(&live)?;
    super::host().reload();
    if id == crate::context_menu::PLUGIN_ID {
        crate::context_menu::sync(app);
    }
    crate::cloud::sync::enqueue_mutation(
        app,
        shiguang_protocol::SyncNamespace::UserPlugins,
        &id,
        shiguang_protocol::SyncOp::Delete,
        None,
    );
    Ok(json!({"deleted": true, "saved_as": saved}))
}

pub fn read(args: &Value) -> Result<Value> {
    let id = args.get("plugin_id").and_then(Value::as_str).unwrap_or_default();
    let snapshot = super::snapshot();
    let plugin = snapshot.plugin(id).ok_or_else(|| anyhow!("插件 {id} 不存在"))?;
    match args.get("path").and_then(Value::as_str).filter(|p| !p.is_empty()) {
        None => {
            let mut files = Vec::new();
            list_files(&plugin.dir, &plugin.dir, &mut files)?;
            Ok(json!({"plugin_id": id, "builtin": plugin.builtin, "dir": plugin.dir, "files": files}))
        }
        Some(rel) => {
            check_rel(rel)?;
            let path = plugin.dir.join(rel);
            let text = std::fs::read_to_string(&path).with_context(|| format!("读取 {rel}"))?;
            let clipped: String = text.chars().take(60_000).collect();
            Ok(json!({"plugin_id": id, "path": rel, "content": clipped, "truncated": clipped.len() < text.len()}))
        }
    }
}

pub fn list() -> Value {
    let snapshot = super::snapshot();
    json!({
        "user_dir": super::host().dirs().user,
        "safe_mode": super::host().safe_mode(),
        "plugins": snapshot.plugins.iter().map(|p| json!({
            "id": p.manifest.id,
            "name": p.manifest.name,
            "version": p.manifest.version,
            "description": p.manifest.description,
            "builtin": p.builtin,
            "enabled": p.enabled,
            "permissions": p.manifest.permissions,
            "tools": snapshot.tools.iter().filter(|t| t.plugin == p.manifest.id).map(|t| t.name.clone()).collect::<Vec<_>>(),
            "ui_slots": ui_items(&p.manifest.ui).into_iter().map(|(s, _)| s).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
        "errors": snapshot.errors,
    })
}

pub fn set_enabled(app: &AppHandle, id: &str, enabled: bool) -> Result<Value> {
    let snapshot = super::snapshot();
    let plugin = snapshot.plugin(id).ok_or_else(|| anyhow!("插件 {id} 不存在"))?;
    if plugin.builtin && id == "core" && !enabled {
        bail!("core 插件不能停用");
    }
    let state = tauri::Manager::state::<crate::AppState>(app);
    let mut overrides = super::host().overrides();
    overrides.insert(id.to_string(), enabled);
    super::settings::save_overrides(&state.db, &overrides)?;
    super::host().set_override(id, enabled);
    if let Ok(val) = serde_json::to_value(&overrides) {
        crate::cloud::sync::enqueue_plugin_setting_upsert(app, super::settings::ENABLED_KEY, &val);
    }
    Ok(json!({"plugin_id": id, "enabled": enabled}))
}

/// 内核执行入口（plugins 插件里的工具）。
pub async fn execute(app: &AppHandle, name: &str, args: &Value, cancel: &CancellationToken, session_id: i64) -> Result<Value> {
    match name {
        "plugin_list" => Ok(list()),
        "plugin_read" => read(args),
        "plugin_write" => write(app, session_id, args, cancel).await,
        "plugin_edit" => edit(app, session_id, args, cancel).await,
        "plugin_diagnostics" => diagnostics(args),
        "plugin_rollback" => rollback(app, session_id, args, cancel).await,
        "plugin_delete" => delete(app, session_id, args, cancel).await,
        "plugin_enable" => {
            let id = args.get("plugin_id").and_then(Value::as_str).unwrap_or_default();
            let enabled = args.get("enabled").and_then(Value::as_bool).unwrap_or(true);
            set_enabled(app, id, enabled)
        }
        "plugin_preview" => {
            let id = args.get("plugin_id").and_then(Value::as_str).unwrap_or_default();
            super::snapshot().plugin(id).ok_or_else(|| anyhow!("插件 {id} 不存在"))?;
            emit_preview(app, id);
            Ok(json!({"opened": true}))
        }
        "applet_list" => {
            let items = crate::applets::list_applets_impl(app);
            Ok(json!({ "applets": items }))
        }
        "applet_open" => {
            let plugin_id = args.get("plugin_id").and_then(Value::as_str).unwrap_or_default();
            let item_id = args.get("item_id").and_then(Value::as_str).unwrap_or(plugin_id);
            let slot = args.get("slot").and_then(Value::as_str);
            let query = args.get("query").and_then(Value::as_str);
            let new_instance = args.get("new_instance").and_then(Value::as_bool).unwrap_or(false);
            let label = crate::applets::open_applet_impl(app, plugin_id, item_id, slot, query, new_instance).await?;
            Ok(json!({ "opened": true, "window_label": label }))
        }
        "applet_shortcut" => {
            let action = args.get("action").and_then(Value::as_str).unwrap_or("create");
            let plugin_id = args.get("plugin_id").and_then(Value::as_str).unwrap_or_default();
            let item_id = args.get("item_id").and_then(Value::as_str).unwrap_or(plugin_id);
            let slot = args.get("slot").and_then(Value::as_str);
            let spec = crate::applets::resolve_applet(plugin_id, item_id, slot)?;
            if action == "remove" {
                let (choice, _) = confirm(
                    app,
                    session_id,
                    cancel,
                    "移除桌面快捷方式",
                    format!("要从桌面移除「{}」的快捷方式吗？", spec.title),
                    format!("目标入口：{}", spec.key()),
                    &["确认移除", "取消"],
                )
                .await?;
                if choice != "确认移除" {
                    return Ok(json!({ "cancelled": true }));
                }
                let removed = crate::applets::remove_desktop_shortcut_impl(app, &spec.key())?;
                return Ok(json!({ "removed": removed, "key": spec.key() }));
            }
            let name = args.get("name").and_then(Value::as_str).filter(|s| !s.trim().is_empty());
            let query = args.get("query").and_then(Value::as_str);
            let new_instance = args.get("new_instance").and_then(Value::as_bool).unwrap_or(false);
            let display_name = name.unwrap_or(&spec.title);
            let (choice, _) = confirm(
                app,
                session_id,
                cancel,
                "创建桌面快捷方式",
                format!("要在桌面创建「{display_name}」的快捷启动图标吗？"),
                format!("入口：{}（双击直接打开独立弹窗）", spec.key()),
                &["创建到桌面", "取消"],
            )
            .await?;
            if choice != "创建到桌面" {
                return Ok(json!({ "cancelled": true }));
            }
            let record = crate::applets::create_desktop_shortcut_impl(
                app,
                &spec.plugin_id,
                &spec.item_id,
                Some(&spec.slot),
                name,
                query,
                new_instance,
            )
            .await?;
            Ok(json!({ "created": true, "shortcut": record }))
        }
        _ => bail!("未知插件工具 {name}"),
    }
}

pub const TOOL_NAMES: &[&str] = &[
    "plugin_list",
    "plugin_read",
    "plugin_write",
    "plugin_edit",
    "plugin_diagnostics",
    "plugin_rollback",
    "plugin_delete",
    "plugin_enable",
    "plugin_preview",
    "applet_list",
    "applet_open",
    "applet_shortcut",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_paths_are_strict() {
        assert!(check_rel("ui/index.html").is_ok());
        assert!(check_rel("../x").is_err());
        assert!(check_rel("a\\b").is_err());
        assert!(check_rel(".history/x").is_err());
        assert!(check_rel("/x").is_err());
    }

    #[test]
    fn syntax_check_catches_errors() {
        assert!(syntax_check("module.exports.run = (a) => a;").is_ok());
        assert!(syntax_check("function (").is_err());
    }

    #[test]
    fn html_inline_script_check_catches_broken_syntax() {
        let html = r#"<!doctype html><html><head><script src="/__sdk/sdk.js"></script></head><body><script>const x = `unterminated;</script></body></html>"#;
        let scripts = extract_inline_scripts(html);
        assert_eq!(scripts.len(), 1);
        assert!(html_script_syntax_check(&scripts[0]).is_err());

        let ok_html = r#"<script type="application/json">{"a":1}</script><script>function ok(){ return 1 + 2; }</script>"#;
        let ok_scripts = extract_inline_scripts(ok_html);
        assert_eq!(ok_scripts.len(), 1);
        assert!(html_script_syntax_check(&ok_scripts[0]).is_ok());
    }

    #[test]
    fn session_grant_skips_confirm_until_new_permission_added() {
        let mut granted = HashSet::new();
        granted.insert("command".to_string());
        let same: HashSet<String> = ["command".to_string()].into_iter().collect();
        let upgraded: HashSet<String> = ["command".to_string(), "open_url".to_string()].into_iter().collect();

        assert_eq!(new_permissions_requiring_confirm(None, &same), Some(vec![]));
        assert_eq!(new_permissions_requiring_confirm(Some(&granted), &same), None);
        assert_eq!(
            new_permissions_requiring_confirm(Some(&granted), &upgraded),
            Some(vec!["open_url".to_string()])
        );
    }
}

#[cfg(test)]
mod example_tests {
    use super::*;

    /// docs/plugin-examples/quick-notes 作为用户插件：能通过校验，脚本工具能完整跑通。
    #[test]
    fn quick_notes_example_validates_and_runs() {
        let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/plugin-examples/quick-notes");
        let root = std::env::temp_dir().join(format!("sg-example-{}", uuid::Uuid::new_v4()));
        let dir = root.join("quick-notes");
        copy_dir(&example, &dir).unwrap();
        let problems = validate(&dir, "quick-notes");
        assert!(problems.is_empty(), "{problems:?}");

        let snapshot = build_snapshot(&Dirs { builtin: super::super::host().dirs().builtin, user: Some(root.clone()) }, &Default::default(), false, 1);
        let plugin = snapshot.plugin("quick-notes").unwrap().clone();
        assert!(snapshot.tools_for_category("notes").contains(&"notes_add".to_string()));
        let source = super::super::script::read_script(&plugin, "notes.js").unwrap();
        let ctx = super::super::script::HostCtx { app: None, plugin, session_id: 0, data_dir: Some(root.join(".data")) };
        let run = |f: &str, args: Value| super::super::script::run_blocking(ctx.clone(), &source, "notes.js", f, &args, super::super::script::HOOK_TIMEOUT);
        let added = run("add", json!({"text": "买牛奶"})).unwrap();
        assert_eq!(added["saved"], true);
        let listed = run("list", json!({})).unwrap();
        assert_eq!(listed["count"], 1);
        assert_eq!(listed["items"][0]["text"], "买牛奶");
        let id = listed["items"][0]["id"].as_str().unwrap().to_string();
        assert!(run("add", json!({"text": "  "})).is_err());
        assert_eq!(run("remove", json!({"id": id})).unwrap()["count"], 0);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn validation_reports_broken_plugins() {
        let root = std::env::temp_dir().join(format!("sg-broken-{}", uuid::Uuid::new_v4()));
        let dir = root.join("broken");
        std::fs::create_dir_all(dir.join("ui")).unwrap();
        std::fs::write(dir.join(PLUGIN_FILE), r#"{"id":"broken","name":"坏","permissions":[],"tools":["tools.json"],"ui":{"tabs":[{"id":"x","view":"ui/missing.json"}]}}"#).unwrap();
        std::fs::write(dir.join("tools.json"), r#"[{"name":"b_run","description":"x","executor":{"kind":"script","file":"x.js"}}]"#).unwrap();
        let problems = validate(&dir, "broken");
        assert!(problems.iter().any(|p| p.contains("script")), "{problems:?}");
        assert!(problems.iter().any(|p| p.contains("missing.json")), "{problems:?}");
        let _ = std::fs::remove_dir_all(root);
    }
}
