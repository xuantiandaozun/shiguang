import { useCallback, useEffect, useMemo, useState } from "react";
import { open } from "@tauri-apps/plugin-dialog";
import { CODE_AGENT_LABELS, ipc, onEvent } from "../lib/ipc";
import type {
  AgentRun,
  AgentRunStatus,
  CliProxyConfig,
  CliTool,
  CodeAgentInfo,
  DatabaseProfileSummary,
  ServerConnection,
  ToolSessionItem,
  ToolSessionList,
  Workspace,
  WorkspaceData,
  WorkspaceDatabaseLink,
  WorkspaceLink,
  WorkspaceServerLink,
} from "../lib/ipc";
import Icon from "./Icon";

const RUN_STATUS: Record<AgentRunStatus, string> = {
  running: "执行中",
  asking: "等待回答",
  idle: "本轮结束",
  error: "出错",
  cancelled: "已中断",
  closed: "已收尾",
};

type SubPage = "workspaces" | "overview" | "tools" | "proxy";
type WorkspaceView = "all" | "recent" | "favorites" | "archived";
type DisplayMode = "cards" | "list";

const WORKSPACE_VIEWS: { id: WorkspaceView; label: string }[] = [
  { id: "all", label: "全部活跃" },
  { id: "recent", label: "最近使用" },
  { id: "favorites", label: "已收藏" },
  { id: "archived", label: "已归档" },
];

interface Draft {
  id: number;
  name: string;
  group_name: string;
  default_tool_id: number | null;
  root: string;
  aliases: string;
  summary: string;
  deploy: string;
  verify: string;
  tools: string;
  links: string;
  rules: string;
  notes: string;
  servers: WorkspaceServerLink[];
  databases: WorkspaceDatabaseLink[];
  default_agent: string;
  agent_mode: string;
}

const EMPTY_DRAFT: Draft = {
  id: 0,
  name: "",
  group_name: "",
  default_tool_id: null,
  root: "",
  aliases: "",
  summary: "",
  deploy: "",
  verify: "",
  tools: "",
  links: "",
  rules: "",
  notes: "",
  servers: [],
  databases: [],
  default_agent: "",
  agent_mode: "",
};

const lines = (s: string) =>
  s
    .split("\n")
    .map((l) => l.trim())
    .filter(Boolean);

const linkText = (l: WorkspaceLink | string) =>
  typeof l === "string" ? l : l.label ? `${l.label} ${l.url}` : l.url;

function toDraft(w: Workspace): Draft {
  const d = w.data ?? {};
  return {
    id: w.id,
    name: w.name ?? "",
    group_name: w.group_name ?? "",
    default_tool_id: w.default_tool_id ?? null,
    root: w.root ?? "",
    aliases: (d.aliases ?? []).join("、"),
    summary: d.summary ?? "",
    deploy: d.deploy ?? "",
    verify: (d.verify_commands ?? []).join("\n"),
    tools: d.tools ?? "",
    links: (d.links ?? []).map(linkText).join("\n"),
    rules: (d.rules ?? []).join("\n"),
    notes: (d.notes ?? []).join("\n"),
    servers: (d.servers ?? []).map((s) => ({
      server_id: s.server_id ?? "",
      role: s.role ?? "",
      service_name: s.service_name ?? "",
      log_path: s.log_path ?? "",
      restart_cmd: s.restart_cmd ?? "",
    })),
    databases: (d.databases ?? []).map((db) => ({
      database_id: db.database_id ?? "",
      role: db.role ?? "",
      note: db.note ?? "",
    })),
    default_agent: d.default_agent ?? "",
    agent_mode: d.agent_mode ?? "",
  };
}

function toData(d: Draft): WorkspaceData {
  const links: WorkspaceLink[] = lines(d.links).map((l) => {
    const m = l.match(/^(.*?)[\s：:]*(https?:\/\/\S+)$/);
    return m ? { label: m[1].trim(), url: m[2] } : { label: "", url: l };
  });
  return {
    aliases: d.aliases
      .split(/[、,，\n]/)
      .map((s) => s.trim())
      .filter(Boolean),
    summary: d.summary,
    deploy: d.deploy,
    verify_commands: lines(d.verify),
    tools: d.tools,
    links,
    rules: lines(d.rules),
    notes: lines(d.notes),
    servers: d.servers.filter((s) => s.server_id.trim()),
    databases: d.databases.filter((db) => db.database_id.trim()),
    default_agent: d.default_agent as WorkspaceData["default_agent"],
    agent_mode: d.agent_mode as WorkspaceData["agent_mode"],
  };
}

function parseTimestamp(value: string | null | undefined): number {
  if (!value) return 0;
  const normalized = value.includes("T") ? value : value.replace(" ", "T");
  const ms = Date.parse(normalized);
  return Number.isNaN(ms) ? 0 : ms;
}

function workspaceSortValue(w: Workspace): number {
  return parseTimestamp(w.last_used_at) || parseTimestamp(w.updated_at) || parseTimestamp(w.created_at);
}

function formatTime(value: string | null | undefined): string {
  const ms = parseTimestamp(value);
  if (!ms) return "未启动";
  const diff = Date.now() - ms;
  if (diff >= 0 && diff < 60_000) return "刚刚";
  if (diff >= 0 && diff < 3_600_000) return `${Math.floor(diff / 60_000)} 分钟前`;
  if (diff >= 0 && diff < 86_400_000) return `${Math.floor(diff / 3_600_000)} 小时前`;
  return new Intl.DateTimeFormat("zh-CN", {
    month: "2-digit",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
  }).format(new Date(ms));
}

function groupLabel(groupName: string): string {
  return groupName.trim() || "未分组";
}

