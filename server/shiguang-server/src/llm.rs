use crate::store::Store;
use anyhow::{anyhow, Result};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use shiguang_protocol::SyncNamespace;

#[derive(Debug, Clone)]
pub struct ActiveLlmConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub thinking_enabled: bool,
    pub reasoning_effort: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallItem {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, Default)]
pub struct LlmTurnResponse {
    pub content: String,
    pub reasoning: String,
    pub tool_calls: Vec<ToolCallItem>,
}

/// 从已同步到服务端的 `settings` 解析当前激活的 LLM 配置。
pub fn resolve_llm_config(store: &Store, model_override: Option<&str>) -> Result<ActiveLlmConfig> {
    let mut base_url = String::new();
    let mut api_key = String::new();
    let mut model = String::new();
    let mut thinking_enabled = false;
    let mut reasoning_effort = "high".to_string();
    let mut active_id = String::new();
    let mut profiles: Vec<Value> = Vec::new();

    for (key, val, _) in store.list_namespace_active(SyncNamespace::Settings)? {
        let s = val
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| val.to_string());
        match key.as_str() {
            "base_url" => base_url = s,
            "api_key" => api_key = s,
            "model" => model = s,
            "thinking_enabled" => thinking_enabled = s == "true",
            "reasoning_effort" => reasoning_effort = s,
            "active_llm_profile_id" => active_id = s,
            "llm_profiles" => {
                if let Some(arr) = val.as_array() {
                    profiles = arr.clone();
                } else if let Some(raw) = val.as_str() {
                    if let Ok(arr) = serde_json::from_str::<Vec<Value>>(raw) {
                        profiles = arr;
                    }
                }
            }
            _ => {}
        }
    }

    if !profiles.is_empty() {
        let chosen = profiles
            .iter()
            .find(|p| p.get("id").and_then(Value::as_str) == Some(active_id.as_str()))
            .or_else(|| profiles.first());
        if let Some(p) = chosen {
            if let Some(u) = p.get("base_url").and_then(Value::as_str) {
                if !u.is_empty() {
                    base_url = u.to_string();
                }
            }
            if let Some(k) = p.get("api_key").and_then(Value::as_str) {
                if !k.is_empty() {
                    api_key = k.to_string();
                }
            }
            if let Some(m) = p.get("model").and_then(Value::as_str) {
                if !m.is_empty() {
                    model = m.to_string();
                }
            }
            if let Some(t) = p.get("thinking_enabled").and_then(Value::as_bool) {
                thinking_enabled = t;
            }
            if let Some(e) = p.get("reasoning_effort").and_then(Value::as_str) {
                if !e.is_empty() {
                    reasoning_effort = e.to_string();
                }
            }
        }
    }

    if let Some(ov) = model_override.map(str::trim).filter(|s| !s.is_empty()) {
        model = ov.to_string();
    }
    if base_url.trim().is_empty() {
        base_url = "https://api.deepseek.com/v1".into();
    }
    if model.trim().is_empty() {
        model = "deepseek-chat".into();
    }
    if api_key.trim().is_empty() {
        anyhow::bail!("服务端尚未同步大模型 API Key，请先在桌面端配置密钥并同步到服务端");
    }

    Ok(ActiveLlmConfig {
        base_url,
        api_key,
        model,
        thinking_enabled,
        reasoning_effort,
    })
}

pub async fn stream_chat_completion<F>(
    client: &reqwest::Client,
    cfg: &ActiveLlmConfig,
    messages: &[Value],
    tools: Option<&Value>,
    mut on_delta: F,
) -> Result<LlmTurnResponse>
where
    F: FnMut(&str, &str),
{
    let endpoint = format!("{}/chat/completions", cfg.base_url.trim_end_matches('/'));
    let mut body = json!({
        "model": cfg.model,
        "messages": messages,
        "stream": true
    });
    if let Some(t) = tools {
        if t.as_array().map(|a| !a.is_empty()).unwrap_or(false) {
            body["tools"] = t.clone();
        }
    }
    // DeepSeek 兼容：仅对含 deepseek 的 base_url 附带思考参数
    if cfg.base_url.to_lowercase().contains("deepseek") && cfg.thinking_enabled {
        body["thinking"] = json!({ "type": "enabled" });
        if !cfg.reasoning_effort.is_empty() {
            body["reasoning_effort"] = json!(cfg.reasoning_effort);
        }
    }

    let resp = client
        .post(&endpoint)
        .bearer_auth(&cfg.api_key)
        .json(&body)
        .send()
        .await
        .map_err(|e| anyhow!("请求大模型接口失败: {e}"))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        anyhow::bail!("大模型接口返回 {status}: {}", text.chars().take(400).collect::<String>());
    }

    let mut out = LlmTurnResponse::default();
    let mut tool_acc: std::collections::BTreeMap<usize, ToolCallItem> =
        std::collections::BTreeMap::new();
    let mut stream = resp.bytes_stream();
    let mut buf = String::new();

    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| anyhow!("读取流式响应失败: {e}"))?;
        buf.push_str(&String::from_utf8_lossy(&bytes));
        while let Some(pos) = buf.find('\n') {
            let line = buf[..pos].trim().to_string();
            buf.drain(..=pos);
            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            let data = data.trim();
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(data) else {
                continue;
            };
            let Some(delta) = v.pointer("/choices/0/delta") else {
                continue;
            };
            if let Some(r) = delta.get("reasoning_content").and_then(Value::as_str) {
                if !r.is_empty() {
                    out.reasoning.push_str(r);
                    on_delta("reasoning", r);
                }
            }
            if let Some(c) = delta.get("content").and_then(Value::as_str) {
                if !c.is_empty() {
                    out.content.push_str(c);
                    on_delta("token", c);
                }
            }
            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for call in calls {
                    let idx = call.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                    let entry = tool_acc.entry(idx).or_insert_with(|| ToolCallItem {
                        id: String::new(),
                        name: String::new(),
                        arguments: String::new(),
                    });
                    if let Some(id) = call.get("id").and_then(Value::as_str) {
                        if !id.is_empty() {
                            entry.id = id.to_string();
                        }
                    }
                    if let Some(name) = call.pointer("/function/name").and_then(Value::as_str) {
                        entry.name.push_str(name);
                    }
                    if let Some(args) = call.pointer("/function/arguments").and_then(Value::as_str)
                    {
                        entry.arguments.push_str(args);
                    }
                }
            }
        }
    }

    out.tool_calls = tool_acc
        .into_values()
        .filter(|c| !c.name.is_empty())
        .enumerate()
        .map(|(i, mut c)| {
            if c.id.is_empty() {
                c.id = format!("call_{i}");
            }
            c
        })
        .collect();

    Ok(out)
}
