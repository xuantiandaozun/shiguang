use anyhow::{ensure, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use minisign_verify::{PublicKey, Signature};

pub const VERSION: &str = match option_env!("SHIGUANG_DEVICE_VERSION") {
    Some(v) => v,
    None => env!("CARGO_PKG_VERSION"),
};
// Same public key as the desktop updater. Only product-specific signed manifests are accepted.
const KEY:&str="untrusted comment: minisign public key: 3DC4B567B010B6B3\nRWSzthCwZ7XEPdoYCnz1yBPIpSB4TMXe/pkg9c3NZF8gDc51ClyI2VA6\n";
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Release {
    product: String,
    pub version: String,
    pub sha256: String,
    pub size: u64,
}

pub fn verify(manifest: &str, signature: &str) -> Result<Release> {
    let decoded = STANDARD.decode(signature.trim())?;
    let sig = Signature::decode(std::str::from_utf8(&decoded)?)?;
    PublicKey::decode(KEY)?.verify(manifest.as_bytes(), &sig, false)?;
    let meta: Release = serde_json::from_str(manifest)?;
    ensure!(
        meta.product == "shiguang-device-windows-x86_64"
            && (1..=134217728).contains(&meta.size)
            && meta.sha256.len() == 64,
        "设备更新清单无效"
    );
    semver::Version::parse(&meta.version)?;
    Ok(meta)
}
