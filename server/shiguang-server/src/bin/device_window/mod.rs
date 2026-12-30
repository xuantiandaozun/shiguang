use super::DeviceBuildMode;
use anyhow::Result;
use native_windows_gui as nwg;
use std::{
    cell::RefCell,
    ffi::{c_void, OsStr},
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    rc::Rc,
    sync::mpsc,
};
use tokio::{runtime::Handle, task::JoinHandle};

const WINDOW_TITLE: &str = "拾光设备端";
const RUN_SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const RUN_VALUE_NAME: &str = "ShiGuangDevice";

const WM_SYSCOMMAND: u32 = 0x0112;
const SC_MINIMIZE: usize = 0xF020;
const WM_SETICON: u32 = 0x0080;
const ICON_SMALL: usize = 0;
const ICON_BIG: usize = 1;
const WM_APP_TRAY: u32 = 0x8000 + 101;
const WM_LBUTTONUP: isize = 0x0202;
const WM_LBUTTONDBLCLK: isize = 0x0203;
const WM_RBUTTONUP: isize = 0x0205;
const WM_NULL: u32 = 0x0000;

const SW_HIDE: i32 = 0;
const SW_SHOW: i32 = 5;
const SW_RESTORE: i32 = 9;

const NIM_ADD: u32 = 0x00000000;
const NIM_MODIFY: u32 = 0x00000001;
const NIM_DELETE: u32 = 0x00000002;
const NIF_MESSAGE: u32 = 0x00000001;
const NIF_ICON: u32 = 0x00000002;
const NIF_TIP: u32 = 0x00000004;
const TRAY_ICON_ID: u32 = 1;

const MF_STRING: u32 = 0x00000000;
const MF_SEPARATOR: u32 = 0x00000800;
const MF_CHECKED: u32 = 0x00000008;
const MF_UNCHECKED: u32 = 0x00000000;
const TPM_RIGHTBUTTON: u32 = 0x0002;
const TPM_RETURNCMD: u32 = 0x0100;
const TPM_NONOTIFY: u32 = 0x0080;

const CMD_TRAY_SHOW: usize = 1001;
const CMD_TRAY_AUTOSTART: usize = 1002;
const CMD_TRAY_EXIT: usize = 1003;

const IMAGE_ICON: u32 = 1;
const LR_DEFAULTCOLOR: u32 = 0x00000000;
const LR_SHARED: u32 = 0x00008000;

#[repr(C)]
struct Point {
    x: i32,
    y: i32,
}

#[repr(C)]
struct NotifyIconDataW {
    cb_size: u32,
    h_wnd: *mut c_void,
    u_id: u32,
    u_flags: u32,
    u_callback_message: u32,
    h_icon: *mut c_void,
    sz_tip: [u16; 128],
    dw_state: u32,
    dw_state_mask: u32,
    sz_info: [u16; 256],
    u_timeout_or_version: u32,
    sz_info_title: [u16; 64],
    dw_info_flags: u32,
    guid_item: [u8; 16],
    h_balloon_icon: *mut c_void,
}

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn copy_wide_tip(dst: &mut [u16; 128], text: &str) {
    dst.fill(0);
    for (i, ch) in OsStr::new(text).encode_wide().take(127).enumerate() {
        dst[i] = ch;
    }
}

fn load_app_icon(size: i32) -> *mut c_void {
    unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let icon = LoadImageW(
            hinst,
            1usize as *const u16,
            IMAGE_ICON,
            size,
            size,
            LR_DEFAULTCOLOR | LR_SHARED,
        );
        if !icon.is_null() {
            return icon;
        }
        // Fallback to standard application icon if resource wasn't linked (e.g. unit test binary).
        LoadIconW(std::ptr::null_mut(), 32512usize as *const u16)
    }
}

fn apply_window_icon(hwnd: *mut c_void) {
    let small = load_app_icon(16);
    let big = load_app_icon(32);
    unsafe {
        if !small.is_null() {
            SendMessageW(hwnd, WM_SETICON, ICON_SMALL, small as isize);
        }
        if !big.is_null() {
            SendMessageW(hwnd, WM_SETICON, ICON_BIG, big as isize);
        }
    }
}

