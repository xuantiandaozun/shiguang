use crate::db::{BatchSummary, ChatMsg, Db, Plan, Rule, Todo};
use crate::organizer::{executor, scanner};
use crate::{llm, windows, AppState};
use serde::{Deserialize, Serialize};
use std::sync::atomic::Ordering;
use tauri::{AppHandle, Emitter, Manager, State};

/// 一套可切换的大模型接口配置（供应商 / Key / 模型）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmProfile {
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub api_key: String,
    /// 统一模型目录 id；`__custom__` 表示自定义 API 模型名
    #[serde(default)]
    pub catalog_model: String,
    /// 实际发给 API 的模型名
    pub model: String,
    #[serde(default)]
    pub thinking_enabled: bool,
    #[serde(default = "default_reasoning_effort")]
    pub reasoning_effort: String,
    /// 自定义模型的识图能力覆盖；None 时继续按内置目录/模型名推断。
    #[serde(default)]
    pub supports_vision: Option<bool>,
    #[serde(default)]
    pub models: Vec<ProfileModel>,
    #[serde(default)]
    pub valid_until: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileModel {
    pub model: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub supports_vision: bool,
    #[serde(default = "default_context_window")]
    pub context_window: usize,
}


#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentRole {
    pub role: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub profile_id: String,
    #[serde(default)]
    pub model: String,
}

pub fn default_subagent_roles() -> Vec<SubagentRole> {
    ["research", "files", "browser"].into_iter().map(|role| SubagentRole {
        role: role.into(), enabled: true, profile_id: String::new(), model: String::new(),
    }).collect()
}

fn default_reasoning_effort() -> String {
    "high".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    /// 已保存的多套大模型配置；当前对话使用 active_llm_profile_id 那一套
    #[serde(default)]
    pub llm_profiles: Vec<LlmProfile>,
    #[serde(default)]
    pub active_llm_profile_id: String,
    pub organize_root: String,
    pub auto_organize: bool,
    pub autostart: bool,
    pub desktop_path: String,
    /// DeepSeek 思考模式开关（仅对 DeepSeek 接口生效）
    pub thinking_enabled: bool,
    /// 思考强度：low / high / max
    pub reasoning_effort: String,
    pub read_image_enabled: bool,
    // ---- 子代理（run_subagent 独立 LLM 循环）----
    /// 子代理思考模式开关，默认关闭（省 token、响应快）
    pub subagent_thinking_enabled: bool,
    /// 子代理思考强度：low / high / max
    pub subagent_reasoning_effort: String,
    /// 子代理模型，留空则跟随主模型
    pub subagent_model: String,
    #[serde(default = "default_subagent_roles")]
    pub subagent_roles: Vec<SubagentRole>,
    /// 摘要压缩模型；留空时跟随主模型。
    #[serde(default)]
    pub compact_model: String,
    /// 当前主模型上下文窗口，用于按预算而不是固定字节数触发压缩。
    #[serde(default = "default_context_window")]
    pub context_window: usize,
    /// 当前主模型最终是否支持图像输入，由激活的档案派生。
    #[serde(default)]
    pub model_supports_vision: bool,
    // ---- System One（高速结构化决策，不是聊天模型）----
    #[serde(default)]
    pub system_one_enabled: bool,
    #[serde(default = "default_system_one_base_url")]
    pub system_one_base_url: String,
    #[serde(default)]
    pub system_one_api_key: String,
    #[serde(default = "default_system_one_model")]
    pub system_one_model: String,
    #[serde(default = "default_system_one_confidence")]
    pub system_one_min_confidence: f64,
    #[serde(default = "default_true")]
    pub system_one_browser_assist: bool,
    #[serde(default = "default_true")]
    pub system_one_context_assist: bool,
    /// 允许 AI 执行命令行（后台任务类工具总开关）
    pub command_tools_enabled: bool,
    /// confirmation: 每次有副作用都确认；balanced: 仅敏感/危险动作确认；autopilot: 非危险动作自动执行
    pub permission_level: String,
    // ---- 个人信息固定字段（用户在设置页维护）----
    pub profile_name: String,
    /// 自媒体号名称（对外默认使用，真实姓名仅招聘等实名场景使用）
    pub profile_alias: String,
    pub profile_gender: String,
    pub profile_birth: String,
    pub profile_phone: String,
    pub profile_email: String,
    pub profile_city: String,
    /// 应用临时目录（只读展示，不入库；路径由 app_data/temp 决定）
    pub temp_path: String,
    // ---- DeepSeek 全家桶能力配置 ----
    #[serde(default)]
    pub deepseek_safety_check: bool,
    #[serde(default = "default_true")]
    pub deepseek_search_for_agent: bool,
    #[serde(default = "default_deepseek_tts_voice")]
    pub deepseek_tts_voice: String,
    #[serde(default = "default_true")]
    pub deepseek_tts_filter_markdown: bool,
}

fn default_deepseek_tts_voice() -> String {
    "stella".to_string()
}

fn default_context_window() -> usize {
    128_000
}
fn default_system_one_base_url() -> String {
    "https://api.typesafe.ai/v1".into()
}
fn default_system_one_model() -> String {
    "jev-latest".into()
}
fn default_system_one_confidence() -> f64 {
    0.75
}
fn default_true() -> bool {
    true
}

pub fn load_settings(db: &Db) -> Settings {
    let get = |k: &str, d: &str| -> String {
        db.get_setting(k)
            .ok()
            .flatten()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| d.to_string())
    };
    let desktop = dirs::desktop_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
    // 分类文件夹直接建在桌面顶层（如「桌面/开发工具」），不再多套一层「桌面整理」
    let default_root = desktop.to_string_lossy().replace('\\', "/");
    let mut settings = Settings {
        base_url: get("base_url", "https://api.deepseek.com/v1"),
        api_key: get("api_key", ""),
        model: get("model", "deepseek-chat"),
        organize_root: get("organize_root", &default_root),
        auto_organize: db
            .get_setting("auto_organize")
            .ok()
            .flatten()
            .map(|v| v == "true")
            .unwrap_or(true),
        autostart: db
            .get_setting("autostart")
            .ok()
            .flatten()
            .map(|v| v == "true")
            .unwrap_or(false),
        desktop_path: desktop.to_string_lossy().replace('\\', "/"),
        thinking_enabled: db
            .get_setting("thinking_enabled")
            .ok()
            .flatten()
            .map(|v| v == "true")
            .unwrap_or(true),
        reasoning_effort: match get("reasoning_effort", "high").as_str() {
            "low" | "high" | "max" => get("reasoning_effort", "high"),
            _ => "high".to_string(),
        },
        read_image_enabled: get("read_image_enabled", "true") == "true",
        subagent_thinking_enabled: db
            .get_setting("subagent_thinking_enabled")
            .ok()
            .flatten()
            .map(|v| v == "true")
            .unwrap_or(false),
        subagent_reasoning_effort: match get("subagent_reasoning_effort", "low").as_str() {
            "low" | "high" | "max" => get("subagent_reasoning_effort", "low"),
            _ => "low".to_string(),
        },
        subagent_model: get("subagent_model", ""),
        subagent_roles: db.get_setting("subagent_roles").ok().flatten()
            .and_then(|raw| serde_json::from_str(&raw).ok()).unwrap_or_else(default_subagent_roles),
        compact_model: get("compact_model", ""),
        context_window: get("context_window", "128000")
            .parse()
            .unwrap_or(128_000)
            .clamp(16_000, 20_000_000),
        model_supports_vision: false,
        system_one_enabled: db
            .get_setting("system_one_enabled")
            .ok()
            .flatten()
            .is_some_and(|v| v == "true"),
        system_one_base_url: get("system_one_base_url", "https://api.typesafe.ai/v1"),
        system_one_api_key: get("system_one_api_key", ""),
        system_one_model: get("system_one_model", "jev-latest"),
        system_one_min_confidence: get("system_one_min_confidence", "0.75")
            .parse::<f64>()
            .unwrap_or(0.75)
            .clamp(0.0, 1.0),
        system_one_browser_assist: db
            .get_setting("system_one_browser_assist")
            .ok()
            .flatten()
            .map(|v| v == "true")
            .unwrap_or(true),
        system_one_context_assist: db
            .get_setting("system_one_context_assist")
            .ok()
            .flatten()
            .map(|v| v == "true")
            .unwrap_or(true),
        command_tools_enabled: db
            .get_setting("command_tools_enabled")
            .ok()
            .flatten()
            .map(|v| v == "true")
            .unwrap_or(true),
        permission_level: match get("permission_level", "balanced").as_str() {
            "confirmation" | "balanced" | "autopilot" => get("permission_level", "balanced"),
            _ => "balanced".to_string(),
        },
        profile_name: get("profile_name", ""),
        profile_alias: get("profile_alias", ""),
        profile_gender: get("profile_gender", ""),
        profile_birth: get("profile_birth", ""),
        profile_phone: get("profile_phone", ""),
        profile_email: get("profile_email", ""),
        profile_city: get("profile_city", ""),
        llm_profiles: Vec::new(),
        active_llm_profile_id: String::new(),
        temp_path: default_temp_path(),
        deepseek_safety_check: get("deepseek_safety_check", "false") == "true",
        deepseek_search_for_agent: get("deepseek_search_for_agent", "true") == "true",
        deepseek_tts_voice: match get("deepseek_tts_voice", "stella").as_str() {
            "tide" => "tide".to_string(),
            _ => "stella".to_string(),
        },
        deepseek_tts_filter_markdown: get("deepseek_tts_filter_markdown", "true") == "true",
    };
    if let Some(new_root) = migrate_legacy_root(db, &desktop, &settings.organize_root) {
        settings.organize_root = new_root;
    }
    hydrate_llm_profiles(db, &mut settings);
    settings
}

fn infer_provider_name(base_url: &str) -> String {
    let u = base_url.to_lowercase();
    if u.contains("deepseek") {
        "DeepSeek".into()
    } else if u.contains("dashscope") || u.contains("aliyuncs") {
        "通义千问".into()
    } else if u.contains("/coding") {
        "火山 Coding Plan".into()
    } else if u.contains("volces.com") || u.contains("volcengine") {
        "火山 Agent Plan".into()
    } else if u.contains("openai.com") {
        "OpenAI".into()
    } else if u.contains("bigmodel") {
        "智谱 GLM".into()
    } else if u.contains("moonshot") {
        "Kimi".into()
    } else if u.contains("siliconflow") {
        "硅基流动".into()
    } else if u.contains("openrouter") {
        "OpenRouter".into()
    } else if u.contains("generativelanguage") || u.contains("googleapis.com") {
        "Google Gemini".into()
    } else if u.contains("agentrouter") {
        "AgentRouter".into()
    } else if u.contains("minimax") {
        "MiniMax".into()
    } else if u.contains("hunyuan") {
        "腾讯混元".into()
    } else {
        "当前配置".into()
    }
}

fn apply_active_llm_profile(settings: &mut Settings) {
    let id = settings.active_llm_profile_id.clone();
    let Some(p) = settings.llm_profiles.iter().find(|p| p.id == id) else {
        return;
    };
    settings.base_url = p.base_url.clone();
    settings.api_key = p.api_key.clone();
    settings.model = p.model.clone();
    settings.thinking_enabled = p.thinking_enabled;
    let effort = p.reasoning_effort.trim();
    settings.reasoning_effort = match effort {
        "low" | "high" | "max" => effort.to_string(),
        _ => "high".to_string(),
    };
    settings.model_supports_vision = if p.catalog_model == "__custom__" {
        p.supports_vision
            .unwrap_or_else(|| crate::llm::models::supports_vision(&p.model))
    } else {
        crate::llm::models::supports_vision(&p.model)
    };
    if let Some(model) = p.models.iter().find(|model| model.model == p.model) {
        settings.model_supports_vision = model.supports_vision;
        settings.context_window = model.context_window;
    }
}

pub fn profile_expired(profile: &LlmProfile) -> anyhow::Result<bool> {
    if profile.valid_until.trim().is_empty() { return Ok(false); }
    let raw = profile.valid_until.trim();
    let deadline = chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M")
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S"))
        .map_err(|_| anyhow::anyhow!("「{}」的有效期格式无效", profile.name))?;
    Ok(chrono::Local::now().naive_local() >= deadline)
}

pub fn ensure_profile_usable(settings: &Settings, profile_id: &str) -> anyhow::Result<()> {
    if let Some(profile) = settings.llm_profiles.iter().find(|p| p.id == profile_id) {
        if profile_expired(profile)? {
            anyhow::bail!("「{}」已到期，请在设置中续期或切换配置", profile.name);
        }
    }
    Ok(())
}

pub fn validate_profiles(settings: &Settings) -> anyhow::Result<()> {
    let mut ids = std::collections::HashSet::new();
    for profile in &settings.llm_profiles {
        if profile.id.trim().is_empty() || !ids.insert(&profile.id) { anyhow::bail!("配置标识不能为空或重复"); }
        profile_expired(profile)?;
        let mut names = std::collections::HashSet::new();
        for model in &profile.models {
            if model.model.trim().is_empty() || model.model != model.model.trim() || !names.insert(&model.model) { anyhow::bail!("「{}」的模型名称不能为空、带首尾空格或重复", profile.name); }
            if !(16_000..=20_000_000).contains(&model.context_window) { anyhow::bail!("模型上下文窗口应在16k～20m之间"); }
        }
        if !profile.models.is_empty() && !profile.models.iter().any(|m| m.model == profile.model) { anyhow::bail!("「{}」当前模型不在已添加列表中", profile.name); }
    }
    let mut roles = std::collections::HashSet::new();
    for role in &settings.subagent_roles {
        if !matches!(role.role.as_str(), "research" | "files" | "browser") || !roles.insert(&role.role) { anyhow::bail!("子代理类型无效或重复"); }
        let profile_id = if role.profile_id.is_empty() { &settings.active_llm_profile_id } else { &role.profile_id };
        let profile = settings.llm_profiles.iter().find(|p| &p.id == profile_id).ok_or_else(|| anyhow::anyhow!("子代理引用的供应商配置不存在"))?;
        if !role.model.is_empty() && !profile.models.iter().any(|m| m.model == role.model) { anyhow::bail!("子代理模型不在所选供应商的列表中"); }
    }
    Ok(())
}

