import { useEffect, useMemo, useRef, useState } from "react";
import { open, confirm } from "@tauri-apps/plugin-dialog";
import { ipc, onEvent, ServerConnection } from "../lib/ipc";
import Icon from "./Icon";

const blank = (): ServerConnection => ({
  id: "",
  name: "",
  host: "",
  port: 22,
  username: "root",
  group: "",
  tags: [],
  note: "",
  auth: "password",
  private_key: "",
  fingerprint: null,
  last_used_at: null,
});

const fieldInput =
  "w-full rounded-lg border border-slate-600 bg-slate-900 px-3 py-2 text-sm text-slate-100 focus:outline-none focus:border-sky-400";
const btnBase =
  "ui-button inline-flex items-center justify-center gap-1.5 rounded-lg px-3 py-1.5 text-xs font-medium disabled:opacity-40 disabled:cursor-not-allowed transition";

const UNGROUPED = "__ungrouped__";
const FILTER_ALL = "__all__";
const FILTER_RECENT = "__recent__";
const FILTER_CONNECTED = "__connected__";
const RECENT_LIMIT = 15;

type SortField = "name" | "host" | "last_used" | "status";
type SortDir = "asc" | "desc";

const AUTH_LABELS: Record<ServerConnection["auth"], string> = {
  password: "密码",
  key: "私钥",
  agent: "Agent",
};

