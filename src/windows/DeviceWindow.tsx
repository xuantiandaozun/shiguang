// 独立设备管理工作台窗口：左侧 SFTP 风格远程设备文件管理 + 右侧拾光原生 AI 对话框。
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { confirm, open, save } from "@tauri-apps/plugin-dialog";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { ipc, type RelayChatEvent, type RelayDevice, type RelayDirectory, type RelayMessage } from "../lib/ipc";
import { fileSize } from "../lib/useTerminalFiles";
import Icon from "../components/Icon";
import FileTypeIcon from "../components/FileTypeIcon";
import Markdown from "../components/Markdown";
import ReplyActions from "../components/ReplyActions";
import appIcon from "../assets/brand-mark.svg";

type Entry = RelayDirectory["entries"][number];
type SortField = "name" | "size";
type SortDir = "asc" | "desc";

interface ToolStep {
  id: string;
  name: string;
  label: string;
  detail?: string;
  state: "running" | "done" | "error";
  summary?: string;
}

interface ChatItem {
  id: string;
  role: "user" | "assistant";
  content: string;
  reasoning?: string;
  reference?: string | null;
  tools?: ToolStep[];
  streaming?: boolean;
  error?: string;
}

const smallBtn =
  "inline-flex items-center justify-center gap-1 rounded-md border border-[#d6dde6] bg-white px-2 py-1 text-xs text-[#334155] hover:bg-[#fff7eb] hover:border-[#dfa658] hover:text-[#7c3f12] disabled:opacity-40 disabled:cursor-not-allowed transition";
const iconBtn =
  "inline-flex h-7 w-7 items-center justify-center rounded-md border border-[#d6dde6] bg-white text-[#475569] hover:bg-[#fff7eb] hover:border-[#dfa658] hover:text-[#7c3f12] disabled:opacity-35 disabled:cursor-not-allowed transition";
const primaryBtn =
  "inline-flex items-center justify-center gap-1 rounded-md px-2.5 py-1 text-xs font-medium text-white bg-[#bc5228] hover:bg-[#a4451f] disabled:opacity-40 disabled:cursor-not-allowed transition shadow-sm";
const downloadBtn =
  "inline-flex items-center justify-center gap-1 rounded-md px-2.5 py-1 text-xs font-medium text-white bg-emerald-600 hover:bg-emerald-700 disabled:opacity-40 disabled:cursor-not-allowed transition shadow-sm";

function joinDevicePath(dir: string, name: string): string {
  if (!dir) return name;
  const sep = dir.startsWith("/") ? "/" : "\\";
  return dir.endsWith(sep) ? `${dir}${name}` : `${dir}${sep}${name}`;
}

function parentDevicePath(path: string): string {
  if (!path) return "";
  const clean = path.replace(/[\\/]+$/, "");
  if (/^[A-Za-z]:$/.test(clean) || clean === "") return "";
  const idx = Math.max(clean.lastIndexOf("\\"), clean.lastIndexOf("/"));
  if (idx < 0) return "";
  const head = clean.slice(0, idx);
  if (/^[A-Za-z]:$/.test(head)) return `${head}\\`;
  return head || "/";
}

function splitBreadcrumbs(path: string): Array<{ label: string; path: string }> {
  const out: Array<{ label: string; path: string }> = [{ label: "此电脑", path: "" }];
  if (!path) return out;
  const winDrive = path.match(/^([A-Za-z]:)(?:[\\/](.*))?$/);
  if (winDrive) {
    const drive = `${winDrive[1]}\\`;
    out.push({ label: drive, path: drive });
    const rest = (winDrive[2] ?? "").split(/[\\/]+/).filter(Boolean);
    let acc = winDrive[1];
    for (const part of rest) {
      acc = `${acc}\\${part}`;
      out.push({ label: part, path: acc });
    }
    return out;
  }
  const parts = path.split("/").filter(Boolean);
  out.push({ label: "/", path: "/" });
  let acc = "";
  for (const part of parts) {
    acc += `/${part}`;
    out.push({ label: part, path: acc });
  }
  return out;
}

const shortName = (p: string) => p.replace(/\\/g, "/").split("/").filter(Boolean).pop() || p;

const STARTERS = [
  { label: "查看系统与磁盘", prompt: "查看这台电脑的系统配置、CPU/内存占用和各磁盘剩余空间" },
  { label: "检查 Python 环境", prompt: "运行 Python 检查目标设备的 Python 版本和常用数据科学包是否已安装" },
  { label: "分析当前目录", prompt: "查看当前所在目录的文件结构并总结主要文件" },
  { label: "查看高占用进程", prompt: "列出当前目标设备上内存占用最高的前 10 个进程" },
];