pub fn settings_for_subagent(settings: &Settings, role: &str) -> anyhow::Result<Settings> {
    let config = settings.subagent_roles.iter().find(|r| r.role == role).ok_or_else(|| anyhow::anyhow!("子代理类型不存在：{role}"))?;
    if !config.enabled { anyhow::bail!("{role} 子代理已停用"); }
    let mut result = settings.clone();
    if !config.profile_id.is_empty() { result.active_llm_profile_id = config.profile_id.clone(); }
    if !result.llm_profiles.iter().any(|p| p.id == result.active_llm_profile_id) { anyhow::bail!("子代理引用的供应商配置不存在"); }
    ensure_profile_usable(&result, &result.active_llm_profile_id)?;
    apply_active_llm_profile(&mut result);
    if !config.model.is_empty() {
        let profile = result.llm_profiles.iter().find(|p| p.id == result.active_llm_profile_id).ok_or_else(|| anyhow::anyhow!("子代理配置不存在"))?;
        let model = profile.models.iter().find(|m| m.model == config.model).ok_or_else(|| anyhow::anyhow!("子代理模型不在供应商列表中"))?;
        result.model = model.model.clone(); result.model_supports_vision = model.supports_vision; result.context_window = model.context_window;
    }
    result.thinking_enabled = settings.subagent_thinking_enabled;
    result.reasoning_effort = settings.subagent_reasoning_effort.clone();
    Ok(result)
}

/// 把旧的单套 base_url/api_key/model 迁成可切换档案；之后以档案为源，回写到生效字段。
fn hydrate_llm_profiles(db: &Db, settings: &mut Settings) {
    let raw = db
        .get_setting("llm_profiles")
        .ok()
        .flatten()
        .unwrap_or_default();
    let mut profiles: Vec<LlmProfile> = if raw.trim().is_empty() {
        Vec::new()
    } else {
        serde_json::from_str(&raw).unwrap_or_default()
    };
    let stored_active = db
        .get_setting("active_llm_profile_id")
        .ok()
        .flatten()
        .unwrap_or_default();

    if profiles.is_empty() {
        let id = "legacy".to_string();
        profiles.push(LlmProfile {
            id: id.clone(),
            name: infer_provider_name(&settings.base_url),
            base_url: settings.base_url.clone(),
            api_key: settings.api_key.clone(),
            catalog_model: String::new(),
            model: settings.model.clone(),
            thinking_enabled: settings.thinking_enabled,
            reasoning_effort: settings.reasoning_effort.clone(),
            supports_vision: None,
            models: Vec::new(), valid_until: String::new(),
        });
        settings.llm_profiles = profiles;
        settings.active_llm_profile_id = id;
        persist_llm_profiles(db, settings);
        return;
    }

    settings.llm_profiles = profiles;
    for p in &mut settings.llm_profiles {
        p.model = crate::llm::provider_headers::sanitize_model(&p.base_url, &p.model);
        if p.models.is_empty() && !p.model.trim().is_empty() {
            p.models.push(ProfileModel { model:p.model.clone(), label:p.model.clone(), supports_vision:p.supports_vision.unwrap_or_else(|| crate::llm::models::supports_vision(&p.model)), context_window:settings.context_window });
        }
    }
    settings.active_llm_profile_id = if settings.llm_profiles.iter().any(|p| p.id == stored_active)
    {
        stored_active
    } else {
        settings.llm_profiles[0].id.clone()
    };
    apply_active_llm_profile(settings);
}

fn persist_llm_profiles(db: &Db, settings: &Settings) {
    if let Ok(json) = serde_json::to_string(&settings.llm_profiles) {
        let _ = db.set_setting("llm_profiles", &json);
    }
    let _ = db.set_setting("active_llm_profile_id", &settings.active_llm_profile_id);
}

fn default_temp_path() -> String {
    dirs::data_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("com.deskhelper.win")
        .join("temp")
        .to_string_lossy()
        .replace('\\', "/")
}

/// 旧版本默认把分类建在「桌面/桌面整理」下。若用户仍在用该默认值（未自定义过），
/// 自动切换到桌面顶层，并同步改写指向旧根目录的规则目标；返回生效的根目录。
fn migrate_legacy_root(db: &Db, desktop: &std::path::Path, current: &str) -> Option<String> {
    let legacy = desktop
        .join("桌面整理")
        .to_string_lossy()
        .replace('\\', "/");
    if current.replace('\\', "/") != legacy {
        return None;
    }
    let new_root = desktop.to_string_lossy().replace('\\', "/");
    db.set_setting("organize_root", &new_root).ok()?;
    if let Ok(rules) = db.list_rules() {
        for r in rules {
            let t = r.target_folder.replace('\\', "/");
            let suffix = t.strip_prefix(&legacy).map(|s| s.trim_start_matches('/'));
            if let Some(suffix) = suffix {
                let target = if suffix.is_empty() {
                    new_root.clone()
                } else {
                    format!("{}/{}", new_root, suffix)
                };
                let _ = db.upsert_rule(Some(r.id), &r.name, &r.match_type, &r.pattern, &target);
            }
        }
    }
    Some(new_root)
}

/// 扫描桌面时要跳过的整理根目录文件夹名；根目录就是桌面本身时无需跳过。
pub fn organize_root_skip(db: &Db) -> Option<String> {
    let settings = load_settings(db);
    let root = std::path::Path::new(&settings.organize_root);
    let desktop = crate::organizer::scanner::desktop_dir().ok()?;
    if root == desktop {
        return None;
    }
    root.file_name().map(|s| s.to_string_lossy().to_string())
}

pub fn normalize_due(raw: &str) -> Option<String> {
    let s = raw.trim().replace('T', " ");
    let s = s.trim();
    for f in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M"] {
        if let Ok(t) = chrono::NaiveDateTime::parse_from_str(s, f) {
            return Some(t.format("%Y-%m-%d %H:%M:%S").to_string());
        }
    }
    if let Ok(d) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return d
            .and_hms_opt(9, 0, 0)
            .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string());
    }
    None
}

// ---------- chat ----------

#[derive(Debug, Serialize)]
pub struct SessionView {
    pub session_id: i64,
    pub messages: Vec<ChatMsg>,
    pub running: bool,
    /// 若目标会话已在另一个聊天窗口打开，则直接聚焦该窗口并在本字段返回窗口名，不重复绑定。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focused_window: Option<String>,
}

fn resolve_chat_session(
    state: &AppState,
    window_label: Option<&str>,
    session_id: Option<i64>,
) -> Result<i64, String> {
    if let Some(sid) = session_id.filter(|&id| id > 0) {
        return Ok(sid);
    }
    if let Some(label) = window_label {
        if let Some(sid) = state.chat_windows.session_for_window(label) {
            return Ok(sid);
        }
    }
    state.db.current_session_id().map_err(|e| e.to_string())
}

/// 把附件路径拼进用户消息。图片在主模型能看图时会由请求层直接嵌入，不必再调 read_image。
fn compose_user_message(
    text: &str,
    attachments: &[String],
    native_vision: bool,
) -> Result<String, String> {
    let text = text.trim();
    let mut paths: Vec<String> = Vec::new();
    for raw in attachments {
        let p = std::path::Path::new(raw.trim());
        if !p.is_absolute() {
            return Err(format!("附件路径必须是绝对路径: {}", raw));
        }
        if !p.exists() {
            return Err(format!("附件不存在: {}", raw));
        }
        if p.is_dir() {
            return Err(format!("暂不支持直接发送文件夹: {}", raw));
        }
        paths.push(p.to_string_lossy().replace('\\', "/"));
    }
    if paths.is_empty() {
        if text.is_empty() {
            return Err("消息不能为空".to_string());
        }
        return Ok(text.to_string());
    }

    let mut block = String::from("【用户附带的文件】\n");
    for (i, path) in paths.iter().enumerate() {
        let hint = if crate::llm::models::is_image_file(path) {
            crate::llm::models::image_attachment_hint(native_vision)
        } else {
            "请用 read_file 读取内容"
        };
        block.push_str(&format!("{}. {}（{}）\n", i + 1, path, hint));
    }
    if text.is_empty() {
        block.push_str("请根据上述附件处理（未另附文字说明）。");
        Ok(block)
    } else {
        Ok(format!("{}\n\n{}", text, block))
    }
}

#[tauri::command]
pub fn import_clipboard_attachments(
    app: AppHandle,
    include_image: bool,
) -> Result<crate::clipboard::ClipboardImport, String> {
    crate::clipboard::import_attachments(&app, include_image)
}

#[tauri::command]
pub fn save_pasted_file(
    app: AppHandle,
    filename: String,
    data_base64: String,
) -> Result<String, String> {
    use base64::Engine;
    let data = base64::engine::general_purpose::STANDARD
        .decode(data_base64)
        .map_err(|e| format!("粘贴内容解码失败: {e}"))?;
    crate::clipboard::save_pasted_bytes(&app, &filename, &data)
}

pub async fn send_chat_message_to_session(
    app: AppHandle,
    text: String,
    attachments: Option<Vec<String>>,
    session_id: i64,
) -> Result<i64, String> {
    let state = app.state::<AppState>();
    let native_vision = {
        let settings = load_settings(&state.db);
        settings.model_supports_vision
    };
    let composed =
        compose_user_message(&text, attachments.as_deref().unwrap_or(&[]), native_vision)?;
    let item = crate::chat_queue::Pending {
        session_id,
        content: composed.clone(),
        event: false,
        origin_turn_seq: 0,
    };
    // 本会话 AI 正在回复：消息排队，由主循环在下一步带进对话（追问），返回 0 表示尚未入库。
    if let crate::chat_queue::Submit::Queued = state.chat_queue.submit(&app, item) {
        return Ok(0);
    }
    let msg_id = match state.db.save_chat(session_id, "user", &composed) {
        Ok(id) => id,
        Err(e) => {
            // 占用已拿到，入库失败要交还。
            state.chat_queue.release(&app, session_id);
            return Err(e.to_string());
        }
    };
    let snapshot = state.session_todos.begin_turn(session_id);
    let _ = app.emit("session-todos", &snapshot);
    let title_src = if text.trim().is_empty() {
        composed.as_str()
    } else {
        text.trim()
    };
    let _ = state.db.auto_title_session(session_id, title_src);
    let _ = app.emit("sessions-changed", ());
    crate::chat_queue::start_runner(app.clone(), session_id, msg_id);
    Ok(msg_id)
}

#[tauri::command]
pub async fn send_chat_message(
    app: AppHandle,
    window: tauri::WebviewWindow,
    text: String,
    attachments: Option<Vec<String>>,
    session_id: Option<i64>,
) -> Result<i64, String> {
    let state = app.state::<AppState>();
    let sid = resolve_chat_session(&state, Some(window.label()), session_id)?;
    send_chat_message_to_session(app, text, attachments, sid).await
}

/// 阅读窗口通过系统保存对话框选定位置后导出 Markdown。
#[tauri::command]
pub async fn save_reply_markdown(window: tauri::WebviewWindow, path: String, content: String) -> Result<(), String> {
    if !window.label().starts_with("reply-") {
        return Err("仅支持在回复详情窗口保存".into());
    }
    let target = std::path::PathBuf::from(path);
    if !target.is_absolute() || !target.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("md")) {
        return Err("请选择绝对路径并使用 .md 扩展名".into());
    }
    tauri::async_runtime::spawn_blocking(move || {
        std::fs::write(target, content.as_bytes()).map_err(|e| format!("保存失败：{e}"))
    }).await.map_err(|e| e.to_string())?
}

/// 中断指定会话的当前回复：仅取消该会话的模型连接、工具、前台子代理与排队消息，不影响其他聊天窗口。
#[tauri::command]
pub fn stop_chat_message(
    app: AppHandle,
    window: tauri::WebviewWindow,
    state: State<AppState>,
    session_id: Option<i64>,
) -> Result<(), String> {
    let sid = resolve_chat_session(&state, Some(window.label()), session_id)?;
    let token = state
        .chat_cancels
        .lock()
        .map_err(|e| e.to_string())?
        .get(&sid)
        .cloned();
    // 先广播取消，避免确认框、SQLite 查询或子代理的锁延迟主请求和命令进程的中断。
    if let Some(t) = &token {
        t.cancel();
    }
    state.ask_user.dismiss(sid);
    let _ = app.emit(
        "ask-user-settled",
        serde_json::json!({ "session_id": sid, "status": "dismissed" }),
    );
    state.subagents.cancel_attached_for_session(sid);
    state.bg_jobs.cancel_attached_for_session(sid);
    // 还没被处理的追问照常入库，下一轮对话能看到；只是不再自动接着回复。
    for item in state.chat_queue.drain_user_and_clear_session(sid) {
        if let Err(e) = crate::chat_queue::persist(&app, &item, false) {
            log::warn!("排队消息入库失败: {e}");
        }
    }
    let busy = state.chat_queue.is_session_running(sid);
    if token.is_some() || busy {
        Ok(())
    } else {
        Err("当前没有进行中的回复".to_string())
    }
}

