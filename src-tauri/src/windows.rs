use tauri::{AppHandle, Emitter, LogicalPosition, LogicalSize, Manager, WebviewUrl, WebviewWindowBuilder};

const CHAT_W: f64 = 400.0;
const CHAT_H: f64 = 620.0;
const BALL: f64 = 76.0;

pub fn toggle_chat(app: &AppHandle) {
    if let Some(chat) = app.get_webview_window("chat") {
        if chat.is_visible().unwrap_or(false) {
            let _ = chat.hide();
        } else {
            show_chat(app);
        }
    }
}

pub fn show_chat(app: &AppHandle) {
    if let Some(chat) = app.get_webview_window("chat") {
        position_chat_near_ball(app);
        let _ = chat.show();
        let _ = chat.unminimize();
        let _ = chat.set_focus();
    }
}

/// 聚焦指定聊天窗口（支持主窗 "chat" 及独立窗口 "chat-2" / "chat-3" ...）。
pub fn focus_chat_window(app: &AppHandle, label: &str) -> bool {
    if label == "chat" {
        show_chat(app);
        return true;
    }
    if let Some(win) = app.get_webview_window(label) {
        let _ = win.show();
        let _ = win.unminimize();
        let _ = win.set_focus();
        return true;
    }
    false
}

/// 聚焦某个会话对应的聊天窗口；未找到独立窗口时回退到主聊天窗。
pub fn show_chat_for_session(app: &AppHandle, session_id: i64) {
    if session_id > 0 {
        if let Some(state) = app.try_state::<crate::AppState>() {
            if let Some(label) = state.chat_windows.window_for_session(session_id) {
                if focus_chat_window(app, &label) {
                    return;
                }
            }
        }
    }
    show_chat(app);
}

/// 打开一个新的独立聊天窗口（与主聊天窗功能完全一致，绑定独立会话，支持并行对话）。
/// 若传入的 `target_session_id` 已在其他窗口打开，则直接聚焦该窗口而不重复打开，避免同会话冲突。
pub fn open_new_chat_window(
    app: &AppHandle,
    from_label: Option<&str>,
    target_session_id: Option<i64>,
) -> Result<crate::chat_windows::ChatWindowInfo, String> {
    let state = app.state::<crate::AppState>();
    // 确保主窗 "chat" 已在注册表中记录其当前会话，使多窗口彼此感知完整。
    if state.chat_windows.session_for_window("chat").is_none() {
        if let Ok(main_sid) = state.db.current_session_id() {
            let _ = state.chat_windows.bind_window("chat", main_sid);
        }
    }

    let session_id = match target_session_id {
        Some(sid) => {
            if let Some(existing_label) = state.chat_windows.window_for_session(sid) {
                if focus_chat_window(app, &existing_label) {
                    if let Some(info) = state
                        .chat_windows
                        .list_windows(&state.db)
                        .into_iter()
                        .find(|w| w.label == existing_label)
                    {
                        return Ok(info);
                    }
                }
            }
            sid
        }
        None => state.db.create_session().map_err(|e| e.to_string())?,
    };

    let (label, idx) = state.chat_windows.allocate_secondary();
    if let Err(other) = state.chat_windows.bind_window(&label, session_id) {
        focus_chat_window(app, &other);
        return Err(format!(
            "该会话已在{}中打开，已为你切换到对应窗口",
            crate::chat_windows::ChatWindowRegistry::window_title_for(&other)
        ));
    }

    let url = WebviewUrl::App(format!("/#/chat?session_id={session_id}").into());
    let mut builder = WebviewWindowBuilder::new(app, label.clone(), url)
        .title(format!("拾光 · 窗口 {idx}"))
        .inner_size(CHAT_W, CHAT_H)
        .min_inner_size(360.0, 480.0)
        .decorations(false)
        .transparent(true)
        .always_on_top(true)
        .resizable(true)
        .skip_taskbar(false);

    // 紧挨来源窗口错位展开，既不盖住原窗口也方便左右对照。
    let anchor = from_label
        .and_then(|l| app.get_webview_window(l))
        .or_else(|| app.get_webview_window("chat"));
    if let Some(ref_win) = anchor {
        if let Ok(pos) = ref_win.outer_position() {
            let scale = ref_win.scale_factor().unwrap_or(1.0);
            let rp: LogicalPosition<f64> = pos.to_logical(scale);
            let step = ((idx.saturating_sub(1)) % 5) as f64;
            let mut x = rp.x - CHAT_W - 14.0;
            let mut y = rp.y + step * 24.0;
            if let Ok(Some(mon)) = ref_win.current_monitor() {
                let ms: LogicalSize<f64> = mon.size().to_logical(scale);
                let mp: LogicalPosition<f64> = mon.position().to_logical(scale);
                // 左侧放不下时放到右侧，再放不下则在屏幕内错位叠放
                if x < mp.x {
                    x = rp.x + CHAT_W + 14.0;
                }
                if x + CHAT_W > mp.x + ms.width {
                    x = (rp.x + 32.0 * (step + 1.0)).clamp(mp.x, (mp.x + ms.width - CHAT_W).max(mp.x));
                }
                y = y.clamp(mp.y, (mp.y + ms.height - CHAT_H).max(mp.y));
            }
            builder = builder.position(x, y);
        } else {
            builder = builder.center();
        }
    } else {
        builder = builder.center();
    }

    let window = match builder.build() {
        Ok(w) => w,
        Err(e) => {
            state.chat_windows.unregister_window(&label);
            return Err(format!("创建聊天窗口失败: {e}"));
        }
    };
    let _ = window.set_focus();
    let _ = app.emit("sessions-changed", ());
    let _ = app.emit("chat-windows-changed", ());

    state
        .chat_windows
        .list_windows(&state.db)
        .into_iter()
        .find(|w| w.label == label)
        .ok_or_else(|| "窗口已创建但未能读取状态".to_string())
}

