//! Shared by the stdio sidecar and the authenticated desktop bridge. New plugin
//! tools are not automatically published as external automation endpoints.
use serde_json::{json, Value};

pub fn plugin(name: &str) -> Option<&'static str> {
    match name {
        "browser_status" | "browser_tabs" | "browser_activate_tab" | "browser_navigate"
        | "browser_snapshot" | "browser_find" | "browser_read" | "browser_click"
        | "browser_type" | "browser_scroll" | "browser_screenshot" | "browser_capabilities"
        | "browser_action" | "browser_wait" | "browser_extract" => Some("browser"),
        "desktop_window" | "desktop_snapshot" | "desktop_action" | "desktop_screenshot" => Some("desktop"),
        _ => None,
    }
}

pub fn definition(function: &Value) -> Option<Value> {
    let name = function["name"].as_str()?;
    plugin(name)?;
    let description = match name {
        "browser_screenshot" => "截取当前页面，返回 PNG 图片和本机保存路径。",
        "desktop_screenshot" => "截取目标窗口，返回 PNG 图片、本机路径和尺寸。可用 ocr=true 获取文字与位置，图上像素坐标可用于 desktop_action。",
        _ => function["description"].as_str()?,
    };
    Some(json!({"name": name, "description": format!("直接操控（默认，无需委托）。{description}"), "inputSchema": function["parameters"]}))
}