/// 将指定会话当前正在等待的长任务切到后台异步运行（不终止任务本身，结束后自动发【后台通知】）。
#[tauri::command]
pub fn detach_chat_wait(
    window: tauri::WebviewWindow,
    state: State<AppState>,
    session_id: Option<i64>,
) {
    if let Ok(sid) = resolve_chat_session(&state, Some(window.label()), session_id) {
        state.chat_queue.request_detach(sid);
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ActiveBgTask {
    /// command / agent / subagent / browser_subagent / remote
    pub kind: String,
    pub id: String,
    pub label: String,
    pub status: String,
    pub started_at: String,
}

#[tauri::command]
pub fn list_active_background_tasks(state: State<AppState>) -> Vec<ActiveBgTask> {
    let mut out = Vec::new();
    for t in state.tasks.list_running() {
        out.push(ActiveBgTask {
            kind: "command".into(),
            id: t.id,
            label: t.label,
            status: t.status,
            started_at: t.started_at,
        });
    }
    if let Ok(runs) = state.db.agent_run_list(30) {
        for r in runs {
            if matches!(r.status.as_str(), "running" | "asking") {
                out.push(ActiveBgTask {
                    kind: "agent".into(),
                    id: r.id,
                    label: format!("{} · {}", crate::agents::label(&r.agent), r.title),
                    status: r.status,
                    started_at: r.created_at,
                });
            }
        }
    }
    for job in state.subagents.list_running() {
        let label: String = job.task.lines().next().unwrap_or(&job.task).chars().take(40).collect();
        out.push(ActiveBgTask {
            kind: "subagent".into(),
            id: job.id,
            label,
            status: job.status,
            started_at: job.started_at,
        });
    }
    if let Ok(delegations) = state.db.list_delegations() {
        for d in delegations {
            if matches!(d.status.as_str(), "running" | "waiting_peer" | "waiting_user")
                && state.db.delegation_agent(&d.id).ok().flatten().is_some()
            {
                out.push(ActiveBgTask {
                    kind: "browser_subagent".into(),
                    id: d.id,
                    label: d.title,
                    status: d.status,
                    started_at: d.created_at,
                });
            }
        }
    }
    for job in state.bg_jobs.list_running() {
        out.push(ActiveBgTask {
            kind: "job".into(),
            id: job.id,
            label: job.label,
            status: job.status,
            started_at: job.started_at,
        });
    }
    let idx = state.file_index.status();
    if idx.running {
        let scope = if idx.roots.is_empty() {
            "文件索引".to_string()
        } else {
            format!("文件索引 · {}", idx.roots.join("、"))
        };
        out.push(ActiveBgTask {
            kind: "file_index".into(),
            id: "file_index".into(),
            label: scope,
            status: "running".into(),
            started_at: idx.started_at,
        });
    }
    for rt in state.servers.list_running_tasks() {
        let kind_cn = match rt.kind.as_str() {
            "ssh_exec" => "远程命令",
            "sftp_upload" => "远程上传",
            "sftp_download" => "远程下载",
            other => other,
        };
        out.push(ActiveBgTask {
            kind: "remote".into(),
            id: rt.id,
            label: format!("{} · {}", rt.server_name, kind_cn),
            status: rt.status,
            started_at: rt.started_at,
        });
    }
    out
}

#[tauri::command]
pub async fn stop_active_background_task(
    app: AppHandle,
    state: State<'_, AppState>,
    kind: String,
    id: String,
) -> Result<(), String> {
    match kind.as_str() {
        "command" => {
            state.tasks.stop(&app, &id).map_err(|e| e.to_string())?;
        }
        "agent" => {
            crate::agents::stop(&app, &id).map_err(|e| e.to_string())?;
        }
        "subagent" => {
            state.subagents.stop(&id).map_err(|e| e.to_string())?;
        }
        "browser_subagent" => {
            crate::delegation::cancel(&app, &id).await.map_err(|e| e.to_string())?;
        }
        "remote" => {
            state.servers.cancel_task(&app, &id).map_err(|e| e.to_string())?;
        }
        "job" => {
            state.bg_jobs.stop(&app, &id).map_err(|e| e.to_string())?;
        }
        "file_index" => {
            state.file_index.stop();
            let _ = app.emit("bg-jobs-changed", ());
        }
        other => return Err(format!("未知后台任务类型: {other}")),
    }
    Ok(())
}

fn messages_for_ui(messages: Vec<ChatMsg>) -> Vec<ChatMsg> {
    messages
        .into_iter()
        .filter_map(|mut msg| {
            if msg.role != "user" {
                msg.content = llm::agent::visible_assistant_content(&msg.content);
                if msg.content.is_empty() {
                    return None;
                }
            }
            Some(msg)
        })
        .collect()
}

#[tauri::command]
pub fn get_current_session(
    app: AppHandle,
    window: tauri::WebviewWindow,
    state: State<AppState>,
    session_id: Option<i64>,
) -> Result<SessionView, String> {
    let label = window.label();
    let sid = if let Some(explicit) = session_id.filter(|&id| id > 0) {
        if state
            .chat_windows
            .other_window_holding_session(explicit, label)
            .is_some()
        {
            // 若指定的会话已被其他窗口持有，退回到本窗已绑定的会话或新建空白会话，避免双窗同会话冲突。
            if let Some(bound) = state.chat_windows.session_for_window(label) {
                bound
            } else {
                state.db.create_session().map_err(|e| e.to_string())?
            }
        } else {
            explicit
        }
    } else if let Some(bound) = state.chat_windows.session_for_window(label) {
        bound
    } else if label == "chat" {
        state.db.current_session_id().map_err(|e| e.to_string())?
    } else {
        state.db.create_session().map_err(|e| e.to_string())?
    };

    if label == "chat" || label.starts_with("chat-") {
        let _ = state.chat_windows.bind_window(label, sid);
        let _ = app.emit("chat-windows-changed", ());
    }
    let messages = messages_for_ui(
        state
            .db
            .load_chat(sid, 50)
            .map_err(|e| e.to_string())?,
    );
    Ok(SessionView {
        session_id: sid,
        messages,
        running: state.chat_queue.is_session_running(sid),
        focused_window: None,
    })
}

#[tauri::command]
pub fn list_sessions(state: State<AppState>) -> Result<Vec<crate::db::SessionInfo>, String> {
    state.db.list_sessions().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn new_session(
    app: AppHandle,
    window: tauri::WebviewWindow,
    state: State<AppState>,
) -> Result<SessionView, String> {
    let label = window.label();
    let id = state.db.create_session().map_err(|e| e.to_string())?;
    if label == "chat" {
        state
            .db
            .set_current_session(id)
            .map_err(|e| e.to_string())?;
    }
    if label == "chat" || label.starts_with("chat-") {
        let _ = state.chat_windows.bind_window(label, id);
    }
    let _ = app.emit("sessions-changed", ());
    let _ = app.emit("chat-windows-changed", ());
    Ok(SessionView {
        session_id: id,
        messages: vec![],
        running: false,
        focused_window: None,
    })
}

#[tauri::command]
pub fn switch_session(
    app: AppHandle,
    window: tauri::WebviewWindow,
    state: State<AppState>,
    id: i64,
) -> Result<SessionView, String> {
    let label = window.label();
    if let Some(other) = state.chat_windows.other_window_holding_session(id, label) {
        windows::focus_chat_window(&app, &other);
        let cur_sid = resolve_chat_session(&state, Some(label), None)?;
        let messages = messages_for_ui(
            state
                .db
                .load_chat(cur_sid, 50)
                .map_err(|e| e.to_string())?,
        );
        return Ok(SessionView {
            session_id: cur_sid,
            messages,
            running: state.chat_queue.is_session_running(cur_sid),
            focused_window: Some(crate::chat_windows::ChatWindowRegistry::window_title_for(&other)),
        });
    }
    if label == "chat" {
        state
            .db
            .set_current_session(id)
            .map_err(|e| e.to_string())?;
    }
    if label == "chat" || label.starts_with("chat-") {
        let _ = state.chat_windows.bind_window(label, id);
    }
    let messages = messages_for_ui(state.db.load_chat(id, 50).map_err(|e| e.to_string())?);
    let _ = app.emit("sessions-changed", ());
    let _ = app.emit("chat-windows-changed", ());
    Ok(SessionView {
        session_id: id,
        messages,
        running: state.chat_queue.is_session_running(id),
        focused_window: None,
    })
}

#[tauri::command]
pub fn delete_session(
    app: AppHandle,
    window: tauri::WebviewWindow,
    state: State<AppState>,
    id: i64,
) -> Result<SessionView, String> {
    let label = window.label();
    if let Some(other) = state.chat_windows.other_window_holding_session(id, label) {
        let title = crate::chat_windows::ChatWindowRegistry::window_title_for(&other);
        return Err(format!("该会话正在「{title}」中打开，请先切换或关闭该窗口"));
    }
    if state.chat_queue.is_session_running(id) {
        return Err("该会话正在执行任务，请先停止后再删除".to_string());
    }
    let was_mine = state.chat_windows.session_for_window(label) == Some(id);
    let fallback = state.db.delete_session(id).map_err(|e| e.to_string())?;
    state.session_todos.drop_session(id);

    let next_sid = if label == "chat" {
        if state
            .chat_windows
            .other_window_holding_session(fallback, label)
            .is_some()
        {
            let fresh = state.db.create_session().map_err(|e| e.to_string())?;
            let _ = state.db.set_current_session(fresh);
            fresh
        } else {
            fallback
        }
    } else if was_mine {
        let fresh = state.db.create_session().map_err(|e| e.to_string())?;
        fresh
    } else {
        resolve_chat_session(&state, Some(label), None)?
    };

    if label == "chat" || label.starts_with("chat-") {
        let _ = state.chat_windows.bind_window(label, next_sid);
    }
    let messages = messages_for_ui(
        state
            .db
            .load_chat(next_sid, 50)
            .map_err(|e| e.to_string())?,
    );
    let _ = app.emit("sessions-changed", ());
    let _ = app.emit("chat-windows-changed", ());
    Ok(SessionView {
        session_id: next_sid,
        messages,
        running: state.chat_queue.is_session_running(next_sid),
        focused_window: None,
    })
}

#[tauri::command]
pub fn recall_message(state: State<AppState>, id: i64) -> Result<(), String> {
    state.db.recall_message(id).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn load_chat_history(
    window: tauri::WebviewWindow,
    state: State<AppState>,
    session_id: Option<i64>,
) -> Result<Vec<ChatMsg>, String> {
    let sid = resolve_chat_session(&state, Some(window.label()), session_id)?;
    Ok(messages_for_ui(
        state
            .db
            .load_chat(sid, 50)
            .map_err(|e| e.to_string())?,
    ))
}

#[tauri::command]
pub fn clear_chat_history(
    window: tauri::WebviewWindow,
    state: State<AppState>,
    session_id: Option<i64>,
) -> Result<(), String> {
    let sid = resolve_chat_session(&state, Some(window.label()), session_id)?;
    state.db.clear_chat(sid).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn list_delegations(app: AppHandle) -> Result<Vec<crate::db::DelegationTask>, String> {
    crate::delegation::list(&app).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_delegation(app: AppHandle, id: String) -> Result<crate::delegation::DelegationView, String> {
    crate::delegation::get(&app, &id).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn show_delegation_window(app: AppHandle, id: String) -> Result<(), String> {
    crate::delegation::get(&app, &id).map_err(|e| e.to_string())?;
    crate::windows::show_delegation(&app, &id).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn create_delegation(app: AppHandle, title: String, goal: String) -> Result<crate::db::DelegationTask, String> {
    crate::delegation::create(&app, &title, &goal, "用户").map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn reply_delegation(app: AppHandle, id: String, content: String) -> Result<crate::db::DelegationTask, String> {
    crate::delegation::reply(&app, &id, "user", &content).await.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cancel_delegation(app: AppHandle, id: String) -> Result<crate::db::DelegationTask, String> {
    crate::delegation::cancel(&app, &id).await.map_err(|e| e.to_string())
}

// ---------- workspaces & code agents ----------

#[tauri::command]
pub fn list_workspaces(app: AppHandle, state: State<'_, AppState>) -> Result<Vec<crate::db::WorkspaceRow>, String> {
    crate::workspace_cli::auto_import_climanager_once(&app, &state.db);
    state.db.workspace_list().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn import_workspaces_from_climanager(
    app: AppHandle,
    state: State<'_, AppState>,
    path: Option<String>,
) -> Result<crate::workspace_cli::CliManagerImportReport, String> {
    let source = match path.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(p) => std::path::PathBuf::from(p),
        None => crate::workspace_cli::default_climanager_db_path(&app)
            .ok_or_else(|| "未在默认目录找到 CLI Manager 数据库（climanager.sqlite3）".to_string())?,
    };
    let report = crate::workspace_cli::import_from_climanager_path(&state.db, &source)?;
    let _ = app.emit("workspaces-changed", 0i64);
    Ok(report)
}

#[tauri::command]
pub fn save_workspace(
    app: AppHandle,
    state: State<'_, AppState>,
    id: i64,
    name: String,
    root: String,
    data: serde_json::Value,
    group_name: Option<String>,
    default_tool_id: Option<i64>,
) -> Result<crate::db::WorkspaceRow, String> {
    let trimmed_root = root.trim();
    let normalized_root = if trimmed_root.is_empty() {
        String::new()
    } else {
        if !std::path::Path::new(trimmed_root).is_dir() {
            return Err(format!("根目录不存在：{root}"));
        }
        crate::workspace_cli::normalize_workspace_path(trimmed_root)
            .unwrap_or_else(|_| crate::workspace_cli::clean_path_prefix(trimmed_root))
    };
    let old_name = if id > 0 {
        state.db.workspace_get(id).ok().flatten().map(|w| w.name)
    } else {
        None
    };
    let data = crate::workspaces::normalize_data(&data).map_err(|e| e.to_string())?;
    let mut saved = state
        .db
        .workspace_save(id, &name, &normalized_root, &data)
        .map_err(|e| e.to_string())?;
    if group_name.is_some() || default_tool_id.is_some() {
        let tool_update = default_tool_id.map(|v| if v > 0 { Some(v) } else { None });
        saved = state
            .db
            .workspace_update_org(saved.id, group_name.as_deref(), tool_update)
            .map_err(|e| e.to_string())?;
    }
    if let Some(old) = old_name {
        if old != saved.name {
            crate::cloud::sync::enqueue_workspace_delete(&app, &old);
        }
    }
    crate::cloud::sync::enqueue_workspace_upsert(&app, &saved);
    let _ = app.emit("workspaces-changed", saved.id);
    Ok(saved)
}

#[tauri::command]
pub fn quick_add_workspace(
    app: AppHandle,
    state: State<'_, AppState>,
    path: String,
    name: Option<String>,
    group_name: Option<String>,
) -> Result<crate::db::WorkspaceRow, String> {
    let normalized = crate::workspace_cli::normalize_workspace_path(&path)?;
    if let Some(existing) = state.db.workspace_by_root(&normalized).map_err(|e| e.to_string())? {
        let _ = state.db.workspace_touch(existing.id);
        let updated = if let Some(ref g) = group_name {
            state
                .db
                .workspace_update_org(existing.id, Some(g.as_str()), None)
                .map_err(|e| e.to_string())?
        } else {
            state
                .db
                .workspace_get(existing.id)
                .map_err(|e| e.to_string())?
                .unwrap_or(existing)
        };
        let _ = app.emit("workspaces-changed", updated.id);
        return Ok(updated);
    }

    let base_name = name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| crate::workspace_cli::workspace_name_from_path(&normalized));
    let mut final_name = base_name.clone();
    let mut suffix = 2u32;
    while state
        .db
        .workspace_by_name(&final_name)
        .map_err(|e| e.to_string())?
        .is_some()
    {
        final_name = format!("{base_name} ({suffix})");
        suffix += 1;
    }

    let mut saved = state
        .db
        .workspace_save(0, &final_name, &normalized, &serde_json::json!({}))
        .map_err(|e| e.to_string())?;
    if let Some(ref g) = group_name {
        if !g.trim().is_empty() {
            saved = state
                .db
                .workspace_update_org(saved.id, Some(g.as_str()), None)
                .map_err(|e| e.to_string())?;
        }
    }
    crate::cloud::sync::enqueue_workspace_upsert(&app, &saved);
    let _ = app.emit("workspaces-changed", saved.id);
    Ok(saved)
}

#[tauri::command]
pub fn delete_workspace(app: AppHandle, state: State<'_, AppState>, id: i64) -> Result<(), String> {
    let old_name = state.db.workspace_get(id).ok().flatten().map(|w| w.name);
    state.db.workspace_delete(id).map_err(|e| e.to_string())?;
    if let Some(name) = old_name {
        crate::cloud::sync::enqueue_workspace_delete(&app, &name);
    }
    let _ = app.emit("workspaces-changed", id);
    Ok(())
}

#[tauri::command]
pub fn detect_workspace(root: String) -> Result<serde_json::Value, String> {
    crate::workspaces::detect(&root).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn toggle_workspace_favorite(
    app: AppHandle,
    state: State<'_, AppState>,
    id: i64,
) -> Result<crate::db::WorkspaceRow, String> {
    let ws = state.db.workspace_toggle_favorite(id).map_err(|e| e.to_string())?;
    let _ = app.emit("workspaces-changed", ws.id);
    Ok(ws)
}

#[tauri::command]
pub fn toggle_workspace_archived(
    app: AppHandle,
    state: State<'_, AppState>,
    id: i64,
) -> Result<crate::db::WorkspaceRow, String> {
    let ws = state.db.workspace_toggle_archived(id).map_err(|e| e.to_string())?;
    let _ = app.emit("workspaces-changed", ws.id);
    Ok(ws)
}

#[tauri::command]
pub fn set_workspace_default_tool(
    app: AppHandle,
    state: State<'_, AppState>,
    workspace_id: i64,
    tool_id: Option<i64>,
) -> Result<crate::db::WorkspaceRow, String> {
    let ws = state
        .db
        .workspace_set_default_tool(workspace_id, tool_id)
        .map_err(|e| e.to_string())?;
    let _ = app.emit("workspaces-changed", ws.id);
    Ok(ws)
}

#[tauri::command]
pub fn open_workspace_in_vscode(
    app: AppHandle,
    state: State<'_, AppState>,
    id: i64,
) -> Result<crate::db::WorkspaceRow, String> {
    let ws = state
        .db
        .workspace_get(id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "工作区不存在".to_string())?;
    crate::workspace_cli::open_in_vscode(&ws.root)?;
    let _ = state.db.workspace_touch(ws.id);
    let updated = state
        .db
        .workspace_get(ws.id)
        .map_err(|e| e.to_string())?
        .unwrap_or(ws);
    let _ = app.emit("workspaces-changed", updated.id);
    Ok(updated)
}

#[tauri::command]
pub fn open_workspace_in_explorer(
    state: State<'_, AppState>,
    id: i64,
) -> Result<(), String> {
    let ws = state
        .db
        .workspace_get(id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "工作区不存在".to_string())?;
    crate::workspace_cli::open_in_explorer(&ws.root)
}

#[tauri::command]
pub fn list_cli_tools(
    state: State<'_, AppState>,
    refresh: Option<bool>,
) -> Result<Vec<crate::workspace_cli::CliTool>, String> {
    crate::workspace_cli::list_tools_with_detection(&state.db, refresh.unwrap_or(false))
}

#[tauri::command]
pub fn save_cli_tool(
    state: State<'_, AppState>,
    id: i64,
    name: String,
    command: String,
    enabled: bool,
) -> Result<Vec<crate::workspace_cli::CliTool>, String> {
    state
        .db
        .cli_tool_save(id, &name, &command, enabled)
        .map_err(|e| e.to_string())?;
    crate::workspace_cli::list_tools_with_detection(&state.db, true)
}

#[tauri::command]
pub fn delete_cli_tool(
    app: AppHandle,
    state: State<'_, AppState>,
    id: i64,
) -> Result<Vec<crate::workspace_cli::CliTool>, String> {
    state.db.cli_tool_delete(id).map_err(|e| e.to_string())?;
    let _ = app.emit("workspaces-changed", 0i64);
    crate::workspace_cli::list_tools_with_detection(&state.db, false)
}

#[tauri::command]
pub fn restore_builtin_cli_tools(
    state: State<'_, AppState>,
) -> Result<Vec<crate::workspace_cli::CliTool>, String> {
    state.db.cli_tool_seed_builtins().map_err(|e| e.to_string())?;
    crate::workspace_cli::list_tools_with_detection(&state.db, true)
}

#[tauri::command]
pub fn get_cli_proxy_config(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<crate::workspace_cli::CliProxyConfig, String> {
    crate::workspace_cli::auto_import_climanager_once(&app, &state.db);
    crate::workspace_cli::read_proxy_config(&state.db)
}

#[tauri::command]
pub fn save_cli_proxy_config(
    state: State<'_, AppState>,
    config: crate::workspace_cli::CliProxyConfig,
) -> Result<crate::workspace_cli::CliProxyConfig, String> {
    crate::workspace_cli::save_proxy_config(&state.db, &config)
}

#[tauri::command]
pub fn launch_workspace_cli(
    app: AppHandle,
    state: State<'_, AppState>,
    workspace_id: i64,
    tool_id: i64,
) -> Result<Vec<crate::db::CliLaunchRecord>, String> {
    let history = crate::workspace_cli::launch_tool(&state.db, workspace_id, tool_id)?;
    let _ = app.emit("workspaces-changed", workspace_id);
    Ok(history)
}

#[tauri::command]
pub fn list_cli_launch_history(
    state: State<'_, AppState>,
) -> Result<Vec<crate::db::CliLaunchRecord>, String> {
    state.db.cli_launch_history_list(50).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn list_cli_sessions(
    state: State<'_, AppState>,
) -> Result<Vec<crate::db::CliSessionRecord>, String> {
    state.db.cli_sessions_list(100).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn scan_cli_sessions(
    app: AppHandle,
) -> Result<Vec<crate::db::CliSessionRecord>, String> {
    let app_clone = app.clone();
    tokio::task::spawn_blocking(move || {
        let state = app_clone.state::<AppState>();
        crate::workspace_cli::scan_sessions(&app_clone, &state.db)
    })
    .await
    .map_err(|e| format!("扫描会话任务异常: {e}"))?
}

#[tauri::command]
pub async fn list_workspace_tool_sessions(
    app: AppHandle,
    workspace_id: i64,
    tool_id: i64,
) -> Result<crate::workspace_cli::ToolSessionList, String> {
    let (root, tool_name, tool_command, proxy_url) = {
        let state = app.state::<AppState>();
        let ws = state
            .db
            .workspace_get(workspace_id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "工作区不存在".to_string())?;
        let tool = state
            .db
            .cli_tool_get(tool_id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "工具不存在".to_string())?;
        let proxy = crate::workspace_cli::read_proxy_config(&state.db)?;
        let proxy_url = crate::workspace_cli::proxy_url(&proxy);
        (ws.root, tool.name, tool.command, proxy_url)
    };
    tokio::task::spawn_blocking(move || {
        crate::workspace_cli::run_tool_session_command(
            &root,
            &tool_name,
            &tool_command,
            proxy_url.as_deref(),
        )
    })
    .await
    .map_err(|e| format!("查询会话任务异常: {e}"))?
}

#[tauri::command]
pub fn open_workspace_tool_session(
    state: State<'_, AppState>,
    workspace_id: i64,
    tool_id: i64,
    session_id: String,
) -> Result<(), String> {
    let ws = state
        .db
        .workspace_get(workspace_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "工作区不存在".to_string())?;
    let tool = state
        .db
        .cli_tool_get(tool_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "工具不存在".to_string())?;
    let proxy = crate::workspace_cli::read_proxy_config(&state.db)?;
    let proxy_url = crate::workspace_cli::proxy_url(&proxy);
    let command = crate::workspace_cli::tool_open_session_command(
        &tool.name,
        &tool.command,
        &session_id,
    )?;
    crate::workspace_cli::spawn_terminal(&ws.root, &tool.name, &command, proxy_url.as_deref())
}

#[tauri::command]
pub fn open_workspace_tool_session_picker(
    state: State<'_, AppState>,
    workspace_id: i64,
    tool_id: i64,
) -> Result<(), String> {
    let ws = state
        .db
        .workspace_get(workspace_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "工作区不存在".to_string())?;
    let tool = state
        .db
        .cli_tool_get(tool_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "工具不存在".to_string())?;
    let proxy = crate::workspace_cli::read_proxy_config(&state.db)?;
    let proxy_url = crate::workspace_cli::proxy_url(&proxy);
    let command = crate::workspace_cli::tool_session_command(&tool.name, &tool.command);
    crate::workspace_cli::spawn_terminal(&ws.root, &tool.name, &command, proxy_url.as_deref())
}

#[tauri::command]
pub async fn list_code_agents(app: AppHandle) -> Result<Vec<crate::agents::AgentInfo>, String> {
    Ok(crate::agents::detect(&app).await)
}

#[tauri::command]
pub async fn set_code_agent(app: AppHandle, kind: String, enabled: bool, path: String) -> Result<Vec<crate::agents::AgentInfo>, String> {
    crate::agents::set_config(&app.state::<AppState>().db, &kind, enabled, &path).map_err(|e| e.to_string())?;
    Ok(crate::agents::detect(&app).await)
}

#[tauri::command]
pub fn list_agent_runs(state: State<'_, AppState>) -> Result<Vec<crate::db::AgentRunRow>, String> {
    state.db.agent_run_list(100).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_agent_run(app: AppHandle, id: String, after: Option<i64>) -> Result<serde_json::Value, String> {
    crate::agents::run_view(&app, &id, after.unwrap_or(0)).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn reply_agent_run(app: AppHandle, id: String, content: String) -> Result<serde_json::Value, String> {
    crate::agents::reply(&app, &id, &content, "user").await.map_err(|e| e.to_string())
}

#[tauri::command]
pub fn stop_agent_run(app: AppHandle, id: String) -> Result<serde_json::Value, String> {
    crate::agents::stop(&app, &id).map_err(|e| e.to_string())
}

/// 必须是 async：同步命令在主线程上建 WebView 窗口会卡住，窗口出来但页面空白（无边框窗口连关闭按钮都没有）。
#[tauri::command]
pub async fn show_agent_run_window(app: AppHandle, id: String) -> Result<(), String> {
    crate::windows::show_agent_run(&app, &id).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn finish_agent_run_worktree(app: AppHandle, id: String, action: String) -> Result<serde_json::Value, String> {
    crate::agents::finish_worktree(&app, &id, &action).await.map_err(|e| e.to_string())
}

// ---------- windows ----------

/// 在系统默认程序中打开链接或本地文件（聊天消息里的链接/图片点击）。
/// 只放行 http(s)/mailto 链接与真实存在的本地路径，防止 javascript: 等协议注入；
/// 走 rundll32 而非 cmd /c start，避免 URL 中的 & 被 cmd 当成命令分隔符。
#[tauri::command]
pub fn open_external(target: String) -> Result<(), String> {
    let t = target.trim();
    if t.is_empty() || t.len() > 2048 {
        return Err("无效的打开目标".to_string());
    }
    let lower = t.to_lowercase();
    let is_link = lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("mailto:")
        || lower.starts_with("chrome://")
        || lower.starts_with("edge://");
    if !is_link && !std::path::Path::new(t).exists() {
        return Err(format!("不是支持的链接，也不是存在的文件: {}", t));
    }
    use std::os::windows::process::CommandExt;
    std::process::Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", t])
        .creation_flags(crate::tasks::CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("打开失败: {}", e))?;
    Ok(())
}

#[tauri::command]
pub fn toggle_chat(app: AppHandle) {
    windows::toggle_chat(&app);
}

/// 打开新的独立聊天窗口（必须是 async，避免在主线程创建 WebView 阻塞渲染）。
#[tauri::command]
pub async fn open_chat_window(
    app: AppHandle,
    window: tauri::WebviewWindow,
    session_id: Option<i64>,
) -> Result<crate::chat_windows::ChatWindowInfo, String> {
    windows::open_new_chat_window(&app, Some(window.label()), session_id)
}

#[tauri::command]
pub fn list_chat_windows(state: State<AppState>) -> Vec<crate::chat_windows::ChatWindowInfo> {
    state.chat_windows.list_windows(&state.db)
}

#[tauri::command]
pub fn focus_chat_window(app: AppHandle, label: String) -> bool {
    windows::focus_chat_window(&app, &label)
}

/// 悬浮球形状变化后同步原生窗口的可点击区域
#[tauri::command]
pub fn set_floatball_region(app: AppHandle, x: f64, y: f64, w: f64, h: f64, shape: String) -> Result<(), String> {
    windows::set_floatball_region(&app, x, y, w, h, &shape)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FloatballState {
    pub x: i32,
    pub y: i32,
    pub mode: String,
    pub side: String,
    #[serde(default)]
    pub y_ratio: Option<f64>,
    #[serde(default)]
    pub monitor_name: Option<String>,
}

const FLOATBALL_STATE_KEY: &str = "floatball_state";

fn save_floatball_state_to_db(db: &crate::db::Db, payload: &FloatballState) -> Result<(), String> {
    if payload.mode != "ball" && payload.mode != "bar" {
        return Err(format!("无效悬浮球模式: {}", payload.mode));
    }
    if payload.side != "left" && payload.side != "right" {
        return Err(format!("无效贴边方向: {}", payload.side));
    }
    let json = serde_json::to_string(payload).map_err(|e| e.to_string())?;
    db.set_setting(FLOATBALL_STATE_KEY, &json)
        .map_err(|e| e.to_string())
}

fn load_floatball_state_from_db(db: &crate::db::Db) -> Option<FloatballState> {
    let raw = db.get_setting(FLOATBALL_STATE_KEY).ok().flatten()?;
    let parsed = serde_json::from_str::<FloatballState>(&raw).ok()?;
    if (parsed.mode == "ball" || parsed.mode == "bar")
        && (parsed.side == "left" || parsed.side == "right")
    {
        Some(parsed)
    } else {
        None
    }
}

/// 读取持久化在 SQLite 中的悬浮球位置与胶囊贴边状态（同步落盘，重启/关机不丢失）。
/// 若前端在 setup 完成 app.manage(AppState) 前抢先调用，返回 APP_STARTING 供前端重试，
/// 避免把启动竞态误判为“无记录”而回退旧 localStorage 并覆盖数据库。
#[tauri::command]
pub fn get_floatball_state(app: AppHandle) -> Result<Option<FloatballState>, String> {
    let Some(state) = app.try_state::<AppState>() else {
        return Err("APP_STARTING".to_string());
    };
    Ok(load_floatball_state_from_db(&state.db))
}

/// 立即保存悬浮球位置与胶囊贴边状态到 SQLite
#[tauri::command]
pub fn save_floatball_state(app: AppHandle, payload: FloatballState) -> Result<(), String> {
    let Some(state) = app.try_state::<AppState>() else {
        return Err("APP_STARTING".to_string());
    };
    save_floatball_state_to_db(&state.db, &payload)
}

/// 检测鼠标左键是否仍处于按下状态，防止拖动中途停顿时误触发贴边回弹
#[tauri::command]
pub fn is_floatball_pointer_down() -> bool {
    windows::is_pointer_down()
}

/// 幂等展示聊天窗（区别于 toggle_chat 的开/关切换），提醒弹窗发消息后调用
#[tauri::command]
pub fn show_chat_window(app: AppHandle) {
    windows::show_chat(&app);
}

#[tauri::command]
pub fn open_main_window(app: AppHandle) {
    windows::open_main(&app);
}

#[tauri::command]
pub fn hide_chat(app: AppHandle, window: tauri::WebviewWindow) {
    windows::hide_chat_window(&app, window.label());
}

#[tauri::command]
pub fn get_browser_extension_info(app: AppHandle) -> crate::browser::ExtensionInfo {
    crate::browser::extension_info(&app)
}

#[tauri::command]
pub fn open_browser_extension_dir(app: AppHandle) -> Result<(), String> {
    let info = crate::browser::extension_info(&app);
    if !info.ready {
        return Err(format!(
            "扩展目录还不完整：{}。请重新安装拾光，或确认安装目录下有 browser-extension 文件夹",
            info.path
        ));
    }
    let path = info.path.replace('/', "\\");
    std::process::Command::new("explorer")
        .arg(&path)
        .spawn()
        .map_err(|e| format!("打开文件夹失败: {e}"))?;
    Ok(())
}

// ---------- todos ----------

#[tauri::command]
pub fn list_todos(state: State<AppState>, filter: Option<String>) -> Result<Vec<Todo>, String> {
    state
        .db
        .list_todos(filter.as_deref().unwrap_or("pending"))
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn add_todo(
    app: AppHandle,
    state: State<AppState>,
    title: String,
    note: Option<String>,
    due_at: Option<String>,
    repeat_rule: Option<String>,
    priority: Option<i64>,
    remind_mode: Option<String>,
) -> Result<Todo, String> {
    let due = due_at.and_then(|d| normalize_due(&d));
    let todo = state
        .db
        .insert_todo(
            title.trim(),
            note.as_deref().unwrap_or(""),
            due.as_deref(),
            repeat_rule.as_deref().unwrap_or("none"),
            priority.unwrap_or(1),
            &normalize_remind_mode(remind_mode.as_deref()),
        )
        .map_err(|e| e.to_string())?;
    let _ = app.emit("todos-changed", ());
    Ok(todo)
}

#[tauri::command]
pub fn update_todo(
    app: AppHandle,
    state: State<AppState>,
    id: i64,
    title: String,
    note: Option<String>,
    due_at: Option<String>,
    repeat_rule: Option<String>,
    priority: Option<i64>,
    remind_mode: Option<String>,
) -> Result<(), String> {
    let due = due_at.and_then(|d| normalize_due(&d));
    state
        .db
        .update_todo(
            id,
            title.trim(),
            note.as_deref().unwrap_or(""),
            due.as_deref(),
            repeat_rule.as_deref().unwrap_or("none"),
            priority.unwrap_or(1),
            &normalize_remind_mode(remind_mode.as_deref()),
        )
        .map_err(|e| e.to_string())?;
    let _ = app.emit("todos-changed", ());
    Ok(())
}

/// 提醒方式白名单：notify（仅系统通知）/ popup（弹窗）/ popup_input（弹窗+输入框）
pub fn normalize_remind_mode(v: Option<&str>) -> String {
    match v.unwrap_or("notify") {
        "popup" | "popup_input" => v.unwrap().to_string(),
        _ => "notify".to_string(),
    }
}

/// 提醒弹窗的「稍后再提醒」：把到期时间延后若干分钟
#[tauri::command]
pub fn snooze_todo_cmd(
    app: AppHandle,
    state: State<AppState>,
    id: i64,
    minutes: Option<i64>,
) -> Result<String, String> {
    let mins = minutes.unwrap_or(10).clamp(1, 24 * 60);
    let new_due = (chrono::Local::now() + chrono::Duration::minutes(mins))
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();
    state.db.snooze(id, &new_due).map_err(|e| e.to_string())?;
    let _ = app.emit("todos-changed", ());
    Ok(new_due)
}

#[tauri::command]
pub fn delete_todo(app: AppHandle, state: State<AppState>, id: i64) -> Result<(), String> {
    state.db.delete_todo(id).map_err(|e| e.to_string())?;
    let _ = app.emit("todos-changed", ());
    Ok(())
}

#[tauri::command]
pub fn set_todo_done(
    app: AppHandle,
    state: State<AppState>,
    id: i64,
    done: bool,
) -> Result<(), String> {
    state
        .db
        .set_todo_done(id, done)
        .map_err(|e| e.to_string())?;
    let _ = app.emit("todos-changed", ());
    Ok(())
}

// ---------- plans ----------

#[tauri::command]
pub fn get_pending_plan(state: State<AppState>) -> Result<Option<Plan>, String> {
    state.db.pending_plan().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_pending_ask(
    window: tauri::WebviewWindow,
    state: State<AppState>,
    session_id: Option<i64>,
) -> Option<crate::ask_user::AskUserPrompt> {
    let sid = resolve_chat_session(&state, Some(window.label()), session_id).ok()?;
    state.ask_user.prompt(sid)
}

#[tauri::command]
pub fn answer_ask_user(
    window: tauri::WebviewWindow,
    state: State<AppState>,
    answers: Vec<crate::ask_user::AskAnswer>,
    session_id: Option<i64>,
) -> Result<(), String> {
    let sid = resolve_chat_session(&state, Some(window.label()), session_id)?;
    state.ask_user.answer(sid, answers).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn dismiss_ask_user(
    window: tauri::WebviewWindow,
    state: State<AppState>,
    session_id: Option<i64>,
) {
    if let Ok(sid) = resolve_chat_session(&state, Some(window.label()), session_id) {
        state.ask_user.dismiss(sid);
    }
}

#[tauri::command]
pub fn get_session_todos(
    state: State<AppState>,
    session_id: Option<i64>,
) -> Result<Vec<crate::session_todo::SessionTodo>, String> {
    let id = match session_id {
        Some(id) => id,
        None => state.db.current_session_id().map_err(|e| e.to_string())?,
    };
    Ok(state.session_todos.list(id))
}

#[tauri::command]
pub fn execute_plan_cmd(
    app: AppHandle,
    state: State<AppState>,
    plan_id: i64,
) -> Result<serde_json::Value, String> {
    let res = executor::execute_plan(&state.db, plan_id).map_err(|e| e.to_string())?;
    let _ = app.emit("plan-executed", &res);
    let _ = app.emit("history-changed", ());
    serde_json::to_value(&res).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn cancel_plan(app: AppHandle, state: State<AppState>, plan_id: i64) -> Result<(), String> {
    state
        .db
        .set_plan_status(plan_id, "cancelled", None)
        .map_err(|e| e.to_string())?;
    let _ = app.emit("plan-cancelled", serde_json::json!({ "plan_id": plan_id }));
    Ok(())
}

// ---------- history ----------

#[tauri::command]
pub fn list_batches(state: State<AppState>) -> Result<Vec<BatchSummary>, String> {
    state.db.list_batches().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn undo_batch_cmd(
    app: AppHandle,
    state: State<AppState>,
    batch_id: String,
) -> Result<u64, String> {
    let count = executor::undo_batch(&state.db, &batch_id).map_err(|e| e.to_string())?;
    let _ = app.emit("history-changed", ());
    Ok(count)
}

// ---------- rules ----------

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuleInput {
    pub id: Option<i64>,
    pub name: String,
    pub match_type: String,
    pub pattern: String,
    pub target_folder: String,
}

pub fn resolve_target_folder(db: &Db, raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("目标文件夹不能为空".to_string());
    }
    let p = std::path::Path::new(raw);
    if p.is_absolute() {
        return Ok(raw.replace('/', "\\"));
    }
    let settings = load_settings(db);
    let root = std::path::Path::new(&settings.organize_root);
    let safe: String = raw
        .chars()
        .map(|c| if "<>:\"/\\|?*".contains(c) { '_' } else { c })
        .collect();
    Ok(root.join(safe).to_string_lossy().to_string())
}

#[tauri::command]
pub fn list_rules(state: State<AppState>) -> Result<Vec<Rule>, String> {
    state.db.list_rules().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn upsert_rule(app: AppHandle, state: State<AppState>, rule: RuleInput) -> Result<i64, String> {
    if !["ext", "keyword", "regex"].contains(&rule.match_type.as_str()) {
        return Err("match_type 必须是 ext / keyword / regex".to_string());
    }
    if rule.match_type == "regex" {
        regex::Regex::new(&rule.pattern).map_err(|e| format!("正则无效: {}", e))?;
    }
    let target = resolve_target_folder(&state.db, &rule.target_folder)?;
    let id = state
        .db
        .upsert_rule(
            rule.id,
            rule.name.trim(),
            &rule.match_type,
            rule.pattern.trim(),
            &target,
        )
        .map_err(|e| e.to_string())?;
    let _ = app.emit("rules-changed", ());
    Ok(id)
}

#[tauri::command]
pub fn toggle_rule(
    app: AppHandle,
    state: State<AppState>,
    id: i64,
    enabled: bool,
) -> Result<(), String> {
    state
        .db
        .toggle_rule(id, enabled)
        .map_err(|e| e.to_string())?;
    let _ = app.emit("rules-changed", ());
    Ok(())
}

#[tauri::command]
pub fn delete_rule(app: AppHandle, state: State<AppState>, id: i64) -> Result<(), String> {
    state.db.delete_rule(id).map_err(|e| e.to_string())?;
    let _ = app.emit("rules-changed", ());
    Ok(())
}

// ---------- settings ----------

#[tauri::command]
pub fn get_settings(app: AppHandle, state: State<AppState>) -> Result<Settings, String> {
    let mut s = load_settings(&state.db);
    s.temp_path = crate::tempfs::temp_path_display(&app);
    Ok(s)
}

#[tauri::command]
pub fn get_temp_info(app: AppHandle) -> Result<crate::tempfs::TempInfo, String> {
    crate::tempfs::info(&app).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn clear_temp_dir(app: AppHandle) -> Result<crate::tempfs::TempInfo, String> {
    crate::tempfs::clear(&app).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn save_settings(
    app: AppHandle,
    state: State<AppState>,
    settings: Settings,
) -> Result<(), String> {
    use tauri_plugin_autostart::ManagerExt;
    let db = &state.db;
    let mut settings = settings;
    if settings.llm_profiles.is_empty() {
        settings.llm_profiles.push(LlmProfile {
            id: "legacy".into(),
            name: infer_provider_name(&settings.base_url),
            base_url: settings.base_url.clone(),
            api_key: settings.api_key.clone(),
            catalog_model: String::new(),
            model: settings.model.clone(),
            thinking_enabled: settings.thinking_enabled,
            reasoning_effort: settings.reasoning_effort.clone(),
            supports_vision: None,
            models: Vec::new(), valid_until: String::new(),
        });
        settings.active_llm_profile_id = "legacy".into();
    }
    if !settings
        .llm_profiles
        .iter()
        .any(|p| p.id == settings.active_llm_profile_id)
    {
        settings.active_llm_profile_id = settings.llm_profiles[0].id.clone();
    }
    apply_active_llm_profile(&mut settings);
    validate_profiles(&settings).map_err(|e| e.to_string())?;
    db.set_setting("subagent_roles", &serde_json::to_string(&settings.subagent_roles).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    persist_llm_profiles(db, &settings);
    for (k, v) in [
        ("base_url", settings.base_url.trim()),
        ("api_key", settings.api_key.trim()),
        ("model", settings.model.trim()),
        ("organize_root", settings.organize_root.trim()),
    ] {
        db.set_setting(k, v).map_err(|e| e.to_string())?;
    }
    db.set_setting(
        "auto_organize",
        if settings.auto_organize {
            "true"
        } else {
            "false"
        },
    )
    .map_err(|e| e.to_string())?;
    db.set_setting(
        "autostart",
        if settings.autostart { "true" } else { "false" },
    )
    .map_err(|e| e.to_string())?;
    db.set_setting(
        "thinking_enabled",
        if settings.thinking_enabled {
            "true"
        } else {
            "false"
        },
    )
    .map_err(|e| e.to_string())?;
    db.set_setting("reasoning_effort", settings.reasoning_effort.trim())
        .map_err(|e| e.to_string())?;
    db.set_setting(
        "read_image_enabled",
        if settings.read_image_enabled { "true" } else { "false" },
    )
    .map_err(|e| e.to_string())?;
    db.set_setting(
        "subagent_thinking_enabled",
        if settings.subagent_thinking_enabled {
            "true"
        } else {
            "false"
        },
    )
    .map_err(|e| e.to_string())?;
    db.set_setting(
        "subagent_reasoning_effort",
        settings.subagent_reasoning_effort.trim(),
    )
    .map_err(|e| e.to_string())?;
    db.set_setting("subagent_model", settings.subagent_model.trim())
        .map_err(|e| e.to_string())?;
    for (k, v) in [
        ("compact_model", settings.compact_model.trim().to_string()),
        (
            "context_window",
            settings
                .context_window
                .clamp(16_000, 20_000_000)
                .to_string(),
        ),
        (
            "system_one_base_url",
            settings.system_one_base_url.trim().to_string(),
        ),
        (
            "system_one_api_key",
            settings.system_one_api_key.trim().to_string(),
        ),
        (
            "system_one_model",
            settings.system_one_model.trim().to_string(),
        ),
        (
            "system_one_min_confidence",
            settings
                .system_one_min_confidence
                .clamp(0.0, 1.0)
                .to_string(),
        ),
    ] {
        db.set_setting(k, &v).map_err(|e| e.to_string())?;
    }
    for (k, enabled) in [
        ("system_one_enabled", settings.system_one_enabled),
        (
            "system_one_browser_assist",
            settings.system_one_browser_assist,
        ),
        (
            "system_one_context_assist",
            settings.system_one_context_assist,
        ),
    ] {
        db.set_setting(k, if enabled { "true" } else { "false" })
            .map_err(|e| e.to_string())?;
    }
    db.set_setting(
        "command_tools_enabled",
        if settings.command_tools_enabled {
            "true"
        } else {
            "false"
        },
    )
    .map_err(|e| e.to_string())?;
    db.set_setting(
        "permission_level",
        match settings.permission_level.as_str() {
            "confirmation" | "balanced" | "autopilot" => settings.permission_level.as_str(),
            _ => "balanced",
        },
    )
    .map_err(|e| e.to_string())?;
    for (k, v) in [
        ("profile_name", settings.profile_name.trim()),
        ("profile_alias", settings.profile_alias.trim()),
        ("profile_gender", settings.profile_gender.trim()),
        ("profile_birth", settings.profile_birth.trim()),
        ("profile_phone", settings.profile_phone.trim()),
        ("profile_email", settings.profile_email.trim()),
        ("profile_city", settings.profile_city.trim()),
        (
            "deepseek_safety_check",
            if settings.deepseek_safety_check { "true" } else { "false" },
        ),
        (
            "deepseek_search_for_agent",
            if settings.deepseek_search_for_agent { "true" } else { "false" },
        ),
        (
            "deepseek_tts_voice",
            if settings.deepseek_tts_voice == "tide" { "tide" } else { "stella" },
        ),
        (
            "deepseek_tts_filter_markdown",
            if settings.deepseek_tts_filter_markdown { "true" } else { "false" },
        ),
    ] {
        db.set_setting(k, v).map_err(|e| e.to_string())?;
    }
    db.set_setting(
        "auto_organize_paused",
        if settings.auto_organize {
            "false"
        } else {
            "true"
        },
    )
    .map_err(|e| e.to_string())?;
    state
        .auto_paused
        .store(!settings.auto_organize, Ordering::Relaxed);
    let _ = if settings.autostart {
        app.autolaunch().enable()
    } else {
        app.autolaunch().disable()
    };
    let _ = app.emit("settings-changed", ());
    crate::cloud::sync::notify_local_change(&app);
    Ok(())
}

fn mask_secret_status(s: &str) -> serde_json::Value {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        serde_json::json!({ "configured": false })
    } else {
        let tail: String = trimmed
            .chars()
            .rev()
            .take(4)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        serde_json::json!({ "configured": true, "tail": tail })
    }
}

/// 供拾光 AI 直接读取自身内部设置（密钥自动脱敏）。
pub fn get_app_settings_for_ai(app: &AppHandle) -> serde_json::Value {
    let state = app.state::<AppState>();
    let s = load_settings(&state.db);
    let cloud = state.cloud.snapshot(&state.db);
    let plugins: Vec<serde_json::Value> = crate::plugins::snapshot()
        .plugins
        .iter()
        .map(|p| {
            serde_json::json!({
                "id": p.manifest.id,
                "name": p.manifest.name,
                "enabled": p.enabled,
                "builtin": p.builtin,
            })
        })
        .collect();
    let profiles: Vec<serde_json::Value> = s
        .llm_profiles
        .iter()
        .map(|p| {
            serde_json::json!({
                "id": p.id,
                "name": p.name,
                "base_url": p.base_url,
                "model": p.model,
                "thinking_enabled": p.thinking_enabled,
                "reasoning_effort": p.reasoning_effort,
                "api_key": mask_secret_status(&p.api_key),
                "valid_until": p.valid_until,
            })
        })
        .collect();
    serde_json::json!({
        "cloud_mode": {
            "app_mode": cloud.config.app_mode,
            "connected": cloud.connected,
            "server_url": cloud.config.server_url,
            "device_id": cloud.config.device_id,
            "device_name": cloud.config.device_name,
            "last_pulled_rev": cloud.config.last_pulled_rev,
            "pending_outbox": cloud.pending_outbox,
        },
        "active_llm_profile_id": s.active_llm_profile_id,
        "llm_profiles": profiles,
        "thinking_enabled": s.thinking_enabled,
        "reasoning_effort": s.reasoning_effort,
        "permission_level": s.permission_level,
        "command_tools_enabled": s.command_tools_enabled,
        "auto_organize": s.auto_organize,
        "autostart": s.autostart,
        "organize_root": s.organize_root,
        "read_image_enabled": s.read_image_enabled,
        "subagent_thinking_enabled": s.subagent_thinking_enabled,
        "subagent_reasoning_effort": s.subagent_reasoning_effort,
        "subagent_model": s.subagent_model,
        "compact_model": s.compact_model,
        "system_one_enabled": s.system_one_enabled,
        "system_one_base_url": s.system_one_base_url,
        "system_one_model": s.system_one_model,
        "system_one_api_key": mask_secret_status(&s.system_one_api_key),
        "system_one_browser_assist": s.system_one_browser_assist,
        "system_one_context_assist": s.system_one_context_assist,
        "deepseek_safety_check": s.deepseek_safety_check,
        "deepseek_search_for_agent": s.deepseek_search_for_agent,
        "deepseek_tts_voice": s.deepseek_tts_voice,
        "deepseek_tts_filter_markdown": s.deepseek_tts_filter_markdown,
        "profile": {
            "name": s.profile_name,
            "alias": s.profile_alias,
            "gender": s.profile_gender,
            "birth": s.profile_birth,
            "phone": s.profile_phone,
            "email": s.profile_email,
            "city": s.profile_city,
        },
        "plugins": plugins,
    })
}

/// 供拾光 AI 按字段局部修改拾光内部设置，修改后立即落盘、刷新 UI 并在服务端模式下自动同步。
pub fn patch_app_settings_for_ai(
    app: &AppHandle,
    args: &serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    let state = app.state::<AppState>();
    let mut s = load_settings(&state.db);
    let mut changed: Vec<String> = Vec::new();

    if let Some(p) = args.get("upsert_llm_profile").and_then(|v| v.as_object()) {
        let id = p
            .get("id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("profile_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]));
        let activate = p.get("activate").and_then(|v| v.as_bool()).unwrap_or(false);
        if let Some(existing) = s.llm_profiles.iter_mut().find(|item| item.id == id) {
            if let Some(v) = p.get("name").and_then(|v| v.as_str()) { existing.name = v.trim().into(); }
            if let Some(v) = p.get("base_url").and_then(|v| v.as_str()) { existing.base_url = v.trim().into(); }
            if let Some(v) = p.get("api_key").and_then(|v| v.as_str()) { existing.api_key = v.trim().into(); }
            if let Some(v) = p.get("model").and_then(|v| v.as_str()) { existing.model = v.trim().into(); }
            if let Some(v) = p.get("thinking_enabled").and_then(|v| v.as_bool()) { existing.thinking_enabled = v; }
            if let Some(v) = p.get("reasoning_effort").and_then(|v| v.as_str()) { existing.reasoning_effort = v.trim().into(); }
        } else {
            let base_url = p.get("base_url").and_then(|v| v.as_str()).unwrap_or("https://api.deepseek.com/v1").trim().to_string();
            let model = p.get("model").and_then(|v| v.as_str()).unwrap_or("deepseek-chat").trim().to_string();
            let name = p
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| infer_provider_name(&base_url));
            s.llm_profiles.push(LlmProfile {
                id: id.clone(),
                name,
                base_url,
                api_key: p.get("api_key").and_then(|v| v.as_str()).unwrap_or("").trim().to_string(),
                catalog_model: "__custom__".into(),
                model,
                thinking_enabled: p.get("thinking_enabled").and_then(|v| v.as_bool()).unwrap_or(false),
                reasoning_effort: p.get("reasoning_effort").and_then(|v| v.as_str()).unwrap_or("high").trim().to_string(),
                supports_vision: None,
                models: Vec::new(),
                valid_until: String::new(),
            });
        }
        if activate {
            s.active_llm_profile_id = id.clone();
        }
        changed.push(format!("llm_profile:{id}"));
    }

    if let Some(v) = args.get("active_llm_profile_id").and_then(|v| v.as_str()) {
        if !s.llm_profiles.iter().any(|p| p.id == v) {
            anyhow::bail!("模型档案 `{v}` 不存在");
        }
        s.active_llm_profile_id = v.to_string();
        changed.push("active_llm_profile_id".into());
    }
    if let Some(v) = args.get("thinking_enabled").and_then(|v| v.as_bool()) {
        s.thinking_enabled = v;
        if let Some(p) = s.llm_profiles.iter_mut().find(|p| p.id == s.active_llm_profile_id) {
            p.thinking_enabled = v;
        }
        changed.push("thinking_enabled".into());
    }
    if let Some(v) = args.get("reasoning_effort").and_then(|v| v.as_str()) {
        s.reasoning_effort = v.to_string();
        if let Some(p) = s.llm_profiles.iter_mut().find(|p| p.id == s.active_llm_profile_id) {
            p.reasoning_effort = v.to_string();
        }
        changed.push("reasoning_effort".into());
    }
    if let Some(v) = args.get("permission_level").and_then(|v| v.as_str()) { s.permission_level = v.into(); changed.push("permission_level".into()); }
    if let Some(v) = args.get("command_tools_enabled").and_then(|v| v.as_bool()) { s.command_tools_enabled = v; changed.push("command_tools_enabled".into()); }
    if let Some(v) = args.get("auto_organize").and_then(|v| v.as_bool()) { s.auto_organize = v; changed.push("auto_organize".into()); }
    if let Some(v) = args.get("autostart").and_then(|v| v.as_bool()) { s.autostart = v; changed.push("autostart".into()); }
    if let Some(v) = args.get("organize_root").and_then(|v| v.as_str()) { s.organize_root = v.into(); changed.push("organize_root".into()); }
    if let Some(v) = args.get("read_image_enabled").and_then(|v| v.as_bool()) { s.read_image_enabled = v; changed.push("read_image_enabled".into()); }
    if let Some(v) = args.get("subagent_thinking_enabled").and_then(|v| v.as_bool()) { s.subagent_thinking_enabled = v; changed.push("subagent_thinking_enabled".into()); }
    if let Some(v) = args.get("subagent_reasoning_effort").and_then(|v| v.as_str()) { s.subagent_reasoning_effort = v.into(); changed.push("subagent_reasoning_effort".into()); }
    if let Some(v) = args.get("subagent_model").and_then(|v| v.as_str()) { s.subagent_model = v.into(); changed.push("subagent_model".into()); }
    if let Some(v) = args.get("compact_model").and_then(|v| v.as_str()) { s.compact_model = v.into(); changed.push("compact_model".into()); }
    if let Some(v) = args.get("system_one_enabled").and_then(|v| v.as_bool()) { s.system_one_enabled = v; changed.push("system_one_enabled".into()); }
    if let Some(v) = args.get("system_one_base_url").and_then(|v| v.as_str()) { s.system_one_base_url = v.into(); changed.push("system_one_base_url".into()); }
    if let Some(v) = args.get("system_one_api_key").and_then(|v| v.as_str()) { s.system_one_api_key = v.into(); changed.push("system_one_api_key".into()); }
    if let Some(v) = args.get("system_one_model").and_then(|v| v.as_str()) { s.system_one_model = v.into(); changed.push("system_one_model".into()); }
    if let Some(v) = args.get("system_one_browser_assist").and_then(|v| v.as_bool()) { s.system_one_browser_assist = v; changed.push("system_one_browser_assist".into()); }
    if let Some(v) = args.get("system_one_context_assist").and_then(|v| v.as_bool()) { s.system_one_context_assist = v; changed.push("system_one_context_assist".into()); }
    if let Some(v) = args.get("deepseek_safety_check").and_then(|v| v.as_bool()) { s.deepseek_safety_check = v; changed.push("deepseek_safety_check".into()); }
    if let Some(v) = args.get("deepseek_search_for_agent").and_then(|v| v.as_bool()) { s.deepseek_search_for_agent = v; changed.push("deepseek_search_for_agent".into()); }
    if let Some(v) = args.get("deepseek_tts_voice").and_then(|v| v.as_str()) { s.deepseek_tts_voice = v.into(); changed.push("deepseek_tts_voice".into()); }
    if let Some(v) = args.get("deepseek_tts_filter_markdown").and_then(|v| v.as_bool()) { s.deepseek_tts_filter_markdown = v; changed.push("deepseek_tts_filter_markdown".into()); }
    if let Some(v) = args.get("profile_name").and_then(|v| v.as_str()) { s.profile_name = v.into(); changed.push("profile_name".into()); }
    if let Some(v) = args.get("profile_alias").and_then(|v| v.as_str()) { s.profile_alias = v.into(); changed.push("profile_alias".into()); }
    if let Some(v) = args.get("profile_gender").and_then(|v| v.as_str()) { s.profile_gender = v.into(); changed.push("profile_gender".into()); }
    if let Some(v) = args.get("profile_birth").and_then(|v| v.as_str()) { s.profile_birth = v.into(); changed.push("profile_birth".into()); }
    if let Some(v) = args.get("profile_phone").and_then(|v| v.as_str()) { s.profile_phone = v.into(); changed.push("profile_phone".into()); }
    if let Some(v) = args.get("profile_email").and_then(|v| v.as_str()) { s.profile_email = v.into(); changed.push("profile_email".into()); }
    if let Some(v) = args.get("profile_city").and_then(|v| v.as_str()) { s.profile_city = v.into(); changed.push("profile_city".into()); }

    save_settings(app.clone(), state.clone(), s).map_err(|e| anyhow::anyhow!(e))?;

    if let Some(map) = args.get("plugin_enabled").and_then(|v| v.as_object()) {
        for (pid, val) in map {
            if let Some(en) = val.as_bool() {
                crate::plugins::authoring::set_enabled(app, pid, en)?;
                changed.push(format!("plugin:{pid}={en}"));
            }
        }
        crate::cloud::sync::notify_local_change(app);
    }

    Ok(serde_json::json!({
        "ok": true,
        "changed": changed,
        "settings": get_app_settings_for_ai(app),
    }))
}

// ---------- desktop ----------

#[tauri::command]
pub fn scan_desktop_preview(state: State<AppState>) -> Result<Vec<scanner::FileItem>, String> {
    scanner::scan_desktop(500, organize_root_skip(&state.db)).map_err(|e| e.to_string())
}

// ---- 个人信息自由条目 ----

#[tauri::command]
pub fn list_profile_entries(state: State<AppState>) -> Vec<crate::db::ProfileEntry> {
    state.db.pf_list().unwrap_or_default()
}

#[tauri::command]
pub fn save_profile_entry(
    app: AppHandle,
    state: State<AppState>,
    id: Option<i64>,
    label: String,
    content: String,
) -> Result<i64, String> {
    let label = label.trim();
    if label.is_empty() {
        return Err("标签不能为空".to_string());
    }
    let result_id = match id {
        Some(i) => {
            state
                .db
                .pf_update_by_id(i, label, content.trim())
                .map_err(|e| e.to_string())?;
            i
        }
        None => state
            .db
            .pf_upsert(label, content.trim())
            .map_err(|e| e.to_string())?,
    };
    let _ = app.emit("profile-changed", ());
    Ok(result_id)
}

#[tauri::command]
pub fn delete_profile_entry(app: AppHandle, state: State<AppState>, id: i64) -> Result<(), String> {
    state.db.pf_delete(id).map_err(|e| e.to_string())?;
    let _ = app.emit("profile-changed", ());
    Ok(())
}

// ---------- 后台任务（主窗口「后台任务」页使用）----------

#[tauri::command]
pub fn list_bg_tasks(state: State<AppState>) -> Vec<crate::tasks::TaskInfo> {
    state.tasks.list()
}

#[tauri::command]
pub fn stop_bg_task(app: AppHandle, state: State<AppState>, id: String) -> Result<(), String> {
    state.tasks.stop(&app, &id).map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub fn read_bg_task_tail(
    state: State<AppState>,
    id: String,
    max_chars: Option<usize>,
) -> Result<String, String> {
    state
        .tasks
        .tail(&id, max_chars.unwrap_or(3000))
        .map_err(|e| e.to_string())
}

// ---------- automation workflows ----------

#[derive(Debug, Clone, Deserialize)]
pub struct AutomationWorkflowInput {
    pub id: Option<i64>,
    pub name: String,
    pub description: String,
    pub prompt: String,
    pub schedule_rule: String,
    pub next_run_at: Option<String>,
    pub enabled: bool,
}

fn validate_workflow(input: &AutomationWorkflowInput) -> Result<(), String> {
    if input.name.trim().is_empty() || input.name.trim().chars().count() > 60 {
        return Err("工作流名称需为 1–60 个字符".into());
    }
    if input.prompt.trim().is_empty() || input.prompt.trim().chars().count() > 4000 {
        return Err("执行内容需为 1–4000 个字符".into());
    }
    if !["manual", "once", "daily", "weekly"].contains(&input.schedule_rule.as_str()) {
        return Err("不支持的执行计划".into());
    }
    if input.schedule_rule != "manual" && input.next_run_at.as_deref().unwrap_or("").is_empty() {
        return Err("定时工作流需要下一次执行时间".into());
    }
    Ok(())
}

#[tauri::command]
pub fn list_automation_workflows(
    state: State<AppState>,
) -> Result<Vec<crate::db::AutomationWorkflow>, String> {
    state
        .db
        .automation_workflow_list()
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn save_automation_workflow(
    app: AppHandle,
    state: State<AppState>,
    input: AutomationWorkflowInput,
) -> Result<crate::db::AutomationWorkflow, String> {
    validate_workflow(&input)?;
    let saved = state
        .db
        .automation_workflow_save(&crate::db::AutomationWorkflow {
            id: input.id.unwrap_or(0),
            name: input.name,
            description: input.description,
            prompt: input.prompt,
            schedule_rule: input.schedule_rule,
            next_run_at: input.next_run_at,
            enabled: input.enabled,
            run_count: 0,
            last_run_at: None,
            created_at: String::new(),
            updated_at: String::new(),
        })
        .map_err(|e| e.to_string())?;
    let _ = app.emit("automation-workflows-changed", ());
    Ok(saved)
}

#[tauri::command]
pub fn delete_automation_workflow(
    app: AppHandle,
    state: State<AppState>,
    id: i64,
) -> Result<(), String> {
    state
        .db
        .automation_workflow_delete(id)
        .map_err(|e| e.to_string())?;
    let _ = app.emit("automation-workflows-changed", ());
    Ok(())
}

fn next_workflow_run(rule: &str, current: Option<&str>) -> Option<String> {
    let current = current
        .and_then(|value| chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S").ok())?;
    let days = match rule {
        "daily" => 1,
        "weekly" => 7,
        _ => return None,
    };
    Some(
        (current + chrono::Duration::days(days))
            .format("%Y-%m-%d %H:%M:%S")
            .to_string(),
    )
}

pub async fn run_automation_workflow(
    app: AppHandle,
    id: i64,
    scheduled: bool,
) -> Result<i64, String> {
    let state = app.state::<AppState>();
    let target_sid = state.db.current_session_id().map_err(|e| e.to_string())?;
    run_automation_workflow_in_session(app, id, scheduled, target_sid).await
}

async fn run_automation_workflow_in_session(
    app: AppHandle,
    id: i64,
    scheduled: bool,
    target_sid: i64,
) -> Result<i64, String> {
    let state = app.state::<AppState>();
    let workflow = state
        .db
        .automation_workflow_get(id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "工作流不存在".to_string())?;
    if scheduled && !workflow.enabled {
        return Err("工作流已停用".into());
    }
    // 定时工作流不应在目标会话忙碌时被标记为已运行；保留到下一轮调度重试。
    if state.chat_queue.is_session_running(target_sid) {
        return Err("当前聊天窗口正在处理另一项任务，将在下一次调度时重试".into());
    }
    let next = next_workflow_run(&workflow.schedule_rule, workflow.next_run_at.as_deref());
    state
        .db
        .mark_automation_workflow_run(id, next.as_deref())
        .map_err(|e| e.to_string())?;
    let _ = app.emit("automation-workflows-changed", ());
    let origin = if scheduled {
        "定时触发"
    } else {
        "手动执行"
    };
    let result = send_chat_message_to_session(app.clone(), format!("【运行工作流：{}｜{}】\n这是一次自主执行任务，不是预设脚本，也不是 Skill。请像处理聊天请求一样，依据目标自行规划并使用当前可用的全部工具完成工作；不要等待用户逐步发送下一条指令。按当前权限策略直接执行允许的操作，仅在危险、不可逆、提权或范围不明时确认。\n\n工作流目标与约束：\n{}", workflow.name, origin, workflow.prompt), None, target_sid).await;
    if result.is_ok() {
        windows::show_chat_for_session(&app, target_sid);
    }
    result
}

#[tauri::command]
pub async fn run_automation_workflow_cmd(
    app: AppHandle,
    window: tauri::WebviewWindow,
    id: i64,
    session_id: Option<i64>,
) -> Result<i64, String> {
    let target_sid = {
        let state = app.state::<AppState>();
        resolve_chat_session(&state, Some(window.label()), session_id)?
    };
    run_automation_workflow_in_session(app, id, false, target_sid).await
}

#[tauri::command]
pub fn list_browser_recipes_cmd(
    state: State<AppState>,
) -> Result<Vec<crate::db::BrowserRecipe>, String> {
    state.db.browser_recipe_list().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn delete_browser_recipe_cmd(
    app: AppHandle,
    state: State<AppState>,
    id: i64,
) -> Result<(), String> {
    state
        .db
        .browser_recipe_delete(id)
        .map_err(|e| e.to_string())?;
    let _ = app.emit("browser-recipes-changed", ());
    Ok(())
}

// ---------- Skills ----------

#[tauri::command]
pub fn list_skills_cmd(state: State<AppState>) -> Vec<crate::skills::SkillInfo> {
    state.skills.list()
}

#[tauri::command]
pub fn create_skill_cmd(
    app: AppHandle,
    state: State<AppState>,
    name: String,
    description: String,
    body: String,
) -> Result<crate::skills::SkillInfo, String> {
    let info = state
        .skills
        .create(&name, &description, &body)
        .map_err(|e| e.to_string())?;
    let _ = app.emit("skills-changed", ());
    Ok(info)
}

#[tauri::command]
pub fn delete_skill_cmd(
    app: AppHandle,
    state: State<AppState>,
    name: String,
) -> Result<(), String> {
    state.skills.delete(&name).map_err(|e| e.to_string())?;
    let _ = app.emit("skills-changed", ());
    Ok(())
}

#[tauri::command]
pub fn set_skill_enabled(
    app: AppHandle,
    state: State<AppState>,
    name: String,
    enabled: bool,
) -> Result<crate::skills::SkillInfo, String> {
    let info = state
        .skills
        .set_enabled(&name, enabled)
        .map_err(|e| e.to_string())?;
    let _ = app.emit("skills-changed", ());
    Ok(info)
}

#[tauri::command]
pub fn scan_external_skills(state: State<AppState>) -> Vec<crate::skills::ExternalSkill> {
    state.skills.scan_external()
}

#[tauri::command]
pub fn sync_skills_cmd(
    app: AppHandle,
    state: State<AppState>,
    source: Option<String>,
    names: Option<Vec<String>>,
    overwrite: Option<bool>,
) -> Result<serde_json::Value, String> {
    let result = state
        .skills
        .sync_from(
            source.as_deref(),
            names.as_deref(),
            overwrite.unwrap_or(false),
        )
        .map_err(|e| e.to_string())?;
    let _ = app.emit("skills-changed", ());
    Ok(result)
}

#[tauri::command]
pub fn read_skill_content(state: State<AppState>, name: String) -> Result<String, String> {
    state.skills.read_raw(&name).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_llm_usage_stats(state: State<AppState>) -> Result<crate::db::LlmUsageSnapshot, String> {
    state.db.llm_usage_snapshot().map_err(|e| e.to_string())
}

#[derive(Debug, Deserialize)]
pub struct DeepSeekChatOptionsPatch {
    pub thinking_enabled: Option<bool>,
    pub reasoning_effort: Option<String>,
    pub deepseek_safety_check: Option<bool>,
    pub deepseek_tts_voice: Option<String>,
}

/// 聊天窗快捷更新 DeepSeek 对话模式与功能开关（同步写回当前激活配置）。
#[tauri::command]
pub fn set_deepseek_chat_options(
    app: AppHandle,
    state: State<AppState>,
    patch: DeepSeekChatOptionsPatch,
) -> Result<Settings, String> {
    let mut settings = load_settings(&state.db);
    if let Some(v) = patch.thinking_enabled {
        settings.thinking_enabled = v;
        if let Some(p) = settings
            .llm_profiles
            .iter_mut()
            .find(|p| p.id == settings.active_llm_profile_id)
        {
            p.thinking_enabled = v;
        }
    }
    if let Some(effort) = patch.reasoning_effort {
        if matches!(effort.as_str(), "low" | "high" | "max") {
            settings.reasoning_effort = effort.clone();
            if let Some(p) = settings
                .llm_profiles
                .iter_mut()
                .find(|p| p.id == settings.active_llm_profile_id)
            {
                p.reasoning_effort = effort;
            }
        }
    }
    if let Some(v) = patch.deepseek_safety_check {
        settings.deepseek_safety_check = v;
    }
    if let Some(voice) = patch.deepseek_tts_voice {
        settings.deepseek_tts_voice = if voice == "tide" {
            "tide".to_string()
        } else {
            "stella".to_string()
        };
    }
    persist_llm_profiles(&state.db, &settings);
    for (k, v) in [
        (
            "thinking_enabled",
            if settings.thinking_enabled { "true" } else { "false" },
        ),
        ("reasoning_effort", settings.reasoning_effort.as_str()),
        (
            "deepseek_safety_check",
            if settings.deepseek_safety_check { "true" } else { "false" },
        ),
        ("deepseek_tts_voice", settings.deepseek_tts_voice.as_str()),
    ] {
        state.db.set_setting(k, v).map_err(|e| e.to_string())?;
    }
    let _ = app.emit("settings-changed", ());
    Ok(settings)
}

#[tauri::command]
pub async fn deepseek_tts(
    state: State<'_, AppState>,
    text: String,
    voice_id: Option<String>,
) -> Result<Vec<String>, String> {
    use base64::Engine;
    let settings = load_settings(&state.db);
    let (root, api_key) = crate::llm::deepseek::resolve_deepseek_credentials(&settings)
        .ok_or_else(|| "当前主模型不是 DeepSeek，或尚未填写 DeepSeek API Key".to_string())?;
    let chunks = crate::llm::deepseek::split_tts_chunks(&text);
    if chunks.is_empty() {
        return Err("没有可朗读的文本".to_string());
    }
    let voice = voice_id.unwrap_or_else(|| settings.deepseek_tts_voice.clone());
    let filter_md = settings.deepseek_tts_filter_markdown;
    let http = reqwest::Client::new();
    let mut out = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        let wav = crate::llm::deepseek::synthesize_tts(
            &http, &root, &api_key, &chunk, &voice, filter_md,
        )
        .await
        .map_err(|e| e.to_string())?;
        out.push(base64::engine::general_purpose::STANDARD.encode(wav));
    }
    Ok(out)
}

#[tauri::command]
pub async fn deepseek_asr(
    state: State<'_, AppState>,
    audio_base64: String,
    filename: Option<String>,
) -> Result<crate::llm::deepseek::AsrResult, String> {
    use base64::Engine;
    let settings = load_settings(&state.db);
    let (root, api_key) = crate::llm::deepseek::resolve_deepseek_credentials(&settings)
        .ok_or_else(|| "当前主模型不是 DeepSeek，或尚未填写 DeepSeek API Key".to_string())?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(audio_base64.trim())
        .map_err(|e| format!("音频解码失败: {e}"))?;
    let name = filename.unwrap_or_else(|| "voice.wav".to_string());
    let ct = if name.ends_with(".ogg") || name.ends_with(".opus") {
        "audio/ogg"
    } else {
        "audio/wav"
    };
    let http = reqwest::Client::new();
    crate::llm::deepseek::transcribe_asr(&http, &root, &api_key, &bytes, &name, ct)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn deepseek_list_files(
    state: State<'_, AppState>,
    purpose: Option<String>,
) -> Result<Vec<crate::llm::deepseek::DeepSeekFileObject>, String> {
    let settings = load_settings(&state.db);
    let (root, api_key) = crate::llm::deepseek::resolve_deepseek_credentials(&settings)
        .ok_or_else(|| "尚未配置 DeepSeek API Key".to_string())?;
    let http = reqwest::Client::new();
    crate::llm::deepseek::list_files(&http, &root, &api_key, purpose.as_deref())
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn deepseek_delete_file(
    state: State<'_, AppState>,
    file_id: String,
) -> Result<(), String> {
    let settings = load_settings(&state.db);
    let (root, api_key) = crate::llm::deepseek::resolve_deepseek_credentials(&settings)
        .ok_or_else(|| "尚未配置 DeepSeek API Key".to_string())?;
    let http = reqwest::Client::new();
    crate::llm::deepseek::delete_file(&http, &root, &api_key, &file_id)
        .await
        .map_err(|e| e.to_string())?;
    let _ = state.db.delete_cached_deepseek_file_by_id(&file_id);
    Ok(())
}

#[tauri::command]
pub async fn continue_chat_message(
    app: AppHandle,
    window: tauri::WebviewWindow,
    state: State<'_, AppState>,
    message_id: i64,
    session_id: Option<i64>,
) -> Result<(), String> {
    let session_id = resolve_chat_session(&state, Some(window.label()), session_id)?;
    if !state.chat_queue.try_acquire(&app, session_id) {
        return Err("当前会话有回复正在生成，请稍后再试".to_string());
    }
    let cancel = tokio_util::sync::CancellationToken::new();
    {
        let mut guard = state.chat_cancels.lock().map_err(|e| e.to_string())?;
        guard.insert(session_id, cancel.clone());
    }
    let app_clone = app.clone();
    tauri::async_runtime::spawn(async move {
        let res = crate::llm::deepseek_chat::continue_deepseek_chat(
            app_clone.clone(),
            session_id,
            message_id,
            cancel,
        )
        .await;
        if let Err(e) = res {
            let _ = app_clone.emit(
                "llm-error",
                serde_json::json!({ "session_id": session_id, "message": e.to_string() }),
            );
        }
        let st = app_clone.state::<AppState>();
        if let Ok(mut guard) = st.chat_cancels.lock() {
            guard.remove(&session_id);
        }
        st.chat_queue.release(&app_clone, session_id);
    });
    Ok(())
}

#[tauri::command]
pub async fn regenerate_chat_message(
    app: AppHandle,
    window: tauri::WebviewWindow,
    state: State<'_, AppState>,
    message_id: i64,
    session_id: Option<i64>,
) -> Result<i64, String> {
    let session_id = resolve_chat_session(&state, Some(window.label()), session_id)?;
    if !state.chat_queue.try_acquire(&app, session_id) {
        return Err("当前会话有回复正在生成，请稍后再试".to_string());
    }
    let history = state.db.load_chat(session_id, 200).map_err(|e| e.to_string())?;
    let Some(pos) = history.iter().position(|m| m.id == message_id && m.role == "assistant") else {
        state.chat_queue.release(&app, session_id);
        return Err("找不到要重新生成的助手回复".to_string());
    };
    let Some(user_msg) = history[..pos].iter().rev().find(|m| m.role == "user") else {
        state.chat_queue.release(&app, session_id);
        return Err("找不到对应的用户提问".to_string());
    };
    if let Err(e) = state.db.delete_chat_message(message_id) {
        state.chat_queue.release(&app, session_id);
        return Err(e.to_string());
    }
    let snapshot = state.session_todos.begin_turn(session_id);
    let _ = app.emit("session-todos", &snapshot);
    crate::chat_queue::start_runner(app.clone(), session_id, user_msg.id);
    Ok(user_msg.id)
}

#[tauri::command]
pub fn list_startup_tasks(app: AppHandle) -> Result<Vec<crate::startup_tasks::StartupTask>, String> {
    crate::startup_tasks::list_tasks(&app).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn save_startup_task(
    app: AppHandle,
    task: crate::startup_tasks::StartupTask,
) -> Result<crate::startup_tasks::StartupTask, String> {
    crate::startup_tasks::save_task(&app, task).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn toggle_startup_task(
    app: AppHandle,
    id: String,
    enabled: bool,
) -> Result<crate::startup_tasks::StartupTask, String> {
    crate::startup_tasks::toggle_task(&app, &id, enabled).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn delete_startup_task(app: AppHandle, id: String) -> Result<bool, String> {
    crate::startup_tasks::delete_task(&app, &id).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn run_startup_task_now(app: AppHandle, id: String) -> Result<String, String> {
    crate::startup_tasks::trigger_now_async(&app, &id).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn list_skill_programs(
    state: State<'_, AppState>,
) -> Vec<crate::startup_tasks::SkillProgramOption> {
    crate::startup_tasks::list_skill_programs(&state.skills)
}

#[cfg(test)]
mod llm_profile_tests {
    use super::*;

    #[test]
    fn provider_models_and_subagent_credentials_stay_independent() {
        let (db,path) = test_db();
        db.set_setting("llm_profiles", r#"[{"id":"a","name":"阿里","base_url":"https://coding.dashscope.aliyuncs.com/v1","api_key":"test-a","model":"qwen-manual","models":[{"model":"qwen-manual","supports_vision":true,"context_window":256000},{"model":"glm-manual","context_window":128000}]},{"id":"b","name":"其他","base_url":"https://api.example.com/v1","api_key":"test-b","model":"other-model","models":[{"model":"other-model","context_window":64000}]}]"#).unwrap();
        db.set_setting("active_llm_profile_id","b").unwrap();
        let mut settings = load_settings(&db);
        settings.subagent_roles.iter_mut().find(|r| r.role == "browser").unwrap().profile_id = "a".into();
        settings.subagent_roles.iter_mut().find(|r| r.role == "browser").unwrap().model = "qwen-manual".into();
        validate_profiles(&settings).unwrap();
        let browser = settings_for_subagent(&settings,"browser").unwrap();
        assert_eq!(settings.api_key,"test-b");
        assert_eq!(browser.api_key,"test-a");
        assert_eq!(browser.base_url,"https://coding.dashscope.aliyuncs.com/v1");
        assert_eq!(browser.model,"qwen-manual");
        assert!(browser.model_supports_vision);
        assert_eq!(browser.context_window,256000);
        settings.subagent_roles.iter_mut().find(|r| r.role == "browser").unwrap().model = "other-model".into();
        assert!(validate_profiles(&settings).is_err());
        assert!(settings_for_subagent(&settings,"browser").is_err());
        cleanup(db,&path);
    }

    #[test]
    fn expired_plan_blocks_until_renewed() {
        let (db,path) = test_db();
        let mut settings = load_settings(&db);
        settings.llm_profiles[0].valid_until = "2000-01-01T00:00".into();
        assert!(ensure_profile_usable(&settings,&settings.active_llm_profile_id).is_err());
        assert!(settings_for_subagent(&settings,"browser").is_err());
        settings.llm_profiles[0].valid_until = "2099-01-01T00:00".into();
        assert!(ensure_profile_usable(&settings,&settings.active_llm_profile_id).is_ok());
        settings.llm_profiles[0].valid_until = "not-a-date".into();
        assert!(validate_profiles(&settings).is_err());
        cleanup(db,&path);
    }

    #[test]
    fn model_lists_and_expiry_survive_storage_roundtrip() {
        let (db,path) = test_db();
        let mut settings = load_settings(&db);
        settings.llm_profiles[0].models = vec![ProfileModel { model:"exact-manual-name".into(),label:"我的模型".into(),supports_vision:false,context_window:128000 }];
        settings.llm_profiles[0].model = "exact-manual-name".into();
        settings.llm_profiles[0].valid_until = "2099-12-01T09:30".into();
        persist_llm_profiles(&db,&settings);
        let restored = load_settings(&db);
        assert_eq!(restored.model,"exact-manual-name");
        assert_eq!(restored.llm_profiles[0].models[0].label,"我的模型");
        assert_eq!(restored.llm_profiles[0].valid_until,"2099-12-01T09:30");
        cleanup(db,&path);
    }
    use crate::db::Db;

    fn test_db() -> (Db, std::path::PathBuf) {
        let path =
            std::env::temp_dir().join(format!("shiguang-llm-profile-{}.db", uuid::Uuid::new_v4()));
        (Db::new(&path).unwrap(), path)
    }

    fn cleanup(db: Db, path: &std::path::Path) {
        drop(db);
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(path.with_extension("db-wal"));
        let _ = std::fs::remove_file(path.with_extension("db-shm"));
    }

    #[test]
    fn migrates_legacy_single_config_into_a_profile() {
        let (db, path) = test_db();
        db.set_setting("base_url", "https://api.deepseek.com/v1")
            .unwrap();
        db.set_setting("api_key", "sk-test").unwrap();
        db.set_setting("model", "deepseek-chat").unwrap();

        let s = load_settings(&db);
        assert_eq!(s.llm_profiles.len(), 1);
        assert_eq!(s.llm_profiles[0].name, "DeepSeek");
        assert_eq!(s.llm_profiles[0].api_key, "sk-test");
        assert_eq!(s.active_llm_profile_id, s.llm_profiles[0].id);
        assert_eq!(s.base_url, "https://api.deepseek.com/v1");
        assert_eq!(s.model, "deepseek-chat");
        cleanup(db, &path);
    }

    #[test]
    fn active_profile_overrides_flattened_fields() {
        let (db, path) = test_db();
        db.set_setting("base_url", "https://api.deepseek.com/v1")
            .unwrap();
        db.set_setting("api_key", "sk-old").unwrap();
        db.set_setting("model", "deepseek-chat").unwrap();
        db.set_setting(
            "llm_profiles",
            r#"[{"id":"a","name":"火山 Agent Plan","base_url":"https://ark.cn-beijing.volces.com/api/v3","api_key":"sk-ark","model":"doubao-seed-2.0-pro","thinking_enabled":false,"reasoning_effort":"high"},{"id":"b","name":"DeepSeek","base_url":"https://api.deepseek.com/v1","api_key":"sk-old","model":"deepseek-chat","thinking_enabled":true,"reasoning_effort":"high"}]"#,
        )
        .unwrap();
        db.set_setting("active_llm_profile_id", "a").unwrap();

        let s = load_settings(&db);
        assert_eq!(s.active_llm_profile_id, "a");
        assert_eq!(s.base_url, "https://ark.cn-beijing.volces.com/api/v3");
        assert_eq!(s.api_key, "sk-ark");
        assert_eq!(s.model, "doubao-seed-2.0-pro");
        assert!(!s.thinking_enabled);
        cleanup(db, &path);
    }

    #[test]
    fn custom_profile_can_override_vision_capability() {
        let (db, path) = test_db();
        db.set_setting(
            "llm_profiles",
            r#"[{"id":"custom","name":"自定义","base_url":"https://api.example.com/v1","api_key":"sk-test","catalog_model":"__custom__","model":"step-3.7-flash","thinking_enabled":false,"reasoning_effort":"high","supports_vision":true}]"#,
        )
        .unwrap();
        db.set_setting("active_llm_profile_id", "custom").unwrap();

        let s = load_settings(&db);
        assert_eq!(s.model, "step-3.7-flash");
        assert!(s.model_supports_vision);
        cleanup(db, &path);
    }

    #[test]
    fn compose_user_message_hints_native_vision() {
        let img =
            std::env::temp_dir().join(format!("shiguang-compose-{}.png", uuid::Uuid::new_v4()));
        std::fs::write(&img, b"x").unwrap();
        let path = img.to_string_lossy().replace('\\', "/");
        let native = compose_user_message("看图", &[path.clone()], true).unwrap();
        assert!(native.contains("已直接附上"));
        assert!(!native.contains("理解画面用 read_image"));
        let fallback = compose_user_message("看图", &[path], false).unwrap();
        assert!(fallback.contains("ocr_image"));
        let _ = std::fs::remove_file(&img);
    }

    #[test]
    fn floatball_state_roundtrips_in_db_and_validates_fields() {
        let (db, path) = test_db();
        assert_eq!(load_floatball_state_from_db(&db), None);

        let bar = FloatballState {
            x: 2320,
            y: 420,
            mode: "bar".into(),
            side: "right".into(),
            y_ratio: Some(0.28),
            monitor_name: Some("\\\\.\\DISPLAY1".into()),
        };
        save_floatball_state_to_db(&db, &bar).unwrap();
        assert_eq!(load_floatball_state_from_db(&db), Some(bar));

        let updated = FloatballState {
            x: 0,
            y: 680,
            mode: "bar".into(),
            side: "left".into(),
            y_ratio: Some(0.45),
            monitor_name: Some("\\\\.\\DISPLAY1".into()),
        };
        save_floatball_state_to_db(&db, &updated).unwrap();
        assert_eq!(load_floatball_state_from_db(&db), Some(updated));

        let bad_mode = FloatballState {
            x: 100,
            y: 100,
            mode: "invalid".into(),
            side: "left".into(),
            y_ratio: None,
            monitor_name: None,
        };
        assert!(save_floatball_state_to_db(&db, &bad_mode).is_err());

        // 确保 floatball_state 属于本机状态，不会被云同步到其他设备
        assert!(!crate::cloud::sync::is_syncable_setting_key(FLOATBALL_STATE_KEY));
        cleanup(db, &path);
    }
}
