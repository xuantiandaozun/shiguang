// 部分模块仍有较深的 json! 结构（如设置、外派），保留较高的宏递归上限。
#![recursion_limit = "256"]

pub mod agents;
pub mod applets;
pub mod ask_user;
pub mod bg_jobs;
pub mod browser;
pub mod builtin_skills;
pub mod chat_queue;
pub mod chat_windows;
pub mod cli_json;
pub mod clipboard;
pub mod cloud;
pub mod commands;
pub mod compact;
pub mod context_menu;
pub mod databases;
pub mod db;
pub mod delegation;
pub mod desktop;
pub mod device_tools;
pub mod file_index;
pub mod llm;
pub mod lookup_cache;
pub mod machine;
pub mod mcp_bridge;
pub mod ntfs_helper;
pub mod ntfs_usn;
pub mod ocr;
pub mod office;
pub mod organizer;
pub mod plugins;
pub mod reader;
pub mod recorder;
pub mod repeat_guard;
pub mod retention;
pub mod reveal;
pub mod session_todo;
pub mod server_tools;
pub mod servers;
pub mod skills;
pub mod startup_tasks;
pub mod system_one;
pub mod tasks;
pub mod tempfs;
pub mod todo;
pub mod tray;
pub mod web;
pub mod windows;
pub mod workspace_cli;
pub mod workspaces;
pub mod writer;

use std::sync::atomic::AtomicBool;
use tauri::Manager;

pub struct AppState {
    pub db: db::Db,
    pub servers: servers::ServerHub,
    pub databases: databases::DatabaseHub,
    /// 托盘「暂停自动整理」开关；true 时 watcher 不做任何自动移动
    pub auto_paused: AtomicBool,
    /// 是否有任意聊天会话正在运行（兼容调度器与旧接口）
    pub chat_busy: AtomicBool,
    /// 每个会话独立的取消令牌；多聊天窗口并发运行时互不干扰
    pub chat_cancels: std::sync::Mutex<std::collections::HashMap<i64, tokio_util::sync::CancellationToken>>,
    /// AI 忙时的追问与后台事件队列（按 session_id 隔离）
    pub chat_queue: chat_queue::ChatQueue,
    /// 多聊天窗口注册表与独占型资源防冲突协调器
    pub chat_windows: chat_windows::ChatWindowRegistry,
    /// 浏览器操作统一入口（扩展桥 / CDP）
    pub browser: browser::Hub,
    /// 本地 OCR（PaddleOCR），首次识别时懒加载模型
    pub ocr: ocr::OcrEngine,
    /// 后台命令任务管理器（输出落日志文件，不占对话上下文）
    pub tasks: tasks::TaskManager,
    /// 通用后台异步工具任务管理器（如全盘空间汇总、索引查询等耗时工具）
    pub bg_jobs: bg_jobs::BgJobHub,
    /// 持久化文件元数据索引（简化版 Everything）
    pub file_index: file_index::FileIndex,
    /// Agent Skills（app_data/skills/）
    pub skills: skills::SkillStore,
    /// 外部 CLI/API 的稳定对照数据缓存
    pub lookup_cache: lookup_cache::LookupCache,
    /// 聊天内待确认的选择题（ask_user 工具）
    pub ask_user: ask_user::AskUserHub,
    /// 当前这次任务的进度清单（todo_write；与提醒待办分表）
    pub session_todos: session_todo::SessionTodoHub,
    /// 后台子代理任务
    pub subagents: llm::subagent::SubagentHub,
    pub delegations: delegation::DelegationHub,
    /// 外派给 Claude Code / Codex 的编码任务
    pub agents: agents::AgentHub,
    /// 操作录屏（录制会话与导出）
    pub recorder: recorder::RecorderHub,
    /// 服务端模式（数据同步、自部署、远程委托、外部 CLI 与双端定时调度）
    pub cloud: cloud::CloudHub,
    /// 开机自动后台执行任务协调器
    pub startup_tasks: startup_tasks::StartupTaskHub,
}