fn position_chat_near_ball(app: &AppHandle) {
    let (Some(ball), Some(chat)) = (
        app.get_webview_window("floatball"),
        app.get_webview_window("chat"),
    ) else {
        return;
    };
    let Ok(pos) = ball.outer_position() else {
        return;
    };
    let scale = ball.scale_factor().unwrap_or(1.0);
    let bp: LogicalPosition<f64> = pos.to_logical(scale);
    let ball_width = ball.outer_size().map(|s| s.to_logical::<f64>(scale).width).unwrap_or(BALL);
    let mut x = bp.x + ball_width / 2.0 + BALL / 2.0 - CHAT_W;
    let mut y = bp.y - CHAT_H - 14.0;
    if let Ok(Some(mon)) = ball.current_monitor() {
        let ms: LogicalSize<f64> = mon.size().to_logical(scale);
        let mp: LogicalPosition<f64> = mon.position().to_logical(scale);
        // 悬浮球上方放不下时，改放到球下方
        if y < mp.y {
            y = bp.y + BALL + 14.0;
        }
        x = x.clamp(mp.x, (mp.x + ms.width - CHAT_W).max(mp.x));
        y = y.clamp(mp.y, (mp.y + ms.height - CHAT_H).max(mp.y));
    }
    let _ = chat.set_position(LogicalPosition::new(x, y));
}

pub fn open_main(app: &AppHandle) {
    if let Some(main) = app.get_webview_window("main") {
        let _ = main.show();
        let _ = main.unminimize();
        let _ = main.set_focus();
    }
}

pub fn show_delegation(app: &AppHandle, id: &str) -> tauri::Result<()> {
    let label = format!("delegation-{id}");
    if let Some(window) = app.get_webview_window(&label) {
        window.show()?;
        window.unminimize()?;
        window.set_focus()?;
        return Ok(());
    }
    let url = WebviewUrl::App(format!("/#/delegation?id={id}").into());
    let window = WebviewWindowBuilder::new(app, label, url)
        .title("拾光 · 委托任务")
        .inner_size(430.0, 650.0)
        .min_inner_size(360.0, 480.0)
        .decorations(false)
        .transparent(true)
        .always_on_top(true)
        .resizable(true)
        .center()
        .build()?;
    window.set_focus()?;
    Ok(())
}

/// 外派运行窗口：不抢焦点、不置顶，用户可随时打开查看或插话。
pub fn show_agent_run(app: &AppHandle, id: &str) -> tauri::Result<()> {
    let label = format!("agent-run-{id}");
    if let Some(window) = app.get_webview_window(&label) {
        window.show()?;
        window.unminimize()?;
        return Ok(());
    }
    let url = WebviewUrl::App(format!("/#/agent-run?id={id}").into());
    WebviewWindowBuilder::new(app, label, url)
        .title("拾光 · 外派任务")
        .inner_size(460.0, 680.0)
        .min_inner_size(360.0, 480.0)
        .decorations(false)
        .transparent(true)
        .resizable(true)
        .focused(false)
        .center()
        .build()?;
    Ok(())
}