function readableError(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

const inputCls =
  "w-full rounded-lg border border-slate-300 bg-white px-3 py-2 text-[13px] text-slate-900 outline-none focus:border-amber-600 placeholder:text-slate-400";
const btnCls =
  "ui-button inline-flex items-center justify-center gap-1.5 rounded-lg h-9 px-3.5 text-[13px] disabled:opacity-40 disabled:cursor-not-allowed";
const cardBtnCls =
  "ui-button inline-flex items-center justify-center gap-1.5 rounded-lg h-8 px-2.5 text-xs disabled:opacity-40 disabled:cursor-not-allowed whitespace-nowrap";

function Field({
  label,
  hint,
  children,
}: {
  label: string;
  hint?: string;
  children: React.ReactNode;
}) {
  return (
    <label className="block">
      <span className="mb-1.5 block text-xs font-medium text-slate-700">
        {label}
        {hint && <span className="ml-1.5 font-normal text-slate-400">{hint}</span>}
      </span>
      {children}
    </label>
  );
}

export default function WorkspacesTab() {
  const [subPage, setSubPage] = useState<SubPage>("workspaces");
  const [displayMode, setDisplayMode] = useState<DisplayMode>(() => {
    try {
      return localStorage.getItem("workspaces-display-mode") === "list" ? "list" : "cards";
    } catch {
      return "cards";
    }
  });

  useEffect(() => {
    try {
      localStorage.setItem("workspaces-display-mode", displayMode);
    } catch {
      /* ignore */
    }
  }, [displayMode]);

  // Core data
  const [workspaces, setWorkspaces] = useState<Workspace[]>([]);
  const [cliTools, setCliTools] = useState<CliTool[]>([]);
  const [proxy, setProxy] = useState<CliProxyConfig>({ enabled: false, host: "127.0.0.1", port: "7890" });
  const [serverList, setServerList] = useState<ServerConnection[]>([]);
  const [dbList, setDbList] = useState<DatabaseProfileSummary[]>([]);
  const [agents, setAgents] = useState<CodeAgentInfo[] | null>(null);
  const [runs, setRuns] = useState<AgentRun[]>([]);
  const [agentPaths, setAgentPaths] = useState<Record<string, string>>({});

  // Selection & filtering
  const [selectedWorkspaceId, setSelectedWorkspaceId] = useState<number | null>(null);
  const [selectedToolId, setSelectedToolId] = useState<number | null>(null);
  const [workspaceView, setWorkspaceView] = useState<WorkspaceView>("all");
  const [workspaceGroupFilter, setWorkspaceGroupFilter] = useState<string>("all");
  const [workspaceSearch, setWorkspaceSearch] = useState("");
  const [contextMenu, setContextMenu] = useState<{ x: number; y: number; workspace: Workspace } | null>(null);
  const [confirmDeleteWorkspace, setConfirmDeleteWorkspace] = useState<Workspace | null>(null);

  // Edit / create workspace modal
  const [draft, setDraft] = useState<Draft | null>(null);

  // Tool session modal
  const [sessionModalWorkspace, setSessionModalWorkspace] = useState<Workspace | null>(null);
  const [modalToolId, setModalToolId] = useState<number | null>(null);
  const [modalToolSessions, setModalToolSessions] = useState<ToolSessionList | null>(null);
  const [loadingModalSessions, setLoadingModalSessions] = useState(false);

  // Custom CLI tool form
  const [toolDraft, setToolDraft] = useState<{ id: number; name: string; command: string; enabled: boolean } | null>(null);
  const [pendingDeleteToolId, setPendingDeleteToolId] = useState<number | null>(null);

  // Feedback
  const [busy, setBusy] = useState(false);
  const [statusMsg, setStatusMsg] = useState<{ text: string; isError?: boolean } | null>(null);

  const showNotice = useCallback((text: string, isError = false) => {
    setStatusMsg({ text, isError });
  }, []);

  useEffect(() => {
    if (!statusMsg || statusMsg.isError) return;
    const t = window.setTimeout(() => setStatusMsg(null), 3800);
    return () => window.clearTimeout(t);
  }, [statusMsg]);

  useEffect(() => {
    if (!contextMenu) return;
    const close = () => setContextMenu(null);
    window.addEventListener("click", close);
    window.addEventListener("blur", close);
    window.addEventListener("scroll", close, true);
    return () => {
      window.removeEventListener("click", close);
      window.removeEventListener("blur", close);
      window.removeEventListener("scroll", close, true);
    };
  }, [contextMenu]);

  const refreshAll = useCallback(
    async (refreshTools = false) => {
      try {
        const [ws, tools, proxyCfg, rs, srvs, dbs] = await Promise.all([
          ipc.listWorkspaces(),
          ipc.listCliTools(refreshTools),
          ipc.getCliProxyConfig(),
          ipc.listAgentRuns(),
          ipc.serverAction<ServerConnection[]>("list_servers").catch(() => []),
          ipc.listDatabases().catch(() => []),
        ]);
        setWorkspaces(ws);
        setCliTools(tools);
        setProxy(proxyCfg);
        setRuns(rs);
        setServerList(Array.isArray(srvs) ? srvs : []);
        setDbList(Array.isArray(dbs) ? dbs : []);
        setSelectedWorkspaceId((prev) => (ws.some((w) => w.id === prev) ? prev : ws[0]?.id ?? null));
        setSelectedToolId((prev) =>
          tools.some((t) => t.id === prev) ? prev : tools.find((t) => t.enabled)?.id ?? tools[0]?.id ?? null
        );
      } catch (e) {
        showNotice(`加载失败：${readableError(e)}`, true);
      }
    },
    [showNotice]
  );

  const loadAgents = useCallback(async () => {
    try {
      const list = await ipc.listCodeAgents();
      setAgents(list);
      setAgentPaths(Object.fromEntries(list.map((a) => [a.kind, a.path_override])));
    } catch (e) {
      showNotice(`检测编码智能体失败：${readableError(e)}`, true);
    }
  }, [showNotice]);

  useEffect(() => {
    void refreshAll(false);
    void loadAgents();
    let active = true;
    const stops: (() => void)[] = [];
    for (const name of ["workspaces-changed", "agent-run-changed", "servers-changed", "databases-changed"]) {
      onEvent(name, () => {
        if (active) void refreshAll(false);
      }).then((stop) => {
        if (active) stops.push(stop);
        else stop();
      });
    }
    return () => {
      active = false;
      stops.forEach((s) => s());
    };
  }, [refreshAll, loadAgents]);

  // Derived data
  const enabledTools = useMemo(() => cliTools.filter((t) => t.enabled), [cliTools]);
  const readyToolCount = useMemo(() => cliTools.filter((t) => t.detected_path).length, [cliTools]);
  const selectedWorkspace = useMemo(
    () => workspaces.find((w) => w.id === selectedWorkspaceId) ?? null,
    [workspaces, selectedWorkspaceId]
  );
  const selectedTool = useMemo(
    () => cliTools.find((t) => t.id === selectedToolId) ?? null,
    [cliTools, selectedToolId]
  );

  const proxyPreview = useMemo(() => {
    if (!proxy.enabled) return "未启用";
    if (!proxy.host.trim() || !proxy.port.trim()) return "配置不完整";
    return `http://${proxy.host.trim()}:${proxy.port.trim()}`;
  }, [proxy]);

  const activeWorkspaces = useMemo(() => workspaces.filter((w) => !w.archived), [workspaces]);
  const archivedWorkspaces = useMemo(() => workspaces.filter((w) => w.archived), [workspaces]);

  const recentWorkspaces = useMemo(
    () =>
      [...activeWorkspaces]
        .sort((a, b) => workspaceSortValue(b) - workspaceSortValue(a))
        .slice(0, 6),
    [activeWorkspaces]
  );

  const allGroupNames = useMemo(() => {
    const set = new Set<string>();
    for (const w of workspaces) {
      const g = w.group_name.trim();
      if (g) set.add(g);
    }
    return Array.from(set).sort((a, b) => a.localeCompare(b, "zh-CN"));
  }, [workspaces]);

  const viewCounts = useMemo(
    () => ({
      all: activeWorkspaces.length,
      recent: Math.min(activeWorkspaces.length, 12),
      favorites: activeWorkspaces.filter((w) => w.favorite).length,
      archived: archivedWorkspaces.length,
    }),
    [activeWorkspaces, archivedWorkspaces]
  );

  const workspaceBaseList = useMemo(() => {
    if (workspaceView === "archived") return archivedWorkspaces;
    if (workspaceView === "favorites") return activeWorkspaces.filter((w) => w.favorite);
    if (workspaceView === "recent") {
      return [...activeWorkspaces]
        .sort((a, b) => workspaceSortValue(b) - workspaceSortValue(a))
        .slice(0, 12);
    }
    return activeWorkspaces;
  }, [workspaceView, activeWorkspaces, archivedWorkspaces]);

  const groupTabs = useMemo(() => {
    const counts = new Map<string, number>();
    for (const w of workspaceBaseList) {
      const key = w.group_name.trim();
      counts.set(key, (counts.get(key) ?? 0) + 1);
    }
    const sorted = Array.from(counts.entries()).sort((a, b) => {
      if (a[0] === "") return 1;
      if (b[0] === "") return -1;
      return b[1] - a[1] || a[0].localeCompare(b[0], "zh-CN");
    });
    return [
      { value: "all", label: "全部分组", count: workspaceBaseList.length },
      ...sorted.map(([g, count]) => ({
        value: g,
        label: groupLabel(g),
        count,
      })),
    ];
  }, [workspaceBaseList]);

  useEffect(() => {
    if (workspaceGroupFilter === "all") return;
    if (!groupTabs.some((t) => t.value === workspaceGroupFilter)) {
      setWorkspaceGroupFilter("all");
    }
  }, [groupTabs, workspaceGroupFilter]);

  const visibleWorkspaces = useMemo(() => {
    let items = [...workspaceBaseList];
    if (workspaceGroupFilter !== "all") {
      items = items.filter((w) => w.group_name.trim() === workspaceGroupFilter);
    }
    const q = workspaceSearch.trim().toLowerCase();
    if (q) {
      items = items.filter((w) => {
        const hay = `${w.name} ${w.root} ${w.group_name} ${(w.data.aliases ?? []).join(" ")} ${w.data.summary ?? ""}`.toLowerCase();
        return hay.includes(q);
      });
    }
    return items;
  }, [workspaceBaseList, workspaceGroupFilter, workspaceSearch]);

  // Actions
  function selectWorkspace(w: Workspace) {
    setSelectedWorkspaceId(w.id);
    if (w.default_tool_id && cliTools.some((t) => t.id === w.default_tool_id)) {
      setSelectedToolId(w.default_tool_id);
    }
  }

  function openContextMenu(e: React.MouseEvent, w: Workspace) {
    e.preventDefault();
    e.stopPropagation();
    selectWorkspace(w);
    const x = Math.min(e.clientX, window.innerWidth - 210);
    const y = Math.min(e.clientY, window.innerHeight - 310);
    setContextMenu({ x: Math.max(8, x), y: Math.max(8, y), workspace: w });
  }

  async function importFromCliManager() {
    setBusy(true);
    try {
      const report = await ipc.importWorkspacesFromCliManager();
      await refreshAll(false);
      showNotice(
        `已同步 CLI Manager：新增 ${report.added} 个、更新 ${report.updated} 个${
          report.proxy_imported ? "，并同步了代理配置" : ""
        }`
      );
    } catch (e) {
      showNotice(`同步失败：${readableError(e)}`, true);
    } finally {
      setBusy(false);
    }
  }

  async function quickAddWorkspace() {
    const dir = await open({ directory: true, multiple: false, title: "选择工作区目录" });
    if (typeof dir !== "string") return;
    setBusy(true);
    try {
      const groupArg =
        workspaceGroupFilter !== "all" && workspaceGroupFilter !== ""
          ? workspaceGroupFilter
          : undefined;
      const saved = await ipc.quickAddWorkspace(dir, undefined, groupArg);
      await refreshAll(false);
      setSelectedWorkspaceId(saved.id);
      showNotice(`已添加工作区：${saved.name}`);
    } catch (e) {
      showNotice(`添加失败：${readableError(e)}`, true);
    } finally {
      setBusy(false);
    }
  }

  async function pickFolderForDraft(detectAfter: boolean) {
    const dir = await open({ directory: true, multiple: false, title: "选择项目根目录" });
    if (typeof dir !== "string") return;
    if (!detectAfter) {
      setDraft((d) => (d ? { ...d, root: dir } : d));
      return;
    }
    setBusy(true);
    try {
      const found = await ipc.detectWorkspace(dir);
      setDraft({
        ...EMPTY_DRAFT,
        group_name:
          workspaceGroupFilter !== "all" && workspaceGroupFilter !== ""
            ? workspaceGroupFilter
            : "",
        name: String(found.name ?? ""),
        root: String(found.root ?? dir),
        summary: String(found.summary ?? ""),
        deploy: String(found.deploy ?? ""),
        verify: ((found.verify_commands as string[]) ?? []).join("\n"),
      });
    } catch (e) {
      showNotice(`识别失败：${readableError(e)}`, true);
    } finally {
      setBusy(false);
    }
  }

  async function saveDraft() {
    if (!draft) return;
    if (!draft.name.trim()) {
      showNotice("工作区名称不能为空", true);
      return;
    }
    setBusy(true);
    try {
      const saved = await ipc.saveWorkspace(draft.id, draft.name.trim(), draft.root.trim(), toData(draft), {
        groupName: draft.group_name.trim(),
        defaultToolId: draft.default_tool_id,
      });
      setDraft(null);
      await refreshAll(false);
      setSelectedWorkspaceId(saved.id);
      showNotice(`已保存工作区：${saved.name}`);
    } catch (e) {
      showNotice(`保存失败：${readableError(e)}`, true);
    } finally {
      setBusy(false);
    }
  }

  async function removeWorkspace(w: Workspace) {
    setBusy(true);
    try {
      await ipc.deleteWorkspace(w.id);
      setConfirmDeleteWorkspace(null);
      await refreshAll(false);
      showNotice(`已移除工作区：${w.name}`);
    } catch (e) {
      showNotice(`删除失败：${readableError(e)}`, true);
    } finally {
      setBusy(false);
    }
  }

  async function toggleFavorite(w: Workspace) {
    setBusy(true);
    try {
      const updated = await ipc.toggleWorkspaceFavorite(w.id);
      setWorkspaces((prev) => prev.map((x) => (x.id === w.id ? updated : x)));
      showNotice(updated.favorite ? `已收藏 ${w.name}` : `已取消收藏 ${w.name}`);
    } catch (e) {
      showNotice(readableError(e), true);
    } finally {
      setBusy(false);
    }
  }

  async function toggleArchived(w: Workspace) {
    setBusy(true);
    try {
      const updated = await ipc.toggleWorkspaceArchived(w.id);
      setWorkspaces((prev) => prev.map((x) => (x.id === w.id ? updated : x)));
      showNotice(updated.archived ? `已归档 ${w.name}` : `已恢复 ${w.name}`);
    } catch (e) {
      showNotice(readableError(e), true);
    } finally {
      setBusy(false);
    }
  }

  async function setDefaultTool(w: Workspace, toolId: number | null) {
    setBusy(true);
    try {
      const updated = await ipc.setWorkspaceDefaultTool(w.id, toolId);
      setWorkspaces((prev) => prev.map((x) => (x.id === w.id ? updated : x)));
      if (toolId === null) {
        showNotice(`已清除 ${w.name} 的默认工具`);
      } else {
        const tool = cliTools.find((t) => t.id === toolId);
        showNotice(`已设置 ${w.name} 默认工具为 ${tool?.name ?? toolId}`);
      }
    } catch (e) {
      showNotice(readableError(e), true);
    } finally {
      setBusy(false);
    }
  }

  async function launchWorkspace(w: Workspace, explicitToolId?: number | null) {
    if (!w.root.trim()) {
      showNotice(`「${w.name}」未配置本地路径，无法启动本地 CLI`, true);
      return;
    }
    const toolId = explicitToolId ?? w.default_tool_id ?? selectedToolId;
    if (!toolId) {
      showNotice("请先选择一个启动工具", true);
      return;
    }
    setBusy(true);
    try {
      await ipc.launchWorkspaceCli(w.id, toolId);
      const tool = cliTools.find((t) => t.id === toolId);
      showNotice(`已在 ${w.name} 启动 ${tool?.name ?? "CLI"}`);
    } catch (e) {
      showNotice(`启动失败：${readableError(e)}`, true);
    } finally {
      setBusy(false);
    }
  }

  async function openInVSCode(w: Workspace) {
    if (!w.root.trim()) {
      showNotice(`「${w.name}」未配置本地路径`, true);
      return;
    }
    setBusy(true);
    try {
      await ipc.openWorkspaceInVSCode(w.id);
      setSelectedWorkspaceId(w.id);
      showNotice(`已用 VS Code 打开 ${w.name}`);
    } catch (e) {
      showNotice(readableError(e), true);
    } finally {
      setBusy(false);
    }
  }

  async function openInExplorer(w: Workspace) {
    if (!w.root.trim()) {
      showNotice(`「${w.name}」未配置本地路径`, true);
      return;
    }
    setBusy(true);
    try {
      await ipc.openWorkspaceInExplorer(w.id);
      showNotice(`已在资源管理器中打开 ${w.name}`);
    } catch (e) {
      showNotice(readableError(e), true);
    } finally {
      setBusy(false);
    }
  }

  // Tool sessions modal
  const queryModalSessions = useCallback(
    async (workspace: Workspace, toolId: number | null) => {
      if (!toolId) {
        setModalToolSessions(null);
        return;
      }
      setLoadingModalSessions(true);
      try {
        const res = await ipc.listWorkspaceToolSessions(workspace.id, toolId);
        setModalToolSessions(res);
      } catch (e) {
        setModalToolSessions(null);
        showNotice(`查询会话失败：${readableError(e)}`, true);
      } finally {
        setLoadingModalSessions(false);
      }
    },
    [showNotice]
  );

  function openSessionModal(w: Workspace) {
    if (!w.root.trim()) {
      showNotice(`「${w.name}」未配置本地路径，无法查询会话`, true);
      return;
    }
    const tid = w.default_tool_id ?? selectedToolId ?? enabledTools[0]?.id ?? null;
    setSessionModalWorkspace(w);
    setModalToolId(tid);
    setModalToolSessions(null);
    if (tid) {
      void queryModalSessions(w, tid);
    }
  }

  async function openToolSessionItem(item: ToolSessionItem) {
    if (!sessionModalWorkspace || !modalToolId) return;
    setBusy(true);
    try {
      await ipc.openWorkspaceToolSession(sessionModalWorkspace.id, modalToolId, item.id);
      showNotice(`已打开会话：${item.title}`);
    } catch (e) {
      showNotice(readableError(e), true);
    } finally {
      setBusy(false);
    }
  }

  async function openInteractivePicker() {
    if (!sessionModalWorkspace || !modalToolId) return;
    setBusy(true);
    try {
      await ipc.openWorkspaceToolSessionPicker(sessionModalWorkspace.id, modalToolId);
      showNotice("已在终端打开交互式会话选择器");
    } catch (e) {
      showNotice(readableError(e), true);
    } finally {
      setBusy(false);
    }
  }

  // CLI tool management
  async function saveToolDraft() {
    if (!toolDraft) return;
    if (!toolDraft.name.trim() || !toolDraft.command.trim()) {
      showNotice("工具名称和启动命令不能为空", true);
      return;
    }
    setBusy(true);
    try {
      const list = await ipc.saveCliTool(
        toolDraft.id,
        toolDraft.name.trim(),
        toolDraft.command.trim(),
        toolDraft.enabled
      );
      setCliTools(list);
      setToolDraft(null);
      showNotice(`已保存工具：${toolDraft.name.trim()}`);
    } catch (e) {
      showNotice(readableError(e), true);
    } finally {
      setBusy(false);
    }
  }

  async function toggleToolEnabled(tool: CliTool) {
    setBusy(true);
    try {
      const list = await ipc.saveCliTool(tool.id, tool.name, tool.command, !tool.enabled);
      setCliTools(list);
      showNotice(!tool.enabled ? `已启用 ${tool.name}` : `已禁用 ${tool.name}`);
    } catch (e) {
      showNotice(readableError(e), true);
    } finally {
      setBusy(false);
    }
  }

  async function removeCliTool(tool: CliTool) {
    setBusy(true);
    try {
      const list = await ipc.deleteCliTool(tool.id);
      setCliTools(list);
      setPendingDeleteToolId(null);
      if (selectedToolId === tool.id) {
        setSelectedToolId(list[0]?.id ?? null);
      }
      showNotice(`已删除工具：${tool.name}`);
    } catch (e) {
      showNotice(readableError(e), true);
    } finally {
      setBusy(false);
    }
  }

  async function restoreBuiltins() {
    setBusy(true);
    try {
      const list = await ipc.restoreBuiltinCliTools();
      setCliTools(list);
      showNotice("已恢复内置 CLI 工具清单");
    } catch (e) {
      showNotice(readableError(e), true);
    } finally {
      setBusy(false);
    }
  }

  // Proxy
  async function saveProxyConfig(e: React.FormEvent) {
    e.preventDefault();
    setBusy(true);
    try {
      const saved = await ipc.saveCliProxyConfig(proxy);
      setProxy(saved);
      showNotice(saved.enabled ? `代理已保存：http://${saved.host}:${saved.port}` : "代理已关闭");
    } catch (e) {
      showNotice(readableError(e), true);
    } finally {
      setBusy(false);
    }
  }

  // Code agent config
  async function saveCodeAgent(a: CodeAgentInfo, enabled: boolean) {
    try {
      const list = await ipc.setCodeAgent(a.kind, enabled, agentPaths[a.kind] ?? "");
      setAgents(list);
      showNotice(`已更新智能体 ${a.label}`);
    } catch (e) {
      showNotice(`保存智能体设置失败：${readableError(e)}`, true);
    }
  }

  const setDraftField =
    (k: keyof Draft) =>
    (e: React.ChangeEvent<HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement>) =>
      setDraft((d) => (d ? { ...d, [k]: e.target.value } : d));

  // Comfortable, ergonomic workspace card designed for maximized desktop screens
  function renderWorkspaceCard(w: Workspace, compact = false) {
    const isSelected = w.id === selectedWorkspaceId;
    const hasRoot = Boolean(w.root.trim());
    return (
      <article
        key={w.id}
        onClick={() => selectWorkspace(w)}
        onDoubleClick={() => hasRoot && void launchWorkspace(w)}
        onContextMenu={(e) => openContextMenu(e, w)}
        className={`ws-card cursor-pointer rounded-xl p-4 flex flex-col justify-between gap-3 ${
          isSelected ? "is-selected" : ""
        } ${w.archived ? "is-archived" : ""}`}
      >
        <div className="space-y-2 min-w-0">
          {/* 顶行：大号星标 + 项目名 + 分组 + 最近时间 */}
          <div className="flex items-center justify-between gap-2">
            <div className="flex items-center gap-2 min-w-0">
              <button
                type="button"
                disabled={busy}
                onClick={(e) => {
                  e.stopPropagation();
                  void toggleFavorite(w);
                }}
                title={w.favorite ? "取消收藏" : "收藏工作区"}
                className={`inline-flex h-7 w-7 items-center justify-center shrink-0 rounded-lg transition hover:bg-amber-50 ${
                  w.favorite ? "text-amber-500" : "text-slate-300 hover:text-amber-500"
                }`}
              >
                <Icon
                  name="star"
                  className="w-4 h-4"
                  style={w.favorite ? { fill: "currentColor" } : undefined}
                />
              </button>
              <h3 className="truncate text-[15px] font-semibold text-slate-900">{w.name}</h3>
              {w.group_name.trim() && (
                <span className="shrink-0 rounded-md bg-amber-50 border border-amber-200/80 px-2 py-0.5 text-[11px] font-medium text-amber-800">
                  {w.group_name.trim()}
                </span>
              )}
              {w.archived && (
                <span className="shrink-0 rounded-md bg-slate-100 border border-slate-200 px-2 py-0.5 text-[11px] text-slate-500">
                  已归档
                </span>
              )}
            </div>
            <span className="shrink-0 text-xs text-slate-400 tabular-nums">
              {formatTime(w.last_used_at)}
            </span>
          </div>

          {/* 路径 */}
          <p className="truncate text-xs text-slate-500 font-mono pl-9" title={w.root || undefined}>
            {w.root || "（无本地路径 · 仅云端运维项目）"}
          </p>

          {/* 摘要 / 关联服务器 / 关联数据库 */}
          {!compact &&
            (w.data.summary ||
              w.data.deploy ||
              (w.data.servers ?? []).length > 0 ||
              (w.data.databases ?? []).length > 0) && (
              <div className="pl-9 space-y-1.5">
                {w.data.summary && (
                  <p className="truncate text-xs text-slate-600" title={w.data.summary}>
                    {w.data.summary}
                  </p>
                )}
                {((w.data.servers ?? []).length > 0 ||
                  (w.data.databases ?? []).length > 0 ||
                  w.data.deploy) && (
                  <div className="flex flex-wrap items-center gap-1.5 text-[11px]">
                    {w.data.deploy && (
                      <span
                        className="truncate max-w-[220px] rounded-md bg-amber-50 px-2 py-0.5 text-amber-800"
                        title={w.data.deploy}
                      >
                        部署: {w.data.deploy}
                      </span>
                    )}
                    {(w.data.servers ?? []).map((s, i) => {
                      const srv = serverList.find((x) => x.id === s.server_id);
                      const label = srv ? srv.name : s.server_id;
                      return (
                        <span
                          key={`s-${i}`}
                          className="rounded-md border border-sky-500/30 bg-sky-500/10 px-2 py-0.5 text-sky-400"
                        >
                          服务器: {label}
                          {s.role ? ` (${s.role})` : ""}
                        </span>
                      );
                    })}
                    {(w.data.databases ?? []).map((d, i) => {
                      const db = dbList.find((x) => x.id === d.database_id);
                      return (
                        <span
                          key={`d-${i}`}
                          className="rounded-md border border-emerald-500/30 bg-emerald-50 px-2 py-0.5 text-emerald-700"
                        >
                          数据库: {db ? db.name : d.database_id}
                        </span>
                      );
                    })}
                  </div>
                )}
              </div>
            )}
        </div>

        {/* 底部操作区：舒适高度 h-8，清晰文字，方便点击 */}
        <div
          className="space-y-2 pt-2.5 border-t border-slate-100"
          onClick={(e) => e.stopPropagation()}
        >
          <div className="flex items-center gap-2">
            <select
              className="flex-1 min-w-0 h-8 rounded-lg border border-slate-200 bg-slate-50/80 px-2.5 text-xs text-slate-800 outline-none hover:border-amber-400 focus:border-amber-500"
              value={w.default_tool_id ?? ""}
              disabled={busy}
              title="该工作区默认启动的 CLI 工具"
              onChange={(e) => void setDefaultTool(w, e.target.value ? Number(e.target.value) : null)}
            >
              <option value="">默认工具：跟随顶部选择</option>
              {cliTools.map((t) => (
                <option key={t.id} value={t.id}>
                  默认：{t.name}
                  {t.detected_path ? "" : " ⚠"}
                </option>
              ))}
            </select>
            <button
              type="button"
              disabled={busy || !hasRoot}
              onClick={() => void launchWorkspace(w)}
              className={`${cardBtnCls} ui-primary px-3.5 font-medium shrink-0`}
              title={hasRoot ? "在终端启动 CLI 工具（也可双击卡片）" : "需先配置本地根目录"}
            >
              <Icon name="terminal" className="w-3.5 h-3.5" />
              启动终端
            </button>
          </div>

          <div className="flex flex-wrap items-center gap-1.5">
            <button
              type="button"
              disabled={busy || !hasRoot}
              onClick={() => openSessionModal(w)}
              className={cardBtnCls}
            >
              会话
            </button>
            <button
              type="button"
              disabled={busy || !hasRoot}
              onClick={() => void openInVSCode(w)}
              className={cardBtnCls}
            >
              VS Code
            </button>
            <button
              type="button"
              disabled={busy || !hasRoot}
              onClick={() => void openInExplorer(w)}
              className={cardBtnCls}
            >
              打开目录
            </button>
            {!compact && (
              <>
                <button
                  type="button"
                  disabled={busy}
                  onClick={() => setDraft(toDraft(w))}
                  className={cardBtnCls}
                >
                  编辑
                </button>
                <button
                  type="button"
                  disabled={busy}
                  onClick={(e) => openContextMenu(e, w)}
                  className={`${cardBtnCls} ml-auto`}
                >
                  更多 ▾
                </button>
              </>
            )}
          </div>
        </div>
      </article>
    );
  }

  return (
    <div className="workspace-page space-y-4 text-sm">
      {/* 顶部子导航栏（仅 4 个高频页签，按钮宽大易点） */}
      <div className="flex flex-wrap items-center justify-between gap-3 border-b border-slate-200 pb-3">
        <div className="flex flex-wrap items-center gap-2" role="tablist" aria-label="工作区功能页">
          {(
            [
              { id: "workspaces", label: "工作区", badge: String(activeWorkspaces.length) },
              { id: "overview", label: "快速启动", badge: null },
              { id: "tools", label: "CLI 工具与智能体", badge: `${readyToolCount}/${cliTools.length}` },
              { id: "proxy", label: "终端代理", badge: proxy.enabled ? "已开启" : "未开启" },
            ] as { id: SubPage; label: string; badge: string | null }[]
          ).map((item) => (
            <button
              key={item.id}
              type="button"
              role="tab"
              aria-selected={subPage === item.id}
              onClick={() => setSubPage(item.id)}
              className={`ws-chip inline-flex items-center gap-2 rounded-lg h-9 px-4 text-[13px] ${
                subPage === item.id ? "is-active" : ""
              }`}
            >
              <span>{item.label}</span>
              {item.badge !== null && (
                <span className="rounded-full bg-black/5 px-2 py-0.5 text-[11px] tabular-nums">
                  {item.badge}
                </span>
              )}
            </button>
          ))}
        </div>

        <div className="flex items-center gap-2.5">
          {statusMsg && (
            <span
              role={statusMsg.isError ? "alert" : "status"}
              className={`max-w-[380px] truncate rounded-lg px-2.5 py-1.5 text-xs ${
                statusMsg.isError
                  ? "bg-rose-50 text-rose-700 font-medium"
                  : "bg-amber-50 text-amber-800"
              }`}
              title={statusMsg.text}
            >
              {statusMsg.text}
            </span>
          )}
          <button
            type="button"
            disabled={busy}
            onClick={() => void refreshAll(true)}
            className={btnCls}
            title="刷新工作区并重新检测 PATH 工具"
          >
            <Icon name="refresh" className="w-4 h-4" />
            刷新
          </button>
        </div>
      </div>

      {/* ==================== 1. 工作区管理（左侧分组栏 + 右侧工作区列表/卡片） ==================== */}
      {subPage === "workspaces" && (
        <div className="flex flex-col md:flex-row gap-5 items-start">
          {/* 左侧视图与分组导航栏 */}
          <aside className="w-full md:w-52 shrink-0 rounded-xl border border-slate-200 bg-slate-50/60 p-2.5 space-y-3">
            <div className="space-y-1">
              <div className="px-2.5 py-1 text-[11px] font-semibold uppercase tracking-wider text-slate-400">
                视图
              </div>
              {WORKSPACE_VIEWS.map((v) => {
                const active = workspaceView === v.id;
                return (
                  <button
                    key={v.id}
                    type="button"
                    onClick={() => setWorkspaceView(v.id)}
                    className={`server-group-btn flex w-full items-center justify-between rounded-lg px-3 py-2 text-[13px] ${
                      active ? "is-active" : "text-slate-700"
                    }`}
                  >
                    <span>{v.label}</span>
                    <span className="text-xs opacity-70 tabular-nums">{viewCounts[v.id]}</span>
                  </button>
                );
              })}
            </div>

            <div className="border-t border-slate-200 pt-3 space-y-1">
              <div className="px-2.5 py-1 text-[11px] font-semibold uppercase tracking-wider text-slate-400">
                分组
              </div>
              <div className="max-h-[420px] overflow-y-auto scrollbar-thin space-y-1">
                {groupTabs.map((tab) => {
                  const active = workspaceGroupFilter === tab.value;
                  return (
                    <button
                      key={tab.value || "__ungrouped__"}
                      type="button"
                      onClick={() => setWorkspaceGroupFilter(tab.value)}
                      className={`server-group-btn flex w-full items-center justify-between rounded-lg px-3 py-2 text-[13px] ${
                        active ? "is-active" : "text-slate-700"
                      }`}
                    >
                      <span className="truncate">{tab.label}</span>
                      <span className="text-xs opacity-70 tabular-nums shrink-0 ml-1.5">
                        {tab.count}
                      </span>
                    </button>
                  );
                })}
              </div>
            </div>

            <div className="border-t border-slate-200 pt-2.5">
              <button
                type="button"
                disabled={busy}
                onClick={() => void importFromCliManager()}
                className="ui-button flex w-full h-9 items-center justify-center gap-1.5 rounded-lg text-xs"
                title="从本机 CLI Manager 同步全部工作区、分组、默认工具与代理"
              >
                <Icon name="download" className="w-3.5 h-3.5" />
                同步 CLI Manager
              </button>
            </div>
          </aside>

          {/* 右侧主区域 */}
          <div className="flex-1 min-w-0 w-full space-y-3.5">
            {/* 搜索 + 视图切换 + 新建工具栏 */}
            <div className="flex flex-wrap items-center justify-between gap-2.5">
              <div className="relative flex-1 min-w-[220px] max-w-md">
                <Icon
                  name="search"
                  className="w-4 h-4 text-slate-400 absolute left-3 top-1/2 -translate-y-1/2 pointer-events-none"
                />
                <input
                  type="text"
                  className={`${inputCls} h-9 pl-9 pr-8`}
                  value={workspaceSearch}
                  onChange={(e) => setWorkspaceSearch(e.target.value)}
                  placeholder="搜索名称、路径、别名或分组…"
                />
                {workspaceSearch && (
                  <button
                    type="button"
                    onClick={() => setWorkspaceSearch("")}
                    className="absolute right-2.5 top-1/2 -translate-y-1/2 text-slate-400 hover:text-slate-700"
                    title="清空搜索"
                  >
                    <Icon name="close" className="w-3.5 h-3.5" />
                  </button>
                )}
              </div>

              <div className="flex flex-wrap items-center gap-2">
                <div className="inline-flex h-9 items-center rounded-lg border border-slate-200 bg-slate-50 p-1">
                  <button
                    type="button"
                    onClick={() => setDisplayMode("cards")}
                    className={`rounded-md px-3 h-7 text-xs transition ${
                      displayMode === "cards"
                        ? "bg-white text-slate-900 font-medium shadow-sm"
                        : "text-slate-500 hover:text-slate-800"
                    }`}
                  >
                    卡片视图
                  </button>
                  <button
                    type="button"
                    onClick={() => setDisplayMode("list")}
                    className={`rounded-md px-3 h-7 text-xs transition ${
                      displayMode === "list"
                        ? "bg-white text-slate-900 font-medium shadow-sm"
                        : "text-slate-500 hover:text-slate-800"
                    }`}
                  >
                    列表视图
                  </button>
                </div>

                <button
                  type="button"
                  disabled={busy}
                  onClick={() => void quickAddWorkspace()}
                  className={`${btnCls} ui-primary`}
                >
                  <Icon name="folderPlus" className="w-4 h-4" />
                  添加目录
                </button>
                <button
                  type="button"
                  disabled={busy}
                  onClick={() => void pickFolderForDraft(true)}
                  className={btnCls}
                  title="选择文件夹并自动识别技术栈、验证命令与部署方式"
                >
                  智能识别
                </button>
                <button
                  type="button"
                  onClick={() =>
                    setDraft({
                      ...EMPTY_DRAFT,
                      group_name:
                        workspaceGroupFilter !== "all" && workspaceGroupFilter !== ""
                          ? workspaceGroupFilter
                          : "",
                    })
                  }
                  className={btnCls}
                >
                  <Icon name="plus" className="w-4 h-4" />
                  新建
                </button>
              </div>
            </div>

            {/* 选中工作区快捷启动条 */}
            <div className="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-amber-200/80 bg-amber-50/40 px-4 py-2.5">
              <div className="flex items-center gap-2 min-w-0 text-[13px]">
                <span className="h-2.5 w-2.5 rounded-full bg-amber-500 shrink-0" />
                <span className="text-slate-500 shrink-0">当前选中：</span>
                <strong className="truncate text-slate-900">
                  {selectedWorkspace?.name ?? "未选择"}
                </strong>
                {selectedWorkspace?.root && (
                  <span className="hidden xl:inline truncate text-xs font-mono text-slate-500 max-w-[340px]">
                    {selectedWorkspace.root}
                  </span>
                )}
              </div>
              <div className="flex flex-wrap items-center gap-2">
                {cliTools.length > 0 && (
                  <select
                    className="h-8 rounded-lg border border-slate-300 bg-white px-2.5 text-xs text-slate-800 outline-none"
                    value={selectedToolId ?? ""}
                    onChange={(e) => setSelectedToolId(Number(e.target.value) || null)}
                  >
                    {cliTools.map((t) => (
                      <option key={t.id} value={t.id} disabled={!t.enabled}>
                        {t.name}
                        {t.detected_path ? "" : " ⚠"}
                        {t.enabled ? "" : " (已禁用)"}
                      </option>
                    ))}
                  </select>
                )}
                <button
                  type="button"
                  disabled={busy || !selectedWorkspace?.root || !selectedToolId}
                  onClick={() =>
                    selectedWorkspace && void launchWorkspace(selectedWorkspace, selectedToolId)
                  }
                  className={`${cardBtnCls} ui-primary px-3.5`}
                >
                  <Icon name="terminal" className="w-3.5 h-3.5" />
                  启动所选
                </button>
                <button
                  type="button"
                  disabled={busy || !selectedWorkspace?.root}
                  onClick={() => selectedWorkspace && openSessionModal(selectedWorkspace)}
                  className={cardBtnCls}
                >
                  会话列表
                </button>
                <button
                  type="button"
                  disabled={busy || !selectedWorkspace?.root}
                  onClick={() => selectedWorkspace && void openInVSCode(selectedWorkspace)}
                  className={cardBtnCls}
                >
                  VS Code
                </button>
              </div>
            </div>

            {/* 结果统计 */}
            <div className="flex items-center justify-between text-xs text-slate-500 px-0.5">
              <span>
                共 <strong className="text-slate-800">{visibleWorkspaces.length}</strong> 个工作区
                {workspaceGroupFilter !== "all" && ` · 分组：${groupLabel(workspaceGroupFilter)}`}
              </span>
              <span className="hidden sm:inline text-slate-400">
                双击卡片/行即可直接启动终端 · 右键可打开快捷菜单
              </span>
            </div>

            {/* 工作区内容区 */}
            {visibleWorkspaces.length === 0 ? (
              <div className="rounded-xl border border-dashed border-slate-300 px-6 py-14 text-center space-y-2">
                <p className="text-sm font-medium text-slate-700">
                  {workspaces.length ? "没有匹配的工作区" : "还没有工作区"}
                </p>
                <p className="text-xs text-slate-400">
                  {workspaces.length
                    ? "试试切换左侧视图/分组，或清空搜索关键词。"
                    : "点击「添加目录」快速添加，或点击左侧「同步 CLI Manager」一键导入。"}
                </p>
              </div>
            ) : displayMode === "cards" ? (
              <div className="grid grid-cols-1 lg:grid-cols-2 2xl:grid-cols-3 gap-4">
                {visibleWorkspaces.map((w) => renderWorkspaceCard(w, false))}
              </div>
            ) : (
              <div className="overflow-x-auto rounded-xl border border-slate-200 bg-white">
                <table className="w-full text-left border-collapse">
                  <thead>
                    <tr className="border-b border-slate-200 bg-slate-50/80 text-xs font-medium text-slate-500">
                      <th className="py-2.5 pl-4 pr-2">工作区</th>
                      <th className="py-2.5 px-2.5 w-28">分组</th>
                      <th className="py-2.5 px-2.5 w-40">默认工具</th>
                      <th className="py-2.5 px-2.5 w-28">最近使用</th>
                      <th className="py-2.5 pl-2 pr-4 text-right w-80">操作</th>
                    </tr>
                  </thead>
                  <tbody className="divide-y divide-slate-100 text-[13px]">
                    {visibleWorkspaces.map((w) => {
                      const isSelected = w.id === selectedWorkspaceId;
                      const hasRoot = Boolean(w.root.trim());
                      return (
                        <tr
                          key={w.id}
                          onClick={() => selectWorkspace(w)}
                          onDoubleClick={() => hasRoot && void launchWorkspace(w)}
                          onContextMenu={(e) => openContextMenu(e, w)}
                          className={`server-list-row cursor-pointer ${
                            isSelected ? "is-selected" : ""
                          } ${w.archived ? "opacity-70" : ""}`}
                        >
                          <td className="py-2.5 pl-4 pr-2 max-w-[340px]">
                            <div className="flex items-center gap-2 min-w-0">
                              <button
                                type="button"
                                disabled={busy}
                                onClick={(e) => {
                                  e.stopPropagation();
                                  void toggleFavorite(w);
                                }}
                                className={`inline-flex h-7 w-7 items-center justify-center rounded-md shrink-0 hover:bg-amber-50 ${
                                  w.favorite ? "text-amber-500" : "text-slate-300 hover:text-amber-500"
                                }`}
                                title={w.favorite ? "取消收藏" : "收藏"}
                              >
                                <Icon
                                  name="star"
                                  className="w-4 h-4"
                                  style={w.favorite ? { fill: "currentColor" } : undefined}
                                />
                              </button>
                              <div className="min-w-0">
                                <div className="truncate font-semibold text-slate-900">{w.name}</div>
                                <div
                                  className="truncate text-xs font-mono text-slate-400"
                                  title={w.root}
                                >
                                  {w.root || "（无本地路径）"}
                                </div>
                              </div>
                            </div>
                          </td>
                          <td className="py-2.5 px-2.5">
                            {w.group_name.trim() ? (
                              <span className="inline-block rounded-md bg-amber-50 border border-amber-200/70 px-2 py-0.5 text-xs text-amber-800">
                                {w.group_name.trim()}
                              </span>
                            ) : (
                              <span className="text-xs text-slate-400">—</span>
                            )}
                          </td>
                          <td className="py-2.5 px-2.5" onClick={(e) => e.stopPropagation()}>
                            <select
                              className="w-full h-8 rounded-lg border border-slate-200 bg-white px-2 text-xs text-slate-700 outline-none"
                              value={w.default_tool_id ?? ""}
                              disabled={busy}
                              onChange={(e) =>
                                void setDefaultTool(
                                  w,
                                  e.target.value ? Number(e.target.value) : null
                                )
                              }
                            >
                              <option value="">跟随顶部</option>
                              {cliTools.map((t) => (
                                <option key={t.id} value={t.id}>
                                  {t.name}
                                </option>
                              ))}
                            </select>
                          </td>
                          <td className="py-2.5 px-2.5 text-xs text-slate-500 tabular-nums whitespace-nowrap">
                            {formatTime(w.last_used_at)}
                          </td>
                          <td
                            className="py-2.5 pl-2 pr-4 text-right whitespace-nowrap"
                            onClick={(e) => e.stopPropagation()}
                          >
                            <div className="inline-flex items-center gap-1.5">
                              <button
                                type="button"
                                disabled={busy || !hasRoot}
                                onClick={() => void launchWorkspace(w)}
                                className={`${cardBtnCls} ui-primary`}
                              >
                                启动
                              </button>
                              <button
                                type="button"
                                disabled={busy || !hasRoot}
                                onClick={() => openSessionModal(w)}
                                className={cardBtnCls}
                              >
                                会话
                              </button>
                              <button
                                type="button"
                                disabled={busy || !hasRoot}
                                onClick={() => void openInVSCode(w)}
                                className={cardBtnCls}
                              >
                                VS Code
                              </button>
                              <button
                                type="button"
                                disabled={busy || !hasRoot}
                                onClick={() => void openInExplorer(w)}
                                className={cardBtnCls}
                              >
                                目录
                              </button>
                              <button
                                type="button"
                                disabled={busy}
                                onClick={() => setDraft(toDraft(w))}
                                className={cardBtnCls}
                              >
                                编辑
                              </button>
                              <button
                                type="button"
                                disabled={busy}
                                onClick={(e) => openContextMenu(e, w)}
                                className={cardBtnCls}
                              >
                                ⋯
                              </button>
                            </div>
                          </td>
                        </tr>
                      );
                    })}
                  </tbody>
                </table>
              </div>
            )}
          </div>
        </div>
      )}

      {/* ==================== 2. 快速启动 / 概览 ==================== */}
      {subPage === "overview" && (
        <div className="space-y-6">
          <div className="grid grid-cols-1 sm:grid-cols-3 gap-4">
            <div className="ws-card rounded-xl p-5 flex flex-col justify-between gap-2.5">
              <div className="flex items-center justify-between text-xs text-slate-500">
                <span>活跃工作区</span>
                <Icon name="files" className="w-4 h-4 text-amber-600" />
              </div>
              <div className="flex items-baseline gap-2">
                <strong className="text-3xl font-bold text-slate-900 tabular-nums">
                  {activeWorkspaces.length}
                </strong>
                {archivedWorkspaces.length > 0 && (
                  <span className="text-xs text-slate-400">+{archivedWorkspaces.length} 已归档</span>
                )}
              </div>
              <button
                type="button"
                onClick={() => setSubPage("workspaces")}
                className="self-start text-xs text-sky-400 hover:underline"
              >
                管理全部工作区 →
              </button>
            </div>
            <div className="ws-card rounded-xl p-5 flex flex-col justify-between gap-2.5">
              <div className="flex items-center justify-between text-xs text-slate-500">
                <span>可用 CLI 工具</span>
                <Icon name="terminal" className="w-4 h-4 text-emerald-600" />
              </div>
              <strong className="text-3xl font-bold text-slate-900 tabular-nums">
                {readyToolCount}{" "}
                <span className="text-base font-normal text-slate-400">/ {cliTools.length}</span>
              </strong>
              <button
                type="button"
                onClick={() => setSubPage("tools")}
                className="self-start text-xs text-sky-400 hover:underline"
              >
                管理 CLI 工具 →
              </button>
            </div>
            <div className="ws-card rounded-xl p-5 flex flex-col justify-between gap-2.5">
              <div className="flex items-center justify-between text-xs text-slate-500">
                <span>终端代理</span>
                <span
                  className={`h-2.5 w-2.5 rounded-full ${
                    proxy.enabled ? "bg-emerald-500" : "bg-slate-300"
                  }`}
                />
              </div>
              <strong className="truncate text-lg font-bold text-slate-900 font-mono" title={proxyPreview}>
                {proxyPreview}
              </strong>
              <button
                type="button"
                onClick={() => setSubPage("proxy")}
                className="self-start text-xs text-sky-400 hover:underline"
              >
                配置终端代理 →
              </button>
            </div>
          </div>

          <section className="space-y-3.5">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <div>
                <h2 className="text-base font-semibold text-slate-900">最近工作区 · 快速启动</h2>
                <p className="text-xs text-slate-500 mt-0.5">
                  双击卡片或点击「启动终端」立即在项目目录打开 CLI
                </p>
              </div>
              <button
                type="button"
                disabled={busy}
                onClick={() => void quickAddWorkspace()}
                className={`${btnCls} ui-primary`}
              >
                <Icon name="folderPlus" className="w-4 h-4" />
                添加目录
              </button>
            </div>

            {recentWorkspaces.length > 0 ? (
              <div className="grid grid-cols-1 lg:grid-cols-2 2xl:grid-cols-3 gap-4">
                {recentWorkspaces.map((w) => renderWorkspaceCard(w, true))}
              </div>
            ) : (
              <div className="rounded-xl border border-dashed border-slate-300 px-6 py-12 text-center text-sm text-slate-500">
                还没有工作区，请先添加目录或同步 CLI Manager。
              </div>
            )}
          </section>
        </div>
      )}

      {/* ==================== 3. CLI 工具与编码智能体 ==================== */}
      {subPage === "tools" && (
        <div className="space-y-6">
          <section className="space-y-3">
            <div className="flex flex-wrap items-start justify-between gap-3">
              <div>
                <h2 className="text-base font-semibold text-slate-900">CLI 启动工具</h2>
                <p className="mt-0.5 text-xs text-slate-500">
                  用于在工作区目录直接打开独立交互式终端，支持自定义命令与 PATH 自动探测。
                </p>
              </div>
              <div className="flex flex-wrap items-center gap-2">
                <button
                  type="button"
                  disabled={busy}
                  onClick={() => setToolDraft({ id: 0, name: "", command: "", enabled: true })}
                  className={`${btnCls} ui-primary`}
                >
                  <Icon name="plus" className="w-4 h-4" />
                  添加工具
                </button>
                <button type="button" disabled={busy} onClick={() => void restoreBuiltins()} className={btnCls}>
                  恢复内置工具
                </button>
                <button type="button" disabled={busy} onClick={() => void refreshAll(true)} className={btnCls}>
                  重新检测 PATH
                </button>
              </div>
            </div>

            {toolDraft && (
              <div className="rounded-xl border border-amber-300 bg-amber-50/40 p-4 space-y-3">
                <div className="text-sm font-semibold text-slate-900">
                  {toolDraft.id ? `编辑工具：${toolDraft.name}` : "添加自定义 CLI 工具"}
                </div>
                <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
                  <Field label="显示名称">
                    <input
                      className={inputCls}
                      value={toolDraft.name}
                      onChange={(e) => setToolDraft((t) => (t ? { ...t, name: e.target.value } : t))}
                      placeholder="例如：aider"
                    />
                  </Field>
                  <Field label="启动命令">
                    <input
                      className={inputCls}
                      value={toolDraft.command}
                      onChange={(e) => setToolDraft((t) => (t ? { ...t, command: e.target.value } : t))}
                      placeholder="例如：aider 或 cursor-agent"
                    />
                  </Field>
                </div>
                <div className="flex items-center justify-between gap-2">
                  <label className="inline-flex items-center gap-2 text-xs text-slate-700">
                    <input
                      type="checkbox"
                      checked={toolDraft.enabled}
                      onChange={(e) =>
                        setToolDraft((t) => (t ? { ...t, enabled: e.target.checked } : t))
                      }
                    />
                    启用该工具
                  </label>
                  <div className="flex gap-2">
                    <button type="button" onClick={() => setToolDraft(null)} className={btnCls}>
                      取消
                    </button>
                    <button
                      type="button"
                      disabled={busy}
                      onClick={() => void saveToolDraft()}
                      className={`${btnCls} ui-primary`}
                    >
                      保存工具
                    </button>
                  </div>
                </div>
              </div>
            )}

            <div className="divide-y divide-slate-200 overflow-hidden rounded-xl border border-slate-200 bg-white">
              {cliTools.map((tool) => {
                const isSelected = tool.id === selectedToolId;
                return (
                  <div
                    key={tool.id}
                    onClick={() => setSelectedToolId(tool.id)}
                    className={`flex flex-wrap items-center justify-between gap-3 px-4 py-3.5 cursor-pointer transition ${
                      isSelected ? "bg-amber-50/60" : "hover:bg-slate-50"
                    }`}
                  >
                    <div className="min-w-0 flex-1">
                      <div className="flex items-center gap-2">
                        <strong className="text-sm text-slate-900">{tool.name}</strong>
                        <code className="rounded bg-slate-100 px-2 py-0.5 text-xs text-slate-600">
                          {tool.command}
                        </code>
                        {!tool.enabled && (
                          <span className="rounded bg-slate-200 px-2 py-0.5 text-[11px] text-slate-500">
                            已禁用
                          </span>
                        )}
                      </div>
                      <p
                        className="mt-1 truncate text-xs text-slate-500 font-mono"
                        title={tool.detected_path ?? undefined}
                      >
                        {tool.detected_path ?? "未在 PATH 中检测到，仍可尝试启动或点击编辑修改命令。"}
                      </p>
                    </div>
                    <div className="flex items-center gap-2 shrink-0" onClick={(e) => e.stopPropagation()}>
                      <span
                        className={`rounded-full px-2.5 py-1 text-xs font-medium ${
                          tool.detected_path
                            ? "bg-emerald-50 text-emerald-700 border border-emerald-200"
                            : "bg-slate-100 text-slate-500 border border-slate-200"
                        }`}
                      >
                        {tool.detected_path ? "已就绪" : "未检测到"}
                      </span>
                      <button
                        type="button"
                        disabled={busy}
                        onClick={() => void toggleToolEnabled(tool)}
                        className={cardBtnCls}
                      >
                        {tool.enabled ? "禁用" : "启用"}
                      </button>
                      <button
                        type="button"
                        disabled={busy}
                        onClick={() =>
                          setToolDraft({
                            id: tool.id,
                            name: tool.name,
                            command: tool.command,
                            enabled: tool.enabled,
                          })
                        }
                        className={cardBtnCls}
                      >
                        编辑
                      </button>
                      {pendingDeleteToolId === tool.id ? (
                        <button
                          type="button"
                          disabled={busy}
                          onClick={() => void removeCliTool(tool)}
                          className={`${cardBtnCls} ui-danger font-semibold`}
                        >
                          确认删除
                        </button>
                      ) : (
                        <button
                          type="button"
                          disabled={busy}
                          onClick={() => setPendingDeleteToolId(tool.id)}
                          className={`${cardBtnCls} ui-danger`}
                        >
                          删除
                        </button>
                      )}
                    </div>
                  </div>
                );
              })}
            </div>
          </section>

          {/* 拾光 AI 外派编码智能体 */}
          <section className="space-y-3 pt-2 border-t border-slate-200">
            <div className="flex items-center justify-between">
              <div>
                <h3 className="text-base font-semibold text-slate-900">AI 自动外派编码智能体</h3>
                <p className="mt-0.5 text-xs text-slate-500">
                  供拾光聊天 AI 自动外派多文件代码修改（使用你自己的 Claude / Codex / Cursor / Pi 订阅额度）。
                </p>
              </div>
              <button
                type="button"
                onClick={() => {
                  setAgents(null);
                  void loadAgents();
                }}
                className={btnCls}
              >
                重新检测
              </button>
            </div>
            {!agents ? (
              <div className="text-xs text-slate-500">正在检测…</div>
            ) : (
              <div className="divide-y divide-slate-200 overflow-hidden rounded-xl border border-slate-200 bg-white">
                {agents.map((a) => (
                  <div key={a.kind} className="space-y-2.5 px-4 py-3.5">
                    <div className="flex items-center justify-between gap-3">
                      <div className="min-w-0">
                        <div className="font-medium text-slate-900">
                          {a.label}
                          <span
                            className={`ml-2 text-xs font-normal ${
                              a.available ? "text-emerald-600" : "text-slate-400"
                            }`}
                          >
                            {a.available ? a.version : "未找到"}
                          </span>
                        </div>
                        {a.path && (
                          <div className="mt-0.5 truncate text-xs text-slate-500 font-mono" title={a.path}>
                            {a.path}
                          </div>
                        )}
                      </div>
                      <label className="flex shrink-0 items-center gap-2 text-xs text-slate-700">
                        <input
                          type="checkbox"
                          checked={a.enabled}
                          onChange={(e) => void saveCodeAgent(a, e.target.checked)}
                        />
                        启用
                      </label>
                    </div>
                    <div className="flex gap-2">
                      <input
                        className={inputCls}
                        value={agentPaths[a.kind] ?? ""}
                        onChange={(e) =>
                          setAgentPaths((p) => ({ ...p, [a.kind]: e.target.value }))
                        }
                        placeholder="自定义路径（留空则从 PATH 查找）"
                      />
                      <button
                        type="button"
                        onClick={() => void saveCodeAgent(a, a.enabled)}
                        className={`${btnCls} shrink-0`}
                      >
                        保存
                      </button>
                    </div>
                  </div>
                ))}
              </div>
            )}
          </section>

          {/* 如有 AI 外派记录则顺带展示 */}
          {runs.length > 0 && (
            <section className="space-y-3 pt-2 border-t border-slate-200">
              <h3 className="text-base font-semibold text-slate-900">最近 AI 外派任务</h3>
              <div className="divide-y divide-slate-200 overflow-hidden rounded-xl border border-slate-200 bg-white">
                {runs.slice(0, 10).map((r) => (
                  <button
                    key={r.id}
                    type="button"
                    onClick={() =>
                      void ipc.showAgentRunWindow(r.id).catch((e) => showNotice(readableError(e), true))
                    }
                    className="flex w-full items-center justify-between gap-4 px-4 py-3 text-left hover:bg-slate-50"
                  >
                    <div className="min-w-0">
                      <div className="truncate font-medium text-[13px] text-slate-900">{r.title}</div>
                      <div className="mt-0.5 text-xs text-slate-500">
                        {CODE_AGENT_LABELS[r.agent] ?? r.agent} · {r.data.workspace_name ?? r.root} ·{" "}
                        {r.created_at}
                      </div>
                    </div>
                    <div className="shrink-0 text-right">
                      <div
                        className={`text-xs ${
                          r.status === "asking"
                            ? "text-amber-600"
                            : r.status === "error"
                              ? "text-rose-600"
                              : "text-slate-500"
                        }`}
                      >
                        {RUN_STATUS[r.status] ?? r.status}
                      </div>
                      <div className="mt-0.5 text-xs text-sky-400">打开窗口</div>
                    </div>
                  </button>
                ))}
              </div>
            </section>
          )}
        </div>
      )}

      {/* ==================== 4. 终端代理配置 ==================== */}
      {subPage === "proxy" && (
        <section className="max-w-xl space-y-4 rounded-xl border border-slate-200 bg-white p-6">
          <div>
            <h2 className="text-base font-semibold text-slate-900">终端代理配置</h2>
            <p className="mt-1 text-xs text-slate-500 leading-relaxed">
              启用后仅向所启动的 CLI 终端子进程注入 <code className="px-1 bg-slate-100 rounded">HTTP_PROXY</code>、
              <code className="px-1 bg-slate-100 rounded">HTTPS_PROXY</code>、
              <code className="px-1 bg-slate-100 rounded">ALL_PROXY</code>，不会修改系统代理或全局环境变量。
            </p>
          </div>

          <form className="space-y-4" onSubmit={(e) => void saveProxyConfig(e)}>
            <label className="flex items-center gap-2.5 text-[13px] font-medium text-slate-800 cursor-pointer">
              <input
                type="checkbox"
                checked={proxy.enabled}
                onChange={(e) => setProxy((p) => ({ ...p, enabled: e.target.checked }))}
              />
              <span>启动终端时自动设置代理环境变量</span>
            </label>

            <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
              <Field label="Host">
                <input
                  className={inputCls}
                  value={proxy.host}
                  onChange={(e) => setProxy((p) => ({ ...p, host: e.target.value }))}
                  placeholder="127.0.0.1"
                />
              </Field>
              <Field label="Port">
                <input
                  className={inputCls}
                  value={proxy.port}
                  onChange={(e) => setProxy((p) => ({ ...p, port: e.target.value }))}
                  placeholder="7897"
                />
              </Field>
            </div>

            <div className="rounded-lg border border-slate-200 bg-slate-50 px-3.5 py-2.5 text-xs text-slate-600">
              当前预览：<strong className="text-slate-900 font-mono text-[13px]">{proxyPreview}</strong>
            </div>

            <button type="submit" disabled={busy} className={`${btnCls} ui-primary`}>
              保存代理配置
            </button>
          </form>
        </section>
      )}

      {/* ==================== 右键 / 更多 上下文菜单 ==================== */}
      {contextMenu && (
        <div
          className="wk-context-menu fixed z-50"
          style={{ left: contextMenu.x, top: contextMenu.y }}
          onClick={(e) => e.stopPropagation()}
        >
          <button
            type="button"
            disabled={!contextMenu.workspace.root.trim()}
            onClick={() => {
              const w = contextMenu.workspace;
              setContextMenu(null);
              void launchWorkspace(w);
            }}
          >
            <span>启动 CLI 终端</span>
            <Icon name="terminal" className="w-3.5 h-3.5 opacity-60" />
          </button>
          <button
            type="button"
            disabled={!contextMenu.workspace.root.trim()}
            onClick={() => {
              const w = contextMenu.workspace;
              setContextMenu(null);
              openSessionModal(w);
            }}
          >
            <span>查看会话列表</span>
            <Icon name="history" className="w-3.5 h-3.5 opacity-60" />
          </button>
          <button
            type="button"
            disabled={!contextMenu.workspace.root.trim()}
            onClick={() => {
              const w = contextMenu.workspace;
              setContextMenu(null);
              void openInVSCode(w);
            }}
          >
            <span>用 VS Code 打开</span>
          </button>
          <button
            type="button"
            disabled={!contextMenu.workspace.root.trim()}
            onClick={() => {
              const w = contextMenu.workspace;
              setContextMenu(null);
              void openInExplorer(w);
            }}
          >
            <span>在资源管理器中打开</span>
            <Icon name="files" className="w-3.5 h-3.5 opacity-60" />
          </button>
          <div className="my-1 border-t border-slate-100" />
          <button
            type="button"
            onClick={() => {
              const w = contextMenu.workspace;
              setContextMenu(null);
              void toggleFavorite(w);
            }}
          >
            <span>{contextMenu.workspace.favorite ? "取消收藏" : "收藏工作区"}</span>
            <Icon name="star" className="w-3.5 h-3.5 opacity-60" />
          </button>
          <button
            type="button"
            onClick={() => {
              const w = contextMenu.workspace;
              setContextMenu(null);
              setDraft(toDraft(w));
            }}
          >
            <span>编辑工作区</span>
            <Icon name="edit" className="w-3.5 h-3.5 opacity-60" />
          </button>
          <button
            type="button"
            onClick={() => {
              const w = contextMenu.workspace;
              setContextMenu(null);
              void toggleArchived(w);
            }}
          >
            <span>{contextMenu.workspace.archived ? "取消归档（恢复）" : "归档工作区"}</span>
          </button>
          <div className="my-1 border-t border-slate-100" />
          <button
            type="button"
            className="is-danger"
            onClick={() => {
              const w = contextMenu.workspace;
              setContextMenu(null);
              setConfirmDeleteWorkspace(w);
            }}
          >
            <span>移除工作区</span>
            <Icon name="trash" className="w-3.5 h-3.5" />
          </button>
        </div>
      )}

      {/* ==================== 确认移除弹窗 ==================== */}
      {confirmDeleteWorkspace && (
        <div
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/40 p-4"
          onClick={() => setConfirmDeleteWorkspace(null)}
        >
          <div
            className="w-full max-w-sm rounded-2xl border border-slate-200 bg-white p-5 shadow-2xl space-y-4"
            onClick={(e) => e.stopPropagation()}
          >
            <div>
              <h3 className="text-base font-semibold text-slate-900">确认移除工作区？</h3>
              <p className="mt-1.5 text-xs text-slate-500 leading-relaxed">
                将从拾光中移除「<strong className="text-slate-800">{confirmDeleteWorkspace.name}</strong>
                」（不会删除磁盘上的项目文件）。
              </p>
            </div>
            <div className="flex justify-end gap-2">
              <button
                type="button"
                onClick={() => setConfirmDeleteWorkspace(null)}
                className={btnCls}
              >
                取消
              </button>
              <button
                type="button"
                disabled={busy}
                onClick={() => void removeWorkspace(confirmDeleteWorkspace)}
                className="h-9 rounded-lg bg-rose-600 px-4 text-[13px] font-medium text-white hover:bg-rose-700 disabled:opacity-40"
              >
                确认移除
              </button>
            </div>
          </div>
        </div>
      )}

      {/* ==================== 弹窗 1：编辑 / 新建工作区（全部字段直接完整回显，不折叠隐藏） ==================== */}
      {draft && (
        <div
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/40 p-4"
          onClick={() => setDraft(null)}
        >
          <div
            className="w-full max-w-3xl max-h-[90vh] flex flex-col rounded-2xl border border-slate-300 bg-white shadow-2xl overflow-hidden"
            onClick={(e) => e.stopPropagation()}
          >
            <div className="flex items-start justify-between gap-3 border-b border-slate-200 px-6 py-4">
              <div className="min-w-0">
                <h3 className="text-base font-semibold text-slate-900">
                  {draft.id ? `编辑工作区：${draft.name}` : "新建工作区"}
                </h3>
                {draft.root && (
                  <p className="mt-0.5 truncate text-xs font-mono text-slate-500">{draft.root}</p>
                )}
              </div>
              <button
                type="button"
                onClick={() => setDraft(null)}
                className="rounded-lg p-1.5 text-slate-400 hover:bg-slate-100 hover:text-slate-700"
              >
                <Icon name="close" className="w-4 h-4" />
              </button>
            </div>

            <div className="flex-1 overflow-y-auto scrollbar-thin px-6 py-5 space-y-5">
              {/* 基本信息 */}
              <div className="space-y-3.5">
                <div className="text-xs font-semibold uppercase tracking-wider text-amber-700">
                  基本信息
                </div>
                <div className="grid grid-cols-1 sm:grid-cols-2 gap-3.5">
                  <Field label="显示名称">
                    <input
                      className={inputCls}
                      value={draft.name}
                      onChange={setDraftField("name")}
                      placeholder="输入工作区显示名称"
                    />
                  </Field>
                  <Field label="分组" hint="例如：公司 / 个人 / 点阵码">
                    <input
                      list="workspace-group-suggestions"
                      className={inputCls}
                      value={draft.group_name}
                      onChange={setDraftField("group_name")}
                      placeholder="留空则为未分组"
                    />
                    <datalist id="workspace-group-suggestions">
                      {allGroupNames.map((g) => (
                        <option key={g} value={g} />
                      ))}
                    </datalist>
                  </Field>
                </div>

                <Field label="根目录">
                  <div className="flex gap-2">
                    <input
                      className={inputCls}
                      value={draft.root}
                      onChange={setDraftField("root")}
                      placeholder="D:/projects/blog（仅云端运维项目可留空）"
                    />
                    <button
                      type="button"
                      onClick={() => void pickFolderForDraft(false)}
                      className={`${btnCls} shrink-0`}
                    >
                      选择目录
                    </button>
                  </div>
                </Field>

                <div className="grid grid-cols-1 sm:grid-cols-2 gap-3.5">
                  <Field label="默认启动工具">
                    <select
                      className={inputCls}
                      value={draft.default_tool_id ?? ""}
                      onChange={(e) =>
                        setDraft((d) =>
                          d
                            ? {
                                ...d,
                                default_tool_id: e.target.value ? Number(e.target.value) : null,
                              }
                            : d
                        )
                      }
                    >
                      <option value="">无默认（跟随工具栏选择）</option>
                      {cliTools.map((t) => (
                        <option key={t.id} value={t.id}>
                          {t.name}
                          {t.detected_path ? "" : " ⚠"}
                        </option>
                      ))}
                    </select>
                  </Field>
                  <Field label="别名" hint="用、或逗号分隔（供 AI 识别）">
                    <input
                      className={inputCls}
                      value={draft.aliases}
                      onChange={setDraftField("aliases")}
                      placeholder="blog、blog.example.com"
                    />
                  </Field>
                </div>
              </div>

              {/* 项目说明与规范 */}
              <div className="space-y-3.5 border-t border-slate-200 pt-4">
                <div className="text-xs font-semibold uppercase tracking-wider text-amber-700">
                  项目说明与规范
                </div>
                <Field label="一句话说明">
                  <input
                    className={inputCls}
                    value={draft.summary}
                    onChange={setDraftField("summary")}
                    placeholder="项目技术栈、核心用途等"
                  />
                </Field>
                <Field label="部署方式">
                  <input
                    className={inputCls}
                    value={draft.deploy}
                    onChange={setDraftField("deploy")}
                    placeholder="例如：push main 即自动部署"
                  />
                </Field>
                <div className="grid grid-cols-1 sm:grid-cols-2 gap-3.5">
                  <Field label="验证命令" hint="每行一条">
                    <textarea
                      rows={3}
                      className={inputCls}
                      value={draft.verify}
                      onChange={setDraftField("verify")}
                      placeholder="npm run build"
                    />
                  </Field>
                  <Field label="必须遵守的规则" hint="每行一条">
                    <textarea
                      rows={3}
                      className={inputCls}
                      value={draft.rules}
                      onChange={setDraftField("rules")}
                      placeholder="push 前先问我"
                    />
                  </Field>
                </div>
                <div className="grid grid-cols-1 sm:grid-cols-2 gap-3.5">
                  <Field label="配套工具" hint="CLI 路径、配置文件路径（不填密钥）">
                    <textarea
                      rows={2}
                      className={inputCls}
                      value={draft.tools}
                      onChange={setDraftField("tools")}
                    />
                  </Field>
                  <Field label="相关链接" hint="每行：名称 网址">
                    <textarea
                      rows={2}
                      className={inputCls}
                      value={draft.links}
                      onChange={setDraftField("links")}
                      placeholder="Git 仓库 https://..."
                    />
                  </Field>
                </div>
                <Field label="经验记录" hint="每行一条，AI 也会追加">
                  <textarea
                    rows={3}
                    className={inputCls}
                    value={draft.notes}
                    onChange={setDraftField("notes")}
                  />
                </Field>
              </div>

              {/* 关联服务器与数据库 */}
              <div className="space-y-3.5 border-t border-slate-200 pt-4">
                <div className="text-xs font-semibold uppercase tracking-wider text-amber-700">
                  关联服务器与数据库
                </div>

                <div className="space-y-2.5 rounded-xl border border-slate-200 bg-slate-50/50 p-3.5">
                  <div className="flex items-center justify-between">
                    <span className="text-xs font-medium text-slate-700">
                      关联服务器（AI 排障自动定位）
                    </span>
                    <button
                      type="button"
                      onClick={() =>
                        setDraft((d) =>
                          d
                            ? {
                                ...d,
                                servers: [
                                  ...d.servers,
                                  {
                                    server_id: serverList[0]?.id ?? "",
                                    role: "prod-api",
                                    service_name: "",
                                    log_path: "",
                                    restart_cmd: "",
                                  },
                                ],
                              }
                            : d
                        )
                      }
                      className={cardBtnCls}
                    >
                      + 添加服务器
                    </button>
                  </div>
                  {draft.servers.length === 0 ? (
                    <div className="text-xs text-slate-400">未关联服务器</div>
                  ) : (
                    draft.servers.map((item, idx) => {
                      const hasMatch = serverList.some((s) => s.id === item.server_id);
                      return (
                        <div
                          key={idx}
                          className="grid grid-cols-1 sm:grid-cols-2 gap-2.5 rounded-lg border border-slate-200 bg-white p-3"
                        >
                          <select
                            className={inputCls}
                            value={item.server_id}
                            onChange={(e) =>
                              setDraft((d) =>
                                d
                                  ? {
                                      ...d,
                                      servers: d.servers.map((s, i) =>
                                        i === idx ? { ...s, server_id: e.target.value } : s
                                      ),
                                    }
                                  : d
                              )
                            }
                          >
                            <option value="">选择服务器…</option>
                            {item.server_id && !hasMatch && (
                              <option value={item.server_id}>未知服务器 ({item.server_id})</option>
                            )}
                            {serverList.map((s) => (
                              <option key={s.id} value={s.id}>
                                {s.name} ({s.host})
                              </option>
                            ))}
                          </select>
                          <div className="flex gap-2">
                            <input
                              className={inputCls}
                              value={item.role}
                              placeholder="角色，如 main / prod-api"
                              onChange={(e) =>
                                setDraft((d) =>
                                  d
                                    ? {
                                        ...d,
                                        servers: d.servers.map((s, i) =>
                                          i === idx ? { ...s, role: e.target.value } : s
                                        ),
                                      }
                                    : d
                                )
                              }
                            />
                            <button
                              type="button"
                              onClick={() =>
                                setDraft((d) =>
                                  d ? { ...d, servers: d.servers.filter((_, i) => i !== idx) } : d
                                )
                              }
                              className={`${cardBtnCls} ui-danger shrink-0`}
                            >
                              删除
                            </button>
                          </div>
                          <input
                            className={inputCls}
                            value={item.service_name}
                            placeholder="服务名，如 order-service"
                            onChange={(e) =>
                              setDraft((d) =>
                                d
                                  ? {
                                      ...d,
                                      servers: d.servers.map((s, i) =>
                                        i === idx ? { ...s, service_name: e.target.value } : s
                                      ),
                                    }
                                  : d
                              )
                            }
                          />
                          <input
                            className={inputCls}
                            value={item.log_path}
                            placeholder="日志路径，如 /var/log/app.log"
                            onChange={(e) =>
                              setDraft((d) =>
                                d
                                  ? {
                                      ...d,
                                      servers: d.servers.map((s, i) =>
                                        i === idx ? { ...s, log_path: e.target.value } : s
                                      ),
                                    }
                                  : d
                              )
                            }
                          />
                          <input
                            className={`${inputCls} sm:col-span-2`}
                            value={item.restart_cmd}
                            placeholder="常用重启命令，如 systemctl restart order-service"
                            onChange={(e) =>
                              setDraft((d) =>
                                d
                                  ? {
                                      ...d,
                                      servers: d.servers.map((s, i) =>
                                        i === idx ? { ...s, restart_cmd: e.target.value } : s
                                      ),
                                    }
                                  : d
                              )
                            }
                          />
                        </div>
                      );
                    })
                  )}
                </div>

                <div className="space-y-2.5 rounded-xl border border-slate-200 bg-slate-50/50 p-3.5">
                  <div className="flex items-center justify-between">
                    <span className="text-xs font-medium text-slate-700">
                      关联数据库（AI 排障自动定位）
                    </span>
                    <button
                      type="button"
                      onClick={() =>
                        setDraft((d) =>
                          d
                            ? {
                                ...d,
                                databases: [
                                  ...d.databases,
                                  {
                                    database_id: dbList[0]?.id ?? "",
                                    role: "prod-main",
                                    note: "",
                                  },
                                ],
                              }
                            : d
                        )
                      }
                      className={cardBtnCls}
                    >
                      + 添加数据库
                    </button>
                  </div>
                  {draft.databases.length === 0 ? (
                    <div className="text-xs text-slate-400">未关联数据库</div>
                  ) : (
                    draft.databases.map((item, idx) => {
                      const hasMatch = dbList.some((db) => db.id === item.database_id);
                      return (
                        <div
                          key={idx}
                          className="grid grid-cols-1 sm:grid-cols-3 gap-2.5 rounded-lg border border-slate-200 bg-white p-3"
                        >
                          <select
                            className={inputCls}
                            value={item.database_id}
                            onChange={(e) =>
                              setDraft((d) =>
                                d
                                  ? {
                                      ...d,
                                      databases: d.databases.map((db, i) =>
                                        i === idx ? { ...db, database_id: e.target.value } : db
                                      ),
                                    }
                                  : d
                              )
                            }
                          >
                            <option value="">选择数据库…</option>
                            {item.database_id && !hasMatch && (
                              <option value={item.database_id}>未知数据库 ({item.database_id})</option>
                            )}
                            {dbList.map((db) => (
                              <option key={db.id} value={db.id}>
                                [{db.env}] {db.name} ({db.db_type})
                              </option>
                            ))}
                          </select>
                          <input
                            className={inputCls}
                            value={item.role}
                            placeholder="角色，如 prod-main"
                            onChange={(e) =>
                              setDraft((d) =>
                                d
                                  ? {
                                      ...d,
                                      databases: d.databases.map((db, i) =>
                                        i === idx ? { ...db, role: e.target.value } : db
                                      ),
                                    }
                                  : d
                              )
                            }
                          />
                          <div className="flex gap-2">
                            <input
                              className={inputCls}
                              value={item.note}
                              placeholder="备注，如核心订单库"
                              onChange={(e) =>
                                setDraft((d) =>
                                  d
                                    ? {
                                        ...d,
                                        databases: d.databases.map((db, i) =>
                                          i === idx ? { ...db, note: e.target.value } : db
                                        ),
                                      }
                                    : d
                                )
                              }
                            />
                            <button
                              type="button"
                              onClick={() =>
                                setDraft((d) =>
                                  d ? { ...d, databases: d.databases.filter((_, i) => i !== idx) } : d
                                )
                              }
                              className={`${cardBtnCls} ui-danger shrink-0`}
                            >
                              删除
                            </button>
                          </div>
                        </div>
                      );
                    })
                  )}
                </div>
              </div>

              {/* AI 外派设置 */}
              <div className="space-y-3 border-t border-slate-200 pt-4">
                <div className="text-xs font-semibold uppercase tracking-wider text-amber-700">
                  AI 外派设置
                </div>
                <div className="grid grid-cols-1 sm:grid-cols-2 gap-3.5">
                  <Field label="默认外派智能体">
                    <select
                      className={inputCls}
                      value={draft.default_agent}
                      onChange={setDraftField("default_agent")}
                    >
                      <option value="">自动（Claude Code 优先）</option>
                      <option value="claude_code">Claude Code</option>
                      <option value="codex">Codex</option>
                      <option value="cursor">Cursor</option>
                      <option value="pi">Pi</option>
                    </select>
                  </Field>
                  <Field label="外派权限">
                    <select
                      className={inputCls}
                      value={draft.agent_mode}
                      onChange={setDraftField("agent_mode")}
                    >
                      <option value="">默认（可改文件、跑命令）</option>
                      <option value="plan">只出方案，不改文件</option>
                      <option value="edit">可改文件、跑命令</option>
                      <option value="full">跳过智能体自身确认</option>
                    </select>
                  </Field>
                </div>
              </div>
            </div>

            <div className="flex items-center justify-end gap-2.5 border-t border-slate-200 px-6 py-3.5 bg-slate-50">
              <button type="button" onClick={() => setDraft(null)} className={btnCls}>
                取消
              </button>
              <button
                type="button"
                disabled={busy}
                onClick={() => void saveDraft()}
                className={`${btnCls} ui-primary px-5`}
              >
                保存工作区
              </button>
            </div>
          </div>
        </div>
      )}

      {/* ==================== 弹窗 2：工作区工具会话列表 ==================== */}
      {sessionModalWorkspace && (
        <div
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/40 p-4"
          onClick={() => setSessionModalWorkspace(null)}
        >
          <div
            className="w-full max-w-2xl max-h-[85vh] flex flex-col rounded-2xl border border-slate-300 bg-white shadow-2xl overflow-hidden"
            onClick={(e) => e.stopPropagation()}
          >
            <div className="flex items-start justify-between gap-3 border-b border-slate-200 px-6 py-4">
              <div className="min-w-0">
                <div className="text-[11px] font-semibold uppercase tracking-wider text-amber-700">
                  工具会话列表
                </div>
                <h3 className="text-base font-semibold text-slate-900">
                  {sessionModalWorkspace.name}
                </h3>
                <p className="mt-0.5 truncate text-xs font-mono text-slate-500">
                  {sessionModalWorkspace.root}
                </p>
              </div>
              <button
                type="button"
                onClick={() => setSessionModalWorkspace(null)}
                className="rounded-lg p-1.5 text-slate-400 hover:bg-slate-100 hover:text-slate-700"
              >
                <Icon name="close" className="w-4 h-4" />
              </button>
            </div>

            <div className="flex flex-wrap items-center justify-between gap-2.5 border-b border-slate-200 bg-slate-50 px-6 py-3">
              <div className="flex items-center gap-2">
                <span className="text-xs text-slate-600">选择工具</span>
                <select
                  className="h-8 rounded-lg border border-slate-300 bg-white px-2.5 text-xs text-slate-800 outline-none"
                  value={modalToolId ?? ""}
                  disabled={loadingModalSessions}
                  onChange={(e) => {
                    const tid = e.target.value ? Number(e.target.value) : null;
                    setModalToolId(tid);
                    void queryModalSessions(sessionModalWorkspace, tid);
                  }}
                >
                  <option value="">请选择工具</option>
                  {cliTools.map((t) => (
                    <option key={t.id} value={t.id}>
                      {t.name}
                    </option>
                  ))}
                </select>
              </div>
              <div className="flex items-center gap-2">
                {modalToolSessions?.interactive_only && (
                  <button
                    type="button"
                    disabled={busy || !modalToolId}
                    onClick={() => void openInteractivePicker()}
                    className={`${cardBtnCls} ui-primary`}
                  >
                    <Icon name="terminal" className="w-3.5 h-3.5" />
                    在终端打开选择器
                  </button>
                )}
                <button
                  type="button"
                  disabled={loadingModalSessions || !modalToolId}
                  onClick={() => void queryModalSessions(sessionModalWorkspace, modalToolId)}
                  className={cardBtnCls}
                >
                  {loadingModalSessions ? "查询中…" : "重新查询"}
                </button>
              </div>
            </div>

            <div className="flex-1 overflow-y-auto scrollbar-thin px-6 py-4 space-y-3">
              {loadingModalSessions ? (
                <div className="py-10 text-center text-xs text-slate-400">正在查询会话列表…</div>
              ) : modalToolSessions ? (
                <>
                  <div className="flex items-center gap-2 rounded-lg bg-slate-100 px-3 py-2 text-xs">
                    <span className="text-slate-500 shrink-0">执行命令</span>
                    <code className="truncate font-mono text-slate-800">
                      {modalToolSessions.command}
                    </code>
                  </div>

                  {modalToolSessions.sessions.length > 0 ? (
                    <div className="divide-y divide-slate-200 rounded-xl border border-slate-200 overflow-hidden">
                      {modalToolSessions.sessions.map((s) => (
                        <div
                          key={s.id}
                          className="flex items-center justify-between gap-3 px-4 py-3 hover:bg-amber-50/40"
                        >
                          <div className="min-w-0">
                            <div className="truncate text-[13px] font-medium text-slate-900">
                              {s.title}
                            </div>
                            <div className="mt-0.5 truncate text-xs font-mono text-slate-500">
                              {s.id}
                              {s.updated ? ` · ${s.updated}` : ""}
                            </div>
                          </div>
                          <button
                            type="button"
                            disabled={busy}
                            onClick={() => void openToolSessionItem(s)}
                            className={`${cardBtnCls} ui-primary shrink-0 px-3`}
                          >
                            打开会话
                          </button>
                        </div>
                      ))}
                    </div>
                  ) : modalToolSessions.lines.length > 0 ? (
                    <div className="space-y-1.5 rounded-xl border border-slate-200 p-3.5 text-xs text-slate-700 leading-relaxed">
                      {modalToolSessions.lines.map((line, idx) => (
                        <div key={idx}>{line}</div>
                      ))}
                    </div>
                  ) : (
                    <pre className="rounded-xl border border-slate-200 bg-slate-50 p-3.5 text-xs text-slate-700 whitespace-pre-wrap break-all">
                      {modalToolSessions.output || modalToolSessions.stderr || "命令没有返回内容。"}
                    </pre>
                  )}
                </>
              ) : (
                <div className="py-10 text-center text-xs text-slate-400">
                  请选择工具后点击「重新查询」加载该工作区的会话列表。
                </div>
              )}
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