pub fn notify_user(app: &tauri::AppHandle, title: &str, body: &str) {
    use tauri_plugin_notification::NotificationExt;
    if let Err(e) = app.notification().builder().title(title).body(body).show() {
        log::warn!("发送系统通知失败: {}", e);
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    env_logger::init();
    // WebView2 默认走系统代理；开着 Clash/V2ray 时内置页面地址 tauri.localhost
    // 不在代理绕过列表里，会被送进代理导致"拒绝连接"。本窗口只加载本地资源，直接禁用代理。
    // 追加而非覆盖，保留外部传入额外参数的能力（如远程调试）。
    #[cfg(target_os = "windows")]
    {
        let existing = std::env::var("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS").unwrap_or_default();
        if !existing.contains("--no-proxy-server") {
            let merged = if existing.is_empty() {
                "--no-proxy-server".to_string()
            } else {
                format!("{} --no-proxy-server", existing)
            };
            std::env::set_var("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS", merged);
        }
    }
    tauri::Builder::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            if context_menu::handle_cli_args(app, &args, false) {
                return;
            }
            if let Some(req) = applets::parse_launch_args(args) {
                applets::dispatch_launch(app.clone(), req, false);
            } else {
                windows::show_chat(app);
            }
        }))
        .plugin(
            tauri_plugin_window_state::Builder::default()
                .with_state_flags(
                    tauri_plugin_window_state::StateFlags::all()
                        ^ tauri_plugin_window_state::StateFlags::VISIBLE,
                )
                // 悬浮球由前端自主管理尺寸、贴边胶囊与位置持久化；截图选区、服务器/终端/SFTP/独立聊天窗按自身策略打开
                .with_denylist(&["capture-overlay", "floatball"])
                .with_filter(|label| {
                    label != "floatball"
                        && label != "capture-overlay"
                        && label != "applet-servers-servers"
                        && !label.starts_with("applet-servers-servers-")
                        && !label.starts_with("terminal-")
                        && !label.starts_with("sftp-")
                        && !label.starts_with("chat-")
                })
                .build(),
        )
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec![]),
        ))
        .on_window_event(|window, event| match event {
            tauri::WindowEvent::CloseRequested { api, .. } => {
                let label = window.label();
                if label == "main" || label == "chat" {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
            tauri::WindowEvent::Destroyed => {
                let label = window.label();
                if label.starts_with("chat-") {
                    if let Some(state) = window.app_handle().try_state::<AppState>() {
                        state.chat_windows.unregister_window(label);
                    }
                    let _ = tauri::Emitter::emit(window.app_handle(), "chat-windows-changed", ());
                }
            }
            _ => {}
        })
        .setup(|app| {
            let app_dir = app
                .path()
                .app_data_dir()
                .unwrap_or_else(|_| std::path::PathBuf::from("."));
            std::fs::create_dir_all(&app_dir)?;
            let _ = std::fs::create_dir_all(tempfs::temp_dir_in(&app_dir));
            let db = db::Db::new(&app_dir.join("deskhelper.db"))?;
            db.recover_delegations()?;
            db.recover_agent_runs()?;
            // 插件：内置插件（程序目录/plugins）+ 用户插件（app_data/plugins），启停覆盖存在设置表。
            let safe_mode = plugins::boot::begin(&app_dir);
            plugins::host().configure(app_dir.join("plugins"), plugins::settings::load_overrides(&db), safe_mode);
            if let Err(e) = llm::tools::seed_registry(&db) {
                log::warn!("初始化动态工具注册表失败，将使用代码内置定义: {e}");
            }
            let paused = db
                .get_setting("auto_organize_paused")
                .ok()
                .flatten()
                .map(|v| v == "true")
                .unwrap_or(false);
            app.manage(AppState {
                servers: servers::ServerHub::new(&app_dir)?,
                databases: databases::DatabaseHub::new(&app_dir)?,
                db,
                auto_paused: AtomicBool::new(paused),
                chat_busy: AtomicBool::new(false),
                chat_cancels: std::sync::Mutex::new(std::collections::HashMap::new()),
                chat_queue: chat_queue::ChatQueue::default(),
                chat_windows: chat_windows::ChatWindowRegistry::new(),
                browser: browser::Hub::spawn(&app_dir),
                ocr: ocr::OcrEngine::new(&app_dir),
                tasks: tasks::TaskManager::new(&app_dir),
                bg_jobs: bg_jobs::BgJobHub::new(),
                file_index: file_index::FileIndex::new(&app_dir)?,
                skills: skills::SkillStore::new(&app_dir),
                lookup_cache: lookup_cache::LookupCache::new(&app_dir),
                ask_user: ask_user::AskUserHub::new(),
                session_todos: session_todo::SessionTodoHub::new(),
                subagents: llm::subagent::SubagentHub::new(),
                delegations: delegation::DelegationHub::default(),
                agents: agents::AgentHub::default(),
                recorder: recorder::RecorderHub::default(),
                cloud: cloud::CloudHub::default(),
                startup_tasks: startup_tasks::StartupTaskHub::default(),
            });
            {
                // 插件变化：补齐注册表、同步 MCP 服务、通知前端刷新界面。
                let handle = app.handle().clone();
                plugins::host().on_change(move |snapshot| {
                    if let Some(state) = handle.try_state::<AppState>() {
                        if let Err(e) = llm::tools::seed_registry(&state.db) {
                            log::warn!("插件重载后更新工具注册表失败: {e}");
                        }
                    }
                    plugins::mcp::sync(snapshot);
                    let _ = tauri::Emitter::emit(&handle, "plugins-changed", snapshot.generation);
                });
                plugins::mcp::sync(&plugins::snapshot());
                let dirs = plugins::host().dirs();
                let roots: Vec<_> = [dirs.builtin, dirs.user].into_iter().flatten().collect();
                if let Some(watcher) = plugins::watch::spawn(roots) {
                    // 监听器需要在整个进程生命周期内存活。
                    std::mem::forget(watcher);
                }
            }
            mcp_bridge::spawn(app.handle().clone(), &app_dir);
            // 每次进程启动开空白会话（已有空会话则复用），与聊天窗欢迎态一致。
            {
                let state = app.state::<AppState>();
                match state.db.start_fresh_session_if_needed() {
                    Ok(sid) => {
                        let _ = state.chat_windows.bind_window("chat", sid);
                    }
                    Err(e) => {
                        log::warn!("启动时创建新会话失败: {}", e);
                    }
                }
            }
            // Catch up NTFS changes that occurred while the app was closed.
            // This runs in the background; the previous index remains searchable.
            app.state::<AppState>().file_index.recover_usn_async();
            // 旧版「工作流经验」一次性迁成外部 Skills
            {
                let state = app.state::<AppState>();
                if let Err(e) = state.skills.migrate_workflows(&state.db) {
                    log::warn!("工作流迁移失败: {}", e);
                }
            }
            if let Err(e) = browser::ensure_extension_unpacked(&app.handle()) {
                log::warn!("准备浏览器扩展失败: {e}");
            }
            if let Err(e) = recorder::screenshot::apply_hotkey(app.handle()) {
                log::warn!("注册全局快捷键失败: {e:#}");
            }
            context_menu::sync(app.handle());
            tray::create_tray(app.handle())?;
            todo::scheduler::spawn(app.handle().clone());
            cloud::spawn_background(app.handle().clone());
            startup_tasks::spawn_on_startup(app.handle().clone());
            // 若通过右键菜单（--cloud-upload ...）或桌面小程序快捷方式（--open ...）冷启动，初始化完毕后直达目标窗口
            let cold_args: Vec<String> = std::env::args().collect();
            if !context_menu::handle_cli_args(app.handle(), &cold_args, true) {
                if let Some(req) = applets::parse_launch_args(&cold_args) {
                    applets::dispatch_launch(app.handle().clone(), req, true);
                }
            }
            // Desktop organization is user-invoked through the editable external Skill.
            // Do not execute legacy database rules in the background.
            log::info!("拾光已启动，数据目录: {:?}", app_dir);
            Ok(())
        })
        .register_uri_scheme_protocol("plugin", |_ctx, request| plugins::protocol::handle(request))
        .invoke_handler(tauri::generate_handler![
            plugins::ipc::list_plugins,
            recorder::recorder_status,
            recorder::recorder_list,
            recorder::recorder_start,
            recorder::recorder_stop,
            recorder::recorder_export,
            recorder::recorder_cancel_export,
            recorder::recorder_project,
            recorder::recorder_save_timeline,
            recorder::recorder_delete,
            recorder::recorder_reveal,
            recorder::screenshot::capture_overlay_init,
            recorder::screenshot::capture_overlay_show,
            recorder::screenshot::capture_finish,
            recorder::screenshot::capture_cancel,
            recorder::screenshot::screenshot_capture,
            recorder::screenshot::screenshot_windows,
            recorder::screenshot::screenshot_recent,
            recorder::screenshot::screenshot_copy,
            plugins::ipc::reload_plugins,
            plugins::ipc::set_plugin_enabled,
            plugins::ipc::get_plugin_settings,
            plugins::ipc::save_plugin_settings,
            plugins::ipc::plugin_versions,
            plugins::ipc::rollback_plugin,
            plugins::ipc::read_plugin_view,
            plugins::ipc::open_plugins_dir,
            plugins::ipc::set_plugin_safe_mode,
            plugins::ipc::plugins_boot_ok,
            plugins::ipc::plugin_call_tool,
            plugins::ipc::open_plugin_window,
            plugins::ipc::plugin_report_diagnostics,
            applets::list_applets,
            applets::open_applet_window,
            applets::create_applet_shortcut,
            applets::remove_applet_shortcut,
            servers::server_action,
            servers::server_terminal,
            servers::server_sftp,
            servers::reveal_server_secret,
            servers::trust_server_host,
            databases::list_databases,
            databases::get_database_password,
            databases::create_database,
            databases::update_database,
            databases::delete_database,
            databases::test_database_connection,
            databases::list_database_tables,
            databases::get_database_table_schema,
            databases::browse_database_table,
            databases::execute_database_sql,
            commands::send_chat_message,
            commands::import_clipboard_attachments,
            commands::save_pasted_file,
            commands::stop_chat_message,
            commands::detach_chat_wait,
            commands::list_active_background_tasks,
            commands::stop_active_background_task,
            reveal::reveal_in_folder,
            commands::save_reply_markdown,
            commands::get_current_session,
            commands::list_sessions,
            commands::new_session,
            commands::switch_session,
            commands::delete_session,
            commands::recall_message,
            commands::load_chat_history,
            commands::clear_chat_history,
            commands::list_delegations,
            commands::get_delegation,
            commands::show_delegation_window,
            commands::create_delegation,
            commands::reply_delegation,
            commands::cancel_delegation,
            commands::list_workspaces,
            commands::import_workspaces_from_climanager,
            commands::save_workspace,
            commands::quick_add_workspace,
            commands::delete_workspace,
            commands::detect_workspace,
            commands::toggle_workspace_favorite,
            commands::toggle_workspace_archived,
            commands::set_workspace_default_tool,
            commands::open_workspace_in_vscode,
            commands::open_workspace_in_explorer,
            commands::list_cli_tools,
            commands::save_cli_tool,
            commands::delete_cli_tool,
            commands::restore_builtin_cli_tools,
            commands::get_cli_proxy_config,
            commands::save_cli_proxy_config,
            commands::launch_workspace_cli,
            commands::list_cli_launch_history,
            commands::list_cli_sessions,
            commands::scan_cli_sessions,
            commands::list_workspace_tool_sessions,
            commands::open_workspace_tool_session,
            commands::open_workspace_tool_session_picker,
            commands::list_code_agents,
            commands::set_code_agent,
            commands::list_agent_runs,
            commands::get_agent_run,
            commands::reply_agent_run,
            commands::stop_agent_run,
            commands::show_agent_run_window,
            commands::finish_agent_run_worktree,
            commands::toggle_chat,
            commands::open_chat_window,
            commands::list_chat_windows,
            commands::focus_chat_window,
            commands::set_floatball_region,
            commands::get_floatball_state,
            commands::save_floatball_state,
            commands::is_floatball_pointer_down,
            commands::open_main_window,
            commands::hide_chat,
            commands::open_external,
            commands::show_chat_window,
            commands::list_todos,
            commands::add_todo,
            commands::update_todo,
            commands::delete_todo,
            commands::set_todo_done,
            commands::snooze_todo_cmd,
            commands::get_pending_plan,
            commands::execute_plan_cmd,
            commands::cancel_plan,
            commands::get_pending_ask,
            commands::answer_ask_user,
            commands::dismiss_ask_user,
            commands::get_session_todos,
            commands::list_batches,
            commands::undo_batch_cmd,
            commands::list_rules,
            commands::upsert_rule,
            commands::toggle_rule,
            commands::delete_rule,
            commands::get_settings,
            commands::save_settings,
            commands::get_temp_info,
            commands::clear_temp_dir,
            commands::scan_desktop_preview,
            commands::list_profile_entries,
            commands::save_profile_entry,
            commands::delete_profile_entry,
            commands::list_bg_tasks,
            commands::stop_bg_task,
            commands::read_bg_task_tail,
            commands::list_automation_workflows,
            commands::save_automation_workflow,
            commands::delete_automation_workflow,
            commands::run_automation_workflow_cmd,
            commands::list_browser_recipes_cmd,
            commands::delete_browser_recipe_cmd,
            commands::list_skills_cmd,
            commands::create_skill_cmd,
            commands::delete_skill_cmd,
            commands::set_skill_enabled,
            commands::scan_external_skills,
            commands::sync_skills_cmd,
            commands::read_skill_content,
            commands::get_llm_usage_stats,
            commands::set_deepseek_chat_options,
            commands::deepseek_tts,
            commands::deepseek_asr,
            commands::deepseek_list_files,
            commands::deepseek_delete_file,
            commands::continue_chat_message,
            commands::regenerate_chat_message,
            commands::get_browser_extension_info,
            commands::open_browser_extension_dir,
            cloud::cloud_get_status,
            cloud::cloud_relay_devices,
            cloud::cloud_relay_manage,
            cloud::cloud_relay_upload_update,
            cloud::cloud_relay_client_info,
            cloud::cloud_relay_create_client_download_link,
            cloud::cloud_relay_directory,
            cloud::cloud_relay_read_text,
            cloud::cloud_relay_write_text,
            cloud::cloud_relay_revoke,
            cloud::cloud_relay_open_window,
            cloud::device_chat::cloud_relay_chat,
            cloud::device_chat::cloud_relay_chat_cancel,
            cloud::device_files::cloud_relay_transfer,
            cloud::device_files::cloud_relay_recycle,
            cloud::cloud_create_web_login_link,
            cloud::cloud_create_device_invite_link,
            cloud::cloud_import_from_link,
            cloud::cloud_connect_server,
            cloud::cloud_switch_local,
            cloud::cloud_sync_now,
            cloud::cloud_probe_deploy_target,
            cloud::cloud_deploy_server,
            cloud::cloud_list_server_tasks,
            cloud::cloud_get_server_task,
            cloud::cloud_delegate_session_task,
            cloud::cloud_reply_server_task,
            cloud::cloud_cancel_server_task,
            cloud::cloud_list_cli_tools,
            cloud::cloud_save_cli_tool,
            cloud::cloud_sync_cli_secrets,
            cloud::cloud_install_server_cli,
            cloud::cloud_probe_cli,
            cloud::cloud_exec_server_cli,
            cloud::cloud_upsert_cli_account,
            cloud::cloud_set_default_cli_account,
            cloud::cloud_delete_cli_account,
            cloud::cloud_probe_cli_account,
            cloud::cloud_uninstall_local_cli,
            cloud::cloud_set_cli_keep_local,
            cloud::cloud_sync_cli_skills,
            cloud::cloud_restore_local_cli_skills,
            cloud::cloud_cli_login_chat_step,
            cloud::cloud_cli_login_stop,
            cloud::cloud_list_scheduled_jobs,
            cloud::cloud_save_scheduled_job,
            cloud::cloud_delete_scheduled_job,
            cloud::cloud_run_scheduled_job_now,
            commands::list_startup_tasks,
            commands::save_startup_task,
            commands::toggle_startup_task,
            commands::delete_startup_task,
            commands::run_startup_task_now,
            commands::list_skill_programs,
        ])
        .build(tauri::generate_context!())
        .expect("error while building shiguang")
        .run(|_app, event| {
            if let tauri::RunEvent::Exit = event {
                context_menu::unregister();
                plugins::mcp::stop_all();
            }
        });
}