/// 提醒弹窗：定位到屏幕右下角（贴着工作区边缘），置顶展示
pub fn show_reminder(app: &AppHandle) {
    let Some(win) = app.get_webview_window("reminder") else {
        return;
    };
    if let (Ok(size), Ok(Some(mon))) = (win.outer_size(), win.current_monitor()) {
        let scale = win.scale_factor().unwrap_or(1.0);
        let ws: LogicalSize<f64> = mon.size().to_logical(scale);
        let mp: LogicalPosition<f64> = mon.position().to_logical(scale);
        let wl: LogicalSize<f64> = size.to_logical(scale);
        // 留出任务栏高度的安全边距
        let x = mp.x + ws.width - wl.width - 16.0;
        let y = mp.y + ws.height - wl.height - 56.0;
        let _ = win.set_position(LogicalPosition::new(x, y));
    }
    let _ = win.show();
    let _ = win.set_focus();
}

pub fn hide_chat(app: &AppHandle) {
    if let Some(chat) = app.get_webview_window("chat") {
        let _ = chat.hide();
    }
}

pub fn hide_chat_window(app: &AppHandle, label: &str) {
    if label == "chat" {
        hide_chat(app);
    } else if let Some(win) = app.get_webview_window(label) {
        let _ = win.close();
    }
}

/// 悬浮球可见形状（逻辑像素，相对窗口左上角）。
/// 原生窗口固定 160×76 且透明，透明部分不该挡鼠标。
/// 早先用 SetWindowRgn 裁窗口，但透明窗口裁区域后，后面窗口变化时透明部分不重绘，
/// 会留下别的窗口的残影；现在改为后台跟踪鼠标：鼠标不在球上时让整个窗口点击穿透。
#[cfg(windows)]
static FLOATBALL_SHAPE: std::sync::Mutex<Option<(f64, f64, f64, f64, bool)>> = std::sync::Mutex::new(None);

/// shape: "circle" 圆球；"left"/"right" 贴边胶囊（按矩形判断）。
#[cfg(windows)]
pub fn set_floatball_region(app: &AppHandle, x: f64, y: f64, w: f64, h: f64, shape: &str) -> Result<(), String> {
    let circle = match shape {
        "circle" => true,
        "left" | "right" => false,
        _ => return Err(format!("未知形状: {shape}")),
    };
    let first = {
        let mut guard = FLOATBALL_SHAPE.lock().map_err(|e| e.to_string())?;
        let first = guard.is_none();
        *guard = Some((x, y, w, h, circle));
        first
    };
    if first {
        let app = app.clone();
        std::thread::spawn(move || floatball_hit_loop(app));
    }
    Ok(())
}

/// 排除桌面壁纸与任务栏等系统外壳窗口，避免点桌面时误判为全屏应用。
fn is_ignored_shell_class(class_name: &str) -> bool {
    matches!(
        class_name,
        "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "NotifyIconOverflowWindow"
    )
}

/// 纯计算判断：给定前景窗口可视矩形、所在显示器矩形与工作区、最大化/标题栏状态，
/// 判断当前前景窗口是否处于全屏状态（如浏览器全屏看视频、播放器全屏、全屏游戏/PPT）。
fn is_fullscreen_metrics(
    win_rect: (i32, i32, i32, i32),
    mon_rect: (i32, i32, i32, i32),
    work_rect: (i32, i32, i32, i32),
    is_zoomed: bool,
    has_caption: bool,
) -> bool {
    let (wl, wt, wr, wb) = win_rect;
    let (ml, mt, mr, mb) = mon_rect;
    let (kl, kt, kr, kb) = work_rect;
    // 允许 1px 容差（部分高分屏缩放或播放器边界会差 1px）
    let covers_monitor = wl <= ml + 1 && wt <= mt + 1 && wr >= mr - 1 && wb >= mb - 1;
    if !covers_monitor {
        return false;
    }
    // 任务栏可见时，正常最大化窗口只会占满 work_rect，盖住整块 monitor_rect（含任务栏）即一定是全屏
    let taskbar_visible = (kl - ml).abs() > 4
        || (kt - mt).abs() > 4
        || (mr - kr).abs() > 4
        || (mb - kb).abs() > 4;
    if taskbar_visible {
        return true;
    }
    // 任务栏自动隐藏时，排除带标准标题栏的普通最大化窗口
    !(is_zoomed && has_caption)
}