fn show_and_focus(hwnd: *mut c_void) {
    unsafe {
        ShowWindow(hwnd, SW_SHOW);
        ShowWindow(hwnd, SW_RESTORE);
        SetForegroundWindow(hwnd);
    }
}

fn hide_to_tray(hwnd: *mut c_void) {
    unsafe {
        ShowWindow(hwnd, SW_HIDE);
    }
}

struct TrayIcon {
    hwnd: *mut c_void,
    hicon: *mut c_void,
    added: bool,
}

impl TrayIcon {
    fn new(hwnd: *mut c_void, tip: &str) -> Self {
        let hicon = load_app_icon(16);
        let mut nid = Self::make_nid(hwnd, hicon, tip, NIF_MESSAGE | NIF_ICON | NIF_TIP);
        let added = unsafe { Shell_NotifyIconW(NIM_ADD, &mut nid) != 0 };
        Self { hwnd, hicon, added }
    }

    fn make_nid(hwnd: *mut c_void, hicon: *mut c_void, tip: &str, flags: u32) -> NotifyIconDataW {
        let mut nid = NotifyIconDataW {
            cb_size: std::mem::size_of::<NotifyIconDataW>() as u32,
            h_wnd: hwnd,
            u_id: TRAY_ICON_ID,
            u_flags: flags,
            u_callback_message: WM_APP_TRAY,
            h_icon: hicon,
            sz_tip: [0u16; 128],
            dw_state: 0,
            dw_state_mask: 0,
            sz_info: [0u16; 256],
            u_timeout_or_version: 0,
            sz_info_title: [0u16; 64],
            dw_info_flags: 0,
            guid_item: [0u8; 16],
            h_balloon_icon: std::ptr::null_mut(),
        };
        copy_wide_tip(&mut nid.sz_tip, tip);
        nid
    }

    fn set_tooltip(&self, tip: &str) {
        if !self.added {
            return;
        }
        let mut nid = Self::make_nid(self.hwnd, self.hicon, tip, NIF_TIP);
        unsafe {
            Shell_NotifyIconW(NIM_MODIFY, &mut nid);
        }
    }

    fn ensure_added(&mut self, tip: &str) {
        let mut nid = Self::make_nid(self.hwnd, self.hicon, tip, NIF_MESSAGE | NIF_ICON | NIF_TIP);
        self.added = unsafe { Shell_NotifyIconW(NIM_ADD, &mut nid) != 0 };
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        if self.added {
            let mut nid = Self::make_nid(self.hwnd, std::ptr::null_mut(), "", 0);
            unsafe {
                Shell_NotifyIconW(NIM_DELETE, &mut nid);
            }
            self.added = false;
        }
    }
}

fn show_tray_context_menu(hwnd: *mut c_void, autostart_checked: bool) -> usize {
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return 0;
        }
        let label_show = to_wide_null("打开拾光设备端");
        let label_auto = to_wide_null("开机自动启动");
        let label_exit = to_wide_null("退出设备端");

        AppendMenuW(menu, MF_STRING, CMD_TRAY_SHOW, label_show.as_ptr());
        AppendMenuW(
            menu,
            MF_STRING
                | if autostart_checked {
                    MF_CHECKED
                } else {
                    MF_UNCHECKED
                },
            CMD_TRAY_AUTOSTART,
            label_auto.as_ptr(),
        );
        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        AppendMenuW(menu, MF_STRING, CMD_TRAY_EXIT, label_exit.as_ptr());
        SetMenuDefaultItem(menu, CMD_TRAY_SHOW as u32, 0);

        let mut pt = Point { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
            pt.x,
            pt.y,
            0,
            hwnd,
            std::ptr::null(),
        ) as usize;
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);
        cmd
    }
}

/// Ensure only one GUI instance runs per user session; if another instance exists, bring it to front.
struct SingleInstanceGuard {
    handle: *mut c_void,
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

fn acquire_single_instance(autostart: bool) -> Option<SingleInstanceGuard> {
    const ERROR_ALREADY_EXISTS: u32 = 183;
    let name = to_wide_null("Local\\ShiGuangDeviceSingleton");
    let handle = unsafe { CreateMutexW(std::ptr::null(), 1, name.as_ptr()) };
    if handle.is_null() {
        return Some(SingleInstanceGuard { handle });
    }
    let last_err = unsafe { GetLastError() };
    if last_err == ERROR_ALREADY_EXISTS {
        if !autostart {
            let title = to_wide_null(WINDOW_TITLE);
            let hwnd = unsafe { FindWindowW(std::ptr::null(), title.as_ptr()) };
            if !hwnd.is_null() {
                show_and_focus(hwnd);
            }
        }
        unsafe { CloseHandle(handle) };
        return None;
    }
    Some(SingleInstanceGuard { handle })
}

fn startup_command_line() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    Some(format!("\"{}\" --autostart", exe.display()))
}