function parseTagInput(raw: string): string[] {
  return raw
    .split(/[,，\s]+/)
    .map((t) => t.trim().replace(/^#+/, "").trim())
    .filter(Boolean);
}

function mergeTags(existing: string[], incoming: string[]): string[] {
  const out = [...existing];
  for (const tag of incoming) {
    const clean = tag.slice(0, 32);
    if (!clean) continue;
    if (!out.some((x) => x.toLowerCase() === clean.toLowerCase())) {
      out.push(clean);
      if (out.length >= 20) break;
    }
  }
  return out;
}

function formatLastUsed(ms?: number | null): string {
  if (!ms || ms <= 0) return "从未连接";
  const diff = Date.now() - ms;
  if (diff < 60_000) return "刚刚";
  if (diff < 3_600_000) return `${Math.floor(diff / 60_000)} 分钟前`;
  if (diff < 86_400_000) return `${Math.floor(diff / 3_600_000)} 小时前`;
  const d = new Date(ms);
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

/** 解析类似 `ssh -p 2222 ubuntu@10.0.0.5` 或 `root@192.168.1.10:2200` 或 `192.168.1.10` 的快捷连接串 */
function parseQuickSshString(raw: string): Partial<Pick<ServerConnection, "username" | "host" | "port" | "name">> | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  let text = trimmed.replace(/^ssh\s+/i, "").trim();
  let port: number | undefined;
  const portFlag = text.match(/(?:^|\s)-p\s*(\d{1,5})(?:\s|$)/);
  if (portFlag) {
    const p = Number(portFlag[1]);
    if (p >= 1 && p <= 65535) port = p;
    text = text.replace(portFlag[0], " ").trim();
  }
  // 去掉其它常见参数如 -i xxx, -o xxx
  const tokens = text.split(/\s+/).filter((t) => t && !t.startsWith("-"));
  const target = tokens.find((t) => t.includes("@") || t.includes(".") || t.includes(":")) || tokens[0];
  if (!target) return null;

  let username: string | undefined;
  let hostPart = target;
  if (target.includes("@")) {
    const [u, h] = target.split("@");
    if (u) username = u;
    hostPart = h || "";
  }
  let host = hostPart;
  const colonIdx = hostPart.lastIndexOf(":");
  if (colonIdx > 0 && !hostPart.includes("]")) {
    const maybePort = Number(hostPart.slice(colonIdx + 1));
    if (Number.isInteger(maybePort) && maybePort >= 1 && maybePort <= 65535) {
      port = maybePort;
      host = hostPart.slice(0, colonIdx);
    }
  }
  host = host.trim();
  if (!host) return null;
  return {
    host,
    ...(username ? { username } : {}),
    ...(port ? { port } : {}),
  };
}

export default function ServersTab() {
  const [servers, setServers] = useState<ServerConnection[]>([]);
  const [editor, setEditor] = useState<ServerConnection | null>(null);
  const [quickParse, setQuickParse] = useState("");
  const [tagDraft, setTagDraft] = useState("");
  const [password, setPassword] = useState("");
  const [secretChanged, setSecretChanged] = useState(false);
  const [visible, setVisible] = useState(false);
  const [filter, setFilter] = useState("");
  const [selectedGroup, setSelectedGroup] = useState<string>(FILTER_ALL);
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [sortField, setSortField] = useState<SortField>("last_used");
  const [sortDir, setSortDir] = useState<SortDir>("desc");
  const [viewMode, setViewMode] = useState<"cards" | "list">(() => {
    try {
      const saved = localStorage.getItem("servers-view-mode");
      return saved === "cards" ? "cards" : "list";
    } catch {
      return "list";
    }
  });
  const [error, setError] = useState("");
  const [message, setMessage] = useState("");
  const [busyId, setBusyId] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [connections, setConnections] = useState<Record<string, string>>({});
  const [secret, setSecret] = useState<{ name: string; value: string } | null>(null);
  const [copiedId, setCopiedId] = useState<string | null>(null);
  const [contextMenu, setContextMenu] = useState<{ x: number; y: number; server: ServerConnection } | null>(null);
  const searchRef = useRef<HTMLInputElement>(null);

  const call = <T,>(name: string, args: Record<string, unknown> = {}) =>
    ipc.serverAction<T>(name, args);
  const load = async () => setServers(await call<ServerConnection[]>("list_servers"));

  useEffect(() => {
    try {
      localStorage.setItem("servers-view-mode", viewMode);
    } catch {
      /* ignore */
    }
  }, [viewMode]);

  useEffect(() => {
    let dead = false;
    const refresh = async () => {
      try {
        const result = await call<ServerConnection[]>("list_servers");
        if (!dead) setServers(result);
      } catch (e) {
        if (!dead) setError(String(e));
      }
    };
    const status = async () => {
      try {
        const result = await ipc.serverTerminal<Record<string, string>>("list", "");
        if (!dead) setConnections(result);
      } catch (e) {
        if (!dead) setError(String(e));
      }
    };
    void refresh();
    void status();
    const listener = onEvent("servers-changed", () => {
      void refresh();
    });
    const timer = window.setInterval(status, 2000);
    return () => {
      dead = true;
      clearInterval(timer);
      void listener.then((f) => f());
    };
  }, []);

  useEffect(() => {
    if (!message) return;
    const t = window.setTimeout(() => setMessage(""), 3200);
    return () => window.clearTimeout(t);
  }, [message]);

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

  async function perform(action: () => Promise<void>, id?: string) {
    setError("");
    setMessage("");
    setBusy(true);
    if (id) setBusyId(id);
    try {
      await action();
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
      setBusyId(null);
    }
  }

  function edit(s: ServerConnection) {
    setEditor({ ...s, tags: [...(s.tags ?? [])] });
    setQuickParse("");
    setTagDraft("");
    setPassword("");
    setSecretChanged(false);
    setVisible(false);
    setError("");
  }

  function duplicate(s: ServerConnection) {
    setEditor({
      ...s,
      id: "",
      name: `${s.name} (副本)`,
      fingerprint: null,
      allow_host_key_changes: false,
      last_used_at: null,
      tags: [...(s.tags ?? [])],
    });
    setQuickParse("");
    setTagDraft("");
    setPassword("");
    setSecretChanged(true);
    setVisible(false);
    setError("");
    setMessage("已基于原配置创建副本，请补充密码或修改主机地址后保存");
  }

  function commitTagDraft() {
    if (!editor || !tagDraft.trim()) return;
    const next = mergeTags(editor.tags ?? [], parseTagInput(tagDraft));
    setEditor({ ...editor, tags: next });
    setTagDraft("");
  }

  async function ensureTrusted(s: ServerConnection): Promise<boolean> {
    const result = await call<{
      status: string;
      fingerprint: string;
      previous_fingerprint?: string;
    }>("test_server_connection", { server_id: s.id });
    if (result.status === "needs_trust") {
      const ok = await confirm(
        `${s.host}:${s.port}\n${
          result.previous_fingerprint ? `原指纹：${result.previous_fingerprint}\n主机指纹已变化。\n` : ""
        }当前指纹：${result.fingerprint}\n请与可信渠道核对后确认。`,
        { title: "核对服务器身份", kind: "warning" }
      );
      if (!ok) return false;
      await ipc.trustServerHost(s.id, result.fingerprint);
      await load();
      return true;
    }
    if (result.status !== "connected") {
      throw new Error("连接失败，请检查服务器地址、端口或凭据配置");
    }
    return true;
  }

  async function testServer(s: ServerConnection) {
    const t0 = performance.now();
    const ok = await ensureTrusted(s);
    if (!ok) return;
    const ms = Math.max(1, Math.round(performance.now() - t0));
    setMessage(`「${s.name}」连接正常 (${ms} ms)`);
  }

  async function openTerminal(s: ServerConnection) {
    if (connections[s.id] !== "connected") {
      const ok = await ensureTrusted(s);
      if (!ok) return;
    }
    await ipc.serverTerminal("open", s.id);
    await load();
  }

  async function openSftp(s: ServerConnection) {
    if (!s.fingerprint) {
      const ok = await ensureTrusted(s);
      if (!ok) return;
    }
    await ipc.serverSftp("open", s.id);
    await load();
  }

  async function remove(s: ServerConnection) {
    if (
      !(await confirm(`删除“${s.name}”的连接信息和已保存密码？远程文件不会删除。`, {
        title: "删除连接",
        kind: "warning",
      }))
    )
      return;
    await call("delete_server", { server_id: s.id });
    if (selectedId === s.id) setSelectedId(null);
    await load();
    setMessage(`已删除连接「${s.name}」`);
  }

  async function copyAddress(s: ServerConnection, mode: "ssh" | "host" = "ssh") {
    const text =
      mode === "host"
        ? s.host
        : s.port === 22
          ? `ssh ${s.username}@${s.host}`
          : `ssh ${s.username}@${s.host} -p ${s.port}`;
    await navigator.clipboard.writeText(text);
    setCopiedId(s.id);
    setMessage(mode === "host" ? `已复制主机地址：${text}` : `已复制命令：${text}`);
    window.setTimeout(() => setCopiedId((cur) => (cur === s.id ? null : cur)), 1600);
  }

  const recentServers = useMemo(() => {
    return servers
      .filter((s) => typeof s.last_used_at === "number" && s.last_used_at > 0)
      .sort((a, b) => (b.last_used_at ?? 0) - (a.last_used_at ?? 0))
      .slice(0, RECENT_LIMIT);
  }, [servers]);

  const groupStats = useMemo(() => {
    const map = new Map<string, number>();
    let ungrouped = 0;
    for (const s of servers) {
      const g = s.group.trim();
      if (!g) ungrouped++;
      else map.set(g, (map.get(g) ?? 0) + 1);
    }
    const groups = [...map.entries()].sort((a, b) => a[0].localeCompare(b[0], "zh-CN"));
    return { groups, ungrouped };
  }, [servers]);

  const allTags = useMemo(() => {
    const counts = new Map<string, number>();
    for (const s of servers) {
      for (const t of s.tags ?? []) {
        const clean = t.trim();
        if (clean) counts.set(clean, (counts.get(clean) ?? 0) + 1);
      }
    }
    return [...counts.entries()].sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0], "zh-CN"));
  }, [servers]);

  const connectedCount = useMemo(
    () => servers.filter((s) => connections[s.id] === "connected").length,
    [servers, connections]
  );

  const filtered = useMemo(() => {
    const rawQ = filter.trim().toLowerCase();
    const cleanQ = rawQ.replace(/^#+/, "");
    const baseList = selectedGroup === FILTER_RECENT ? recentServers : servers;

    const list = baseList.filter((s) => {
      if (selectedGroup === FILTER_CONNECTED && connections[s.id] !== "connected") return false;
      if (selectedGroup === UNGROUPED && s.group.trim() !== "") return false;
      if (
        selectedGroup !== FILTER_ALL &&
        selectedGroup !== FILTER_RECENT &&
        selectedGroup !== FILTER_CONNECTED &&
        selectedGroup !== UNGROUPED &&
        s.group.trim() !== selectedGroup
      ) {
        return false;
      }
      if (!cleanQ) return true;
      const tagsText = (s.tags ?? []).join(" ");
      const haystack = `${s.name} ${s.host} ${s.username} ${s.group} ${tagsText} ${s.note}`.toLowerCase();
      return haystack.includes(cleanQ);
    });

    if (selectedGroup === FILTER_RECENT) return list;

    const dir = sortDir === "asc" ? 1 : -1;
    const rankStatus = (id: string) =>
      connections[id] === "connected" ? 2 : connections[id] === "connecting" ? 1 : 0;

    const indexMap = new Map(servers.map((s, idx) => [s.id, idx]));

    return [...list].sort((a, b) => {
      switch (sortField) {
        case "name":
          return a.name.localeCompare(b.name, "zh-CN") * dir;
        case "host":
          return a.host.localeCompare(b.host) * dir;
        case "status": {
          const diff = rankStatus(a.id) - rankStatus(b.id);
          return diff !== 0 ? diff * dir : (indexMap.get(a.id) ?? 0) - (indexMap.get(b.id) ?? 0);
        }
        case "last_used":
        default: {
          const diff = (a.last_used_at ?? 0) - (b.last_used_at ?? 0);
          if (diff !== 0) return diff * dir;
          return ((indexMap.get(a.id) ?? 0) - (indexMap.get(b.id) ?? 0)) * (sortDir === "desc" ? 1 : -1);
        }
      }
    });
  }, [servers, recentServers, selectedGroup, filter, connections, sortField, sortDir]);

  const selectedServer = useMemo(
    () => filtered.find((s) => s.id === selectedId) ?? null,
    [filtered, selectedId]
  );

  // Xshell 键盘快捷键：/ 聚焦搜索，↑↓ 切换会话，Enter 连接 SSH，Shift+Enter 打开 SFTP
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (editor || secret) return;
      if (e.key === "Escape") {
        setContextMenu(null);
        return;
      }
      const tag = (e.target as HTMLElement)?.tagName;
      if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") {
        if (e.key === "Escape" && e.target === searchRef.current) {
          setFilter("");
          searchRef.current?.blur();
        }
        return;
      }
      if (e.key === "/") {
        e.preventDefault();
        searchRef.current?.focus();
        return;
      }
      if (!filtered.length) return;
      if (e.key === "ArrowDown" || e.key === "ArrowUp") {
        e.preventDefault();
        const idx = filtered.findIndex((s) => s.id === selectedId);
        const nextIdx =
          e.key === "ArrowDown"
            ? idx < 0 || idx >= filtered.length - 1
              ? 0
              : idx + 1
            : idx <= 0
              ? filtered.length - 1
              : idx - 1;
        setSelectedId(filtered[nextIdx].id);
      } else if (e.key === "Enter" && selectedServer && !busy) {
        e.preventDefault();
        if (e.shiftKey) void perform(() => openSftp(selectedServer), selectedServer.id);
        else void perform(() => openTerminal(selectedServer), selectedServer.id);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [editor, secret, filtered, selectedId, selectedServer, busy]);

  const toggleSort = (field: SortField) => {
    if (sortField === field) {
      setSortDir((d) => (d === "asc" ? "desc" : "asc"));
    } else {
      setSortField(field);
      setSortDir(field === "last_used" || field === "status" ? "desc" : "asc");
    }
  };

  const sortArrow = (field: SortField) =>
    sortField === field ? (sortDir === "asc" ? " ↑" : " ↓") : "";

  const filterByTag = (tag: string) => {
    setFilter((cur) => (cur.trim().replace(/^#+/, "").toLowerCase() === tag.toLowerCase() ? "" : `#${tag}`));
  };

  const openMenuAt = (e: React.MouseEvent, server: ServerConnection) => {
    e.preventDefault();
    e.stopPropagation();
    setSelectedId(server.id);
    const menuW = 200;
    const menuH = 310;
    const x = Math.min(e.clientX, window.innerWidth - menuW - 8);
    const y = Math.min(e.clientY, window.innerHeight - menuH - 8);
    setContextMenu({ x: Math.max(8, x), y: Math.max(8, y), server });
  };

  const saveEditor = async (connectAfter: boolean) => {
    if (!editor) return;
    await perform(async () => {
      const { id, fingerprint: _, last_used_at: __, ...fields } = editor;
      const finalTags = mergeTags(fields.tags ?? [], parseTagInput(tagDraft));
      const saved = await call<ServerConnection>(id ? "update_server" : "create_server", {
        ...fields,
        tags: finalTags,
        ...(id ? { server_id: id } : {}),
        ...(secretChanged || !id ? { secret: password } : {}),
      });
      setEditor(null);
      setPassword("");
      setTagDraft("");
      setQuickParse("");
      setVisible(false);
      await load();
      if (saved?.id) setSelectedId(saved.id);
      setMessage("连接已保存");
      if (connectAfter && saved) {
        await openTerminal(saved);
      }
    });
  };

  return (
    <div className="server-page h-full min-h-0 flex flex-col gap-3 select-none">
      {/* 顶部 Xshell 风格工具栏 */}
      <div className="shrink-0 flex flex-wrap items-center justify-between gap-2.5 rounded-xl border border-[#dde2ea] bg-white px-3.5 py-2.5 shadow-[0_1px_2px_rgba(15,23,42,0.03)]">
        <div className="flex flex-wrap items-center gap-2 min-w-0 flex-1">
          <div className="relative flex-1 min-w-[240px] max-w-md">
            <Icon
              name="search"
              className="pointer-events-none absolute left-2.5 top-1/2 -translate-y-1/2 w-3.5 h-3.5 text-slate-400"
            />
            <input
              ref={searchRef}
              aria-label="搜索服务器"
              className="w-full rounded-lg border border-[#d9dfe7] bg-[#f8f9fb] pl-8 pr-14 py-1.5 text-xs text-slate-100 focus:bg-white focus:outline-none focus:border-[#bc5228] transition"
              placeholder="搜索会话名、IP/域名、分组、标签或备注…  (按 / 聚焦)"
              value={filter}
              onChange={(e) => setFilter(e.target.value)}
            />
            {filter ? (
              <button
                type="button"
                onClick={() => setFilter("")}
                className="absolute right-2 top-1/2 -translate-y-1/2 rounded px-1.5 py-0.5 text-[11px] text-slate-400 hover:bg-slate-200/60 hover:text-slate-200"
                title="清空搜索"
              >
                清空
              </button>
            ) : (
              <kbd className="pointer-events-none absolute right-2.5 top-1/2 -translate-y-1/2 rounded border border-[#dce1e8] bg-white px-1.5 py-0.5 font-mono text-[10px] text-slate-400">
                /
              </kbd>
            )}
          </div>

          {/* 选中会话快捷工具组（Xshell 顶部快速启动区） */}
          <div className="hidden lg:flex items-center gap-1.5 pl-2 border-l border-[#e4e8ee]">
            <button
              type="button"
              className={`${btnBase} ${selectedServer ? "ui-primary" : ""}`}
              disabled={busy || !selectedServer}
              onClick={() => selectedServer && void perform(() => openTerminal(selectedServer), selectedServer.id)}
              title="打开选中服务器的 SSH 终端 (Enter)"
            >
              <Icon name="terminal" className="w-3.5 h-3.5" />
              {selectedServer && connections[selectedServer.id] === "connected" ? "进入终端" : "SSH 终端"}
            </button>
            <button
              type="button"
              className={btnBase}
              disabled={busy || !selectedServer}
              onClick={() => selectedServer && void perform(() => openSftp(selectedServer), selectedServer.id)}
              title="打开选中服务器的 XFTP 双栏文件管理 (Shift+Enter)"
            >
              <Icon name="files" className="w-3.5 h-3.5" />
              XFTP 文件
            </button>
            <button
              type="button"
              className={btnBase}
              disabled={busy || !selectedServer}
              onClick={() => selectedServer && void perform(() => testServer(selectedServer), selectedServer.id)}
              title="测试 SSH 连通性与延迟"
            >
              <Icon name="bolt" className="w-3.5 h-3.5" />
              测试
            </button>
            <button
              type="button"
              className={btnBase}
              disabled={busy || !selectedServer}
              onClick={() => selectedServer && edit(selectedServer)}
              title="编辑选中会话属性"
            >
              <Icon name="edit" className="w-3.5 h-3.5" />
              属性
            </button>
          </div>
        </div>

        <div className="flex items-center gap-2 shrink-0">
          <div className="inline-flex rounded-lg border border-[#d9dfe7] bg-[#f5f6f8] p-0.5 text-xs">
            <button
              type="button"
              onClick={() => setViewMode("list")}
              className={`rounded-md px-2.5 py-1 transition ${
                viewMode === "list"
                  ? "bg-white text-[#92400e] font-semibold shadow-sm"
                  : "text-slate-400 hover:text-slate-200"
              }`}
            >
              列表
            </button>
            <button
              type="button"
              onClick={() => setViewMode("cards")}
              className={`rounded-md px-2.5 py-1 transition ${
                viewMode === "cards"
                  ? "bg-white text-[#92400e] font-semibold shadow-sm"
                  : "text-slate-400 hover:text-slate-200"
              }`}
            >
              卡片
            </button>
          </div>
          <button
            className={`${btnBase} ui-primary px-3.5 py-1.5 text-xs`}
            disabled={busy}
            onClick={() => edit(blank())}
          >
            <Icon name="plus" className="w-3.5 h-3.5" />
            新建会话
          </button>
        </div>
      </div>

      {error && (
        <div
          role="alert"
          className="shrink-0 flex items-center justify-between gap-3 rounded-lg border border-red-200 bg-red-50 px-3.5 py-2 text-xs text-red-700 whitespace-pre-wrap break-all"
        >
          <span>{error}</span>
          <button type="button" className="shrink-0 text-red-500 hover:text-red-800" onClick={() => setError("")}>
            <Icon name="close" className="w-3.5 h-3.5" />
          </button>
        </div>
      )}
      {message && (
        <div
          role="status"
          className="shrink-0 flex items-center gap-2 rounded-lg border border-amber-200 bg-[#fff8ec] px-3.5 py-1.5 text-xs font-medium text-[#92400e]"
        >
          <Icon name="check" className="w-3.5 h-3.5 text-emerald-600" />
          {message}
        </div>
      )}

      {/* 主工作区：左侧会话树 + 右侧会话列表/卡片 */}
      {!servers.length ? (
        <div className="flex flex-1 flex-col items-center justify-center rounded-xl border border-dashed border-[#d5dce6] bg-white py-16 px-6 text-center">
          <div className="mb-3 flex h-12 w-12 items-center justify-center rounded-2xl bg-[#fff3df] text-[#bc5228]">
            <Icon name="server" className="w-6 h-6" />
          </div>
          <h3 className="text-base font-semibold text-slate-100">还没有保存任何服务器会话</h3>
          <p className="mt-1.5 max-w-md text-xs text-slate-400 leading-relaxed">
            新建会话后，双击即可打开全屏 SSH 命令终端（支持选中复制、右键粘贴、快捷命令栏、AI 协助），或打开 XFTP 风格双栏文件管理窗口。
          </p>
          <button
            className={`${btnBase} ui-primary mt-5 px-4 py-2 text-sm`}
            onClick={() => edit(blank())}
          >
            <Icon name="plus" className="w-4 h-4" />
            新建第一个服务器会话
          </button>
        </div>
      ) : (
        <div className="flex flex-1 min-h-0 gap-3">
          {/* 左侧会话树导航 */}
          <aside className="w-56 shrink-0 flex flex-col rounded-xl border border-[#dde2ea] bg-white overflow-hidden">
            <div className="flex-1 min-h-0 overflow-y-auto scrollbar-thin p-2.5 space-y-0.5">
              <div className="px-2 pb-1 text-[11px] font-semibold text-slate-400 uppercase tracking-wider">
                会话视图
              </div>
              <button
                type="button"
                onClick={() => setSelectedGroup(FILTER_ALL)}
                className={`server-group-btn w-full flex items-center justify-between rounded-lg px-2.5 py-2 text-xs text-left ${
                  selectedGroup === FILTER_ALL ? "is-active" : "text-slate-300"
                }`}
              >
                <span className="flex items-center gap-2 truncate">
                  <Icon name="server" className="w-3.5 h-3.5 opacity-75" />
                  全部会话
                </span>
                <span className="tabular-nums text-[11px] opacity-75">{servers.length}</span>
              </button>
              <button
                type="button"
                onClick={() => setSelectedGroup(FILTER_RECENT)}
                className={`server-group-btn w-full flex items-center justify-between rounded-lg px-2.5 py-2 text-xs text-left ${
                  selectedGroup === FILTER_RECENT ? "is-active" : "text-slate-300"
                }`}
                title="按最近操作时间排序，最多显示 15 台"
              >
                <span className="flex items-center gap-2 truncate">
                  <Icon name="history" className="w-3.5 h-3.5 opacity-75" />
                  最近连接
                </span>
                <span className="tabular-nums text-[11px] opacity-75">{recentServers.length}</span>
              </button>
              <button
                type="button"
                onClick={() => setSelectedGroup(FILTER_CONNECTED)}
                className={`server-group-btn w-full flex items-center justify-between rounded-lg px-2.5 py-2 text-xs text-left ${
                  selectedGroup === FILTER_CONNECTED ? "is-active" : "text-slate-300"
                }`}
              >
                <span className="flex items-center gap-2 truncate">
                  <span
                    className={`inline-block h-2 w-2 rounded-full ${
                      connectedCount > 0 ? "bg-emerald-500" : "bg-slate-300"
                    }`}
                  />
                  活跃终端
                </span>
                <span className="tabular-nums text-[11px] opacity-75">{connectedCount}</span>
              </button>

              {(groupStats.groups.length > 0 || groupStats.ungrouped > 0) && (
                <>
                  <div className="px-2 pt-3.5 pb-1 text-[11px] font-semibold text-slate-400 uppercase tracking-wider">
                    会话分组
                  </div>
                  {groupStats.groups.map(([name, count]) => (
                    <button
                      key={name}
                      type="button"
                      onClick={() => setSelectedGroup(name)}
                      className={`server-group-btn w-full flex items-center justify-between rounded-lg px-2.5 py-1.5 text-xs text-left ${
                        selectedGroup === name ? "is-active" : "text-slate-300"
                      }`}
                    >
                      <span className="flex items-center gap-2 truncate" title={name}>
                        <Icon name="files" className="w-3.5 h-3.5 opacity-70" />
                        <span className="truncate">{name}</span>
                      </span>
                      <span className="tabular-nums text-[11px] opacity-75">{count}</span>
                    </button>
                  ))}
                  {groupStats.ungrouped > 0 && (
                    <button
                      type="button"
                      onClick={() => setSelectedGroup(UNGROUPED)}
                      className={`server-group-btn w-full flex items-center justify-between rounded-lg px-2.5 py-1.5 text-xs text-left ${
                        selectedGroup === UNGROUPED ? "is-active" : "text-slate-300"
                      }`}
                    >
                      <span className="flex items-center gap-2 truncate">
                        <Icon name="files" className="w-3.5 h-3.5 opacity-45" />
                        未分组
                      </span>
                      <span className="tabular-nums text-[11px] opacity-75">{groupStats.ungrouped}</span>
                    </button>
                  )}
                </>
              )}

              {allTags.length > 0 && (
                <>
                  <div className="px-2 pt-3.5 pb-1.5 text-[11px] font-semibold text-slate-400 uppercase tracking-wider">
                    标签筛选
                  </div>
                  <div className="flex flex-wrap gap-1 px-1">
                    {allTags.map(([tag, count]) => {
                      const active = filter.trim().replace(/^#+/, "").toLowerCase() === tag.toLowerCase();
                      return (
                        <button
                          key={tag}
                          type="button"
                          onClick={() => filterByTag(tag)}
                          className={`rounded-md border px-1.5 py-0.5 text-[11px] transition ${
                            active
                              ? "border-[#e8a23a] bg-[#fff3df] text-[#92400e] font-medium"
                              : "border-[#e2e6ec] bg-[#f8f9fb] text-slate-400 hover:border-[#dfa658] hover:text-slate-200"
                          }`}
                          title={`按标签「${tag}」筛选（${count} 台）`}
                        >
                          #{tag}
                        </button>
                      );
                    })}
                  </div>
                </>
              )}
            </div>

            <div className="shrink-0 border-t border-[#e8ecf1] bg-[#fafbfc] px-3 py-2 text-[11px] text-slate-400 flex items-center justify-between">
              <span>共 {servers.length} 台</span>
              <span className={connectedCount > 0 ? "text-emerald-600 font-medium" : ""}>
                {connectedCount > 0 ? `${connectedCount} 台在线` : "暂无连接"}
              </span>
            </div>
          </aside>

          {/* 右侧会话主面板 */}
          <div className="flex-1 min-w-0 flex flex-col rounded-xl border border-[#dde2ea] bg-white overflow-hidden">
            <div className="flex-1 min-h-0 overflow-auto scrollbar-thin">
              {!filtered.length ? (
                <div className="py-20 text-center text-sm text-slate-400">
                  {selectedGroup === FILTER_RECENT && !filter
                    ? "还没有最近连接过的服务器，双击任意会话或打开 SFTP 后会自动记录"
                    : "当前筛选条件下没有匹配的服务器"}
                </div>
              ) : viewMode === "list" ? (
                <table className="w-full text-left text-xs border-collapse">
                  <thead className="sticky top-0 z-10 bg-[#f6f7f9] text-[11px] text-slate-400 border-b border-[#e2e6ec]">
                    <tr>
                      <th className="py-2.5 pl-3.5 pr-2 font-semibold w-[24%]">
                        <button type="button" onClick={() => toggleSort("name")} className="hover:text-slate-100">
                          会话名称{sortArrow("name")}
                        </button>
                      </th>
                      <th className="py-2.5 pr-2 font-semibold w-[24%]">
                        <button type="button" onClick={() => toggleSort("host")} className="hover:text-slate-100">
                          连接地址{sortArrow("host")}
                        </button>
                      </th>
                      <th className="py-2.5 pr-2 font-semibold w-[18%]">分组 / 标签</th>
                      <th className="py-2.5 pr-2 font-semibold w-[14%]">
                        <button type="button" onClick={() => toggleSort("last_used")} className="hover:text-slate-100">
                          状态 / 最近{sortArrow("last_used")}
                        </button>
                      </th>
                      <th className="py-2.5 pr-3.5 text-right font-semibold w-[20%]">快捷操作</th>
                    </tr>
                  </thead>
                  <tbody>
                    {filtered.map((s) => {
                      const st = connections[s.id];
                      const isConnected = st === "connected";
                      const isConnecting = st === "connecting";
                      const isSelected = selectedId === s.id;
                      const rowBusy = busy && busyId === s.id;
                      const usedLabel = formatLastUsed(s.last_used_at);
                      return (
                        <tr
                          key={s.id}
                          className={`server-list-row border-t border-[#edf0f4] cursor-pointer ${
                            isSelected ? "is-selected" : ""
                          }`}
                          onClick={() => setSelectedId(s.id)}
                          onDoubleClick={() => void perform(() => openTerminal(s), s.id)}
                          onContextMenu={(e) => openMenuAt(e, s)}
                        >
                          <td className="py-2.5 pl-3.5 pr-2">
                            <div className="flex items-center gap-2 min-w-0">
                              <span
                                className={`inline-block h-2 w-2 shrink-0 rounded-full ${
                                  isConnected
                                    ? "bg-emerald-500 shadow-[0_0_0_3px_rgba(16,185,129,0.18)]"
                                    : isConnecting
                                      ? "bg-amber-500 animate-pulse"
                                      : "bg-slate-300"
                                }`}
                                title={isConnected ? "SSH 终端已连接" : isConnecting ? "连接中" : "未连接"}
                              />
                              <div className="min-w-0">
                                <div className="font-semibold text-slate-100 truncate" title={s.name}>
                                  {s.name}
                                </div>
                                {s.note && (
                                  <div className="text-[11px] text-slate-400 truncate max-w-[260px]" title={s.note}>
                                    {s.note}
                                  </div>
                                )}
                              </div>
                            </div>
                          </td>
                          <td className="py-2.5 pr-2">
                            <div className="flex items-center gap-1.5 min-w-0">
                              <code className="font-mono text-xs text-slate-200 truncate select-text">
                                {s.username}@{s.host}
                                {s.port !== 22 ? `:${s.port}` : ""}
                              </code>
                              <span className="shrink-0 rounded border border-[#e2e6ec] bg-[#f8f9fb] px-1 py-0.2 text-[10px] text-slate-400">
                                {AUTH_LABELS[s.auth]}
                              </span>
                            </div>
                          </td>
                          <td className="py-2.5 pr-2">
                            <div className="flex flex-wrap items-center gap-1">
                              {s.group && (
                                <span className="rounded bg-[#fff3df] px-1.5 py-0.5 text-[11px] font-medium text-[#92400e]">
                                  {s.group}
                                </span>
                              )}
                              {(s.tags ?? []).slice(0, 3).map((tag) => (
                                <button
                                  key={tag}
                                  type="button"
                                  onClick={(e) => {
                                    e.stopPropagation();
                                    filterByTag(tag);
                                  }}
                                  className="rounded border border-[#e2e6ec] bg-[#fafbfc] px-1.5 py-0.5 text-[11px] text-slate-400 hover:border-[#dfa658] hover:text-[#92400e]"
                                >
                                  #{tag}
                                </button>
                              ))}
                              {(s.tags?.length ?? 0) > 3 && (
                                <span className="text-[10px] text-slate-400">+{(s.tags?.length ?? 0) - 3}</span>
                              )}
                            </div>
                          </td>
                          <td className="py-2.5 pr-2 whitespace-nowrap">
                            <div
                              className={
                                isConnected
                                  ? "text-emerald-600 font-semibold"
                                  : isConnecting
                                    ? "text-amber-600 font-medium"
                                    : "text-slate-400"
                              }
                            >
                              {isConnected ? "已连接" : isConnecting ? "连接中…" : "未连接"}
                            </div>
                            <div className="text-[11px] text-slate-400 tabular-nums">{usedLabel}</div>
                          </td>
                          <td
                            className="py-2 pr-3.5 text-right whitespace-nowrap"
                            onClick={(e) => e.stopPropagation()}
                            onDoubleClick={(e) => e.stopPropagation()}
                          >
                            <div className="inline-flex items-center gap-1.5">
                              <button
                                className={`${btnBase} ui-primary px-2.5 py-1`}
                                disabled={busy}
                                onClick={() => void perform(() => openTerminal(s), s.id)}
                                title="打开 SSH 终端（或双击整行）"
                              >
                                <Icon name="terminal" className="w-3.5 h-3.5" />
                                {rowBusy ? "连接…" : isConnected ? "终端" : "SSH"}
                              </button>
                              <button
                                className={`${btnBase} px-2.5 py-1`}
                                disabled={busy}
                                onClick={() => void perform(() => openSftp(s), s.id)}
                                title="打开 XFTP 左右双栏文件管理"
                              >
                                <Icon name="files" className="w-3.5 h-3.5" />
                                XFTP
                              </button>
                              <button
                                className={`${btnBase} px-2 py-1`}
                                disabled={busy}
                                onClick={(e) => openMenuAt(e, s)}
                                title="更多操作（右键整行也可打开）"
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
              ) : (
                <div className="grid grid-cols-1 md:grid-cols-2 2xl:grid-cols-3 gap-3 p-3.5">
                  {filtered.map((s) => {
                    const st = connections[s.id];
                    const isConnected = st === "connected";
                    const isConnecting = st === "connecting";
                    const isSelected = selectedId === s.id;
                    const cardBusy = busy && busyId === s.id;
                    const usedLabel = formatLastUsed(s.last_used_at);
                    const tags = s.tags ?? [];
                    return (
                      <div
                        key={s.id}
                        onClick={() => setSelectedId(s.id)}
                        onDoubleClick={() => void perform(() => openTerminal(s), s.id)}
                        onContextMenu={(e) => openMenuAt(e, s)}
                        className={`server-card rounded-xl p-4 flex flex-col justify-between gap-3 cursor-pointer ${
                          isConnected ? "is-connected" : ""
                        } ${isSelected ? "is-selected" : ""}`}
                      >
                        <div className="space-y-2">
                          <div className="flex items-start justify-between gap-2">
                            <div className="min-w-0 flex items-center gap-2">
                              <span
                                className={`inline-block h-2.5 w-2.5 shrink-0 rounded-full ${
                                  isConnected
                                    ? "bg-emerald-500"
                                    : isConnecting
                                      ? "bg-amber-500 animate-pulse"
                                      : "bg-slate-300"
                                }`}
                                title={isConnected ? "终端已连接" : isConnecting ? "连接中" : "未连接"}
                              />
                              <h3 className="text-sm font-semibold text-slate-100 truncate" title={s.name}>
                                {s.name}
                              </h3>
                            </div>
                            <div className="flex items-center gap-1.5 shrink-0">
                              {s.group && (
                                <span className="rounded-md bg-[#fff3df] px-2 py-0.5 text-[11px] font-medium text-[#92400e]">
                                  {s.group}
                                </span>
                              )}
                              <span className="rounded-md border border-[#e2e6ec] bg-[#f8f9fb] px-1.5 py-0.5 text-[11px] text-slate-400">
                                {AUTH_LABELS[s.auth]}
                              </span>
                            </div>
                          </div>

                          <div className="flex items-center justify-between gap-2 rounded-lg border border-[#e5e9f0] bg-[#f8f9fb] px-2.5 py-1.5">
                            <code className="text-xs font-mono text-slate-200 truncate select-text">
                              {s.username}@{s.host}:{s.port}
                            </code>
                            <button
                              type="button"
                              onClick={(e) => {
                                e.stopPropagation();
                                void copyAddress(s);
                              }}
                              className="shrink-0 text-[11px] text-slate-400 hover:text-[#bc5228] transition"
                              title="复制 SSH 连接命令"
                            >
                              {copiedId === s.id ? "已复制" : "复制"}
                            </button>
                          </div>

                          {tags.length > 0 && (
                            <div className="flex flex-wrap gap-1.5">
                              {tags.map((tag) => (
                                <button
                                  key={tag}
                                  type="button"
                                  onClick={(e) => {
                                    e.stopPropagation();
                                    filterByTag(tag);
                                  }}
                                  className="rounded-md border border-[#e2e6ec] bg-[#fafbfc] px-2 py-0.5 text-[11px] text-slate-400 hover:border-[#dfa658] hover:text-[#92400e] transition"
                                >
                                  #{tag}
                                </button>
                              ))}
                            </div>
                          )}

                          <div className="flex items-center justify-between gap-2 text-[11px] text-slate-400">
                            <span className="truncate" title={s.note}>
                              {s.note || "无备注"}
                            </span>
                            <span className="shrink-0 tabular-nums">{usedLabel}</span>
                          </div>
                        </div>

                        <div
                          className="flex flex-wrap items-center justify-between gap-2 pt-2.5 border-t border-[#edf0f4]"
                          onClick={(e) => e.stopPropagation()}
                          onDoubleClick={(e) => e.stopPropagation()}
                        >
                          <div className="flex items-center gap-1.5">
                            <button
                              className={`${btnBase} ui-primary`}
                              disabled={busy}
                              onClick={() => void perform(() => openTerminal(s), s.id)}
                            >
                              <Icon name="terminal" className="w-3.5 h-3.5" />
                              {cardBusy ? "连接中…" : isConnected ? "进入终端" : "SSH 终端"}
                            </button>
                            <button
                              className={btnBase}
                              disabled={busy}
                              onClick={() => void perform(() => openSftp(s), s.id)}
                            >
                              <Icon name="files" className="w-3.5 h-3.5" />
                              XFTP
                            </button>
                          </div>
                          <div className="flex items-center gap-1">
                            <button
                              className="rounded-md px-2 py-1 text-xs text-slate-400 hover:bg-[#f3f5f8] hover:text-slate-100 transition"
                              disabled={busy}
                              onClick={() => edit(s)}
                            >
                              编辑
                            </button>
                            <button
                              className="rounded-md px-2 py-1 text-xs text-slate-400 hover:bg-[#f3f5f8] hover:text-slate-100 transition"
                              disabled={busy}
                              onClick={(e) => openMenuAt(e, s)}
                            >
                              更多
                            </button>
                          </div>
                        </div>
                      </div>
                    );
                  })}
                </div>
              )}
            </div>

            {/* 底部状态条 */}
            <footer className="shrink-0 flex flex-wrap items-center justify-between gap-2 border-t border-[#e8ecf1] bg-[#fafbfc] px-3.5 py-1.5 text-[11px] text-slate-400">
              <div className="flex items-center gap-3 truncate">
                <span>
                  当前显示 <strong className="text-slate-200 tabular-nums">{filtered.length}</strong> / {servers.length} 台
                </span>
                {selectedServer && (
                  <span className="truncate font-mono text-slate-300">
                    已选：{selectedServer.name} ({selectedServer.username}@{selectedServer.host}:{selectedServer.port})
                  </span>
                )}
              </div>
              <span className="shrink-0">
                双击会话连 SSH · Enter 终端 · Shift+Enter XFTP · 右键更多操作
              </span>
            </footer>
          </div>
        </div>
      )}

      {/* 右键上下文菜单（Xshell 风格） */}
      {contextMenu && (
        <div
          className="wk-context-menu fixed z-50"
          style={{ left: contextMenu.x, top: contextMenu.y }}
          onClick={(e) => e.stopPropagation()}
        >
          <div className="px-2.5 py-1.5 text-[11px] font-semibold text-slate-400 border-b border-[#edf0f4] mb-1 truncate max-w-[210px]">
            {contextMenu.server.name}
          </div>
          <button
            type="button"
            disabled={busy}
            onClick={() => {
              const s = contextMenu.server;
              setContextMenu(null);
              void perform(() => openTerminal(s), s.id);
            }}
          >
            <span className="flex items-center gap-2">
              <Icon name="terminal" className="w-3.5 h-3.5 text-[#bc5228]" />
              打开 SSH 终端
            </span>
            <span className="text-[10px] text-slate-400">Enter</span>
          </button>
          <button
            type="button"
            disabled={busy}
            onClick={() => {
              const s = contextMenu.server;
              setContextMenu(null);
              void perform(() => openSftp(s), s.id);
            }}
          >
            <span className="flex items-center gap-2">
              <Icon name="files" className="w-3.5 h-3.5 text-emerald-600" />
              打开 XFTP 文件管理
            </span>
            <span className="text-[10px] text-slate-400">Shift+↵</span>
          </button>
          <button
            type="button"
            disabled={busy}
            onClick={() => {
              const s = contextMenu.server;
              setContextMenu(null);
              void perform(() => testServer(s), s.id);
            }}
          >
            <span className="flex items-center gap-2">
              <Icon name="bolt" className="w-3.5 h-3.5" />
              测试连接
            </span>
          </button>
          <div className="my-1 border-t border-[#edf0f4]" />
          <button
            type="button"
            onClick={() => {
              const s = contextMenu.server;
              setContextMenu(null);
              void copyAddress(s, "ssh");
            }}
          >
            <span className="flex items-center gap-2">
              <Icon name="copy" className="w-3.5 h-3.5" />
              复制 SSH 命令
            </span>
          </button>
          <button
            type="button"
            onClick={() => {
              const s = contextMenu.server;
              setContextMenu(null);
              void copyAddress(s, "host");
            }}
          >
            <span className="flex items-center gap-2">
              <Icon name="copy" className="w-3.5 h-3.5 opacity-70" />
              仅复制主机 IP/域名
            </span>
          </button>
          {contextMenu.server.auth !== "agent" && (
            <button
              type="button"
              disabled={busy}
              onClick={() => {
                const s = contextMenu.server;
                setContextMenu(null);
                void perform(async () =>
                  setSecret({ name: s.name, value: await ipc.revealServerSecret(s.id) })
                );
              }}
            >
              <span className="flex items-center gap-2">
                <Icon name="key" className="w-3.5 h-3.5" />
                查看{contextMenu.server.auth === "key" ? "私钥口令" : "密码"}
              </span>
            </button>
          )}
          <div className="my-1 border-t border-[#edf0f4]" />
          <button
            type="button"
            disabled={busy}
            onClick={() => {
              const s = contextMenu.server;
              setContextMenu(null);
              duplicate(s);
            }}
          >
            <span className="flex items-center gap-2">
              <Icon name="plus" className="w-3.5 h-3.5" />
              克隆为新会话
            </span>
          </button>
          <button
            type="button"
            disabled={busy}
            onClick={() => {
              const s = contextMenu.server;
              setContextMenu(null);
              edit(s);
            }}
          >
            <span className="flex items-center gap-2">
              <Icon name="edit" className="w-3.5 h-3.5" />
              编辑会话属性
            </span>
          </button>
          <button
            type="button"
            className="is-danger"
            disabled={busy}
            onClick={() => {
              const s = contextMenu.server;
              setContextMenu(null);
              void perform(() => remove(s), s.id);
            }}
          >
            <span className="flex items-center gap-2">
              <Icon name="trash" className="w-3.5 h-3.5" />
              删除会话
            </span>
          </button>
        </div>
      )}

      {/* 查看密码弹窗 */}
      {secret && (
        <div
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/45 p-4"
          onClick={() => setSecret(null)}
        >
          <div
            role="dialog"
            aria-modal="true"
            aria-label="查看服务器密码"
            className="w-full max-w-md rounded-xl border border-[#d7dde6] bg-white p-5 space-y-4 shadow-2xl"
            onClick={(e) => e.stopPropagation()}
            onKeyDown={(e) => {
              if (e.key === "Escape") setSecret(null);
            }}
          >
            <div className="flex items-center justify-between">
              <h3 className="text-sm font-semibold text-slate-100">{secret.name} · 已保存的密码 / 口令</h3>
              <button type="button" onClick={() => setSecret(null)} className="text-slate-400 hover:text-slate-100">
                <Icon name="close" className="w-4 h-4" />
              </button>
            </div>
            <input
              autoFocus
              readOnly
              aria-label="已保存密码"
              className={`${fieldInput} font-mono select-text`}
              value={secret.value || "（未保存密码或口令）"}
            />
            <div className="flex justify-end gap-2">
              <button
                className={btnBase}
                onClick={() =>
                  void perform(async () => {
                    await navigator.clipboard.writeText(secret.value);
                    setMessage("密码已复制");
                  })
                }
              >
                <Icon name="copy" className="w-3.5 h-3.5" />
                复制
              </button>
              <button className={`${btnBase} ui-primary`} onClick={() => setSecret(null)}>
                关闭
              </button>
            </div>
          </div>
        </div>
      )}

      {/* 新增 / 编辑服务器弹窗 */}
      {editor && (
        <div
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/45 p-4"
          onClick={() => {
            if (!busy) {
              setEditor(null);
              setPassword("");
              setTagDraft("");
              setQuickParse("");
            }
          }}
        >
          <form
            role="dialog"
            aria-modal="true"
            aria-label={editor.id ? "编辑会话属性" : "新建服务器会话"}
            className="w-full max-w-2xl max-h-[92vh] overflow-y-auto rounded-2xl border border-[#d7dde6] bg-white p-5 space-y-4 shadow-2xl"
            onClick={(e) => e.stopPropagation()}
            onKeyDown={(e) => {
              if (e.key === "Escape" && !busy) {
                setEditor(null);
                setPassword("");
                setTagDraft("");
                setQuickParse("");
              }
            }}
            onSubmit={(e) => {
              e.preventDefault();
              void saveEditor(false);
            }}
          >
            <div className="flex items-center justify-between border-b border-[#e8ecf1] pb-3">
              <div>
                <h3 className="text-base font-semibold text-slate-100">
                  {editor.id ? "编辑会话属性" : "新建服务器会话"}
                </h3>
                <p className="text-[11px] text-slate-400 mt-0.5">
                  配置 SSH/SFTP 连接信息，支持密码、私钥文件或 SSH Agent 认证
                </p>
              </div>
              <button
                type="button"
                disabled={busy}
                className="rounded-lg p-1.5 text-slate-400 hover:bg-[#f3f5f8] hover:text-slate-100"
                onClick={() => {
                  setEditor(null);
                  setPassword("");
                  setTagDraft("");
                  setQuickParse("");
                }}
              >
                <Icon name="close" className="w-4 h-4" />
              </button>
            </div>

            {!editor.id && (
              <div className="rounded-xl border border-[#ece5dc] bg-[#fffaf2] p-3 space-y-1.5">
                <div className="text-[11px] font-medium text-[#92400e]">
                  快捷解析（可选）：粘贴 SSH 命令或连接串自动填表
                </div>
                <div className="flex gap-2">
                  <input
                    className="flex-1 rounded-lg border border-[#e4d2b5] bg-white px-2.5 py-1.5 font-mono text-xs text-slate-100 focus:border-[#bc5228] focus:outline-none"
                    placeholder="例如：ssh -p 2222 ubuntu@10.0.0.5 或 root@192.168.1.10:2200"
                    value={quickParse}
                    onChange={(e) => setQuickParse(e.target.value)}
                    onKeyDown={(e) => {
                      if (e.key === "Enter") {
                        e.preventDefault();
                        const parsed = parseQuickSshString(quickParse);
                        if (parsed) {
                          setEditor((cur) =>
                            cur
                              ? {
                                  ...cur,
                                  host: parsed.host ?? cur.host,
                                  username: parsed.username ?? cur.username,
                                  port: parsed.port ?? cur.port,
                                  name: cur.name || parsed.host || cur.name,
                                }
                              : cur
                          );
                          setMessage("已解析并自动填充主机信息");
                        }
                      }
                    }}
                  />
                  <button
                    type="button"
                    className={`${btnBase} shrink-0`}
                    onClick={() => {
                      const parsed = parseQuickSshString(quickParse);
                      if (!parsed) {
                        setError("未能识别该连接串，请输入如 root@1.2.3.4:22 或 ssh -p 2222 user@host");
                        return;
                      }
                      setError("");
                      setEditor((cur) =>
                        cur
                          ? {
                              ...cur,
                              host: parsed.host ?? cur.host,
                              username: parsed.username ?? cur.username,
                              port: parsed.port ?? cur.port,
                              name: cur.name || parsed.host || cur.name,
                            }
                          : cur
                      );
                    }}
                  >
                    一键解析
                  </button>
                </div>
              </div>
            )}

            <div className="grid grid-cols-2 gap-3.5">
              <label className="space-y-1 text-xs text-slate-300">
                <span>会话名称 *</span>
                <input
                  autoFocus
                  required
                  className={fieldInput}
                  placeholder="例如：生产 API 主节点"
                  value={editor.name}
                  onChange={(e) => setEditor({ ...editor, name: e.target.value })}
                />
              </label>
              <label className="space-y-1 text-xs text-slate-300">
                <span>分组（选填）</span>
                <input
                  list="server-group-options"
                  className={fieldInput}
                  placeholder="例如：生产 / 测试 / 个人"
                  value={editor.group}
                  onChange={(e) => setEditor({ ...editor, group: e.target.value })}
                />
                <datalist id="server-group-options">
                  {groupStats.groups.map(([g]) => (
                    <option key={g} value={g} />
                  ))}
                </datalist>
              </label>
              <label className="space-y-1 text-xs text-slate-300">
                <span>主机地址 (IP / 域名) *</span>
                <input
                  required
                  className={`${fieldInput} font-mono`}
                  placeholder="192.168.1.10 或 example.com"
                  value={editor.host}
                  onChange={(e) => setEditor({ ...editor, host: e.target.value })}
                />
              </label>
              <div className="grid grid-cols-3 gap-2">
                <label className="col-span-2 space-y-1 text-xs text-slate-300">
                  <span>用户名 *</span>
                  <input
                    required
                    className={`${fieldInput} font-mono`}
                    value={editor.username}
                    onChange={(e) => setEditor({ ...editor, username: e.target.value })}
                  />
                </label>
                <label className="space-y-1 text-xs text-slate-300">
                  <span>端口 *</span>
                  <input
                    type="number"
                    min={1}
                    max={65535}
                    required
                    className={`${fieldInput} font-mono`}
                    value={editor.port}
                    onChange={(e) => setEditor({ ...editor, port: Number(e.target.value) })}
                  />
                </label>
              </div>
              <label className="col-span-2 space-y-1 text-xs text-slate-300">
                <span>认证方式</span>
                <div className="grid grid-cols-3 gap-2">
                  {(["password", "key", "agent"] as const).map((mode) => (
                    <button
                      key={mode}
                      type="button"
                      onClick={() => {
                        setEditor({ ...editor, auth: mode });
                        setPassword("");
                        setSecretChanged(true);
                      }}
                      className={`rounded-lg border px-3 py-2 text-xs font-medium transition ${
                        editor.auth === mode
                          ? "border-[#bc5228] bg-[#fff3df] text-[#92400e]"
                          : "border-[#dce1e8] bg-white text-slate-300 hover:bg-[#f8f9fb]"
                      }`}
                    >
                      {mode === "password" ? "密码认证" : mode === "key" ? "私钥文件" : "SSH Agent"}
                    </button>
                  ))}
                </div>
              </label>
            </div>

            {editor.auth === "key" && (
              <label className="block space-y-1 text-xs text-slate-300">
                <span>私钥绝对路径 *</span>
                <div className="flex gap-2">
                  <input
                    required
                    className={`${fieldInput} font-mono`}
                    placeholder="C:\Users\...\.ssh\id_ed25519"
                    value={editor.private_key}
                    onChange={(e) => setEditor({ ...editor, private_key: e.target.value })}
                  />
                  <button
                    type="button"
                    className={`${btnBase} shrink-0`}
                    onClick={() =>
                      void perform(async () => {
                        const path = await open({ multiple: false });
                        if (typeof path === "string") setEditor({ ...editor, private_key: path });
                      })
                    }
                  >
                    选择文件
                  </button>
                </div>
              </label>
            )}

            {editor.auth !== "agent" && (
              <label className="block space-y-1 text-xs text-slate-300">
                <span>{editor.auth === "key" ? "私钥口令（无口令可留空）" : "登录密码"}</span>
                <div className="flex gap-2">
                  <input
                    autoComplete="off"
                    className={`${fieldInput} font-mono`}
                    type={visible ? "text" : "password"}
                    placeholder={editor.id && !secretChanged ? "留空保持原密码，点击查看可读取" : "输入登录密码"}
                    value={password}
                    onChange={(e) => {
                      setPassword(e.target.value);
                      setSecretChanged(true);
                    }}
                  />
                  <button
                    type="button"
                    className={`${btnBase} shrink-0`}
                    disabled={busy}
                    onClick={() =>
                      void perform(async () => {
                        if (!visible && editor.id && !secretChanged)
                          setPassword(await ipc.revealServerSecret(editor.id));
                        setVisible(!visible);
                      })
                    }
                  >
                    {visible ? "隐藏" : "查看"}
                  </button>
                  <button
                    type="button"
                    className={`${btnBase} shrink-0`}
                    disabled={busy}
                    onClick={() =>
                      void perform(async () => {
                        const text =
                          editor.id && !secretChanged
                            ? await ipc.revealServerSecret(editor.id)
                            : password;
                        await navigator.clipboard.writeText(text);
                        setMessage("密码已复制");
                      })
                    }
                  >
                    复制
                  </button>
                </div>
              </label>
            )}

            {(!editor.id || servers.some((s) =>
              s.id === editor.id && s.host === editor.host && s.port === editor.port
            )) && (
              <label className="block cursor-pointer space-y-1.5 text-xs text-slate-300">
                <span className="flex items-center gap-2">
                  <input
                    type="checkbox"
                    checked={!!editor.allow_host_key_changes}
                    onChange={(e) => setEditor({ ...editor, allow_host_key_changes: e.target.checked })}
                  />
                  主机指纹变化时自动连接（含 MCP）
                </span>
                <span className="block pl-5 leading-5 text-amber-700">
                  首次连接自动记住指纹。开启后即使指纹变化也会继续登录，可能向冒充的服务器泄露密码或文件。
                </span>
              </label>
            )}

            {/* 自定义标签 */}
            <div className="space-y-1.5 text-xs text-slate-300">
              <span>标签（选填，按回车或逗号添加）</span>
              <div className="flex flex-wrap items-center gap-1.5 rounded-lg border border-[#dce1e8] bg-white px-2.5 py-1.5 focus-within:border-[#bc5228]">
                {(editor.tags ?? []).map((tag) => (
                  <span
                    key={tag}
                    className="inline-flex items-center gap-1 rounded-md bg-[#fff3df] px-2 py-0.5 text-xs text-[#92400e]"
                  >
                    #{tag}
                    <button
                      type="button"
                      className="text-slate-400 hover:text-rose-600"
                      onClick={() =>
                        setEditor({
                          ...editor,
                          tags: (editor.tags ?? []).filter((t) => t !== tag),
                        })
                      }
                      aria-label={`移除标签 ${tag}`}
                    >
                      ×
                    </button>
                  </span>
                ))}
                <input
                  className="min-w-[140px] flex-1 bg-transparent text-xs text-slate-100 py-0.5 focus:outline-none"
                  placeholder={(editor.tags?.length ?? 0) === 0 ? "例如：GPU, Docker, 华东节点" : "继续添加标签…"}
                  value={tagDraft}
                  onChange={(e) => setTagDraft(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === "Enter" || e.key === "," || e.key === "，") {
                      e.preventDefault();
                      commitTagDraft();
                    } else if (e.key === "Backspace" && !tagDraft && (editor.tags?.length ?? 0) > 0) {
                      setEditor({ ...editor, tags: (editor.tags ?? []).slice(0, -1) });
                    }
                  }}
                  onBlur={commitTagDraft}
                />
              </div>
              {allTags.length > 0 && (
                <div className="flex flex-wrap items-center gap-1 pt-0.5">
                  <span className="text-[11px] text-slate-400">常用：</span>
                  {allTags
                    .filter(([t]) => !(editor.tags ?? []).some((x) => x.toLowerCase() === t.toLowerCase()))
                    .slice(0, 12)
                    .map(([tag]) => (
                      <button
                        key={tag}
                        type="button"
                        onClick={() => setEditor({ ...editor, tags: mergeTags(editor.tags ?? [], [tag]) })}
                        className="rounded border border-[#e2e6ec] bg-[#fafbfc] px-1.5 py-0.5 text-[11px] text-slate-400 hover:border-[#dfa658] hover:text-[#92400e]"
                      >
                        + {tag}
                      </button>
                    ))}
                </div>
              )}
            </div>

            <label className="block space-y-1 text-xs text-slate-300">
              <span>备注（选填）</span>
              <textarea
                rows={2}
                className={fieldInput}
                placeholder="用途说明、部署服务、注意事项等"
                value={editor.note}
                onChange={(e) => setEditor({ ...editor, note: e.target.value })}
              />
            </label>

            <div className="flex items-center justify-between gap-2 pt-3 border-t border-[#e8ecf1]">
              <span className="text-[11px] text-slate-400">
                密码保存在本机 SQLite，普通 AI 查询不会读取明文密码
              </span>
              <div className="flex items-center gap-2">
                <button
                  type="button"
                  className={btnBase}
                  disabled={busy}
                  onClick={() => {
                    setEditor(null);
                    setPassword("");
                    setTagDraft("");
                    setQuickParse("");
                  }}
                >
                  取消
                </button>
                <button
                  type="button"
                  disabled={busy}
                  className={btnBase}
                  onClick={() => void saveEditor(true)}
                >
                  <Icon name="terminal" className="w-3.5 h-3.5" />
                  保存并连接
                </button>
                <button disabled={busy} className={`${btnBase} ui-primary px-4`} type="submit">
                  {busy ? "保存中…" : "保存会话"}
                </button>
              </div>
            </div>
          </form>
        </div>
      )}
    </div>
  );
}