/// 检测悬浮球所在显示器上当前前景窗口是否为其他软件的全屏窗口。
#[cfg(windows)]
fn is_foreground_fullscreen_on_monitor(ball_hwnd: windows_sys::Win32::Foundation::HWND) -> bool {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetClassNameW, GetDesktopWindow, GetForegroundWindow, GetShellWindow, GetWindowLongW,
        GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindowVisible, IsZoomed, GWL_STYLE,
        WS_CAPTION,
    };

    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_null() || fg == ball_hwnd || fg == GetDesktopWindow() || fg == GetShellWindow() {
            return false;
        }
        if IsWindowVisible(fg) == 0 || IsIconic(fg) != 0 {
            return false;
        }
        // 拾光自身窗口（聊天窗/主窗等）激活时不压低悬浮球
        let mut fg_pid: u32 = 0;
        GetWindowThreadProcessId(fg, &mut fg_pid);
        if fg_pid == std::process::id() {
            return false;
        }

        let mut class_buf = [0u16; 128];
        let class_len = GetClassNameW(fg, class_buf.as_mut_ptr(), class_buf.len() as i32);
        if class_len > 0 {
            let class_name = String::from_utf16_lossy(&class_buf[..class_len as usize]);
            if is_ignored_shell_class(&class_name) {
                return false;
            }
        }

        let fg_mon = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
        let ball_mon = MonitorFromWindow(ball_hwnd, MONITOR_DEFAULTTONEAREST);
        if fg_mon.is_null() || fg_mon != ball_mon {
            return false;
        }

        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            rcMonitor: RECT { left: 0, top: 0, right: 0, bottom: 0 },
            rcWork: RECT { left: 0, top: 0, right: 0, bottom: 0 },
            dwFlags: 0,
        };
        if GetMonitorInfoW(fg_mon, &mut mi) == 0 {
            return false;
        }

        // 优先取 DWM 真实可视边界（剔除 Win10/11 不可见阴影边框），失败时回退 GetWindowRect
        let mut fg_rc = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        let dwm_ok = DwmGetWindowAttribute(
            fg,
            DWMWA_EXTENDED_FRAME_BOUNDS as u32,
            (&mut fg_rc as *mut RECT).cast(),
            std::mem::size_of::<RECT>() as u32,
        ) == 0;
        if !dwm_ok && GetWindowRect(fg, &mut fg_rc) == 0 {
            return false;
        }

        let style = GetWindowLongW(fg, GWL_STYLE) as u32;
        let has_caption = (style & WS_CAPTION) == WS_CAPTION;
        let zoomed = IsZoomed(fg) != 0;

        is_fullscreen_metrics(
            (fg_rc.left, fg_rc.top, fg_rc.right, fg_rc.bottom),
            (mi.rcMonitor.left, mi.rcMonitor.top, mi.rcMonitor.right, mi.rcMonitor.bottom),
            (mi.rcWork.left, mi.rcWork.top, mi.rcWork.right, mi.rcWork.bottom),
            zoomed,
            has_caption,
        )
    }
}

/// 切换悬浮球置顶状态：全屏避让时取消置顶并沉底（不抢焦点）；退出全屏后恢复置顶。
#[cfg(windows)]
fn set_floatball_topmost_suppressed(
    ball_hwnd: windows_sys::Win32::Foundation::HWND,
    suppressed: bool,
) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SetWindowPos, HWND_BOTTOM, HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE,
        SWP_NOSIZE,
    };
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    unsafe {
        if suppressed {
            SetWindowPos(ball_hwnd, HWND_NOTOPMOST, 0, 0, 0, 0, flags);
            SetWindowPos(ball_hwnd, HWND_BOTTOM, 0, 0, 0, 0, flags);
        } else {
            SetWindowPos(ball_hwnd, HWND_TOPMOST, 0, 0, 0, 0, flags);
        }
    }
}