pub(super) fn set_windows_autostart(enabled: bool) -> Result<()> {
    const HKEY_CURRENT_USER: isize = -2147483647; // 0x80000001
    const KEY_SET_VALUE: u32 = 0x0002;
    const REG_SZ: u32 = 1;
    const ERROR_FILE_NOT_FOUND: u32 = 2;

    let subkey = to_wide_null(RUN_SUBKEY);
    let val_name = to_wide_null(RUN_VALUE_NAME);
    let mut hkey: isize = 0;
    let open_res = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            std::ptr::null(),
            0,
            KEY_SET_VALUE,
            std::ptr::null(),
            &mut hkey,
            std::ptr::null_mut(),
        )
    };
    if open_res != 0 {
        anyhow::bail!("无法打开开机自启注册表项（错误码 {open_res}）");
    }

    let op_res = if enabled {
        let Some(cmd) = startup_command_line() else {
            unsafe { RegCloseKey(hkey) };
            anyhow::bail!("无法获取当前程序路径");
        };
        let wide = to_wide_null(&cmd);
        let byte_len = (wide.len() * 2) as u32;
        unsafe {
            RegSetValueExW(
                hkey,
                val_name.as_ptr(),
                0,
                REG_SZ,
                wide.as_ptr() as *const u8,
                byte_len,
            )
        }
    } else {
        let rc = unsafe { RegDeleteValueW(hkey, val_name.as_ptr()) };
        if rc == ERROR_FILE_NOT_FOUND {
            0
        } else {
            rc
        }
    };
    unsafe { RegCloseKey(hkey) };
    if op_res != 0 {
        anyhow::bail!("更新开机自启失败（错误码 {op_res}）");
    }
    Ok(())
}

pub(super) fn load_autostart_pref(pref_path: Option<&Path>) -> bool {
    match pref_path.and_then(|p| std::fs::read_to_string(p).ok()) {
        Some(text) => text.trim() != "0",
        // Default to enabled on first run so the device reconnects automatically after reboot.
        None => true,
    }
}

fn save_autostart_pref(pref_path: Option<&Path>, enabled: bool) {
    if let Some(path) = pref_path {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(path, if enabled { "1" } else { "0" });
    }
}

#[link(name = "kernel32")]
extern "system" {
    fn CreateMutexW(
        lp_mutex_attributes: *const c_void,
        b_initial_owner: i32,
        lp_name: *const u16,
    ) -> *mut c_void;
    fn GetLastError() -> u32;
    fn CloseHandle(h_object: *mut c_void) -> i32;
    fn GetModuleHandleW(lp_module_name: *const u16) -> *mut c_void;
}

#[link(name = "user32")]
extern "system" {
    fn FindWindowW(lp_class_name: *const u16, lp_window_name: *const u16) -> *mut c_void;
    fn ShowWindow(h_wnd: *mut c_void, n_cmd_show: i32) -> i32;
    fn SetForegroundWindow(h_wnd: *mut c_void) -> i32;
    fn LoadImageW(
        h_inst: *mut c_void,
        name: *const u16,
        img_type: u32,
        cx: i32,
        cy: i32,
        fu_load: u32,
    ) -> *mut c_void;
    fn LoadIconW(h_instance: *mut c_void, lp_icon_name: *const u16) -> *mut c_void;
    fn SendMessageW(h_wnd: *mut c_void, msg: u32, w_param: usize, l_param: isize) -> isize;
    fn PostMessageW(h_wnd: *mut c_void, msg: u32, w_param: usize, l_param: isize) -> i32;
    fn RegisterWindowMessageW(lp_string: *const u16) -> u32;
    fn CreatePopupMenu() -> *mut c_void;
    fn AppendMenuW(
        h_menu: *mut c_void,
        u_flags: u32,
        u_id_new_item: usize,
        lp_new_item: *const u16,
    ) -> i32;
    fn SetMenuDefaultItem(h_menu: *mut c_void, u_item: u32, f_by_pos: u32) -> i32;
    fn TrackPopupMenu(
        h_menu: *mut c_void,
        u_flags: u32,
        x: i32,
        y: i32,
        n_reserved: i32,
        h_wnd: *mut c_void,
        prc_rect: *const c_void,
    ) -> i32;
    fn DestroyMenu(h_menu: *mut c_void) -> i32;
    fn GetCursorPos(lp_point: *mut Point) -> i32;
}

