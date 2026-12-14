use anyhow::{anyhow, bail, Result};
use std::path::Path;

/// 主模型直接看图时的单图上限（DeepSeek 文档为 32 MiB，留余量）
pub const MAX_NATIVE_IMAGE_BYTES: usize = 20 * 1024 * 1024;

fn mime_of(path: &Path) -> Option<&'static str> {
    crate::llm::models::native_image_mime(path).or_else(|| {
        match path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref()
        {
            Some("bmp") => Some("image/bmp"),
            _ => None,
        }
    })
}

/// 把本地图片编成 OpenAI 兼容的 data URL。失败时返回原因（格式/过大/读盘）。
pub fn encode_image_data_uri(path: &Path, max_bytes: usize) -> Result<String> {
    let mime = mime_of(path)
        .ok_or_else(|| anyhow!("不支持的图片格式（支持 png / jpg / jpeg / gif / webp / bmp）"))?;
    let bytes = std::fs::read(path).map_err(|e| anyhow!("读取图片失败: {}", e))?;
    if bytes.len() > max_bytes {
        bail!(
            "图片过大（约 {}MB，上限 {}MB），请先压缩再识别",
            bytes.len() / 1024 / 1024,
            max_bytes / 1024 / 1024
        );
    }
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Ok(format!("data:{};base64,{}", mime, b64))
}