export default function DeviceWindow() {
  const qs = useMemo(() => new URLSearchParams(window.location.hash.split("?")[1] ?? ""), []);
  const deviceId = qs.get("id") || "";
  const initialName = qs.get("name") || "目标设备";

  const [device, setDevice] = useState<RelayDevice>({ id: deviceId, name: initialName, online: true });
  const [serverError, setServerError] = useState("");
  const [maximized, setMaximized] = useState(true);
  const [banner, setBanner] = useState<{ text: string; error?: boolean } | null>(null);

  // 分栏宽度（百分比）
  const [splitPct, setSplitPct] = useState(44);
  const draggingSplit = useRef(false);
  const splitRef = useRef<HTMLDivElement>(null);

  // ================= 左侧文件管理状态 =================
  const [drives, setDrives] = useState<string[]>([]);
  const [currentPath, setCurrentPath] = useState("");
  const [address, setAddress] = useState("");
  const [editingPath, setEditingPath] = useState(false);
  const pathInputRef = useRef<HTMLInputElement>(null);
  const [history, setHistory] = useState<{ stack: string[]; index: number }>({ stack: [""], index: 0 });
  const [directory, setDirectory] = useState<RelayDirectory | null>(null);
  const [dirLoading, setDirLoading] = useState(false);
  const [dirError, setDirError] = useState("");
  const [filter, setFilter] = useState("");
  const [sort, setSort] = useState<{ field: SortField; dir: SortDir }>({ field: "name", dir: "asc" });
  const [selectedName, setSelectedName] = useState<string | null>(null);
  const [fileBusy, setFileBusy] = useState(false);
  const [transferNotice, setTransferNotice] = useState("");
  const [contextMenu, setContextMenu] = useState<{ x: number; y: number; entry?: Entry } | null>(null);
  const [preview, setPreview] = useState<{
    path: string;
    content: string;
    original: string;
    truncated: boolean;
    editing: boolean;
    saving: boolean;
  } | null>(null);
  const [previewBusy, setPreviewBusy] = useState(false);

  // ================= 右侧拾光对话状态 =================
  const historyKey = `device-chat:v1:${deviceId}`;
  const [saveError, setSaveError] = useState("");
  const loadFailed = useRef(false);
  const [toolLimit, setToolLimit] = useState(() => {
    let saved: number;
    try { saved = Number(localStorage.getItem(`${historyKey}:limit`)); }
    catch { return 15; }
    return [1, 5, 15, 30, 50, 100, 150].includes(saved) ? saved : 15;
  });
  const [messages, setMessages] = useState<ChatItem[]>(() => {
    let saved: ChatItem[];
    try {
      saved = JSON.parse(localStorage.getItem(historyKey) ?? "[]");
      if (!Array.isArray(saved) || saved.some((m) => typeof m?.content !== "string")) throw new Error();
    } catch {
      loadFailed.current = true;
      return [];
    }
    return saved.map((m) => !m.streaming ? m : {
      ...m, streaming: false, error: "上次对话中断，请核对设备上的执行结果。",
      tools: m.tools?.map((t) => t.state === "running" ? { ...t, state: "error", summary: "结果未知" } : t),
    });
  });
  useEffect(() => {
    function persist() {
      if (loadFailed.current) {
        setSaveError("无法读取设备对话，已暂停保存以保护原记录。请重新打开窗口。");
        return;
      }
      try {
        if (messages.length) localStorage.setItem(historyKey, JSON.stringify(messages));
        else localStorage.removeItem(historyKey);
        localStorage.setItem(`${historyKey}:limit`, String(toolLimit));
        setSaveError("");
      } catch {
        setSaveError("无法保存设备对话，请检查本地存储空间。");
      }
    }
    // 发送和结束时立即保存，流式文本合并写入。
    const last = messages[messages.length - 1];
    if (!last?.streaming || (!last.content && !last.reasoning)) return persist();
    const timer = window.setTimeout(persist, 400);
    window.addEventListener("pagehide", persist);
    return () => {
      window.clearTimeout(timer);
      window.removeEventListener("pagehide", persist);
    };
  }, [historyKey, messages, toolLimit]);
  const [input, setInput] = useState("");
  const [reference, setReference] = useState<string | null>(null);
  const [streaming, setStreaming] = useState(false);
  const [statusText, setStatusText] = useState("");
  const chatEndRef = useRef<HTMLDivElement>(null);
  const inputRef = useRef<HTMLTextAreaElement>(null);

  const online = device.online && !serverError;

  // 同步窗口最大化状态
  useEffect(() => {
    const win = getCurrentWindow();
    void win.isMaximized().then(setMaximized).catch(() => {});
    const unlisten = win.onResized(() => {
      void win.isMaximized().then(setMaximized).catch(() => {});
    });
    return () => {
      void unlisten.then((f) => f());
    };
  }, []);

  // 定时轮询设备在线状态与名称
  useEffect(() => {
    if (!deviceId) return;
    let alive = true;
    let timer: number | undefined;
    async function poll() {
      try {
        const res = await ipc.cloudRelayDevices();
        if (!alive) return;
        setServerError("");
        const found = res.devices.find((d) => d.id === deviceId);
        if (found) {
          setDevice(found);
          void getCurrentWindow().setTitle(`${found.name} — 拾光设备管理`).catch(() => {});
        } else {
          setDevice((prev) => ({ ...prev, online: false }));
          setServerError("该设备已被移除");
        }
      } catch (e) {
        if (alive) setServerError(String(e));
      } finally {
        if (alive) timer = window.setTimeout(poll, 3500);
      }
    }
    void poll();
    return () => {
      alive = false;
      window.clearTimeout(timer);
    };
  }, [deviceId]);

  useEffect(() => {
    if (!banner) return;
    const t = window.setTimeout(() => setBanner(null), 3500);
    return () => window.clearTimeout(t);
  }, [banner]);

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

  // 拖动分割线
  useEffect(() => {
    const onMove = (e: MouseEvent) => {
      if (!draggingSplit.current || !splitRef.current) return;
      const rect = splitRef.current.getBoundingClientRect();
      const pct = ((e.clientX - rect.left) / rect.width) * 100;
      setSplitPct(Math.max(26, Math.min(68, pct)));
    };
    const onUp = () => {
      draggingSplit.current = false;
      document.body.style.cursor = "";
    };
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", onUp);
    return () => {
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", onUp);
    };
  }, []);

  // 读取目录
  const loadDirectory = useCallback(
    async (targetPath: string, pushHistory = true) => {
      if (!deviceId) return;
      setDirLoading(true);
      setDirError("");
      try {
        const res = await ipc.cloudRelayDirectory(deviceId, targetPath);
        setCurrentPath(targetPath);
        setAddress(targetPath);
        setEditingPath(false);
        setDirectory(res);
        if (res.error) setDirError(res.error);
        if (targetPath === "" && res.entries.length > 0) {
          setDrives(res.entries.filter((e) => e.directory).map((e) => e.name));
        }
        setSelectedName((prev) => (res.entries.some((e) => e.name === prev) ? prev : null));
        if (pushHistory) {
          setHistory((prev) => {
            if (prev.stack[prev.index] === targetPath) return prev;
            const nextStack = [...prev.stack.slice(0, prev.index + 1), targetPath];
            return { stack: nextStack, index: nextStack.length - 1 };
          });
        }
      } catch (e) {
        setDirError(String(e));
      } finally {
        setDirLoading(false);
      }
    },
    [deviceId]
  );

  // 首次加载盘符根目录
  useEffect(() => {
    if (online && directory === null && !dirLoading) {
      void loadDirectory("", false);
    }
  }, [online, directory, dirLoading, loadDirectory]);

  const navigateHistory = (delta: -1 | 1) => {
    const nextIdx = history.index + delta;
    if (nextIdx < 0 || nextIdx >= history.stack.length) return;
    setHistory((prev) => ({ ...prev, index: nextIdx }));
    void loadDirectory(history.stack[nextIdx], false);
  };

  // 键盘快捷键（Ctrl+L 聚焦路径栏，F5 刷新目录）
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "l") {
        e.preventDefault();
        setEditingPath(true);
        setTimeout(() => pathInputRef.current?.select(), 20);
      } else if (e.key === "F5" && online) {
        e.preventDefault();
        void loadDirectory(currentPath, false);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [online, currentPath, loadDirectory]);

  // 自动滚动聊天到底部
  useEffect(() => {
    chatEndRef.current?.scrollIntoView({ behavior: "smooth" });
  }, [messages, statusText]);

  // 自动调整聊天输入框高度
  useEffect(() => {
    const el = inputRef.current;
    if (!el) return;
    el.style.height = "auto";
    el.style.height = `${Math.min(el.scrollHeight, 128)}px`;
  }, [input]);

  const visibleEntries = useMemo(() => {
    const raw = directory?.entries ?? [];
    const q = filter.trim().toLowerCase();
    const filtered = q ? raw.filter((e) => e.name.toLowerCase().includes(q)) : raw;
    return [...filtered].sort((a, b) => {
      if (a.directory !== b.directory) return a.directory ? -1 : 1;
      const cmp =
        sort.field === "size"
          ? a.size - b.size
          : a.name.localeCompare(b.name, "zh-CN", { numeric: true, sensitivity: "base" });
      return sort.dir === "asc" ? cmp : -cmp;
    });
  }, [directory, filter, sort]);

  const selectedEntry = useMemo(
    () => visibleEntries.find((e) => e.name === selectedName) ?? null,
    [visibleEntries, selectedName]
  );

  const crumbs = useMemo(() => splitBreadcrumbs(currentPath), [currentPath]);

  const toggleSort = (field: SortField) => {
    setSort((prev) =>
      prev.field === field ? { field, dir: prev.dir === "asc" ? "desc" : "asc" } : { field, dir: "asc" }
    );
  };

  // 文件操作：上传 / 下载 / 回收站 / 预览
  async function operateFile(action: "upload" | "download" | "delete", entryOverride?: Entry | null) {
    const target = entryOverride ?? selectedEntry;
    if (fileBusy || !online) return;
    if (action === "upload" && !currentPath) {
      setBanner({ text: "请先进入一个具体盘符或目录后再上传", error: true });
      return;
    }
    setFileBusy(true);
    setTransferNotice("");
    try {
      if (action === "upload") {
        const local = await open({ title: `上传到 ${device.name} · ${currentPath}`, multiple: false, directory: false });
        if (!local || typeof local !== "string") return;
        const msg = await ipc.cloudRelayTransfer(deviceId, local, currentPath, null, setTransferNotice);
        setTransferNotice(msg);
        setBanner({ text: msg });
        await loadDirectory(currentPath, false);
      } else if (target && !target.directory) {
        const remote = joinDevicePath(currentPath, target.name);
        if (action === "download") {
          const local = await save({
            title: `从 ${device.name} 下载`,
            defaultPath: target.name.replace(/[\\/:*?"<>|]/g, "_"),
          });
          if (!local) return;
          const msg = await ipc.cloudRelayTransfer(deviceId, local, remote, target.size, setTransferNotice);
          setTransferNotice(msg);
          setBanner({ text: msg });
        } else {
          const ok = await confirm(`将「${device.name}」上的文件移入回收站？\n${remote}`, {
            title: "移入远程回收站",
            kind: "warning",
          });
          if (!ok) return;
          await ipc.cloudRelayRecycle(deviceId, remote);
          setBanner({ text: `已移入回收站：${target.name}` });
          setSelectedName(null);
          await loadDirectory(currentPath, false);
        }
      }
    } catch (e) {
      setBanner({ text: String(e), error: true });
      setTransferNotice("");
    } finally {
      setFileBusy(false);
    }
  }

  async function openPreview(entry: Entry) {
    if (!online || entry.directory || previewBusy) return;
    const remote = joinDevicePath(currentPath, entry.name);
    setPreviewBusy(true);
    try {
      const res = await ipc.cloudRelayReadText(deviceId, remote, 0, 48000);
      if (res.error) {
        setBanner({ text: res.error, error: true });
        return;
      }
      const text = res.text ?? "";
      setPreview({
        path: remote,
        content: text,
        original: text,
        truncated: !!res.truncated,
        editing: false,
        saving: false,
      });
    } catch (e) {
      setBanner({ text: String(e), error: true });
    } finally {
      setPreviewBusy(false);
    }
  }

  async function savePreview() {
    if (!preview || preview.saving || !online) return;
    setPreview((p) => (p ? { ...p, saving: true } : null));
    try {
      const res = await ipc.cloudRelayWriteText(deviceId, preview.path, preview.content, true);
      if (res.error) {
        setBanner({ text: res.error, error: true });
        setPreview((p) => (p ? { ...p, saving: false } : null));
        return;
      }
      setBanner({ text: `已保存：${shortName(preview.path)}` });
      setPreview((p) => (p ? { ...p, original: p.content, editing: false, saving: false } : null));
      void loadDirectory(currentPath, false);
    } catch (e) {
      setBanner({ text: String(e), error: true });
      setPreview((p) => (p ? { ...p, saving: false } : null));
    }
  }

  function copyPath(path: string) {
    void navigator.clipboard.writeText(path).then(
      () => setBanner({ text: `已复制路径：${path}` }),
      () => setBanner({ text: "复制路径失败", error: true })
    );
  }

  function attachReference(path: string) {
    setReference(path);
    setBanner({ text: `已引用给拾光：${shortName(path)}` });
    inputRef.current?.focus();
  }

  // ================= 右侧拾光对话发送逻辑 =================
  async function sendMessage(overrideText?: string, history = messages, refPath = reference) {
    const text = (overrideText ?? input).trim();
    if (!text || streaming || !online) return;
    if (!overrideText) setInput("");

    const userMsg: ChatItem = {
      id: `u-${Date.now()}`,
      role: "user",
      content: text,
      reference: refPath,
    };
    const asstId = `a-${Date.now() + 1}`;
    const asstMsg: ChatItem = {
      id: asstId,
      role: "assistant",
      content: "",
      reasoning: "",
      tools: [],
      streaming: true,
    };

    const nextHistory = [...history, userMsg];
    setMessages([...nextHistory, asstMsg]);
    setStreaming(true);
    setStatusText("正在连接目标设备…");

    const apiHistory: RelayMessage[] = nextHistory
      .filter((m) => !m.error && m.content.trim())
      .slice(-20)
      .map((m) => ({ role: m.role, content: m.content.slice(0, 8000) }));

    // 若用户没单独引用文件，但左侧已进入具体目录，附带当前浏览目录方便 AI 理解“当前目录”
    const effectiveRef = refPath || (currentPath ? currentPath : null);

    try {
      const finalReply = await ipc.cloudRelayChat(deviceId, apiHistory, effectiveRef, toolLimit, (ev: RelayChatEvent) => {
        if (ev.type === "status") {
          setStatusText(ev.text);
          return;
        }
        setMessages((prev) =>
          prev.map((m) => {
            if (m.id !== asstId) return m;
            if (ev.type === "delta") {
              return { ...m, content: m.content + ev.delta };
            }
            if (ev.type === "reasoning") {
              return { ...m, reasoning: (m.reasoning ?? "") + ev.delta };
            }
            if (ev.type === "round_reset") {
              return { ...m, content: "" };
            }
            if (ev.type === "tool_start") {
              const tools = [...(m.tools ?? [])];
              tools.push({
                id: ev.id,
                name: ev.name,
                label: ev.label,
                detail: ev.detail,
                state: "running",
              });
              return { ...m, tools };
            }
            if (ev.type === "tool_done") {
              const tools = (m.tools ?? []).map((t) =>
                t.id === ev.id
                  ? { ...t, state: ev.ok ? ("done" as const) : ("error" as const), summary: ev.summary }
                  : t
              );
              return { ...m, tools };
            }
            return m;
          })
        );
      });

      setMessages((prev) =>
        prev.map((m) =>
          m.id === asstId ? { ...m, content: finalReply || m.content, streaming: false } : m
        )
      );
      // 执行完后刷新左侧当前目录，及时看到新建/修改的文件
      if (online) void loadDirectory(currentPath, false);
    } catch (e) {
      const errText = String(e);
      setMessages((prev) =>
        prev.map((m) =>
          m.id === asstId
            ? {
                ...m,
                streaming: false,
                error: errText,
                content: m.content || "",
              }
            : m
        )
      );
    } finally {
      setStreaming(false);
      setStatusText("");
    }
  }

  async function stopChat() {
    try {
      await ipc.cloudRelayChatCancel(deviceId);
    } catch {
      /* ignore */
    }
  }

  function regenerateLast() {
    if (streaming || !online) return;
    const lastUserIdx = [...messages].reverse().findIndex((m) => m.role === "user");
    if (lastUserIdx < 0) return;
    const realIdx = messages.length - 1 - lastUserIdx;
    const target = messages[realIdx];
    setReference(target.reference ?? null);
    void sendMessage(target.content, messages.slice(0, realIdx), target.reference ?? null);
  }

  return (
    <div className="flex h-screen w-screen flex-col overflow-hidden bg-[#f1f3f6] text-[#1f2329] select-none">
      {/* ================= 顶部工作台标题栏（对齐 ServerSftp） ================= */}
      <header className="shrink-0 flex items-center justify-between gap-3 border-b border-[#e2e6ec] bg-white px-4 py-2 shadow-[0_1px_2px_rgba(15,23,42,0.03)]">
        <div className="flex min-w-0 items-center gap-2.5">
          <div className="flex h-8 w-8 shrink-0 items-center justify-center rounded-lg bg-[#fff4e2] border border-[#f2cfa0] text-[#bc5228]">
            <Icon name="server" className="w-4 h-4" />
          </div>
          <div className="min-w-0">
            <div className="flex items-center gap-2">
              <h1 className="truncate text-sm font-semibold text-[#1f2329]" title={device.name}>
                {device.name}
              </h1>
              <span
                className={`inline-flex items-center gap-1 rounded-full px-2 py-0.5 text-[11px] font-medium ${
                  online
                    ? "bg-emerald-50 text-emerald-700 border border-emerald-200"
                    : "bg-slate-100 text-slate-500 border border-slate-200"
                }`}
              >
                <span
                  className={`h-1.5 w-1.5 rounded-full ${
                    online ? "bg-emerald-500 animate-pulse" : "bg-slate-400"
                  }`}
                />
                {online ? "在线" : serverError ? "状态异常" : "离线"}
              </span>
            </div>
            <p className="truncate font-mono text-[11px] text-[#64748b]">
              设备 ID: {deviceId.slice(0, 12)} · {currentPath || "此电脑（全部盘符）"}
            </p>
          </div>
        </div>

        <div className="flex shrink-0 items-center gap-2">
          {banner && (
            <span
              role="status"
              className={`max-w-[360px] truncate rounded-md px-2.5 py-1 text-xs border ${
                banner.error
                  ? "bg-rose-50 text-rose-700 border-rose-200"
                  : "bg-[#fff8ec] text-[#875318] border-[#f0d3a5]"
              }`}
              title={banner.text}
            >
              {banner.text}
            </span>
          )}
          <button
            type="button"
            className={smallBtn}
            disabled={!online || dirLoading}
            onClick={() => void loadDirectory(currentPath, false)}
            title="刷新远程目录 (F5)"
          >
            <Icon name="refresh" className={`w-3.5 h-3.5 ${dirLoading ? "animate-spin" : ""}`} />
            刷新目录
          </button>
          <button
            type="button"
            className={iconBtn}
            onClick={() => void getCurrentWindow().toggleMaximize().catch(() => {})}
            title={maximized ? "还原窗口" : "最大化窗口"}
          >
            <Icon name="maximize" className="w-3.5 h-3.5" />
          </button>
        </div>
      </header>

      {/* ================= 主体左右分栏：左侧文件管理 + 拖动条 + 右侧拾光对话 ================= */}
      <div ref={splitRef} className="flex flex-1 min-h-0 overflow-hidden p-2.5 gap-0">
        {/* ================= 左侧：目标设备文件管理（SFTP 风格） ================= */}
        <section
          aria-label="目标设备文件管理"
          className="sftp-pane flex min-w-[320px] min-h-0 flex-col rounded-xl overflow-hidden"
          style={{ width: `${splitPct}%` }}
        >
          {/* 标题 + 快捷盘符 */}
          <div className="shrink-0 flex flex-wrap items-center justify-between gap-2 border-b border-[#e5e9f0] bg-[#f8f9fb] px-3 py-1.5">
            <div className="flex items-center gap-2">
              <Icon name="files" className="w-3.5 h-3.5 text-[#bc5228]" />
              <span className="text-xs font-semibold text-[#1f2329]">目标设备文件</span>
            </div>
            <div className="flex flex-wrap items-center gap-1">
              <button
                type="button"
                disabled={!online}
                onClick={() => void loadDirectory("")}
                className={`rounded px-1.5 py-0.5 text-[11px] transition ${
                  currentPath === ""
                    ? "bg-[#fff3df] text-[#92400e] font-medium"
                    : "text-[#475569] hover:bg-[#fff3df] hover:text-[#92400e]"
                }`}
              >
                此电脑
              </button>
              {drives.map((d) => {
                const active = currentPath.toUpperCase().startsWith(d.toUpperCase());
                return (
                  <button
                    key={d}
                    type="button"
                    disabled={!online}
                    onClick={() => void loadDirectory(d)}
                    className={`rounded px-1.5 py-0.5 font-mono text-[11px] transition ${
                      active
                        ? "bg-[#fff3df] text-[#92400e] font-medium"
                        : "text-[#475569] hover:bg-[#fff3df] hover:text-[#92400e]"
                    }`}
                  >
                    {d}
                  </button>
                );
              })}
            </div>
          </div>

          {/* 导航 + 面包屑/路径编辑栏 */}
          <div className="shrink-0 flex items-center gap-1 border-b border-[#edf0f4] px-2.5 py-1.5 bg-white">
            <button
              type="button"
              className={iconBtn}
              disabled={!online || history.index <= 0}
              onClick={() => navigateHistory(-1)}
              title="后退"
            >
              <Icon name="back" className="w-3.5 h-3.5" />
            </button>
            <button
              type="button"
              className={iconBtn}
              disabled={!online || history.index >= history.stack.length - 1}
              onClick={() => navigateHistory(1)}
              title="前进"
            >
              <Icon name="forward" className="w-3.5 h-3.5" />
            </button>
            <button
              type="button"
              className={iconBtn}
              disabled={!online || dirLoading || currentPath === ""}
              onClick={() => void loadDirectory(parentDevicePath(currentPath))}
              title="上级目录"
            >
              <Icon name="up" className="w-3.5 h-3.5" />
            </button>

            {editingPath ? (
              <form
                className="flex flex-1 min-w-0 items-center gap-1"
                onSubmit={(e) => {
                  e.preventDefault();
                  void loadDirectory(address.trim());
                }}
              >
                <input
                  ref={pathInputRef}
                  autoFocus
                  aria-label="目标设备路径"
                  placeholder="输入路径如 C:\Users 或留空查看盘符"
                  className="min-w-0 flex-1 rounded-md border border-[#bc5228] bg-white px-2 py-1 font-mono text-xs text-[#1f2329] focus:outline-none"
                  value={address}
                  onChange={(e) => setAddress(e.target.value)}
                  onBlur={() => setEditingPath(false)}
                />
                <button type="submit" className={smallBtn} onMouseDown={(e) => e.preventDefault()}>
                  前往
                </button>
              </form>
            ) : (
              <div
                onClick={() => {
                  setEditingPath(true);
                  setTimeout(() => pathInputRef.current?.select(), 20);
                }}
                className="flex flex-1 min-w-0 items-center gap-0.5 overflow-x-auto scrollbar-none rounded-md border border-[#dce1e8] bg-[#f8f9fb] px-2 py-1 text-xs cursor-text hover:border-[#c9d2de]"
                title="点击输入路径 (Ctrl+L)"
              >
                {crumbs.map((c, idx) => (
                  <span key={`${c.path}-${idx}`} className="inline-flex items-center shrink-0">
                    {idx > 0 && <Icon name="chevronRight" className="w-3 h-3 text-slate-400 mx-0.5" />}
                    <button
                      type="button"
                      onClick={(e) => {
                        e.stopPropagation();
                        void loadDirectory(c.path);
                      }}
                      className="rounded px-1 py-0.2 font-mono text-[11px] text-[#334155] hover:bg-[#fff3df] hover:text-[#92400e] transition"
                    >
                      {c.label}
                    </button>
                  </span>
                ))}
              </div>
            )}

            <button
              type="button"
              className={iconBtn}
              disabled={!online || dirLoading}
              onClick={() => void loadDirectory(currentPath, false)}
              title="刷新目录 (F5)"
            >
              <Icon name="refresh" className={`w-3.5 h-3.5 ${dirLoading ? "animate-spin" : ""}`} />
            </button>
          </div>

          {/* 筛选 + 文件操作工具栏 */}
          <div className="shrink-0 flex flex-wrap items-center justify-between gap-2 border-b border-[#edf0f4] bg-[#fcfcfd] px-2.5 py-1.5">
            <div className="relative flex-1 min-w-[130px] max-w-[210px]">
              <Icon
                name="search"
                className="pointer-events-none absolute left-2 top-1/2 -translate-y-1/2 w-3 h-3 text-slate-400"
              />
              <input
                aria-label="筛选远程文件"
                placeholder="快速筛选…"
                className="w-full rounded-md border border-[#dce1e8] bg-white pl-6 pr-2 py-1 text-xs focus:border-[#bc5228] focus:outline-none"
                value={filter}
                onChange={(e) => setFilter(e.target.value)}
              />
            </div>

            <div className="flex flex-wrap items-center gap-1">
              <button
                type="button"
                className={primaryBtn}
                disabled={!online || fileBusy || !currentPath}
                onClick={() => void operateFile("upload")}
                title="从本机上传文件到此目录"
              >
                <Icon name="upload" className="w-3.5 h-3.5" />
                上传
              </button>
              <button
                type="button"
                className={downloadBtn}
                disabled={!online || fileBusy || !selectedEntry || selectedEntry.directory}
                onClick={() => void operateFile("download")}
                title="下载选中文件到本机"
              >
                <Icon name="download" className="w-3.5 h-3.5" />
                下载
              </button>
              <button
                type="button"
                className={smallBtn}
                disabled={!online || previewBusy || !selectedEntry || selectedEntry.directory}
                onClick={() => selectedEntry && void openPreview(selectedEntry)}
                title="在线预览或编辑文本文件"
              >
                <Icon name="eye" className="w-3.5 h-3.5" />
                预览
              </button>
              <button
                type="button"
                className={smallBtn}
                disabled={!online || !selectedEntry}
                onClick={() =>
                  selectedEntry && attachReference(joinDevicePath(currentPath, selectedEntry.name))
                }
                title="引用路径到右侧拾光对话框"
              >
                <Icon name="ai" className="w-3.5 h-3.5 text-[#bc5228]" />
                给 AI
              </button>
              <button
                type="button"
                className={smallBtn}
                disabled={!online || fileBusy || !selectedEntry || selectedEntry.directory}
                onClick={() => void operateFile("delete")}
                title="移入目标设备回收站"
              >
                <Icon name="trash" className="w-3.5 h-3.5 text-rose-500" />
              </button>
            </div>
          </div>

          {(dirError || serverError) && (
            <div className="shrink-0 bg-rose-50 border-b border-rose-200 px-3 py-1.5 text-xs text-rose-600 break-all">
              {serverError || dirError}
            </div>
          )}

          {/* 文件表格 */}
          <div
            className="min-h-0 flex-1 overflow-auto scrollbar-thin bg-white"
            onContextMenu={(e) => {
              e.preventDefault();
              setContextMenu({ x: e.clientX, y: e.clientY });
            }}
          >
            <table className="w-full table-fixed text-left text-xs border-collapse">
              <thead className="sticky top-0 z-10 bg-[#f5f7fa] text-[#64748b] border-b border-[#e2e6ec]">
                <tr>
                  <th className="py-2 pl-3 font-semibold">
                    <button
                      type="button"
                      onClick={() => toggleSort("name")}
                      className="hover:text-[#1f2329]"
                    >
                      名称{sort.field === "name" ? (sort.dir === "asc" ? " ↑" : " ↓") : ""}
                    </button>
                  </th>
                  <th className="w-24 pr-3 text-right font-semibold">
                    <button
                      type="button"
                      onClick={() => toggleSort("size")}
                      className="hover:text-[#1f2329]"
                    >
                      大小{sort.field === "size" ? (sort.dir === "asc" ? " ↑" : " ↓") : ""}
                    </button>
                  </th>
                  <th className="w-24 pr-3 text-right font-semibold">快捷操作</th>
                </tr>
              </thead>
              <tbody>
                {visibleEntries.map((entry) => {
                  const isSelected = selectedName === entry.name;
                  const full = joinDevicePath(currentPath, entry.name);
                  return (
                    <tr
                      key={entry.name}
                      className={`sftp-row group border-b border-[#f1f3f6] cursor-pointer ${
                        isSelected ? "is-selected" : ""
                      }`}
                      aria-selected={isSelected}
                      onClick={() => setSelectedName(entry.name)}
                      onDoubleClick={() => {
                        if (!online) return;
                        if (entry.directory) {
                          void loadDirectory(full);
                        } else {
                          void openPreview(entry);
                        }
                      }}
                      onContextMenu={(e) => {
                        e.preventDefault();
                        e.stopPropagation();
                        setSelectedName(entry.name);
                        setContextMenu({ x: e.clientX, y: e.clientY, entry });
                      }}
                    >
                      <td className="py-2 pl-3 pr-2" title={full}>
                        <div className="flex min-w-0 items-center gap-2">
                          <FileTypeIcon name={entry.name} directory={entry.directory} regular={!entry.directory} />
                          <span
                            className={`truncate ${
                              entry.directory ? "font-medium text-[#1f2329]" : "text-[#334155]"
                            }`}
                          >
                            {entry.name}
                          </span>
                        </div>
                      </td>
                      <td className="pr-3 text-right font-mono text-[11px] text-[#64748b] tabular-nums">
                        {entry.directory ? "文件夹" : fileSize(entry.size)}
                      </td>
                      <td className="pr-3 text-right">
                        <div className="inline-flex items-center gap-2 opacity-0 group-hover:opacity-100 focus-within:opacity-100 transition">
                          {!entry.directory && (
                            <button
                              type="button"
                              disabled={!online || previewBusy}
                              onClick={(e) => {
                                e.stopPropagation();
                                void openPreview(entry);
                              }}
                              className="text-[11px] text-[#475569] hover:text-[#bc5228]"
                            >
                              预览
                            </button>
                          )}
                          <button
                            type="button"
                            disabled={!online}
                            onClick={(e) => {
                              e.stopPropagation();
                              attachReference(full);
                            }}
                            className="text-[11px] font-medium text-[#a36313] hover:underline"
                          >
                            引用
                          </button>
                        </div>
                      </td>
                    </tr>
                  );
                })}
              </tbody>
            </table>

            {!online && (
              <div className="flex flex-col items-center justify-center py-14 text-center text-xs text-[#64748b]">
                <p>设备当前离线，上线后将自动恢复目录访问。</p>
              </div>
            )}
            {online && dirLoading && !directory && (
              <div className="py-12 text-center text-xs text-[#64748b]">正在读取远程目录…</div>
            )}
            {online && !dirLoading && directory && !visibleEntries.length && (
              <div className="py-12 text-center text-xs text-[#64748b]">
                {filter ? "没有匹配的文件或文件夹" : "此目录为空"}
              </div>
            )}
          </div>

          {/* 底部状态条 / 传输进度 */}
          <div className="shrink-0 flex items-center justify-between gap-2 border-t border-[#e5e9f0] bg-[#f8f9fb] px-3 py-1.5 text-[11px] text-[#64748b]">
            <span className="truncate">
              {transferNotice ||
                `${visibleEntries.length} 项${directory?.truncated ? "（仅显示前 500 项）" : ""}${
                  selectedEntry ? ` · 已选 ${selectedEntry.name}` : ""
                }`}
            </span>
            <span className="shrink-0 text-[10px] text-[#94a3b8]">双击打开/预览 · 右键更多</span>
          </div>
        </section>

        {/* ================= 中间可拖动分隔条 ================= */}
        <div
          role="separator"
          aria-orientation="vertical"
          onMouseDown={() => {
            draggingSplit.current = true;
            document.body.style.cursor = "col-resize";
          }}
          className="group relative flex w-2.5 shrink-0 cursor-col-resize items-center justify-center"
          title="拖动调整左右分栏宽度"
        >
          <div className="h-12 w-1 rounded-full bg-[#cbd5e1] group-hover:bg-[#dfa658] transition" />
        </div>

        {/* ================= 右侧：正常拾光风格 AI 对话框 ================= */}
        <section
          aria-label="拾光设备对话"
          className="sftp-pane flex min-w-[360px] flex-1 min-h-0 flex-col rounded-xl overflow-hidden bg-white select-text"
        >
          {/* 对话区顶栏（对齐 ChatPanel） */}
          <div className="shrink-0 flex items-center justify-between gap-2 border-b border-[#edf0f4] bg-[#fcfcfd] px-3.5 py-2 select-none">
            <div className="flex items-center gap-2 min-w-0">
              <img src={appIcon} alt="拾光" className="h-5 w-5 shrink-0" />
              <span className="text-sm font-semibold text-[#1f2329] truncate">拾光 · 远程协作</span>

            </div>
            <div className="flex items-center gap-1.5 shrink-0">
              <label className="flex items-center gap-1 text-xs text-slate-600" title="每条消息可调用工具的次数，用完后询问是否继续">
                工具额度
                <select className={smallBtn} disabled={streaming} value={toolLimit} onChange={(e) => setToolLimit(Number(e.target.value))}>
                  {[1, 5, 15, 30, 50, 100, 150].map((n) => <option key={n} value={n}>{n} 次</option>)}
                </select>
              </label>
              {messages.length > 0 && (
                <button
                  type="button"
                  disabled={streaming}
                  onClick={async () => {
                    if (!await confirm("新对话会清空这台设备的本地聊天记录，是否继续？", { title: "新对话" })) return;
                    setMessages([]);
                    setReference(null);
                  }}
                  className={smallBtn}
                  title="清空当前设备对话"
                >
                  <Icon name="clear" className="w-3.5 h-3.5" />
                  新对话
                </button>
              )}
            </div>
          </div>

          {saveError && <div role="alert" className="px-4 py-2 text-xs text-red-600">{saveError}</div>}
          {/* 消息流区域 */}
          <div className="min-h-0 flex-1 overflow-y-auto scrollbar-thin px-4 py-4 space-y-4 bg-[#fafbfc]" role="log">
            {messages.length === 0 ? (
              <div className="flex h-full flex-col items-center justify-center px-4 text-center">
                <img src={appIcon} alt="拾光" className="h-12 w-12 mb-3 opacity-90" />
                <h2 className="text-base font-semibold text-[#1f2329]">
                  直接对话操控「{device.name}」
                </h2>
                <p className="mt-1.5 max-w-md text-xs leading-5 text-[#64748b]">
                  像平时和拾光聊天一样下达指令：可执行 PowerShell / CMD 命令、运行 Python 脚本，以及读取、修改和创建目标电脑上的文件。
                </p>
                <div className="mt-5 grid w-full max-w-lg grid-cols-2 gap-2">
                  {STARTERS.map((s) => (
                    <button
                      key={s.label}
                      type="button"
                      disabled={!online || streaming}
                      onClick={() => void sendMessage(s.prompt)}
                      className="rounded-xl border border-[#e2e6ec] bg-white px-3 py-2.5 text-left hover:border-[#dfa658] hover:bg-[#fffaf2] disabled:opacity-40 transition shadow-[0_1px_2px_rgba(15,23,42,0.03)]"
                    >
                      <div className="text-xs font-medium text-[#1f2329]">{s.label}</div>
                      <div className="mt-0.5 line-clamp-2 text-[11px] text-[#64748b]">{s.prompt}</div>
                    </button>
                  ))}
                </div>
              </div>
            ) : (
              messages.map((m, idx) => {
                if (m.role === "user") {
                  return (
                    <div key={m.id} className="flex flex-col items-end gap-1">
                      {m.reference && (
                        <span
                          className="max-w-[85%] truncate rounded-md bg-[#fff4e2] border border-[#f0d3a5] px-2 py-0.5 font-mono text-[11px] text-[#875318]"
                          title={m.reference}
                        >
                          📎 {shortName(m.reference)}
                        </span>
                      )}
                      <div className="max-w-[85%] rounded-2xl rounded-tr-sm bg-[#b57520] text-[#fff8ef] text-sm px-3.5 py-2 whitespace-pre-wrap break-words leading-6 shadow-sm">
                        {m.content}
                      </div>
                    </div>
                  );
                }

                const isLastAssistant = idx === messages.length - 1;
                return (
                  <div key={m.id} className="flex flex-col items-start gap-2">
                    {/* 工具调用过程（对齐 ChatPanel） */}
                    {m.tools && m.tools.length > 0 && (
                      <div className="w-full max-w-[92%] space-y-1 pl-1">
                        {m.tools.map((t) => (
                          <div
                            key={t.id}
                            className={`flex items-start gap-2 text-[11px] leading-4 ${
                              t.state === "error" ? "text-rose-600" : "text-[#64748b]"
                            }`}
                          >
                            {t.state === "running" ? (
                              <span className="mt-0.5 inline-block h-3 w-3 shrink-0 rounded-full border-2 border-[#d9933b] border-t-transparent animate-spin" />
                            ) : t.state === "done" ? (
                              <span className="shrink-0 font-bold text-emerald-600">✓</span>
                            ) : (
                              <span className="shrink-0 font-bold text-rose-500">!</span>
                            )}
                            <div className="min-w-0 flex-1">
                              <span className="font-medium text-[#334155]">{t.label}</span>
                              {t.detail && (
                                <span className="ml-1.5 font-mono text-[11px] text-[#64748b] break-all">
                                  {t.detail}
                                </span>
                              )}
                              {t.summary && (
                                <span
                                  className={`ml-1.5 ${
                                    t.state === "error" ? "text-rose-600" : "text-[#94a3b8]"
                                  }`}
                                >
                                  ({t.summary})
                                </span>
                              )}
                            </div>
                          </div>
                        ))}
                      </div>
                    )}

                    {/* 助手回复气泡（对齐 ChatPanel + Markdown + ReplyActions） */}
                    {(m.content || m.reasoning || m.streaming || m.error) && (
                      <div className="max-w-[92%] rounded-2xl rounded-tl-sm bg-white text-[#1f2329] text-sm px-3.5 py-2.5 break-words leading-6 border border-[#e2e5e9] shadow-[0_1px_2px_rgba(15,23,42,0.04)]">
                        {m.reasoning &&
                          (m.streaming && !m.content ? (
                            <div className="mb-2 text-xs leading-5">
                              <div className="flex items-center gap-1.5 text-[#64748b] mb-1">
                                <span className="inline-block w-2 h-2 rounded-full bg-[#e8a23a] animate-pulse" />
                                正在思考…
                              </div>
                              <div className="whitespace-pre-wrap break-words text-[#64748b] border-l-2 border-[#e8a23a]/50 pl-2 max-h-36 overflow-y-auto scrollbar-thin">
                                {m.reasoning}
                              </div>
                            </div>
                          ) : (
                            <details className="mb-2 text-xs">
                              <summary className="cursor-pointer text-[#64748b] hover:text-[#1f2329] select-none">
                                思考过程
                              </summary>
                              <div className="mt-1 whitespace-pre-wrap break-words leading-5 text-[#64748b] border-l-2 border-[#dce1e8] pl-2 max-h-36 overflow-y-auto scrollbar-thin">
                                {m.reasoning}
                              </div>
                            </details>
                          ))}

                        {m.content && <Markdown content={m.content} />}

                        {m.streaming && !m.content && !m.reasoning && (
                          <div className="flex items-center gap-2 text-xs text-[#64748b]">
                            <span className="inline-block h-3 w-3 rounded-full border-2 border-[#d9933b] border-t-transparent animate-spin" />
                            <span>{statusText || "正在处理…"}</span>
                          </div>
                        )}

                        {m.streaming && m.content && (
                          <span className="inline-block w-1.5 h-3.5 bg-[#d9933b] ml-0.5 align-middle animate-pulse" />
                        )}

                        {m.error && (
                          <div className="mt-2 rounded-lg border border-rose-200 bg-rose-50 px-2.5 py-1.5 text-xs text-rose-700">
                            {m.error}
                          </div>
                        )}

                        {m.content && !m.streaming && (
                          <ReplyActions
                            content={m.content}
                            disabled={streaming}
                            onRegenerate={isLastAssistant ? regenerateLast : undefined}
                          />
                        )}
                      </div>
                    )}
                  </div>
                );
              })
            )}
            <div ref={chatEndRef} />
          </div>

          {/* 底部拾光标准输入区（对齐 ChatPanel） */}
          <div className="shrink-0 border-t border-[#edf0f4] bg-white px-3.5 py-2.5 select-none">
            {streaming && statusText && (
              <div className="mb-2 flex items-center gap-1.5 text-[11px] text-[#875318]" role="status">
                <span className="inline-block h-2 w-2 rounded-full bg-[#e8a23a] animate-pulse" />
                <span className="truncate">{statusText}</span>
              </div>
            )}

            {reference && (
              <div className="mb-2 flex flex-wrap items-center gap-1.5">
                <span
                  className="inline-flex items-center gap-1.5 max-w-full px-2.5 py-1 rounded-lg bg-[#fff8ec] border border-[#f0d3a5] text-[11px] text-[#875318]"
                  title={reference}
                >
                  <span className="truncate font-mono">📎 {reference}</span>
                  <button
                    type="button"
                    onClick={() => setReference(null)}
                    className="shrink-0 text-[#a36313] hover:text-rose-600 leading-none"
                    title="取消引用"
                  >
                    ×
                  </button>
                </span>
              </div>
            )}

            <div className="rounded-xl border border-[#dfe3e8] bg-[#f8f9fb] focus-within:border-[#c98428] focus-within:bg-white transition shadow-sm">
              <textarea
                ref={inputRef}
                value={input}
                onChange={(e) => setInput(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter" && !e.shiftKey) {
                    e.preventDefault();
                    void sendMessage();
                  }
                }}
                rows={1}
                maxLength={8000}
                disabled={!online}
                placeholder={
                  online
                    ? `给「${device.name}」发指令，例如运行命令、跑 Python 或处理左侧文件…`
                    : "设备离线，暂无法发送指令"
                }
                className="chat-input w-full resize-none scrollbar-thin bg-transparent text-[#1f2329] text-sm px-3 pt-2.5 pb-1.5 outline-none border-0 placeholder:text-[#8c939d] min-h-[40px] max-h-32 block disabled:opacity-50"
              />
              <div className="flex items-center justify-between gap-2 px-2.5 pb-2 pt-1 border-t border-[#edf0f3]">
                <div className="flex items-center gap-2 text-[11px] text-[#8c939d] min-w-0 truncate">
                  {currentPath && !reference ? (
                    <span className="truncate font-mono" title={`当前左侧目录：${currentPath}`}>
                      目录上下文：{shortName(currentPath)}
                    </span>
                  ) : (
                    <span>Enter 发送 · Shift+Enter 换行</span>
                  )}
                </div>
                <div className="flex items-center gap-1.5 shrink-0">
                  {streaming ? (
                    <button
                      type="button"
                      onClick={() => void stopChat()}
                      className="inline-flex items-center gap-1 rounded-lg bg-rose-500 hover:bg-rose-600 text-white px-3 py-1.5 text-xs font-medium transition shadow-sm"
                    >
                      <Icon name="stop" className="w-3 h-3" />
                      停止
                    </button>
                  ) : (
                    <button
                      type="button"
                      disabled={!input.trim() || !online}
                      onClick={() => void sendMessage()}
                      className="inline-flex items-center gap-1 rounded-lg bg-[#bc5228] hover:bg-[#a4451f] text-white px-3 py-1.5 text-xs font-medium disabled:opacity-40 disabled:cursor-not-allowed transition shadow-sm"
                    >
                      <Icon name="send" className="w-3.5 h-3.5" />
                      发送
                    </button>
                  )}
                </div>
              </div>
            </div>
          </div>
        </section>
      </div>

      {/* ================= 文件右键菜单（对齐 ServerSftp） ================= */}
      {contextMenu && (
        <div
          className="wk-context-menu fixed z-50"
          style={{
            left: Math.min(contextMenu.x, window.innerWidth - 196),
            top: Math.min(contextMenu.y, window.innerHeight - 220),
          }}
        >
          {contextMenu.entry ? (
            <>
              <button
                type="button"
                disabled={!online}
                onClick={() => {
                  const entry = contextMenu.entry!;
                  setContextMenu(null);
                  if (entry.directory) {
                    void loadDirectory(joinDevicePath(currentPath, entry.name));
                  } else {
                    void openPreview(entry);
                  }
                }}
              >
                <span>{contextMenu.entry.directory ? "进入文件夹" : "预览 / 编辑"}</span>
              </button>
              <button
                type="button"
                disabled={!online}
                onClick={() => {
                  const full = joinDevicePath(currentPath, contextMenu.entry!.name);
                  setContextMenu(null);
                  attachReference(full);
                }}
              >
                <span>引用给拾光 AI</span>
              </button>
              {!contextMenu.entry.directory && (
                <button
                  type="button"
                  disabled={!online || fileBusy}
                  onClick={() => {
                    const entry = contextMenu.entry!;
                    setContextMenu(null);
                    void operateFile("download", entry);
                  }}
                >
                  <span>下载到本机</span>
                </button>
              )}
              <button
                type="button"
                onClick={() => {
                  const full = joinDevicePath(currentPath, contextMenu.entry!.name);
                  setContextMenu(null);
                  copyPath(full);
                }}
              >
                <span>复制完整路径</span>
              </button>
              {!contextMenu.entry.directory && (
                <button
                  type="button"
                  className="is-danger"
                  disabled={!online || fileBusy}
                  onClick={() => {
                    const entry = contextMenu.entry!;
                    setContextMenu(null);
                    void operateFile("delete", entry);
                  }}
                >
                  <span>移入回收站</span>
                </button>
              )}
            </>
          ) : (
            <>
              <button
                type="button"
                disabled={!online || fileBusy || !currentPath}
                onClick={() => {
                  setContextMenu(null);
                  void operateFile("upload");
                }}
              >
                <span>上传文件到此目录</span>
              </button>
              <button
                type="button"
                disabled={!online || dirLoading}
                onClick={() => {
                  setContextMenu(null);
                  void loadDirectory(currentPath, false);
                }}
              >
                <span>刷新目录</span>
              </button>
            </>
          )}
        </div>
      )}

      {/* ================= 远程文本预览 & 快速编辑弹窗 ================= */}
      {preview && (
        <div
          className="fixed inset-0 z-50 flex items-center justify-center bg-slate-900/40 backdrop-blur-[1px] p-6"
          onClick={() => !preview.saving && setPreview(null)}
        >
          <div
            className="flex h-[80vh] w-full max-w-4xl flex-col overflow-hidden rounded-xl border border-[#d6dde6] bg-white shadow-2xl"
            onClick={(e) => e.stopPropagation()}
          >
            <div className="flex items-center justify-between gap-3 border-b border-[#e5e9f0] bg-[#f8f9fb] px-4 py-2.5">
              <div className="min-w-0">
                <div className="truncate font-mono text-xs font-semibold text-[#1f2329]" title={preview.path}>
                  {preview.path}
                </div>
                {preview.truncated && (
                  <div className="text-[11px] text-amber-700">文件较大，仅加载前 48,000 字符（截断状态下建议通过 AI 命令修改）</div>
                )}
              </div>
              <div className="flex items-center gap-1.5 shrink-0">
                <button
                  type="button"
                  className={smallBtn}
                  onClick={() => {
                    attachReference(preview.path);
                    setPreview(null);
                  }}
                >
                  <Icon name="ai" className="w-3.5 h-3.5 text-[#bc5228]" />
                  引用给 AI
                </button>
                {!preview.truncated && !preview.editing && (
                  <button
                    type="button"
                    className={smallBtn}
                    onClick={() => setPreview((p) => (p ? { ...p, editing: true } : null))}
                  >
                    <Icon name="edit" className="w-3.5 h-3.5" />
                    编辑
                  </button>
                )}
                {preview.editing && (
                  <>
                    <button
                      type="button"
                      className={primaryBtn}
                      disabled={preview.saving || preview.content === preview.original}
                      onClick={() => void savePreview()}
                    >
                      {preview.saving ? "保存中…" : "保存"}
                    </button>
                    <button
                      type="button"
                      className={smallBtn}
                      disabled={preview.saving}
                      onClick={() => setPreview((p) => (p ? { ...p, content: p.original, editing: false } : null))}
                    >
                      取消编辑
                    </button>
                  </>
                )}
                <button
                  type="button"
                  className={iconBtn}
                  disabled={preview.saving}
                  onClick={() => setPreview(null)}
                  title="关闭"
                >
                  <Icon name="close" className="w-3.5 h-3.5" />
                </button>
              </div>
            </div>
            {preview.editing ? (
              <textarea
                value={preview.content}
                onChange={(e) => setPreview((p) => (p ? { ...p, content: e.target.value } : null))}
                className="min-h-0 flex-1 resize-none bg-white p-4 font-mono text-xs leading-6 text-[#1f2329] outline-none select-text"
              />
            ) : (
              <pre className="min-h-0 flex-1 overflow-auto whitespace-pre-wrap break-words bg-white p-4 font-mono text-xs leading-6 text-[#1f2329] select-text">
                {preview.content || "（空文件）"}
              </pre>
            )}
          </div>
        </div>
      )}
    </div>
  );
}