#[link(name = "shell32")]
extern "system" {
    fn Shell_NotifyIconW(dw_message: u32, lp_data: *mut NotifyIconDataW) -> i32;
}

#[link(name = "advapi32")]
extern "system" {
    fn RegCreateKeyExW(
        h_key: isize,
        lp_sub_key: *const u16,
        reserved: u32,
        lp_class: *const u16,
        dw_options: u32,
        sam_desired: u32,
        lp_security_attributes: *const c_void,
        phk_result: *mut isize,
        lpdw_disposition: *mut u32,
    ) -> u32;
    fn RegSetValueExW(
        h_key: isize,
        lp_value_name: *const u16,
        reserved: u32,
        dw_type: u32,
        lp_data: *const u8,
        cb_data: u32,
    ) -> u32;
    fn RegDeleteValueW(h_key: isize, lp_value_name: *const u16) -> u32;
    fn RegCloseKey(h_key: isize) -> u32;
}

// Preserve the signed bytes. Browsers may append a duplicate counter before .exe.
fn download_invitation() -> Option<String> {
    let path = std::env::current_exe().ok()?;
    let stem = path.file_stem()?.to_str()?;
    let raw = stem.strip_prefix("shiguang-device-sgjoin_")?;
    let code = raw.get(..64)?;
    if !code.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(format!("sgjoin_{code}"))
}

