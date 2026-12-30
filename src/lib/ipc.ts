import { Channel, invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

export type RelayMessage = { role: "user" | "assistant"; content: string };
export type RelayChatEvent =
  | { type: "status"; text: string }
  | { type: "delta"; delta: string }
  | { type: "reasoning"; delta: string }
  | { type: "round_reset" }
  | { type: "tool_start"; id: string; name: string; label: string; detail?: string }
  | { type: "tool_done"; id: string; name: string; label: string; ok: boolean; summary?: string };
export type RelayGroup = { id: string; name: string };
export type RelayTask = {kind: 'rename'|'autostart'|'update'; ticket:string; status:string; version?:string; enabled?:boolean};
export type RelayDevice = {
  id: string; name: string; online: boolean;
  group_id?: string | null;
  stopped?: boolean;
  version?: string | null;
  autostart?: boolean | null;
  tasks?: RelayTask[];
};
export type RelayClientInfo = {
  available: boolean;
  filename: string;
  size_bytes: number;
  sha256: string | null;
  updated_at: string | null;
  public_url: string | null;
};
export type RelayClientDownloadLink = {
  url: string;
  path: string;
  public_url: string | null;
  filename: string;
  size_bytes: number;
  sha256: string;
  updated_at: string | null;
  expires_at: string;
  ttl_hours: number;
};
export type RelayDirectory = {
  entries: { name: string; directory: boolean; size: number }[];
  truncated: boolean;
  error: string | null;
};
export type RelayTextRead = {
  operation: string;
  text?: string;
  offset?: number;
  returned_chars?: number;
  total_chars?: number;
  file_size_bytes?: number;
  truncated?: boolean;
  error?: string;
};

export interface FloatballState {
  x: number;
  y: number;
  mode: "ball" | "bar";
  side: "left" | "right";
  yRatio?: number | null;
  monitorName?: string | null;
}

export interface Todo {
  id: number;
  title: string;
  note: string;
  due_at: string | null;
  repeat_rule: string;
  priority: number;
  status: string;
  reminded: boolean;
  /** 提醒方式：notify=仅系统通知 / popup=弹窗 / popup_input=弹窗+输入框（内容发给 AI） */
  remind_mode: string;
  created_at: string;
  done_at: string | null;
}

export interface Rule {
  id: number;
  name: string;
  match_type: string;
  pattern: string;
  target_folder: string;
  enabled: boolean;
  approved: boolean;
  created_at: string;
}

export interface PlanCategory {
  name: string;
  action?: "move" | "delete";
  target_folder: string;
  files: string[];
}

export interface Plan {
  id: number;
  summary: string;
  categories: PlanCategory[];
  status: string;
  batch_id: string | null;
  created_at: string;
}

export interface BatchPath {
  src: string;
  dst: string;
  op_type: string;
}

export interface BatchSummary {
  batch_id: string;
  created_at: string;
  count: number;
  undone: boolean;
  paths: BatchPath[];
}

export interface LlmProfile {
  id: string;
  name: string;
  base_url: string;
  api_key: string;
  /** 统一模型目录 id；__custom__ 表示手写 API 模型名 */
  catalog_model?: string;
  /** 实际发给 API 的模型名（由目录解析） */
  model: string;
  thinking_enabled: boolean;
  reasoning_effort: string;
  /** 自定义模型是否支持直接接收图像；未设置时按模型目录/名称自动判断 */
  supports_vision?: boolean | null;
  models?: ProfileModel[];
  valid_until?: string;
}

export interface ProfileModel {
  model: string;
  label: string;
  supports_vision: boolean;
  context_window: number;
}

export interface SubagentRole {
  role: "research" | "files" | "browser";
  enabled: boolean;
  profile_id: string;
  model: string;
}

export interface Settings {
  base_url: string;
  api_key: string;
  model: string;
  llm_profiles: LlmProfile[];
  active_llm_profile_id: string;
  organize_root: string;
  auto_organize: boolean;
  autostart: boolean;
  desktop_path: string;
  thinking_enabled: boolean;
  reasoning_effort: string;
  subagent_thinking_enabled: boolean;
  subagent_reasoning_effort: string;
  subagent_model: string;
  subagent_roles: SubagentRole[];
  compact_model: string;
  context_window: number;
  /** 当前生效主模型的最终识图能力（由档案配置派生） */
  model_supports_vision: boolean;
  read_image_enabled: boolean;
  system_one_enabled: boolean;
  system_one_base_url: string;
  system_one_api_key: string;
  system_one_model: string;
  system_one_min_confidence: number;
  system_one_browser_assist: boolean;
  system_one_context_assist: boolean;
  /** 子代理模型在统一目录中的 id */
  subagent_catalog_model?: string;
  command_tools_enabled: boolean;
  /** confirmation=每次确认 / balanced=仅敏感操作确认 / autopilot=非危险操作自动执行 */
  permission_level: string;
  profile_name: string;
  profile_alias: string;
  profile_gender: string;
  profile_birth: string;
  profile_phone: string;
  profile_email: string;
  profile_city: string;
  temp_path: string;
  deepseek_safety_check?: boolean;
  deepseek_search_for_agent?: boolean;
  deepseek_tts_voice?: "stella" | "tide";
  deepseek_tts_filter_markdown?: boolean;
}

export interface DeepSeekFileObject {
  id: string;
  bytes: number;
  created_at: number;
  filename: string;
  purpose: string;
  expires_at?: number | null;
}

export interface DeepSeekAsrResult {
  request_id: string;
  text: string;
  duration_ms: number;
}

export interface DeepSeekMessageMeta {
  finish_reason?: string;
  refused?: boolean;
  reasoning_content?: string;
}

export interface TempInfo {
  path: string;
  file_count: number;
  dir_count: number;
  total_bytes: number;
}

export interface ProfileEntry {
  id: number;
  label: string;
  content: string;
  updated_at: string;
}

export interface ChatMsg {
  id: number;
  role: string;
  content: string;
  created_at: string;
  meta_json?: string;
}

export interface SessionInfo {
  id: number;
  title: string;
  created_at: string;
  updated_at: string;
  msg_count: number;
}

export interface SessionView {
  session_id: number;
  messages: ChatMsg[];
  running?: boolean;
  focused_window?: string | null;
}

export interface ChatWindowInfo {
  label: string;
  title: string;
  session_id: number;
  session_title: string;
  is_main: boolean;
  running: boolean;
  current_tool: string | null;
  goal: string;
  workspace_name: string | null;
  resources: string[];
}

export interface WorkspaceLink { label: string; url: string }
export interface WorkspaceServerLink {
  server_id: string;
  role: string;
  service_name: string;
  log_path: string;
  restart_cmd: string;
}
export interface WorkspaceDatabaseLink {
  database_id: string;
  role: string;
  note: string;
}
export interface WorkspaceData {
  aliases?: string[];
  summary?: string;
  deploy?: string;
  verify_commands?: string[];
  tools?: string;
  links?: (WorkspaceLink | string)[];
  rules?: string[];
  notes?: string[];
  servers?: WorkspaceServerLink[];
  databases?: WorkspaceDatabaseLink[];
  default_agent?: CodeAgentKind | "";
  agent_mode?: "plan" | "edit" | "full" | "";
}
export interface Workspace {
  id: number;
  name: string;
  root: string;
  data: WorkspaceData;
  last_used_at: string | null;
  created_at: string;
  updated_at: string;
  favorite: boolean;
  group_name: string;
  archived: boolean;
  default_tool_id: number | null;
}
export interface CliTool {
  id: number;
  name: string;
  command: string;
  detected_path: string | null;
  enabled: boolean;
}
export interface CliProxyConfig {
  enabled: boolean;
  host: string;
  port: string;
}
export interface CliLaunchRecord {
  id: number;
  workspace_id: number;
  workspace_name: string;
  workspace_path: string;
  tool_id: number;
  tool_name: string;
  command: string;
  launched_at: string;
  proxy_enabled: boolean;
  proxy_url: string | null;
}
export interface CliSessionRecord {
  id: number;
  workspace_id: number;
  workspace_name: string;
  tool_id: number;
  tool_name: string;
  title: string;
  source_path: string;
  updated_at: string;
  matched_by: string;
}
export interface ToolSessionItem {
  id: string;
  title: string;
  updated: string;
  line: string;
}
export interface ToolSessionList {
  command: string;
  output: string;
  stderr: string;
  lines: string[];
  sessions: ToolSessionItem[];
  interactive_only: boolean;
  interactive_command: string | null;
}
export interface CliManagerImportReport {
  added: number;
  updated: number;
  proxy_imported: boolean;
  source_path: string;
}
export type CodeAgentKind = "claude_code" | "codex" | "cursor" | "pi";
export const CODE_AGENT_LABELS: Record<CodeAgentKind, string> = { claude_code: "Claude Code", codex: "Codex", cursor: "Cursor", pi: "Pi" };
export interface CodeAgentInfo {
  kind: CodeAgentKind;
  label: string;
  path: string | null;
  version: string | null;
  enabled: boolean;
  available: boolean;
  path_override: string;
}
export type AgentRunStatus = "running" | "asking" | "idle" | "error" | "cancelled" | "closed";
export interface AgentRun {
  id: string;
  agent: CodeAgentKind;
  workspace_id: number | null;
  session_id: number;
  title: string;
  root: string;
  mode: string;
  status: AgentRunStatus;
  data: Record<string, any>;
  created_at: string;
  updated_at: string;
}
export interface AgentRunEvent {
  id: number;
  run_id: string;
  kind: string;
  content: string;
  created_at: string;
}
export interface AgentRunView {
  run: AgentRun;
  events: AgentRunEvent[];
  agent_label: string;
}

export interface DelegationTask {
  id: string;
  title: string;
  origin: string;
  status: "running" | "waiting_peer" | "waiting_user" | "complete" | "blocked" | "error" | "cancelled";
  question: string | null;
  result: string | null;
  created_at: string;
  updated_at: string;
}

export interface DelegationMessage {
  id: number;
  task_id: string;
  role: "external" | "user" | "shiguang" | "tool" | "system";
  content: string;
  created_at: string;
}

export interface DelegationView {
  task: DelegationTask;
  messages: DelegationMessage[];
}

export interface BgTask {
  id: string;
  label: string;
  command: string;
  shell: string;
  shell_selection: string;
  transport: string;
  success_exit_codes: number[];
  /** running / done / failed / cancelled / timeout */
  status: string;
  exit_code: number | null;
  pid: number;
  started_at: string;
  finished_at: string | null;
  log_path: string;
}

export interface ActiveBgTask {
  kind: "command" | "agent" | "subagent" | "browser_subagent" | "remote" | string;
  id: string;
  label: string;
  status: string;
  started_at: string;
}

export interface SkillInfo {
  name: string;
  description: string;
  enabled: boolean;
  /** internal = 应用内置只读；external = 用户目录可写 */
  scope: string;
  source: string;
  synced_from: string;
  path: string;
  updated_at: string;
}

export interface ExternalSkill {
  name: string;
  description: string;
  source: string;
  path: string;
  already_synced: boolean;
}

export interface SyncSkillsResult {
  imported: number;
  updated: number;
  skipped: number;
  errors: string[];
  details: unknown[];
  local_dir: string;
}

export interface AutomationWorkflow {
  id: number;
  name: string;
  description: string;
  prompt: string;
  schedule_rule: "manual" | "once" | "daily" | "weekly";
  next_run_at: string | null;
  enabled: boolean;
  run_count: number;
  last_run_at: string | null;
  created_at: string;
  updated_at: string;
}

export interface AutomationWorkflowInput {
  id?: number;
  name: string;
  description: string;
  prompt: string;
  schedule_rule: string;
  next_run_at: string | null;
  enabled: boolean;
}

export interface BrowserRecipe {
  id: number;
  name: string;
  site_pattern: string;
  goal: string;
  recipe_json: string;
  verification_json: string;
  success_count: number;
  failure_count: number;
  last_used_at: string | null;
  created_at: string;
  updated_at: string;
}

export interface ExecResult {
  plan_id: number;
  batch_id: string;
  moved: number;
  deleted: number;
  skipped: number;
}

export interface AskOption {
  label: string;
  description: string;
}

export interface AskQuestion {
  id: string;
  question: string;
  header?: string | null;
  options: AskOption[];
  multi_select: boolean;
  details?: string | null;
}

export interface AskUserPrompt {
  questions: AskQuestion[];
}

export interface AskAnswer {
  id: string;
  selected: string[];
  custom?: string | null;
}

export interface SessionTodo {
  content: string;
  status: "pending" | "in_progress" | "completed";
}

export interface SessionTodoSnapshot {
  session_id: number;
  todos: SessionTodo[];
}

export interface LlmUsageTotals {
  requests: number;
  prompt_tokens: number;
  completion_tokens: number;
  total_tokens: number;
  cache_hit_tokens: number;
  cache_miss_tokens: number;
}

export interface LlmUsageBySource {
  source: string;
  requests: number;
  prompt_tokens: number;
  completion_tokens: number;
  total_tokens: number;
  cache_hit_tokens: number;
  cache_miss_tokens: number;
}

export interface LlmUsageDay {
  day: string;
  requests: number;
  prompt_tokens: number;
  completion_tokens: number;
  total_tokens: number;
  cache_hit_tokens: number;
  cache_miss_tokens: number;
}

export interface LlmUsagePeriod {
  totals: LlmUsageTotals;
  by_source: LlmUsageBySource[];
}

export interface LlmUsageSnapshot {
  today: LlmUsagePeriod;
  last_7d: LlmUsagePeriod;
  all: LlmUsagePeriod;
  daily: LlmUsageDay[];
  recent: LlmUsageRequest[];
}

export interface LlmUsageRequest {
  id: number;
  source: string;
  model: string;
  prompt_tokens: number;
  completion_tokens: number;
  total_tokens: number;
  cache_hit_tokens: number;
  cache_miss_tokens: number;
  created_at: string;
}

export const ipc = {
  serverTerminal: <T = unknown>(action: string, serverId: string, extra: Record<string, unknown> = {}) => invoke<T>("server_terminal", { action, serverId, ...extra }),
  serverSftp: <T = unknown>(action: string, serverId: string, payload?: Record<string, unknown>) =>
    invoke<T>("server_sftp", { action, serverId, payload: payload ?? null }),
  revealServerSecret: (serverId: string) => invoke<string>("reveal_server_secret", { serverId }),
  serverAction: <T = unknown>(name: string, args: Record<string, unknown> = {}) => invoke<T>("server_action", { name, args }),
  trustServerHost: (serverId: string, fingerprint: string) => invoke<ServerConnection>("trust_server_host", { serverId, fingerprint }),
  sendChat: (text: string, attachments?: string[], sessionId?: number | null) =>
    invoke<number>("send_chat_message", {
      text,
      attachments: attachments ?? null,
      sessionId: sessionId ?? null,
    }),
  importClipboardAttachments: (includeImage = true) =>
    invoke<{ paths: string[]; skipped_dirs: number }>("import_clipboard_attachments", {
      includeImage,
    }),
  savePastedFile: (filename: string, dataBase64: string) =>
    invoke<string>("save_pasted_file", { filename, dataBase64 }),
  stopChat: (sessionId?: number | null) =>
    invoke<void>("stop_chat_message", { sessionId: sessionId ?? null }),
  detachChatWait: (sessionId?: number | null) =>
    invoke<void>("detach_chat_wait", { sessionId: sessionId ?? null }),
  listActiveBgTasks: () => invoke<ActiveBgTask[]>("list_active_background_tasks"),
  stopActiveBgTask: (kind: string, id: string) =>
    invoke<void>("stop_active_background_task", { kind, id }),
  /** 在资源管理器中定位聊天消息里的文件（支持相对路径），返回解析后的完整路径 */
  revealInFolder: (path: string) => invoke<string>("reveal_in_folder", { path }),
  saveReplyMarkdown: (path: string, content: string) => invoke<void>("save_reply_markdown", { path, content }),
  getCurrentSession: (sessionId?: number | null) =>
    invoke<SessionView>("get_current_session", { sessionId: sessionId ?? null }),
  listSessions: () => invoke<SessionInfo[]>("list_sessions"),
  newSession: () => invoke<SessionView>("new_session"),
  switchSession: (id: number) => invoke<SessionView>("switch_session", { id }),
  deleteSession: (id: number) => invoke<SessionView>("delete_session", { id }),
  recallMessage: (id: number) => invoke<void>("recall_message", { id }),
  loadChat: (sessionId?: number | null) =>
    invoke<ChatMsg[]>("load_chat_history", { sessionId: sessionId ?? null }),
  clearChat: (sessionId?: number | null) =>
    invoke<void>("clear_chat_history", { sessionId: sessionId ?? null }),
  listDelegations: () => invoke<DelegationTask[]>("list_delegations"),
  getDelegation: (id: string) => invoke<DelegationView>("get_delegation", { id }),
  showDelegationWindow: (id: string) => invoke<void>("show_delegation_window", { id }),
  createDelegation: (title: string, goal: string) => invoke<DelegationTask>("create_delegation", { title, goal }),
  replyDelegation: (id: string, content: string) => invoke<DelegationTask>("reply_delegation", { id, content }),
  cancelDelegation: (id: string) => invoke<DelegationTask>("cancel_delegation", { id }),
  recorderStatus: () => invoke<RecorderStatus>("recorder_status"),
  recorderList: () => invoke<Recording[]>("recorder_list"),
  recorderStart: (title?: string, url?: string, opts?: RecorderStartOpts) =>
    invoke<{ id: string; title: string }>("recorder_start", { title: title || null, url: url || null, opts: opts ?? null }),
  recorderStop: () => invoke<{ id: string; duration_s: number }>("recorder_stop"),
  recorderExport: (id: string, opts?: RecorderExportOpts) => invoke<{ path: string }>("recorder_export", { id, opts: opts ?? null }),
  recorderCancelExport: () => invoke<void>("recorder_cancel_export"),
  recorderProject: (id: string) => invoke<RecorderProject>("recorder_project", { id }),
  recorderSaveTimeline: (id: string, timeline: TimelineDoc) => invoke<TimelineDoc>("recorder_save_timeline", { id, timeline }),
  recorderDelete: (id: string) => invoke<void>("recorder_delete", { id }),
  recorderReveal: (path: string) => invoke<void>("recorder_reveal", { path }),
  captureOverlayInit: (id: string) => invoke<{ image: string; width: number; height: number; windows: { hwnd: number; title: string; process: string; rect: [number, number, number, number] }[]; copy: boolean }>("capture_overlay_init", { id }),
  captureOverlayShow: () => invoke<void>("capture_overlay_show"),
  captureFinish: (id: string, kind: "region" | "window", rect: [number, number, number, number] | null, hwnd: number | null, copy: boolean | null) =>
    invoke<ScreenshotResult>("capture_finish", { id, kind, rect, hwnd, copy }),
  captureCancel: (id: string) => invoke<void>("capture_cancel", { id }),
  screenshotCapture: (mode: "interactive" | "screen" | "window", opts: { window?: string; includeSelf?: boolean; copy?: boolean } = {}) =>
    invoke<ScreenshotResult>("screenshot_capture", { mode, window: opts.window ?? null, includeSelf: opts.includeSelf ?? null, copy: opts.copy ?? null }),
  screenshotWindows: (includeSelf?: boolean) => invoke<ScreenWindow[]>("screenshot_windows", { includeSelf: includeSelf ?? null }),
  screenshotRecent: (limit?: number) => invoke<{ path: string; name: string }[]>("screenshot_recent", { limit: limit ?? null }),
  screenshotCopy: (path: string) => invoke<void>("screenshot_copy", { path }),
  listWorkspaces: () => invoke<Workspace[]>("list_workspaces"),
  importWorkspacesFromCliManager: (path?: string) =>
    invoke<CliManagerImportReport>("import_workspaces_from_climanager", { path: path ?? null }),
  saveWorkspace: (
    id: number,
    name: string,
    root: string,
    data: WorkspaceData,
    opts?: { groupName?: string; defaultToolId?: number | null }
  ) =>
    invoke<Workspace>("save_workspace", {
      id,
      name,
      root,
      data,
      groupName: opts?.groupName,
      defaultToolId:
        opts?.defaultToolId === undefined
          ? undefined
          : opts.defaultToolId === null
            ? 0
            : opts.defaultToolId,
    }),
  quickAddWorkspace: (path: string, name?: string, groupName?: string) =>
    invoke<Workspace>("quick_add_workspace", { path, name: name ?? null, groupName: groupName ?? null }),
  deleteWorkspace: (id: number) => invoke<void>("delete_workspace", { id }),
  detectWorkspace: (root: string) => invoke<Record<string, any>>("detect_workspace", { root }),
  toggleWorkspaceFavorite: (id: number) => invoke<Workspace>("toggle_workspace_favorite", { id }),
  toggleWorkspaceArchived: (id: number) => invoke<Workspace>("toggle_workspace_archived", { id }),
  setWorkspaceDefaultTool: (workspaceId: number, toolId: number | null) =>
    invoke<Workspace>("set_workspace_default_tool", { workspaceId, toolId }),
  openWorkspaceInVSCode: (id: number) => invoke<Workspace>("open_workspace_in_vscode", { id }),
  openWorkspaceInExplorer: (id: number) => invoke<void>("open_workspace_in_explorer", { id }),
  listCliTools: (refresh = false) => invoke<CliTool[]>("list_cli_tools", { refresh }),
  saveCliTool: (id: number, name: string, command: string, enabled: boolean) =>
    invoke<CliTool[]>("save_cli_tool", { id, name, command, enabled }),
  deleteCliTool: (id: number) => invoke<CliTool[]>("delete_cli_tool", { id }),
  restoreBuiltinCliTools: () => invoke<CliTool[]>("restore_builtin_cli_tools"),
  getCliProxyConfig: () => invoke<CliProxyConfig>("get_cli_proxy_config"),
  saveCliProxyConfig: (config: CliProxyConfig) => invoke<CliProxyConfig>("save_cli_proxy_config", { config }),
  launchWorkspaceCli: (workspaceId: number, toolId: number) =>
    invoke<CliLaunchRecord[]>("launch_workspace_cli", { workspaceId, toolId }),
  listCliLaunchHistory: () => invoke<CliLaunchRecord[]>("list_cli_launch_history"),
  listCliSessions: () => invoke<CliSessionRecord[]>("list_cli_sessions"),
  scanCliSessions: () => invoke<CliSessionRecord[]>("scan_cli_sessions"),
  listWorkspaceToolSessions: (workspaceId: number, toolId: number) =>
    invoke<ToolSessionList>("list_workspace_tool_sessions", { workspaceId, toolId }),
  openWorkspaceToolSession: (workspaceId: number, toolId: number, sessionId: string) =>
    invoke<void>("open_workspace_tool_session", { workspaceId, toolId, sessionId }),
  openWorkspaceToolSessionPicker: (workspaceId: number, toolId: number) =>
    invoke<void>("open_workspace_tool_session_picker", { workspaceId, toolId }),
  listCodeAgents: () => invoke<CodeAgentInfo[]>("list_code_agents"),
  setCodeAgent: (kind: string, enabled: boolean, path: string) => invoke<CodeAgentInfo[]>("set_code_agent", { kind, enabled, path }),
  listAgentRuns: () => invoke<AgentRun[]>("list_agent_runs"),
  getAgentRun: (id: string, after = 0) => invoke<AgentRunView>("get_agent_run", { id, after }),
  replyAgentRun: (id: string, content: string) => invoke<unknown>("reply_agent_run", { id, content }),
  stopAgentRun: (id: string) => invoke<unknown>("stop_agent_run", { id }),
  showAgentRunWindow: (id: string) => invoke<void>("show_agent_run_window", { id }),
  finishAgentRunWorktree: (id: string, action: "apply" | "discard") => invoke<unknown>("finish_agent_run_worktree", { id, action }),
  toggleChat: () => invoke<void>("toggle_chat"),
  openChatWindow: (sessionId?: number | null) =>
    invoke<ChatWindowInfo>("open_chat_window", { sessionId: sessionId ?? null }),
  listChatWindows: () => invoke<ChatWindowInfo[]>("list_chat_windows"),
  focusChatWindow: (label: string) => invoke<boolean>("focus_chat_window", { label }),
  setFloatballRegion: (x: number, y: number, w: number, h: number, shape: "circle" | "left" | "right") =>
    invoke<void>("set_floatball_region", { x, y, w, h, shape }),
  getFloatballState: () => invoke<FloatballState | null>("get_floatball_state"),
  saveFloatballState: (payload: FloatballState) =>
    invoke<void>("save_floatball_state", { payload }),
  isFloatballPointerDown: () => invoke<boolean>("is_floatball_pointer_down"),
  openMain: () => invoke<void>("open_main_window"),
  hideChat: () => invoke<void>("hide_chat"),
  /** 在系统默认浏览器/程序中打开 http(s) 链接或本地文件 */
  openExternal: (target: string) => invoke<void>("open_external", { target }),
  getBrowserExtension: () =>
    invoke<{ path: string; ready: boolean }>("get_browser_extension_info"),
  openBrowserExtensionDir: () => invoke<void>("open_browser_extension_dir"),
  /** 幂等展示聊天窗（区别于 toggle 的开/关切换） */
  showChat: () => invoke<void>("show_chat_window"),

  listTodos: (filter?: string) => invoke<Todo[]>("list_todos", { filter }),
  addTodo: (
    title: string,
    note: string,
    dueAt: string | null,
    repeatRule: string,
    priority: number,
    remindMode?: string
  ) => invoke<Todo>("add_todo", { title, note, dueAt, repeatRule, priority, remindMode: remindMode ?? "notify" }),
  updateTodo: (
    id: number,
    title: string,
    note: string,
    dueAt: string | null,
    repeatRule: string,
    priority: number,
    remindMode?: string
  ) =>
    invoke<void>("update_todo", { id, title, note, dueAt, repeatRule, priority, remindMode: remindMode ?? "notify" }),
  deleteTodo: (id: number) => invoke<void>("delete_todo", { id }),
  setTodoDone: (id: number, done: boolean) => invoke<void>("set_todo_done", { id, done }),
  /** 把待办提醒延后 minutes 分钟，返回新的到期时间 */
  snoozeTodo: (id: number, minutes?: number) =>
    invoke<string>("snooze_todo_cmd", { id, minutes: minutes ?? 10 }),

  getPendingPlan: () => invoke<Plan | null>("get_pending_plan"),
  executePlan: (planId: number) => invoke<ExecResult>("execute_plan_cmd", { planId }),
  cancelPlan: (planId: number) => invoke<void>("cancel_plan", { planId }),
  getPendingAsk: (sessionId?: number | null) =>
    invoke<AskUserPrompt | null>("get_pending_ask", { sessionId: sessionId ?? null }),
  answerAskUser: (answers: AskAnswer[], sessionId?: number | null) =>
    invoke<void>("answer_ask_user", { answers, sessionId: sessionId ?? null }),
  dismissAskUser: (sessionId?: number | null) =>
    invoke<void>("dismiss_ask_user", { sessionId: sessionId ?? null }),
  getSessionTodos: (sessionId?: number | null) =>
    invoke<SessionTodo[]>("get_session_todos", { sessionId: sessionId ?? null }),

  listBatches: () => invoke<BatchSummary[]>("list_batches"),
  undoBatch: (batchId: string) => invoke<number>("undo_batch_cmd", { batchId }),

  listRules: () => invoke<Rule[]>("list_rules"),
  upsertRule: (rule: { id?: number; name: string; matchType: string; pattern: string; targetFolder: string }) =>
    invoke<number>("upsert_rule", { rule }),
  toggleRule: (id: number, enabled: boolean) => invoke<void>("toggle_rule", { id, enabled }),
  deleteRule: (id: number) => invoke<void>("delete_rule", { id }),

  getSettings: () => invoke<Settings>("get_settings"),
  saveSettings: (settings: Settings) => invoke<void>("save_settings", { settings }),
  setDeepSeekChatOptions: (patch: {
    thinking_enabled?: boolean;
    reasoning_effort?: string;
    deepseek_safety_check?: boolean;
    deepseek_tts_voice?: "stella" | "tide";
  }) => invoke<Settings>("set_deepseek_chat_options", { patch }),
  deepseekTts: (text: string, voiceId?: string) =>
    invoke<string[]>("deepseek_tts", { text, voiceId: voiceId ?? null }),
  deepseekAsr: (audioBase64: string, filename?: string) =>
    invoke<DeepSeekAsrResult>("deepseek_asr", { audioBase64, filename: filename ?? null }),
  deepseekListFiles: (purpose?: string) =>
    invoke<DeepSeekFileObject[]>("deepseek_list_files", { purpose: purpose ?? null }),
  deepseekDeleteFile: (fileId: string) =>
    invoke<void>("deepseek_delete_file", { fileId }),
  continueChatMessage: (messageId: number, sessionId?: number | null) =>
    invoke<void>("continue_chat_message", { messageId, sessionId: sessionId ?? null }),
  regenerateChatMessage: (messageId: number, sessionId?: number | null) =>
    invoke<number>("regenerate_chat_message", { messageId, sessionId: sessionId ?? null }),
  getTempInfo: () => invoke<TempInfo>("get_temp_info"),
  clearTempDir: () => invoke<TempInfo>("clear_temp_dir"),

  listProfileEntries: () => invoke<ProfileEntry[]>("list_profile_entries"),
  saveProfileEntry: (id: number | null, label: string, content: string) =>
    invoke<number>("save_profile_entry", { id, label, content }),
  deleteProfileEntry: (id: number) => invoke<void>("delete_profile_entry", { id }),

  listBgTasks: () => invoke<BgTask[]>("list_bg_tasks"),
  stopBgTask: (id: string) => invoke<void>("stop_bg_task", { id }),
  readBgTaskTail: (id: string, maxChars?: number) =>
    invoke<string>("read_bg_task_tail", { id, maxChars: maxChars ?? null }),

  listAutomationWorkflows: () => invoke<AutomationWorkflow[]>("list_automation_workflows"),
  saveAutomationWorkflow: (input: AutomationWorkflowInput) =>
    invoke<AutomationWorkflow>("save_automation_workflow", { input }),
  deleteAutomationWorkflow: (id: number) => invoke<void>("delete_automation_workflow", { id }),
  runAutomationWorkflow: (id: number, sessionId?: number | null) =>
    invoke<number>("run_automation_workflow_cmd", { id, sessionId: sessionId ?? null }),
  listBrowserRecipes: () => invoke<BrowserRecipe[]>("list_browser_recipes_cmd"),
  deleteBrowserRecipe: (id: number) => invoke<void>("delete_browser_recipe_cmd", { id }),

  listSkills: () => invoke<SkillInfo[]>("list_skills_cmd"),
  createSkill: (name: string, description: string, body: string) =>
    invoke<SkillInfo>("create_skill_cmd", { name, description, body }),
  deleteSkill: (name: string) => invoke<void>("delete_skill_cmd", { name }),
  setSkillEnabled: (name: string, enabled: boolean) =>
    invoke<SkillInfo>("set_skill_enabled", { name, enabled }),
  scanExternalSkills: () => invoke<ExternalSkill[]>("scan_external_skills"),
  syncSkills: (source?: string | null, names?: string[] | null, overwrite?: boolean) =>
    invoke<SyncSkillsResult>("sync_skills_cmd", {
      source: source ?? null,
      names: names ?? null,
      overwrite: overwrite ?? false,
    }),
  readSkillContent: (name: string) => invoke<string>("read_skill_content", { name }),
  getLlmUsageStats: () => invoke<LlmUsageSnapshot>("get_llm_usage_stats"),

  // ---------- 插件 ----------
  listPlugins: () => invoke<PluginManifestList>("list_plugins"),
  reloadPlugins: () => invoke<PluginManifestList>("reload_plugins"),
  setPluginEnabled: (id: string, enabled: boolean) => invoke<unknown>("set_plugin_enabled", { id, enabled }),
  getPluginSettings: (id: string) => invoke<Record<string, unknown>>("get_plugin_settings", { id }),
  savePluginSettings: (id: string, values: Record<string, unknown>) =>
    invoke<Record<string, unknown>>("save_plugin_settings", { id, values }),
  pluginVersions: (id: string) => invoke<PluginVersion[]>("plugin_versions", { id }),
  rollbackPlugin: (id: string, version: string) => invoke<unknown>("rollback_plugin", { id, version }),
  readPluginView: (id: string, path: string) => invoke<unknown>("read_plugin_view", { id, path }),
  openPluginsDir: () => invoke<void>("open_plugins_dir"),
  setPluginSafeMode: (enabled: boolean) => invoke<PluginManifestList>("set_plugin_safe_mode", { enabled }),
  pluginsBootOk: () => invoke<void>("plugins_boot_ok"),
  pluginCallTool: <T = unknown>(pluginId: string, tool: string, args: Record<string, unknown> = {}) =>
    invoke<T>("plugin_call_tool", { pluginId, tool, args }),
  openPluginWindow: (pluginId: string, route: string, query?: string) =>
    invoke<void>("open_plugin_window", { pluginId, route, query: query ?? null }),
  pluginReportDiagnostics: (pluginId: string, slot: string, payload: Record<string, unknown>) =>
    invoke<void>("plugin_report_diagnostics", { pluginId, slot, payload }),
  listApplets: () => invoke<AppletEntry[]>("list_applets"),
  openAppletWindow: (
    pluginId: string,
    itemId: string,
    opts?: { slot?: string; query?: string; newInstance?: boolean }
  ) =>
    invoke<string>("open_applet_window", {
      pluginId,
      itemId,
      slot: opts?.slot ?? null,
      query: opts?.query ?? null,
      newInstance: opts?.newInstance ?? false,
    }),
  createAppletShortcut: (
    pluginId: string,
    itemId: string,
    opts?: { slot?: string; name?: string; query?: string; newInstance?: boolean }
  ) =>
    invoke<ShortcutRecord>("create_applet_shortcut", {
      pluginId,
      itemId,
      slot: opts?.slot ?? null,
      name: opts?.name ?? null,
      query: opts?.query ?? null,
      newInstance: opts?.newInstance ?? false,
    }),
  removeAppletShortcut: (key: string) => invoke<boolean>("remove_applet_shortcut", { key }),

  // ---- 服务端模式（模式切换、自部署、同步、委托、CLI、双端定时任务） ----
  cloudGetStatus: () => invoke<CloudStatusSnapshot>("cloud_get_status"),
  cloudRelayDevices: () => invoke<{ devices: RelayDevice[]; groups?:RelayGroup[] }>("cloud_relay_devices"),
  relayManage: (action: Record<string,unknown>) => invoke<{pending?:boolean;error?:string;stopped?:boolean}>("cloud_relay_manage", {action}),
  relayInspectUpdate: (path: string) =>
    invoke<{version: string; hash: string}>("cloud_relay_upload_update", {path, expectedHash: null}),
  relayUploadUpdate: (path: string, expectedHash: string) =>
    invoke<{manifest: string; signature: string; object: string; version: string}>("cloud_relay_upload_update", {path, expectedHash}),
  cloudRelayClientInfo: () => invoke<RelayClientInfo>("cloud_relay_client_info"),
  cloudRelayCreateClientDownloadLink: (ttlHours = 24) =>
    invoke<RelayClientDownloadLink>("cloud_relay_create_client_download_link", { ttlHours }),
  cloudRelayDirectory: (id: string, path: string) => invoke<RelayDirectory>("cloud_relay_directory", { id, path }),
  cloudRelayReadText: (id: string, path: string, offset?: number, maxChars?: number) =>
    invoke<RelayTextRead>("cloud_relay_read_text", { id, path, offset, maxChars }),
  cloudRelayWriteText: (id: string, path: string, text: string, overwrite = true) =>
    invoke<{ operation: string; written_bytes?: number; error?: string }>("cloud_relay_write_text", { id, path, text, overwrite }),
  cloudRelayRevoke: (id: string) => invoke<void>("cloud_relay_revoke", { id }),
  cloudRelayOpenWindow: (id: string, name: string) => invoke<string>("cloud_relay_open_window", { id, name }),
  cloudRelayRecycle: (id: string, path: string) => invoke<void>("cloud_relay_recycle", { id, path }),
  cloudRelayTransfer: (id: string, local: string, remote: string, downloadSize: number | null, onStatus: (text: string) => void) => {
    const status = new Channel<string>();
    status.onmessage = onStatus;
    return invoke<string>("cloud_relay_transfer", { id, local, remote, downloadSize, status });
  },
  cloudRelayChat: (id: string, history: RelayMessage[], reference: string | null, toolLimit: number, onEvent: (ev: RelayChatEvent) => void) => {
    const events = new Channel<RelayChatEvent>();
    events.onmessage = onEvent;
    return invoke<string>("cloud_relay_chat", { id, history, reference, toolLimit, events });
  },
  cloudRelayChatCancel: (id: string) => invoke<void>("cloud_relay_chat_cancel", { id }),
  cloudCreateWebLoginLink: (ttlHours = 24) =>
    invoke<{ url: string; expires_at: string; ttl_hours: number }>("cloud_create_web_login_link", {
      ttlHours,
    }),
  cloudCreateDeviceInviteLink: (ttlMinutes = 60) =>
    invoke<{ url: string; expires_at: string; ttl_minutes: number; synced_items: number }>(
      "cloud_create_device_invite_link",
      { ttlMinutes },
    ),
  cloudImportFromLink: (opts: {
    link: string;
    deviceName?: string;
    initialStrategy?: "pull_server" | "merge";
  }) =>
    invoke<{ status: CloudStatusSnapshot; pulled: number; pushed: number }>("cloud_import_from_link", {
      link: opts.link,
      deviceName: opts.deviceName ?? null,
      initialStrategy: opts.initialStrategy ?? "pull_server",
    }),
  cloudConnectServer: (opts: {
    serverUrl: string;
    bootstrapToken: string;
    deviceName?: string;
    initialStrategy?: "merge" | "push_local" | "pull_server";
  }) =>
    invoke<CloudStatusSnapshot>("cloud_connect_server", {
      serverUrl: opts.serverUrl,
      bootstrapToken: opts.bootstrapToken,
      deviceName: opts.deviceName ?? null,
      initialStrategy: opts.initialStrategy ?? "merge",
    }),
  cloudSwitchLocal: (clearToken = false) =>
    invoke<CloudStatusSnapshot>("cloud_switch_local", { clearToken }),
  cloudSyncNow: (forcePush = false) =>
    invoke<CloudSyncReport>("cloud_sync_now", { forcePush }),
  cloudProbeDeployTarget: (serverId: string) =>
    invoke<DeployProbeResult>("cloud_probe_deploy_target", { serverId }),
  cloudDeployServer: (req: DeployServerRequest) =>
    invoke<DeployServerResult>("cloud_deploy_server", { req }),
  cloudListServerTasks: () => invoke<ServerTaskSummary[]>("cloud_list_server_tasks"),
  cloudGetServerTask: (taskId: string) =>
    invoke<ServerTaskDetail>("cloud_get_server_task", { taskId }),
  cloudDelegateSessionTask: (sessionId: number, title: string, goal: string) =>
    invoke<ServerTaskSummary>("cloud_delegate_session_task", { sessionId, title, goal }),
  cloudReplyServerTask: (
    taskId: string,
    message: string,
    sessionId?: number,
    approveCheckpoint?: boolean
  ) =>
    invoke<void>("cloud_reply_server_task", {
      taskId,
      message,
      sessionId: sessionId ?? null,
      approveCheckpoint: approveCheckpoint ?? null,
    }),
  cloudCancelServerTask: (taskId: string) =>
    invoke<boolean>("cloud_cancel_server_task", { taskId }),
  cloudListCliTools: () => invoke<CliOverview>("cloud_list_cli_tools"),
  cloudSaveCliTool: (spec: CliToolSpec) =>
    invoke<CliToolSpec>("cloud_save_cli_tool", { spec }),
  cloudSyncCliSecrets: (
    toolId: string,
    envValues: Record<string, string>,
    captureLocalFiles = true
  ) =>
    invoke<unknown>("cloud_sync_cli_secrets", {
      toolId,
      envValues,
      captureLocalFiles,
    }),
  cloudInstallServerCli: (toolId: string) =>
    invoke<CliInstallResult>("cloud_install_server_cli", { toolId }),
  cloudProbeCli: (toolId: string) =>
    invoke<CliDualProbe>("cloud_probe_cli", { toolId }),
  cloudExecServerCli: (
    toolId: string,
    command: string,
    account?: string,
    timeoutSecs?: number
  ) =>
    invoke<CliExecResponse>("cloud_exec_server_cli", {
      toolId,
      command,
      account: account ?? null,
      timeoutSecs: timeoutSecs ?? null,
    }),
  cloudUpsertCliAccount: (
    toolId: string,
    label: string,
    id?: string,
    setDefault = false
  ) =>
    invoke<CliAccountProfile>("cloud_upsert_cli_account", {
      toolId,
      id: id ?? null,
      label,
      setDefault,
    }),
  cloudSetDefaultCliAccount: (toolId: string, accountId: string) =>
    invoke<void>("cloud_set_default_cli_account", { toolId, accountId }),
  cloudDeleteCliAccount: (toolId: string, accountId: string) =>
    invoke<void>("cloud_delete_cli_account", { toolId, accountId }),
  cloudProbeCliAccount: (toolId: string, accountId: string) =>
    invoke<CliAccountProfile>("cloud_probe_cli_account", { toolId, accountId }),
  cloudUninstallLocalCli: (
    toolId: string,
    removeBinary = true,
    removeCredentials = true,
    force = false
  ) =>
    invoke<CliUninstallResult>("cloud_uninstall_local_cli", {
      toolId,
      removeBinary,
      removeCredentials,
      force,
    }),
  cloudSetCliKeepLocal: (toolId: string, keep: boolean) =>
    invoke<void>("cloud_set_cli_keep_local", { toolId, keep }),
  cloudSyncCliSkills: (toolId: string) =>
    invoke<CliSkillSyncResult>("cloud_sync_cli_skills", { toolId }),
  cloudRestoreLocalCliSkills: (toolId?: string) =>
    invoke<CliSkillSyncResult>("cloud_restore_local_cli_skills", {
      toolId: toolId ?? null,
    }),
  cloudCliLoginChatStep: (req: CliLoginChatStepRequest) =>
    invoke<CliLoginChatStepResponse>("cloud_cli_login_chat_step", { req }),
  cloudCliLoginStop: (sessionId?: string | null) =>
    invoke<void>("cloud_cli_login_stop", { sessionId: sessionId ?? null }),
  cloudListScheduledJobs: () => invoke<ScheduledJobsView>("cloud_list_scheduled_jobs"),
  cloudSaveScheduledJob: (job: ScheduledJob) =>
    invoke<ScheduledJob>("cloud_save_scheduled_job", { job }),
  cloudDeleteScheduledJob: (jobId: string) =>
    invoke<void>("cloud_delete_scheduled_job", { jobId }),
  cloudRunScheduledJobNow: (jobId: string) =>
    invoke<string>("cloud_run_scheduled_job_now", { jobId }),
  listStartupTasks: () => invoke<StartupTask[]>("list_startup_tasks"),
  saveStartupTask: (task: StartupTask) => invoke<StartupTask>("save_startup_task", { task }),
  toggleStartupTask: (id: string, enabled: boolean) =>
    invoke<StartupTask>("toggle_startup_task", { id, enabled }),
  deleteStartupTask: (id: string) => invoke<boolean>("delete_startup_task", { id }),
  runStartupTaskNow: (id: string) => invoke<string>("run_startup_task_now", { id }),
  listSkillPrograms: () => invoke<SkillProgramOption[]>("list_skill_programs"),
  // 数据库管理
  listDatabases: () => invoke<DatabaseProfileSummary[]>("list_databases"),
  getDatabasePassword: (id: string) => invoke<string>("get_database_password", { id }),
  createDatabase: (req: UpsertDatabaseRequest) => invoke<DatabaseProfileSummary>("create_database", { req }),
  updateDatabase: (id: string, req: UpsertDatabaseRequest) =>
    invoke<DatabaseProfileSummary>("update_database", { id, req }),
  deleteDatabase: (id: string) => invoke<void>("delete_database", { id }),
  testDatabaseConnection: (id: string) => invoke<TestDatabaseResponse>("test_database_connection", { id }),
  listDatabaseTables: (id: string, database?: string) =>
    invoke<DbTablesResponse>("list_database_tables", { id, database: database ?? null }),
  getDatabaseTableSchema: (id: string, table: string, schema?: string) =>
    invoke<DbSchemaResponse>("get_database_table_schema", { id, table, schema: schema ?? null }),
  browseDatabaseTable: (id: string, table: string, opts?: { schema?: string; limit?: number; offset?: number }) =>
    invoke<DbQueryResponse>("browse_database_table", {
      id,
      table,
      schema: opts?.schema ?? null,
      limit: opts?.limit ?? 100,
      offset: opts?.offset ?? 0,
    }),
  executeDatabaseSql: (id: string, req: DbQueryRequest) =>
    invoke<DbQueryResponse>("execute_database_sql", { id, req }),
};

export interface AppletEntry {
  key: string;
  plugin_id: string;
  plugin_name: string;
  builtin: boolean;
  slot: "applet" | "tab" | "window" | string;
  item_id: string;
  title: string;
  description: string;
  icon: string | null;
  width: number;
  height: number;
  maximized?: boolean;
  multi: boolean;
  shortcut_path: string | null;
  shortcut_name: string | null;
}

export interface ShortcutRecord {
  key: string;
  plugin_id: string;
  slot: string;
  item_id: string;
  query?: string | null;
  name: string;
  lnk_path: string;
  icon_path: string;
  new_instance: boolean;
}

/** 插件界面挂载项：component（仅内置）/ entry（iframe 页面）/ view（声明式 JSON）三选一。 */
export interface PluginUiItem {
  id?: string;
  route?: string;
  title?: string;
  label?: string;
  description?: string;
  icon?: string;
  order?: number;
  group?: string;
  group_label?: string;
  nav?: boolean;
  lazy?: boolean;
  width?: number;
  height?: number;
  multi?: boolean;
  component?: string;
  entry?: string;
  view?: string;
}

export interface PluginSlashCommand {
  trigger: string;
  label?: string;
  description?: string;
  kind?: "meta" | "prompt";
  /** kind=prompt：选择后发给 AI 的文字 */
  prompt?: string;
}

export interface PluginUi {
  applets?: PluginUiItem[];
  tabs?: PluginUiItem[];
  windows?: PluginUiItem[];
  tool_labels?: Record<string, string>;
  slash_commands?: PluginSlashCommand[];
  [slot: string]: unknown;
}

export interface PluginInfo {
  id: string;
  name: string;
  version: string;
  description: string;
  order: number;
  builtin: boolean;
  enabled: boolean;
  permissions: string[];
  tools: string[];
  ui: PluginUi | null;
  settings_schema: JsonSchema | null;
}

export interface JsonSchema {
  type?: string;
  title?: string;
  description?: string;
  properties?: Record<string, JsonSchema & { default?: unknown; enum?: unknown[]; format?: string }>;
  required?: string[];
  [key: string]: unknown;
}

export interface PluginError {
  plugin: string;
  path: string;
  message: string;
}

export interface PluginManifestList {
  generation: number;
  safe_mode: boolean;
  plugins: PluginInfo[];
  tool_labels: Record<string, string>;
  errors: PluginError[];
}

export interface PluginVersion {
  version: string;
  reason: string | null;
  at: string | null;
}

export interface RecorderStatus {
  recording: boolean; id?: string; title?: string; url?: string; channel?: string;
  elapsed_s?: number; frames?: number; events?: number; clicks?: number; marks?: number; ended_reason?: string | null;
}
export interface Recording {
  id: string; title: string; url: string; started_at: string; duration_s: number; clicks: number; marks: number;
  size: [number, number]; end_reason: string | null; exported: string | null; exported_at: string | null; thumb: string; dir: string;
}
/** 录制来源：browser 网页标签页；screen 整块屏幕；select 让用户框选区域或点选窗口；window 按名称找窗口 */
export interface RecorderStartOpts { source?: "browser" | "screen" | "window" | "region" | "select"; window?: string; monitor?: number; include_self?: boolean }
export interface RecorderExportOpts { zoom?: boolean; style?: "plain" | "padded"; zoom_scale?: number; cursor_scale?: number; fps?: number; preview?: boolean; burn_subtitles?: boolean; tighten?: boolean }
export interface RecorderExportProgress { id: string; phase: "ffmpeg" | "audio" | "font" | "scene" | "render" | "done"; done?: number; total?: number; ok?: boolean; scene?: number; scenes?: number; font?: string }
export interface ScreenshotResult { path: string; width: number; height: number; copied: boolean }
export interface ScreenWindow { hwnd: number; pid: number; title: string; process: string; rect: [number, number, number, number]; minimized: boolean }
export interface ZoomSeg { start: number; end: number; scale: number; focus?: [number, number] }
export interface MaskSeg { start: number; end: number; rect: [number, number, number, number] }
export interface CutSeg { start: number; end: number }
export interface NarrationItem { at: number; text: string; audio?: string }
export interface MusicTrack { path: string; volume: number; duck: number; fade_in: number; fade_out: number }
export interface SubtitleStyle { preset?: string; [k: string]: unknown }
export interface SceneItem { id: string; kind: "insert" | "overlay"; at: number; duration: number; file: string; title?: string; template?: string; vars?: Record<string, unknown> }
export interface TimelineDoc {
  zooms_edited: boolean; zooms: ZoomSeg[]; masks: MaskSeg[]; cuts: CutSeg[]; narration: NarrationItem[]; burn_subtitles?: boolean | null;
  music?: MusicTrack | null; tighten?: boolean | null;
  subtitle_style?: SubtitleStyle | null; scenes?: SceneItem[];
}
export interface RecorderProject {
  meta: { id: string; title: string; width: number; height: number };
  duration: number; dir: string;
  frames: [number, string][];
  clicks: { t: number; label: string }[];
  marks: { t: number; label: string; note: string }[];
  timeline: TimelineDoc;
  preview: string | null;
  burn_default: boolean;
  tighten_default: boolean;
  music_library: string[];
  music_dir: string;
  subtitle_presets?: { id: string; label: string }[];
  scene_templates?: { id: string; label: string; overlay: boolean }[];
}

export function onEvent<T>(name: string, cb: (payload: T) => void): Promise<() => void> {
  return listen<T>(name, (e) => cb(e.payload));
}

export interface ServerConnection {
  id: string; name: string; host: string; port: number; username: string; group: string; tags?: string[]; note: string; auth: "password" | "key" | "agent"; private_key: string; fingerprint: string | null; allow_host_key_changes?: boolean; last_used_at?: number | null;
}
export interface RemoteTask {
  id: string; server_id: string; server_name: string; kind: string; status: string; bytes: number; exit_code: number | null; error: string | null; started_at: string; finished_at: string | null; log_path: string;
}
export interface RemoteTaskView { task: RemoteTask; output: string; output_offset: number; next_offset: number; has_more: boolean; }

export interface CloudHealthResponse {
  status: string;
  server_id: string;
  version: string;
  uptime_secs: number;
  memory_rss_kb: number | null;
  active_tasks: number;
  connected_devices: number;
}

export interface CloudModeConfig {
  app_mode: "local" | "server";
  server_url: string;
  device_id: string;
  device_name: string;
  device_token: string;
  server_id: string;
  auto_sync: boolean;
  last_pulled_rev: number;
  last_synced_at: string;
}

export interface CloudStatusSnapshot {
  config: CloudModeConfig;
  connected: boolean;
  pending_outbox: number;
  last_error: string | null;
  server_health: CloudHealthResponse | null;
}

export interface CloudSyncReport {
  pushed: number;
  pulled: number;
  conflicts: number;
  latest_rev: number;
}

export interface DeployProbeResult {
  server_id: string;
  server_name: string;
  host: string;
  os: string;
  arch: string;
  mem_total_mb: number;
  has_systemd: boolean;
  has_cargo: boolean;
  suggested_url: string;
}

export interface DeployServerRequest {
  server_id: string;
  port: number;
  public_url: string;
  local_binary_path: string;
  download_url: string;
  auto_switch_mode: boolean;
}

export interface DeployServerResult {
  server_url: string;
  bootstrap_token: string;
  switched_to_server_mode: boolean;
  steps_log: string[];
}

export interface ServerTaskSummary {
  id: string;
  title: string;
  goal: string;
  origin_device_id: string;
  origin_session_id: number;
  status: string;
  question?: string | null;
  result?: string | null;
  last_msg_id: number;
  created_at: string;
  updated_at: string;
}

export interface ServerTaskDetail {
  task: ServerTaskSummary;
  messages: { id: number; task_id: string; role: string; content: string; meta_json: string; created_at: string }[];
  checkpoint?: Record<string, unknown> | null;
}

export type CliMigrationState =
  | "local_only"
  | "pending_migration"
  | "awaiting_cloud_login"
  | "cloud_ready_local_redundant"
  | "cloud_only"
  | "cloud_and_local_kept"
  | "not_installed";

export interface CliConfigFileMapping {
  key: string;
  win_path: string;
  linux_path: string;
}

export interface CliToolSpec {
  id: string;
  name: string;
  binary: string;
  description: string;
  sync_to_server: boolean;
  install_strategy: "builtin_recipe" | "github_release" | "npm" | "uv_tool" | "custom_script";
  recipe: string;
  package_name: string;
  github_repo: string;
  custom_linux_cmd: string;
  custom_win_cmd: string;
  auth_mode: "none" | "env_vars" | "config_files" | "env_and_files" | "oauth_device";
  env_keys: string[];
  config_files: CliConfigFileMapping[];
  verify_cmd: string;
  auth_check_cmd: string;
  login_hint?: string;
  credential_dirs_win?: string[];
  skill_keywords?: string[];
  default_skill_name?: string;
  updated_at: string;
}

export interface CliRuntimeStatus {
  tool_id: string;
  host_kind: "server" | "local";
  installed: boolean;
  version: string;
  auth_ok: boolean;
  message: string;
  checked_at: string;
}

export interface CliLocalInstallInfo {
  tool_id: string;
  installed: boolean;
  version: string;
  binary_path: string;
  install_source: string;
  uninstall_cmd: string;
  can_auto_uninstall: boolean;
  credential_paths: string[];
  kept_local: boolean;
}

export interface CliLinkedSkillInfo {
  name: string;
  cloud_adapted: boolean;
  auto_generated: boolean;
  has_backup: boolean;
}

export interface CliSkillSyncResult {
  tool_id: string;
  mode: string;
  updated_skills: string[];
  created_skills: string[];
  restored_skills: string[];
  message: string;
}

export interface CliDualProbe {
  local: CliRuntimeStatus;
  server: CliRuntimeStatus | null;
  local_install?: CliLocalInstallInfo | null;
  skill_sync?: CliSkillSyncResult | null;
}

export interface CliAccountProfile {
  id: string;
  tool_id: string;
  label: string;
  is_default: boolean;
  is_primary_home: boolean;
  auth_ok: boolean;
  identity: string;
  message: string;
  checked_at: string;
  updated_at: string;
}

export interface CliOverview {
  specs: CliToolSpec[];
  local_statuses: CliRuntimeStatus[];
  server_statuses: CliRuntimeStatus[];
  server_accounts: Record<string, CliAccountProfile[]>;
  local_installs: Record<string, CliLocalInstallInfo>;
  migration_states: Record<string, CliMigrationState>;
  linked_skills: Record<string, CliLinkedSkillInfo[]>;
  pending_attention_count: number;
  configured_secret_keys: Record<string, string[]>;
}

export interface CliInstallResult {
  tool_id: string;
  success: boolean;
  stdout: string;
  stderr: string;
  status: CliRuntimeStatus;
}

export interface CliExecResponse {
  tool_id: string;
  success: boolean;
  exit_code: number | null;
  stdout: string;
  stderr: string;
}

export interface CliUninstallResult {
  tool_id: string;
  binary_removed: boolean;
  credentials_removed: string[];
  stdout: string;
  stderr: string;
  local_info: CliLocalInstallInfo;
}

export interface CliLoginChatMessage {
  role: "user" | "assistant";
  content: string;
}

export interface CliLoginInputField {
  key: string;
  label: string;
  placeholder: string;
  secret: boolean;
}

export interface CliLoginBrowserAuth {
  title: string;
  auth_url: string;
  user_code: string;
  instructions: string;
  callback_port?: number | null;
  callback_mode?: string;
  forward_active: boolean;
  forward_note: string;
}

export interface CliLoginChatStepRequest {
  tool_id: string;
  account_id?: string | null;
  account_label?: string | null;
  messages: CliLoginChatMessage[];
  login_session_id?: string | null;
}

export interface CliLoginChatStepResponse {
  assistant_message: string;
  status: "need_user_input" | "need_browser_auth" | "completed" | "error";
  login_session_id?: string | null;
  browser_auth?: CliLoginBrowserAuth | null;
  input_fields: CliLoginInputField[];
  activity_log: string[];
  server_status?: CliRuntimeStatus | null;
  skill_sync?: CliSkillSyncResult | null;
}

export interface ScheduledJob {
  id: string;
  name: string;
  description: string;
  prompt: string;
  cron_expr: string;
  timezone: string;
  execution_target: "server" | "local_device";
  target_device_id?: string | null;
  target_device_name?: string | null;
  required_capabilities: string[];
  misfire_policy: "skip" | "run_once_on_online" | "notify_missed";
  notify_policy: "silent" | "on_failure" | "always_desktop" | "webhook";
  webhook_url?: string | null;
  enabled: boolean;
  run_count: number;
  last_run_at?: string | null;
  next_run_at?: string | null;
  created_at: string;
  updated_at: string;
}

export interface JobRunRecord {
  id: string;
  job_id: string;
  job_name: string;
  runner_type: "server" | "local_device";
  device_id: string;
  status: string;
  summary: string;
  output: string;
  started_at: string;
  finished_at?: string | null;
}

export interface ScheduledJobsView {
  current_device_id: string;
  current_device_name: string;
  app_mode: string;
  jobs: ScheduledJob[];
  runs: JobRunRecord[];
}

export interface StartupTask {
  id: string;
  name: string;
  description: string;
  enabled: boolean;
  kind: "skill_program" | "command" | "ai_prompt";
  skill_name: string;
  skill_entry: string;
  skill_runtime: "powershell" | "python" | "node" | "direct";
  skill_args: string[];
  command: string;
  shell: "powershell" | "cmd";
  workdir: string;
  prompt: string;
  trigger_mode: "on_boot" | "every_launch";
  delay_secs: number;
  retry_count: number;
  timeout_secs: number;
  notify_mode: "always" | "on_error" | "silent";
  last_status: string;
  last_run_at: string | null;
  last_boot_time: number | null;
  last_summary: string;
  last_output: string;
  run_count: number;
  created_at: string;
  updated_at: string;
}

export interface SkillProgramOption {
  skill_name: string;
  skill_description: string;
  entry: string;
  runtime: "powershell" | "python" | "node" | "direct";
}

export interface DatabaseProfileSummary {
  id: string;
  name: string;
  db_type: "mysql" | "postgres" | string;
  env: string;
  group: string;
  host: string;
  port: number;
  database: string;
  username: string;
  ssl_mode: "disabled" | "preferred" | "required" | string;
  ssh_server_id?: string | null;
  read_only: boolean;
  note: string;
  last_used_at?: number | null;
  has_password: boolean;
}

export interface UpsertDatabaseRequest {
  name: string;
  db_type: string;
  env: string;
  group: string;
  host: string;
  port: number;
  database: string;
  username: string;
  ssl_mode: string;
  ssh_server_id?: string | null;
  read_only: boolean;
  note: string;
  password?: string | null;
}

export interface TestDatabaseResponse {
  ok: boolean;
  version: string;
  latency_ms: number;
  via_ssh_tunnel: boolean;
  message: string;
}

export interface DbQueryRequest {
  sql: string;
  database?: string | null;
  max_rows?: number;
  timeout_secs?: number;
  allow_write?: boolean;
  allow_dangerous?: boolean;
}

export interface DbQueryResponse {
  risk_level: "read_only" | "write" | "dangerous";
  columns: string[];
  rows: unknown[][];
  rows_affected: number;
  truncated: boolean;
  elapsed_ms: number;
}

export interface DbTableInfo {
  schema: string;
  name: string;
  table_type: string;
  row_estimate?: number | null;
  comment: string;
}

export interface DbTablesResponse {
  database: string;
  tables: DbTableInfo[];
}

export interface DbColumnInfo {
  name: string;
  data_type: string;
  nullable: boolean;
  is_primary_key: boolean;
  default_value?: string | null;
  comment: string;
}

export interface DbIndexInfo {
  name: string;
  unique: boolean;
  columns: string[];
}

export interface DbSchemaResponse {
  schema: string;
  table: string;
  columns: DbColumnInfo[];
  indexes: DbIndexInfo[];
}