#[cfg(windows)]
fn floatball_hit_loop(app: AppHandle) {
    use windows_sys::Win32::Foundation::{POINT, RECT};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetCursorPos, GetWindowLongW, GetWindowRect, GWL_EXSTYLE, WS_EX_TOPMOST,
    };
    let mut ignoring = false;
    let mut fullscreen_suppressed = false;
    let mut tick: u32 = 0;
    loop {
        std::thread::sleep(std::time::Duration::from_millis(20));
        tick = tick.wrapping_add(1);
        let Some(win) = app.get_webview_window("floatball") else { return };
        let Ok(hwnd) = win.hwnd() else { continue };
        let raw_hwnd = hwnd.0 as windows_sys::Win32::Foundation::HWND;
        let Some((x, y, w, h, circle)) = FLOATBALL_SHAPE.lock().ok().and_then(|g| *g) else { continue };
        // 按住左键（正在拖动/点击）时保持可交互且不触发全屏压低，避免拖到一半异常
        let dragging = is_pointer_down() && !ignoring;
        if dragging {
            continue;
        }
        // 每 160ms 检测一次前景窗口是否全屏（看视频/游戏等），全屏时自动退到后方不遮挡画面
        if tick % 8 == 0 {
            let should_suppress = is_foreground_fullscreen_on_monitor(raw_hwnd);
            if should_suppress != fullscreen_suppressed {
                fullscreen_suppressed = should_suppress;
                set_floatball_topmost_suppressed(raw_hwnd, fullscreen_suppressed);
                if fullscreen_suppressed && !ignoring {
                    ignoring = true;
                    let _ = win.set_ignore_cursor_events(true);
                }
            } else if fullscreen_suppressed {
                // 防止期间被其他操作重新置顶，兜底压回后方
                let ex = unsafe { GetWindowLongW(raw_hwnd, GWL_EXSTYLE) as u32 };
                if (ex & WS_EX_TOPMOST) != 0 {
                    set_floatball_topmost_suppressed(raw_hwnd, true);
                }
            }
        }
        if fullscreen_suppressed {
            if !ignoring {
                ignoring = true;
                let _ = win.set_ignore_cursor_events(true);
            }
            continue;
        }
        let mut pt = POINT { x: 0, y: 0 };
        let mut rc = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        if unsafe { GetCursorPos(&mut pt) } == 0 || unsafe { GetWindowRect(raw_hwnd, &mut rc) } == 0 {
            continue;
        }
        let s = win.scale_factor().unwrap_or(1.0);
        let px = (pt.x - rc.left) as f64 / s;
        let py = (pt.y - rc.top) as f64 / s;
        let pad = 1.0;
        let inside = if circle {
            let (cx, cy, r) = (x + w / 2.0, y + h / 2.0, w.min(h) / 2.0 + pad);
            (px - cx).powi(2) + (py - cy).powi(2) <= r * r
        } else {
            px >= x - pad && px <= x + w + pad && py >= y - pad && py <= y + h + pad
        };
        if inside == ignoring {
            ignoring = !inside;
            let _ = win.set_ignore_cursor_events(ignoring);
        }
    }
}

/// 判断鼠标左键当前是否处于按下状态，用于避免拖动悬浮球/胶囊停顿时误触发贴边回弹。
#[cfg(windows)]
pub fn is_pointer_down() -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
    unsafe { GetAsyncKeyState(VK_LBUTTON as i32) as u16 & 0x8000 != 0 }
}

#[cfg(not(windows))]
pub fn is_pointer_down() -> bool {
    false
}

#[cfg(not(windows))]
pub fn set_floatball_region(_: &AppHandle, _: f64, _: f64, _: f64, _: f64, _: &str) -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_maximized_window_with_taskbar_is_not_fullscreen() {
        let mon = (0, 0, 2560, 1600);
        let work = (0, 0, 2560, 1528);
        assert!(!is_fullscreen_metrics((0, 0, 2560, 1528), mon, work, true, true));
    }

    #[test]
    fn video_fullscreen_covering_monitor_is_detected() {
        let mon = (0, 0, 2560, 1600);
        let work = (0, 0, 2560, 1528);
        // 浏览器 HTML5 视频全屏 / F11 / 播放器全屏
        assert!(is_fullscreen_metrics((0, 0, 2560, 1600), mon, work, false, false));
        // 即使部分播放器保留最大化标记，只要盖住任务栏区域也算全屏
        assert!(is_fullscreen_metrics((0, 0, 2560, 1600), mon, work, true, true));
    }

    #[test]
    fn autohide_taskbar_distinguishes_maximized_from_fullscreen() {
        let mon = (0, 0, 1920, 1080);
        let work = (0, 0, 1920, 1078);
        // 自动隐藏任务栏时，带标题栏的普通最大化窗口不算全屏
        assert!(!is_fullscreen_metrics((0, 0, 1920, 1080), mon, work, true, true));
        // 去掉标题栏的视频/游戏全屏算全屏
        assert!(is_fullscreen_metrics((0, 0, 1920, 1080), mon, work, false, false));
        assert!(is_fullscreen_metrics((0, 0, 1920, 1080), mon, work, true, false));
    }

    #[test]
    fn shell_desktop_classes_are_ignored() {
        assert!(is_ignored_shell_class("Progman"));
        assert!(is_ignored_shell_class("WorkerW"));
        assert!(is_ignored_shell_class("Shell_TrayWnd"));
        assert!(!is_ignored_shell_class("Chrome_WidgetWin_1"));
    }
}