pub fn show(runtime: Handle, autostart: bool) -> Result<()> {
    let Some(_singleton) = acquire_single_instance(autostart) else {
        return Ok(());
    };

    let mode = super::build_mode();
    let is_embedded = mode == DeviceBuildMode::Embedded;
    let invite = download_invitation();
    let invited = invite.is_some();
    let has_bundled_token = super::bundled_bootstrap_token().is_some();

    nwg::init()?;
    nwg::Font::set_global_family("Microsoft YaHei UI")?;

    let mut flags = nwg::WindowFlags::WINDOW | nwg::WindowFlags::MINIMIZE_BOX;
    if !autostart {
        flags |= nwg::WindowFlags::VISIBLE;
    }

    let win_height = if is_embedded {
        236
    } else if has_bundled_token || invited {
        276
    } else {
        316
    };

    let mut window = nwg::Window::default();
    nwg::Window::builder()
        .title(WINDOW_TITLE)
        .size((490, win_height))
        .flags(flags)
        .build(&mut window)?;

    let raw_hwnd = window
        .handle
        .hwnd()
        .map(|h| h as *mut c_void)
        .unwrap_or(std::ptr::null_mut());
    if !raw_hwnd.is_null() {
        apply_window_icon(raw_hwnd);
    }

    let data_dir = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|p| p.join("ShiGuangDevice"));
    let config = data_dir.as_ref().map(|p| p.join("server.txt"));
    let autostart_pref = data_dir.as_ref().map(|p| p.join("autostart.txt"));

    let saved = config
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default();
    let mut lines = saved.lines();
    let saved_server = lines
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let last_server = if invited {
        super::bundled_server_url().filter(|url| url.starts_with("https://")).unwrap_or_default().to_owned()
    } else if is_embedded {
        super::bundled_server_url()
            .map(str::to_string)
            .or(saved_server)
            .unwrap_or_default()
    } else {
        saved_server
            .or_else(|| super::bundled_server_url().map(str::to_string))
            .unwrap_or_default()
    };
    let last_name = lines
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .unwrap_or_else(|| "目标设备".into());

    let first_invite = invited && !super::has_saved_token(&last_server);
    let autostart_enabled = !first_invite && load_autostart_pref(autostart_pref.as_deref());
    let autostart_sync_err = if first_invite { None } else { set_windows_autostart(autostart_enabled).err() };
    if !first_invite && autostart_sync_err.is_none() {
        save_autostart_pref(autostart_pref.as_deref(), autostart_enabled);
    }

    let label = |text: &str, y: i32| -> Result<nwg::Label> {
        let mut control = nwg::Label::default();
        nwg::Label::builder()
            .parent(&window)
            .text(text)
            .position((22, y))
            .size((96, 24))
            .build(&mut control)?;
        Ok(control)
    };
    let input = |text: &str, y: i32, password: bool, width: i32| -> Result<nwg::TextInput> {
        let mut control = nwg::TextInput::default();
        let mut builder = nwg::TextInput::builder()
            .parent(&window)
            .text(text)
            .position((122, y))
            .size((width, 26));
        if password {
            builder = builder.password(Some('●'));
        }
        builder.build(&mut control)?;
        Ok(control)
    };

    let mut y = 20;
    let mut _server_label = None;
    let mut server_input = None;
    if !is_embedded {
        _server_label = Some(label("服务地址", y + 2)?);
        server_input = Some(input(&last_server, y, false, 344)?);
        if invited { server_input.as_ref().unwrap().set_readonly(true); }
        y += 40;
    }

    let _name_label = label("设备名称", y + 2)?;
    let name = input(&last_name, y, false, 246)?;
    let mut rename = nwg::Button::default();
    nwg::Button::builder()
        .parent(&window)
        .text("保存名称")
        .position((376, y - 1))
        .size((90, 28))
        .build(&mut rename)?;
    y += 40;

    let mut _key_label = None;
    let mut key_input = None;
    if !is_embedded && !has_bundled_token && !invited {
        _key_label = Some(label("首次接入凭证", y + 2)?);
        key_input = Some(input("", y, true, 344)?);
        y += 40;
    }

    let mut autostart_box = nwg::CheckBox::default();
    nwg::CheckBox::builder()
        .parent(&window)
        .text("开机自动启动（登录 Windows 后在托盘自动连接）")
        .position((22, y))
        .size((444, 24))
        .check_state(if autostart_enabled {
            nwg::CheckBoxState::Checked
        } else {
            nwg::CheckBoxState::Unchecked
        })
        .build(&mut autostart_box)?;
    let autostart_box = Rc::new(autostart_box);
    y += 38;

    let mut start = nwg::Button::default();
    nwg::Button::builder()
        .parent(&window)
        .text("允许主端访问")
        .position((22, y))
        .size((142, 34))
        .build(&mut start)?;
    let mut to_tray = nwg::Button::default();
    nwg::Button::builder()
        .parent(&window)
        .text("最小化到托盘")
        .position((176, y))
        .size((126, 34))
        .build(&mut to_tray)?;
    y += 48;

    let initial_msg = if invited && last_server.is_empty() {
        "此安装包未配置 HTTPS 服务地址，请联系管理员重新打包。".to_string()
    } else if first_invite {
        "确认后，主端可读写本机文件、执行命令并传输文件。仅在信任该服务端时允许访问。".to_string()
    } else if let Some(err) = autostart_sync_err {
        format!("未连接 · 开机自启设置失败：{err}")
    } else {
        "未连接 · 不允许远程访问".to_string()
    };
    let mut message = nwg::Label::default();
    nwg::Label::builder()
        .parent(&window)
        .text(&initial_msg)
        .position((22, y))
        .size((444, 52))
        .build(&mut message)?;
    let message = Rc::new(message);
    let mut notice = nwg::Notice::default();
    nwg::Notice::builder().parent(&window).build(&mut notice)?;

    let tray = Rc::new(RefCell::new(TrayIcon::new(raw_hwnd, WINDOW_TITLE)));
    let last_tip = Rc::new(RefCell::new(WINDOW_TITLE.to_string()));
    let taskbar_created_msg = unsafe {
        let name_w = to_wide_null("TaskbarCreated");
        RegisterWindowMessageW(name_w.as_ptr())
    };

    let (tx, rx) = mpsc::channel::<(usize, bool, String)>();
    let task = Rc::new(RefCell::new(None::<JoinHandle<()>>));
    let rename_task = Rc::new(RefCell::new(None::<JoinHandle<()>>));
    let generation = Rc::new(std::cell::Cell::new(0usize));
    let embedded_url = last_server.clone();

    let window_handle = window.handle;
    let start_handle = start.handle;
    let rename_handle = rename.handle;
    let to_tray_handle = to_tray.handle;
    let autostart_handle = autostart_box.handle;
    let notice_handle = notice.handle;
    let notifier = notice.sender();

    // Auto-connect immediately on startup if we have URL, name, and saved/bundled/env credential.
    let can_autoconnect = !first_invite && !last_server.is_empty()
        && !last_name.is_empty()
        && (super::has_saved_token(&last_server)
            || has_bundled_token
            || std::env::var("SHIGUANG_BOOTSTRAP_TOKEN")
                .ok()
                .is_some_and(|v| !v.trim().is_empty()));
    if can_autoconnect {
        let id = generation.get().wrapping_add(1);
        generation.set(id);
        let secret = std::env::var("SHIGUANG_BOOTSTRAP_TOKEN")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| super::bundled_bootstrap_token().map(str::to_string))
            .unwrap_or_default();
        let (tx_c, notifier_c, config_c) = (tx.clone(), notifier, config.clone());
        let url_c = last_server.clone();
        let name_c = last_name.clone();
        if let Some(ref s) = server_input {
            s.set_enabled(false);
        }
        start.set_text("停止访问");
        message.set_text("正在接入服务端…");
        tray.borrow().set_tooltip("拾光设备端 · 正在连接");
        *last_tip.borrow_mut() = "拾光设备端 · 正在连接".into();
        *task.borrow_mut() = Some(runtime.spawn(async move {
            let saved_flag = std::sync::atomic::AtomicBool::new(false);
            let result = super::worker(
                url_c.clone(),
                Some(name_c.clone()),
                false,
                Some(secret),
                |text| {
                    if text.starts_with("在线")
                        && !saved_flag.swap(true, std::sync::atomic::Ordering::Relaxed)
                    {
                        if let Some(path) = &config_c {
                            if let Some(parent) = path.parent() {
                                let _ = std::fs::create_dir_all(parent);
                            }
                            let _ = std::fs::write(path, format!("{url_c}\n{name_c}"));
                        }
                    }
                    let _ = tx_c.send((id, false, text.into()));
                    notifier_c.notice();
                },
            )
            .await;
            let text = result
                .err()
                .map_or_else(|| "已离线".into(), |err| err.to_string());
            let _ = tx_c.send((id, true, text));
            notifier_c.notice();
        }));
    }

    // Raw Win32 handler for minimize-to-tray, tray icon clicks/menu, and Explorer restart.
    let raw_handler = nwg::bind_raw_event_handler(&window_handle, 0x10001, {
        let tray = tray.clone();
        let last_tip = last_tip.clone();
        let autostart_box_ref = autostart_box.clone();
        let message_ref = message.clone();
        let autostart_pref = autostart_pref.clone();
        move |hwnd, msg, w, l| {
            if msg == WM_SYSCOMMAND && (w & 0xFFF0) == SC_MINIMIZE {
                hide_to_tray(hwnd as *mut c_void);
                return Some(0);
            }
            if taskbar_created_msg != 0 && msg == taskbar_created_msg {
                tray.borrow_mut().ensure_added(&last_tip.borrow());
                return None;
            }
            if msg == WM_APP_TRAY {
                match l {
                    WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
                        show_and_focus(hwnd as *mut c_void);
                    }
                    WM_RBUTTONUP => {
                        let checked =
                            autostart_box_ref.check_state() == nwg::CheckBoxState::Checked;
                        match show_tray_context_menu(hwnd as *mut c_void, checked) {
                            CMD_TRAY_SHOW => show_and_focus(hwnd as *mut c_void),
                            CMD_TRAY_AUTOSTART => {
                                let next = !checked;
                                match set_windows_autostart(next) {
                                    Ok(()) => {
                                        save_autostart_pref(autostart_pref.as_deref(), next);
                                        autostart_box_ref.set_check_state(if next {
                                            nwg::CheckBoxState::Checked
                                        } else {
                                            nwg::CheckBoxState::Unchecked
                                        });
                                        message_ref.set_text(if next {
                                            "已开启开机自动启动。"
                                        } else {
                                            "已关闭开机自动启动。"
                                        });
                                    }
                                    Err(err) => {
                                        message_ref.set_text(&format!("开机自启设置失败：{err}"));
                                    }
                                }
                            }
                            CMD_TRAY_EXIT => {
                                nwg::stop_thread_dispatch();
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
                return Some(0);
            }
            None
        }
    })?;

    let handler = nwg::full_bind_event_handler(&window_handle, {
        let (task, rename_task, generation) =
            (task.clone(), rename_task.clone(), generation.clone());
        let tray = tray.clone();
        let last_tip = last_tip.clone();
        move |event, _, handle| match event {
            nwg::Event::OnWindowClose if handle == window_handle => nwg::stop_thread_dispatch(),
            nwg::Event::OnNotice if handle == notice_handle => {
                for (id, finished, text) in rx.try_iter() {
                    if id != generation.get() {
                        continue;
                    }
                    if let Some(value) = text.strip_prefix("管理名称:") {
                        name.set_text(value);
                        tray.borrow()
                            .set_tooltip(&format!("拾光设备端 · {value}（在线）"));
                        continue;
                    }
                    if let Some(value) = text.strip_prefix("管理自启:") {
                        autostart_box.set_check_state(if value == "true" {
                            nwg::CheckBoxState::Checked
                        } else {
                            nwg::CheckBoxState::Unchecked
                        });
                        continue;
                    }
                    message.set_text(&text);
                    let tip = if text.starts_with("在线") {
                        format!("拾光设备端 · {}（在线）", name.text().trim())
                    } else if finished {
                        "拾光设备端 · 未连接".into()
                    } else {
                        format!("拾光设备端 · {text}")
                    };
                    tray.borrow().set_tooltip(&tip);
                    *last_tip.borrow_mut() = tip;
                    if text.starts_with("在线") {
                        if let Some(ref k) = key_input {
                            k.set_text("");
                        }
                    }
                    if finished {
                        task.borrow_mut().take();
                        if let Some(ref s) = server_input {
                            s.set_enabled(true);
                        }
                        start.set_text("允许主端访问");
                    }
                }
            }
            nwg::Event::OnButtonClick if handle == to_tray_handle => {
                if !raw_hwnd.is_null() {
                    hide_to_tray(raw_hwnd);
                }
            }
            nwg::Event::OnButtonClick if handle == autostart_handle => {
                let checked = autostart_box.check_state() == nwg::CheckBoxState::Checked;
                match set_windows_autostart(checked) {
                    Ok(()) => {
                        save_autostart_pref(autostart_pref.as_deref(), checked);
                        message.set_text(if checked {
                            "已开启开机自动启动。"
                        } else {
                            "已关闭开机自动启动。"
                        });
                    }
                    Err(err) => {
                        autostart_box.set_check_state(if checked {
                            nwg::CheckBoxState::Unchecked
                        } else {
                            nwg::CheckBoxState::Checked
                        });
                        message.set_text(&format!("开机自启设置失败：{err}"));
                    }
                }
            }
            nwg::Event::OnButtonClick if handle == start_handle => {
                generation.set(generation.get().wrapping_add(1));
                if let Some(job) = task.borrow_mut().take() {
                    job.abort();
                    if let Some(job) = rename_task.borrow_mut().take() {
                        job.abort();
                    }
                    if let Some(ref s) = server_input {
                        s.set_enabled(true);
                    }
                    start.set_text("允许主端访问");
                    message.set_text("未连接 · 不允许远程访问");
                    tray.borrow().set_tooltip("拾光设备端 · 未连接");
                    *last_tip.borrow_mut() = "拾光设备端 · 未连接".into();
                    return;
                }
                let url = server_input
                    .as_ref()
                    .map(|s| s.text().trim().to_owned())
                    .unwrap_or_else(|| embedded_url.clone());
                let device_name = name.text().trim().to_owned();
                if url.is_empty() || device_name.is_empty() {
                    message.set_text(if is_embedded {
                        "请填写设备名称。"
                    } else {
                        "请填写服务地址和设备名称。"
                    });
                    return;
                }
                if invited && !super::has_saved_token(&url) {
                    let prompt = format!("允许 {url} 的主端远程管理本机「{device_name}」？\n\n主端可以读取、修改和删除文件，传输文件并执行命令。可在拾光设备端停止访问。仅在信任管理方时选择是。");
                    let choice = nwg::modal_message(window_handle, &nwg::MessageParams {
                        title: "确认允许远程管理", content: &prompt,
                        buttons: nwg::MessageButtons::YesNo, icons: nwg::MessageIcons::Warning,
                    });
                    if !matches!(choice, nwg::MessageChoice::Yes) { return; }
                    save_autostart_pref(autostart_pref.as_deref(), autostart_box.check_state() == nwg::CheckBoxState::Checked);
                }
                let mut secret = invite.clone().or_else(|| key_input.as_ref().map(|k| k.text())).unwrap_or_default();
                if secret.trim().is_empty() {
                    secret = std::env::var("SHIGUANG_BOOTSTRAP_TOKEN")
                        .ok()
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| super::bundled_bootstrap_token().map(str::to_string))
                        .unwrap_or_default();
                }
                let (tx, notifier, id, config) =
                    (tx.clone(), notifier, generation.get(), config.clone());
                if let Some(ref s) = server_input {
                    s.set_enabled(false);
                }
                start.set_text("停止访问");
                message.set_text("正在接入服务端…");
                tray.borrow().set_tooltip("拾光设备端 · 正在连接");
                *last_tip.borrow_mut() = "拾光设备端 · 正在连接".into();
                *task.borrow_mut() = Some(runtime.spawn(async move {
                    let saved = std::sync::atomic::AtomicBool::new(false);
                    let result = super::worker(
                        url.clone(),
                        Some(device_name.clone()),
                        false,
                        Some(secret),
                        |text| {
                            if text.starts_with("在线")
                                && !saved.swap(true, std::sync::atomic::Ordering::Relaxed)
                            {
                                if let Some(path) = &config {
                                    if let Some(parent) = path.parent() {
                                        let _ = std::fs::create_dir_all(parent);
                                    }
                                    let _ = std::fs::write(path, format!("{url}\n{device_name}"));
                                }
                            }
                            let _ = tx.send((id, false, text.into()));
                            notifier.notice();
                        },
                    )
                    .await;
                    let text = result
                        .err()
                        .map_or_else(|| "已离线".into(), |err| err.to_string());
                    let _ = tx.send((id, true, text));
                    notifier.notice();
                }));
            }
            nwg::Event::OnButtonClick if handle == rename_handle => {
                if rename_task
                    .borrow()
                    .as_ref()
                    .is_some_and(|job| !job.is_finished())
                {
                    return;
                }
                let url = server_input
                    .as_ref()
                    .map(|s| s.text().trim().to_owned())
                    .unwrap_or_else(|| embedded_url.clone());
                let device_name = name.text().trim().to_owned();
                if url.is_empty() || device_name.is_empty() {
                    message.set_text(if is_embedded {
                        "请填写设备名称。"
                    } else {
                        "请填写服务地址和设备名称。"
                    });
                    return;
                }
                let (tx, notifier, id, config) =
                    (tx.clone(), notifier, generation.get(), config.clone());
                *rename_task.borrow_mut() = Some(runtime.spawn(async move {
                    let result =
                        super::worker(url.clone(), Some(device_name.clone()), true, None, |_| {})
                            .await;
                    let text = match result {
                        Ok(()) => {
                            if let Some(path) = &config {
                                if let Some(parent) = path.parent() {
                                    let _ = std::fs::create_dir_all(parent);
                                }
                                let _ = std::fs::write(path, format!("{url}\n{device_name}"));
                            }
                            "名称已保存，主端刷新后可见。".into()
                        }
                        Err(err) => err.to_string(),
                    };
                    let _ = tx.send((id, false, text));
                    notifier.notice();
                }));
            }
            _ => (),
        }
    });

    nwg::dispatch_thread_events();
    let _ = nwg::unbind_raw_event_handler(&raw_handler);
    nwg::unbind_event_handler(&handler);
    if let Some(job) = task.borrow_mut().take() {
        job.abort();
    }
    if let Some(job) = rename_task.borrow_mut().take() {
        job.abort();
    }
    Ok(())
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use super::*;

    #[test]
    fn notify_icon_data_w_size_matches_win64_sdk() {
        assert_eq!(std::mem::size_of::<NotifyIconDataW>(), 976);
    }
}
