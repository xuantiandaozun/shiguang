use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=SHIGUANG_DEVICE_MODE");
    println!("cargo:rerun-if-env-changed=SHIGUANG_DEVICE_DEFAULT_URL");
    println!("cargo:rerun-if-env-changed=SHIGUANG_DEVICE_BOOTSTRAP_TOKEN");
    println!("cargo:rerun-if-env-changed=SHIGUANG_YY_THUNKS_OBJ");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os == "windows" && target_env == "msvc" {
        // Target Windows Vista / Server 2008 / Server 2008 R2 / Win7+ subsystem compatibility.
        println!("cargo:rustc-link-arg-bin=shiguang-device=/SUBSYSTEM:WINDOWS,6.00");

        // Link YY-Thunks (when present) to thunk Win8+/Win10+ APIs (GetSystemTimePreciseAsFileTime,
        // WaitOnAddress, ProcessPrng, combase CoTaskMemFree, etc.) for Windows Server 2008/2008 R2/Win7.
        let yy_thunk_obj = std::env::var_os("SHIGUANG_YY_THUNKS_OBJ")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                let arch_dir = match std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
                    Ok("x86") => "x86",
                    _ => "x64",
                };
                std::env::var_os("LOCALAPPDATA").map(|la| {
                    PathBuf::from(la)
                        .join("sg-build")
                        .join("yy-thunks")
                        .join("build")
                        .join("native")
                        .join("objs")
                        .join(arch_dir)
                        .join("YY_Thunks_for_Vista.obj")
                })
            });
        if let Some(obj) = yy_thunk_obj {
            if obj.is_file() {
                println!("cargo:rerun-if-changed={}", obj.display());
                println!("cargo:rustc-link-arg-bin=shiguang-device={}", obj.display());
                // Windows 10 SDK's ole32.lib resolves YY-Thunks' CUIViewSettings::GetIids
                // CoTaskMemAlloc reference to combase.dll (Win8+ only). Delay-load it so
                // Windows Server 2008/2008 R2 and Windows 7 never try to load combase.dll.
                println!("cargo:rustc-link-arg-bin=shiguang-device=/DELAYLOAD:combase.dll");
                println!("cargo:rustc-link-arg-bin=shiguang-device=delayimp.lib");
            }
        }

        // Embed ComCtl32 v6 manifest so GetWindowSubclass/SetWindowSubclass resolve on Windows.
        println!("cargo:rustc-link-arg-bin=shiguang-device=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bin=shiguang-device=/MANIFESTDEPENDENCY:type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'"
        );

        // Embed ShiGuang's application icon (RT_GROUP_ICON id=1) into shiguang-device.exe.
        let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
        let icon_path = manifest_dir
            .join("..")
            .join("..")
            .join("src-tauri")
            .join("icons")
            .join("icon.ico");
        println!("cargo:rerun-if-changed={}", icon_path.display());
        if let Ok(ico_bytes) = std::fs::read(&icon_path) {
            if let Some(res_bytes) = build_icon_res(&ico_bytes) {
                let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
                let res_path = out_dir.join("shiguang-device-icon.res");
                std::fs::write(&res_path, res_bytes).expect("write icon .res");
                println!(
                    "cargo:rustc-link-arg-bin=shiguang-device={}",
                    res_path.display()
                );
            }
        }
    }
}

/// Convert a Windows `.ico` file into a compiled Win32 `.res` resource containing
/// `RT_ICON` (type 3) entries and `RT_GROUP_ICON` (type 14, id 1).
fn build_icon_res(ico: &[u8]) -> Option<Vec<u8>> {
    if ico.len() < 6 {
        return None;
    }
    let reserved = u16::from_le_bytes([ico[0], ico[1]]);
    let ico_type = u16::from_le_bytes([ico[2], ico[3]]);
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    if reserved != 0 || ico_type != 1 || count == 0 || ico.len() < 6 + count * 16 {
        return None;
    }

    let mut res = Vec::with_capacity(ico.len() + 512);
    // Standard 32-byte empty leading resource header
    push_res_entry(&mut res, 0, 0, &[], 0, 0);

    let mut group = Vec::with_capacity(6 + count * 14);
    group.extend_from_slice(&0u16.to_le_bytes());
    group.extend_from_slice(&1u16.to_le_bytes());
    group.extend_from_slice(&(count as u16).to_le_bytes());

    for i in 0..count {
        let off = 6 + i * 16;
        let bytes_in_res = u32::from_le_bytes([ico[off + 8], ico[off + 9], ico[off + 10], ico[off + 11]]) as usize;
        let image_offset = u32::from_le_bytes([ico[off + 12], ico[off + 13], ico[off + 14], ico[off + 15]]) as usize;
        let end = image_offset.checked_add(bytes_in_res)?;
        if end > ico.len() {
            return None;
        }
        let icon_id = (i + 1) as u16;
        // RT_ICON = 3
        push_res_entry(&mut res, 3, icon_id, &ico[image_offset..end], 0x1030, 0x0409);

        // GRPICONDIRENTRY: first 12 bytes of ICONDIRENTRY + 2-byte resource ID
        group.extend_from_slice(&ico[off..off + 12]);
        group.extend_from_slice(&icon_id.to_le_bytes());
    }

    // RT_GROUP_ICON = 14, resource ID = 1
    push_res_entry(&mut res, 14, 1, &group, 0x1030, 0x0409);
    Some(res)
}

fn push_res_entry(out: &mut Vec<u8>, res_type: u16, res_id: u16, data: &[u8], flags: u16, lang: u16) {
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&32u32.to_le_bytes()); // HeaderSize
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_type.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&lang.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);
    while out.len() % 4 != 0 {
        out.push(0);
    }
}
