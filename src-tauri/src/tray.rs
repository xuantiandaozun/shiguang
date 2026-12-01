use tauri::menu::{MenuBuilder, MenuItemBuilder};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::AppHandle;

pub fn create_tray(app: &AppHandle) -> tauri::Result<()> {
    let show_chat = MenuItemBuilder::with_id("show_chat", "打开聊天窗").build(app)?;
    let new_chat_window = MenuItemBuilder::with_id("new_chat_window", "新建聊天窗口").build(app)?;
    let open_main = MenuItemBuilder::with_id("open_main", "打开主窗口").build(app)?;
    let quit = MenuItemBuilder::with_id("quit", "退出拾光").build(app)?;

    let menu = MenuBuilder::new(app)
        .items(&[&show_chat, &new_chat_window, &open_main])
        .separator()
        .item(&quit)
        .build()?;

    TrayIconBuilder::with_id("main-tray")
        .tooltip("拾光 · AI 桌面助手")
        .icon(app.default_window_icon().unwrap().clone())
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "show_chat" => crate::windows::show_chat(app),
            "new_chat_window" => {
                let handle = app.clone();
                tauri::async_runtime::spawn(async move {
                    if let Err(e) = crate::windows::open_new_chat_window(&handle, Some("chat"), None) {
                        log::warn!("托盘新建聊天窗口失败: {e}");
                    }
                });
            }
            "open_main" => crate::windows::open_main(app),
            "quit" => {
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                crate::windows::toggle_chat(tray.app_handle());
            }
        })
        .build(app)?;
    Ok(())
}
