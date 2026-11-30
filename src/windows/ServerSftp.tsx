// XFTP 风格独立文件管理窗口：左侧本机文件 + 中间快捷传输栏 + 右侧远程服务器 + 底部传输队列。
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { confirm } from "@tauri-apps/plugin-dialog";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { ipc, type ServerConnection } from "../lib/ipc";
import { fileSize, remoteJoin, type RemoteEntry, type RemoteListing } from "../lib/useTerminalFiles";
import Icon from "../components/Icon";
import FileTypeIcon from "../components/FileTypeIcon";

interface LocalEntry {
  name: string;
  path: string;
  is_dir: boolean;
  is_file: boolean;
  size: number | null;
  mtime: number | null;
}

interface LocalListing {
  path: string;
  parent: string | null;
  entries: LocalEntry[];
  truncated: boolean;
}

interface LocalRoots {
  quick: Array<{ label: string; path: string }>;
  drives: string[];
  default_path: string;
}

interface SftpTransfer {
  id: string;
  direction: "upload" | "download";
  name: string;
  local_path: string;
  remote_path: string;
  status: string;
  bytes: number;
  error: string | null;
}

type PaneSide = "local" | "remote";
type SortField = "name" | "size" | "mtime";
type SortDir = "asc" | "desc";

function localJoin(dir: string, name: string): string {
  const sep = dir.includes("\\") ? "\\" : "/";
  const clean = dir.endsWith("\\") || dir.endsWith("/") ? dir.slice(0, -1) : dir;
  return `${clean}${sep}${name}`;
}

function formatTime(mtime: number | null): string {
  if (mtime === null) return "—";
  const d = new Date(mtime * 1000);
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

function formatRwx(perm: number | null): string {
  if (perm === null) return "—";
  const mode = perm & 0o777;
  const bits = (shift: number) =>
    `${(mode >> (shift + 2)) & 1 ? "r" : "-"}${(mode >> (shift + 1)) & 1 ? "w" : "-"}${(mode >> shift) & 1 ? "x" : "-"}`;
  return `${bits(6)}${bits(3)}${bits(0)}`;
}

function splitLocalBreadcrumbs(path: string): Array<{ label: string; path: string }> {
  if (!path) return [];
  const winDrive = path.match(/^([A-Za-z]:)(?:\\(.*))?$/);
  if (winDrive) {
    const drive = `${winDrive[1]}\\`;
    const rest = (winDrive[2] ?? "").split(/[\\/]+/).filter(Boolean);
    const out = [{ label: drive, path: drive }];
    let acc = winDrive[1];
    for (const part of rest) {
      acc = `${acc}\\${part}`;
      out.push({ label: part, path: acc });
    }
    return out;
  }
  const parts = path.split("/").filter(Boolean);
  const out = [{ label: "/", path: "/" }];
  let acc = "";
  for (const part of parts) {
    acc += `/${part}`;
    out.push({ label: part, path: acc });
  }
  return out;
}

function splitRemoteBreadcrumbs(path: string): Array<{ label: string; path: string }> {
  if (!path || path === ".") return [{ label: "~", path: "." }];
  const parts = path.split("/").filter(Boolean);
  const out = [{ label: "/", path: "/" }];
  let acc = "";
  for (const part of parts) {
    acc += `/${part}`;
    out.push({ label: part, path: acc });
  }
  return out;
}

const smallBtn =
  "inline-flex items-center justify-center gap-1 rounded-md border border-[#d6dde6] bg-white px-2 py-1 text-xs text-[#334155] hover:bg-[#fff7eb] hover:border-[#dfa658] hover:text-[#7c3f12] disabled:opacity-40 disabled:cursor-not-allowed transition";
const iconBtn =
  "inline-flex h-7 w-7 items-center justify-center rounded-md border border-[#d6dde6] bg-white text-[#475569] hover:bg-[#fff7eb] hover:border-[#dfa658] hover:text-[#7c3f12] disabled:opacity-35 disabled:cursor-not-allowed transition";
const primaryBtn =
  "inline-flex items-center justify-center gap-1 rounded-md px-2.5 py-1 text-xs font-medium text-white bg-[#bc5228] hover:bg-[#a4451f] disabled:opacity-40 disabled:cursor-not-allowed transition shadow-sm";
const downloadBtn =
  "inline-flex items-center justify-center gap-1 rounded-md px-2.5 py-1 text-xs font-medium text-white bg-emerald-600 hover:bg-emerald-700 disabled:opacity-40 disabled:cursor-not-allowed transition shadow-sm";

export default function ServerSftp() {
  const serverId = new URLSearchParams(window.location.hash.split("?")[1]).get("server") || "";
  const [server, setServer] = useState<ServerConnection | null>(null);
  const [maximized, setMaximized] = useState(true);
  const [activePane, setActivePane] = useState<PaneSide>("remote");

  // 左侧：本机状态
  const [roots, setRoots] = useState<LocalRoots>({ quick: [], drives: [], default_path: "" });
  const [localListing, setLocalListing] = useState<LocalListing>({ path: "", parent: null, entries: [], truncated: false });
  const [localAddress, setLocalAddress] = useState("");
  const [localEditingPath, setLocalEditingPath] = useState(false);
  const [localFilter, setLocalFilter] = useState("");
  const [localShowHidden, setLocalShowHidden] = useState(false);
  const [localLoading, setLocalLoading] = useState(false);
  const [localError, setLocalError] = useState("");
  const [localSelected, setLocalSelected] = useState<string[]>([]);
  const localAnchorRef = useRef<string | null>(null);
  const [localSort, setLocalSort] = useState<{ field: SortField; dir: SortDir }>({ field: "name", dir: "asc" });
  const [localHistory, setLocalHistory] = useState<{ stack: string[]; index: number }>({ stack: [], index: -1 });
  const localPathInputRef = useRef<HTMLInputElement>(null);

  // 右侧：远程服务器状态
  const [remoteListing, setRemoteListing] = useState<RemoteListing>({ path: ".", entries: [], truncated: false });
  const [remoteAddress, setRemoteAddress] = useState(".");
  const [remoteEditingPath, setRemoteEditingPath] = useState(false);
  const [remoteFilter, setRemoteFilter] = useState("");
  const [remoteShowHidden, setRemoteShowHidden] = useState(true);
  const [remoteLoading, setRemoteLoading] = useState(false);
  const [remoteError, setRemoteError] = useState("");
  const [remoteSelected, setRemoteSelected] = useState<string[]>([]);
  const remoteAnchorRef = useRef<string | null>(null);
  const [remoteConnected, setRemoteConnected] = useState(false);
  const [remoteSort, setRemoteSort] = useState<{ field: SortField; dir: SortDir }>({ field: "name", dir: "asc" });
  const [remoteHistory, setRemoteHistory] = useState<{ stack: string[]; index: number }>({ stack: [], index: -1 });
  const remotePathInputRef = useRef<HTMLInputElement>(null);

  // 远程书签（按服务器持久化）
  const [bookmarks, setBookmarks] = useState<string[]>(() => {
    try {
      const raw = localStorage.getItem(`sftp-bookmarks:${serverId}`);
      if (raw) {
        const arr = JSON.parse(raw);
        if (Array.isArray(arr)) return arr.filter((x) => typeof x === "string");
      }
    } catch {
      /* ignore */
    }
    return [];
  });

  // 拖拽传输状态
  const [dragSource, setDragSource] = useState<PaneSide | null>(null);
  const [dropTarget, setDropTarget] = useState<PaneSide | null>(null);

  // 中间分割比例（百分比）
  const [splitPct, setSplitPct] = useState(49);
  const dragging = useRef(false);
  const splitContainerRef = useRef<HTMLDivElement>(null);

  // 底部传输队列（初始折叠节省高度，发起传输后自动展开）
  const [transfers, setTransfers] = useState<SftpTransfer[]>([]);
  const [queueOpen, setQueueOpen] = useState(false);

  // 文本预览 & 在线编辑弹窗
  const [preview, setPreview] = useState<{
    path: string;
    content: string;
    original: string;
    truncated: boolean;
    editing: boolean;
    saving: boolean;
  } | null>(null);
  const [previewBusy, setPreviewBusy] = useState(false);

  // 权限修改弹窗 (chmod)
  const [chmodModal, setChmodModal] = useState<{ entry: RemoteEntry; mode: number; busy: boolean } | null>(null);

  // 输入弹框（新建目录/重命名）
  const [promptModal, setPromptModal] = useState<{
    title: string;
    label: string;
    initial: string;
    onConfirm: (value: string) => Promise<void>;
  } | null>(null);
  const [promptValue, setPromptValue] = useState("");
  const [promptBusy, setPromptBusy] = useState(false);

  // 右键菜单
  const [contextMenu, setContextMenu] = useState<{
    side: PaneSide;
    x: number;
    y: number;
    localEntry?: LocalEntry;
    remoteEntry?: RemoteEntry;
  } | null>(null);

  const [banner, setBanner] = useState<{ text: string; error?: boolean } | null>(null);

  const alive = useRef(true);
  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
    };
  }, []);

  useEffect(() => {
    try {
      localStorage.setItem(`sftp-bookmarks:${serverId}`, JSON.stringify(bookmarks));
    } catch {
      /* ignore */
    }
  }, [bookmarks, serverId]);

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

  const sftp = useCallback(
    <T,>(action: string, payload?: Record<string, unknown>) => ipc.serverSftp<T>(action, serverId, payload),
    [serverId]
  );

  // 窗口最大化监听
  useEffect(() => {
    let dead = false;
    const win = getCurrentWindow();
    const sync = () => {
      win
        .isMaximized()
        .then((v) => !dead && setMaximized(v))
        .catch(() => {});
    };
    sync();
    const listener = win.onResized(sync);
    return () => {
      dead = true;
      void listener.then((u) => u()).catch(() => {});
    };
  }, []);

  const loadLocal = useCallback(
    async (targetPath?: string, recordHistory = true) => {
      const path = targetPath ?? localListing.path;
      setLocalLoading(true);
      setLocalError("");
      try {
        const res = await sftp<LocalListing>("local_list", path ? { path } : {});
        if (!alive.current) return;
        setLocalListing(res);
        setLocalAddress(res.path);
        setLocalEditingPath(false);
        setLocalSelected([]);
        localAnchorRef.current = null;
        if (recordHistory && res.path) {
          setLocalHistory((prev) => {
            if (prev.stack[prev.index] === res.path) return prev;
            const next = prev.stack.slice(0, prev.index + 1);
            next.push(res.path);
            const trimmed = next.slice(-50);
            return { stack: trimmed, index: trimmed.length - 1 };
          });
        }
        try {
          localStorage.setItem(`sftp-local-path:${serverId}`, res.path);
        } catch {
          /* ignore */
        }
      } catch (e) {
        if (alive.current) setLocalError(String(e));
      } finally {
        if (alive.current) setLocalLoading(false);
      }
    },
    [sftp, localListing.path, serverId]
  );

  const loadRemote = useCallback(
    async (targetPath?: string, recordHistory = true) => {
      const path = targetPath ?? (remoteListing.path || ".");
      setRemoteLoading(true);
      setRemoteError("");
      try {
        const res = await sftp<RemoteListing>("remote_list", { path });
        if (!alive.current) return;
        setRemoteListing(res);
        setRemoteAddress(res.path);
        setRemoteEditingPath(false);
        setRemoteSelected([]);
        remoteAnchorRef.current = null;
        setRemoteConnected(true);
        if (recordHistory && res.path) {
          setRemoteHistory((prev) => {
            if (prev.stack[prev.index] === res.path) return prev;
            const next = prev.stack.slice(0, prev.index + 1);
            next.push(res.path);
            const trimmed = next.slice(-50);
            return { stack: trimmed, index: trimmed.length - 1 };
          });
        }
      } catch (e) {
        if (alive.current) {
          setRemoteError(String(e));
          setRemoteConnected(false);
        }
      } finally {
        if (alive.current) setRemoteLoading(false);
      }
    },
    [sftp, remoteListing.path]
  );

  // 初始化
  useEffect(() => {
    let cancelled = false;
    (async () => {
      try {
        const [info, rootInfo] = await Promise.all([
          sftp<ServerConnection>("server_info"),
          sftp<LocalRoots>("local_roots"),
        ]);
        if (cancelled) return;
        setServer(info);
        setRoots(rootInfo);
        let initialLocal = rootInfo.default_path;
        try {
          const saved = localStorage.getItem(`sftp-local-path:${serverId}`);
          if (saved) initialLocal = saved;
        } catch {
          /* ignore */
        }
        await Promise.all([loadLocal(initialLocal, true), loadRemote(".", true)]);
      } catch (e) {
        if (!cancelled) setRemoteError(String(e));
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [serverId]);

  const pollTransfer = useCallback(
    async (item: SftpTransfer) => {
      setTransfers((prev) => [item, ...prev.slice(0, 49)]);
      setQueueOpen(true);
      while (alive.current) {
        await new Promise((r) => setTimeout(r, 450));
        if (!alive.current) return;
        try {
          const res = await sftp<{ task: { status: string; bytes: number; error: string | null } }>("transfer", {
            task_id: item.id,
          });
          const updated: SftpTransfer = { ...item, ...res.task };
          setTransfers((prev) => prev.map((t) => (t.id === item.id ? updated : t)));
          if (updated.status !== "running") {
            if (updated.status === "done") {
              if (item.direction === "upload") void loadRemote(undefined, false);
              else void loadLocal(undefined, false);
            }
            return;
          }
        } catch (e) {
          setTransfers((prev) =>
            prev.map((t) =>
              t.id === item.id ? { ...t, status: "unknown", error: `状态查询失败：${String(e)}` } : t
            )
          );
          return;
        }
      }
    },
    [sftp, loadLocal, loadRemote]
  );

  // 上传（左 → 右）
  const uploadEntries = useCallback(
    async (entries: LocalEntry[]) => {
      if (!entries.length || !remoteListing.path.startsWith("/")) return;
      let started = 0;
      for (const entry of entries) {
        const remoteTarget = remoteJoin(remoteListing.path, entry.name);
        try {
          const spec = await sftp<{
            local_path: string;
            remote_path: string;
            exists?: boolean;
            sensitive?: boolean;
          }>("prepare_upload", {
            local_path: entry.path,
            remote_path: remoteTarget,
            overwrite: false,
          });
          let overwrite = false;
          if (spec.exists || spec.sensitive) {
            const ok = await confirm(
              `本机：${entry.path}\n→ 远程：${spec.remote_path}\n${
                spec.exists ? "远程已存在同名文件/目录，将覆盖。\n" : ""
              }${spec.sensitive ? "目标位于系统敏感目录，请确认影响。\n" : ""}是否继续上传？`,
              {
                title: spec.exists ? "确认覆盖上传" : "确认上传位置",
                kind: "warning",
                okLabel: spec.exists ? "覆盖上传" : "继续上传",
                cancelLabel: "跳过",
              }
            );
            if (!ok) continue;
            overwrite = !!spec.exists;
          }
          const res = await sftp<{ task_id: string }>("upload", {
            local_path: entry.path,
            remote_path: spec.remote_path,
            overwrite,
          });
          started++;
          void pollTransfer({
            id: res.task_id,
            direction: "upload",
            name: entry.name,
            local_path: entry.path,
            remote_path: spec.remote_path,
            status: "running",
            bytes: 0,
            error: null,
          });
        } catch (e) {
          setBanner({ text: `上传 ${entry.name} 失败：${String(e)}`, error: true });
        }
      }
      if (started > 0) setBanner({ text: `已加入 ${started} 个上传任务` });
    },
    [remoteListing.path, sftp, pollTransfer]
  );

  // 下载（右 → 左）
  const downloadEntries = useCallback(
    async (entries: RemoteEntry[]) => {
      if (!entries.length || !localListing.path) return;
      let started = 0;
      for (const entry of entries) {
        const remotePath = remoteJoin(remoteListing.path, entry.name);
        const localTarget = localJoin(localListing.path, entry.name);
        try {
          const st = await sftp<{ exists: boolean; is_dir: boolean }>("local_exists", { path: localTarget });
          let overwrite = false;
          if (st.exists) {
            const ok = await confirm(
              `远程：${remotePath}\n→ 本机：${localTarget}\n本机已存在同名文件/目录，是否覆盖下载？`,
              { title: "确认覆盖下载", kind: "warning", okLabel: "覆盖下载", cancelLabel: "跳过" }
            );
            if (!ok) continue;
            overwrite = true;
          }
          const res = await sftp<{ task_id: string }>("download", {
            remote_path: remotePath,
            local_path: localTarget,
            overwrite,
          });
          started++;
          void pollTransfer({
            id: res.task_id,
            direction: "download",
            name: entry.name,
            local_path: localTarget,
            remote_path: remotePath,
            status: "running",
            bytes: 0,
            error: null,
          });
        } catch (e) {
          setBanner({ text: `下载 ${entry.name} 失败：${String(e)}`, error: true });
        }
      }
      if (started > 0) setBanner({ text: `已加入 ${started} 个下载任务` });
    },
    [localListing.path, remoteListing.path, sftp, pollTransfer]
  );

  const retryTransfer = async (t: SftpTransfer) => {
    try {
      const res = await sftp<{ task_id: string }>(t.direction, {
        local_path: t.local_path,
        remote_path: t.remote_path,
        overwrite: true,
      });
      void pollTransfer({ ...t, id: res.task_id, status: "running", bytes: 0, error: null });
    } catch (e) {
      setBanner({ text: `重试失败：${String(e)}`, error: true });
    }
  };

  const openPrompt = (title: string, label: string, initial: string, onConfirm: (v: string) => Promise<void>) => {
    setPromptValue(initial);
    setPromptModal({ title, label, initial, onConfirm });
  };

  // 本机操作
  const handleLocalMkdir = () => {
    if (!localListing.path) return;
    openPrompt("新建本机文件夹", "文件夹名称", "", async (name) => {
      await sftp("local_mkdir", { parent: localListing.path, name });
      await loadLocal(undefined, false);
      setBanner({ text: `已创建本机文件夹「${name}」` });
    });
  };

  const handleLocalRename = (entry: LocalEntry) => {
    openPrompt("重命名本机项目", "新名称", entry.name, async (newName) => {
      if (newName === entry.name) return;
      await sftp("local_rename", { path: entry.path, new_name: newName });
      await loadLocal(undefined, false);
      setBanner({ text: `已重命名为「${newName}」` });
    });
  };

  const handleLocalDelete = async (entries: LocalEntry[]) => {
    if (!entries.length) return;
    const names = entries
      .slice(0, 5)
      .map((e) => e.name)
      .join("、");
    const ok = await confirm(
      `将选中的 ${entries.length} 个本机项目移到回收站？\n${names}${entries.length > 5 ? " 等" : ""}`,
      { title: "移到回收站", kind: "warning", okLabel: "移到回收站", cancelLabel: "取消" }
    );
    if (!ok) return;
    for (const entry of entries) {
      await sftp("local_delete", { path: entry.path });
    }
    await loadLocal(undefined, false);
    setBanner({ text: `已将 ${entries.length} 项移到回收站` });
  };

  // 远程操作
  const handleRemoteMkdir = () => {
    if (!remoteListing.path.startsWith("/")) return;
    openPrompt("新建远程文件夹", "文件夹名称", "", async (name) => {
      const target = remoteJoin(remoteListing.path, name.trim());
      await sftp("remote_mkdir", { path: target });
      await loadRemote(undefined, false);
      setBanner({ text: `已创建远程目录「${name}」` });
    });
  };

  const handleRemoteRename = (entry: RemoteEntry) => {
    openPrompt("重命名远程项目", "新名称", entry.name, async (newName) => {
      if (newName === entry.name) return;
      const oldPath = remoteJoin(remoteListing.path, entry.name);
      const newPath = remoteJoin(remoteListing.path, newName.trim());
      await sftp("remote_rename", { old_path: oldPath, new_path: newPath });
      await loadRemote(undefined, false);
      setBanner({ text: `已重命名为「${newName}」` });
    });
  };

  const handleRemoteDelete = async (entries: RemoteEntry[]) => {
    if (!entries.length) return;
    const names = entries
      .slice(0, 5)
      .map((e) => e.name)
      .join("、");
    const ok = await confirm(
      `永久删除服务器上的 ${entries.length} 个项目（含子目录）？此操作不可撤销。\n${names}${entries.length > 5 ? " 等" : ""}`,
      { title: "确认删除远程文件", kind: "warning", okLabel: "确认删除", cancelLabel: "取消" }
    );
    if (!ok) return;
    for (const entry of entries) {
      await sftp("remote_delete", { path: remoteJoin(remoteListing.path, entry.name) });
    }
    await loadRemote(undefined, false);
    setBanner({ text: `已删除 ${entries.length} 个远程项目` });
  };

  const handleRemotePreview = async (entry: RemoteEntry, startEditing = false) => {
    const path = remoteJoin(remoteListing.path, entry.name);
    setPreviewBusy(true);
    try {
      const res = await sftp<{ content: string; truncated: boolean }>("preview", { path });
      setPreview({
        path,
        content: res.content,
        original: res.content,
        truncated: res.truncated,
        editing: startEditing && !res.truncated,
        saving: false,
      });
    } catch (e) {
      setBanner({ text: String(e), error: true });
    } finally {
      setPreviewBusy(false);
    }
  };

  const handleSaveRemoteText = async () => {
    if (!preview || preview.saving || preview.truncated) return;
    setPreview((p) => (p ? { ...p, saving: true } : p));
    try {
      await sftp("write_text", { path: preview.path, content: preview.content });
      setPreview((p) => (p ? { ...p, original: p.content, saving: false } : p));
      setBanner({ text: `已保存远程文件：${preview.path}` });
      void loadRemote(undefined, false);
    } catch (e) {
      setBanner({ text: `保存失败：${String(e)}`, error: true });
      setPreview((p) => (p ? { ...p, saving: false } : p));
    }
  };

  const handleApplyChmod = async () => {
    if (!chmodModal || chmodModal.busy) return;
    setChmodModal((m) => (m ? { ...m, busy: true } : m));
    try {
      const path = remoteJoin(remoteListing.path, chmodModal.entry.name);
      await sftp("remote_chmod", { path, mode: chmodModal.mode });
      setChmodModal(null);
      await loadRemote(undefined, false);
      setBanner({ text: `已将 ${chmodModal.entry.name} 权限更新为 ${chmodModal.mode.toString(8).padStart(3, "0")}` });
    } catch (e) {
      setBanner({ text: `修改权限失败：${String(e)}`, error: true });
      setChmodModal((m) => (m ? { ...m, busy: false } : m));
    }
  };

  // 排序与过滤
  const visibleLocal = useMemo(() => {
    const q = localFilter.toLowerCase();
    const list = localListing.entries.filter((e) => {
      if (!localShowHidden && e.name.startsWith(".")) return false;
      return !q || e.name.toLowerCase().includes(q);
    });
    const dir = localSort.dir === "asc" ? 1 : -1;
    return [...list].sort((a, b) => {
      if (a.is_dir !== b.is_dir) return a.is_dir ? -1 : 1;
      if (localSort.field === "size") return ((a.size ?? -1) - (b.size ?? -1)) * dir || a.name.localeCompare(b.name);
      if (localSort.field === "mtime") return ((a.mtime ?? 0) - (b.mtime ?? 0)) * dir || a.name.localeCompare(b.name);
      return a.name.localeCompare(b.name, "zh-CN") * dir;
    });
  }, [localListing.entries, localFilter, localShowHidden, localSort]);

  const visibleRemote = useMemo(() => {
    const q = remoteFilter.toLowerCase();
    const list = remoteListing.entries.filter((e) => {
      if (!remoteShowHidden && e.name.startsWith(".")) return false;
      return !q || e.name.toLowerCase().includes(q);
    });
    const dir = remoteSort.dir === "asc" ? 1 : -1;
    return [...list].sort((a, b) => {
      if (a.stat.is_dir !== b.stat.is_dir) return a.stat.is_dir ? -1 : 1;
      if (remoteSort.field === "size")
        return ((a.stat.size ?? -1) - (b.stat.size ?? -1)) * dir || a.name.localeCompare(b.name);
      if (remoteSort.field === "mtime")
        return ((a.stat.mtime ?? 0) - (b.stat.mtime ?? 0)) * dir || a.name.localeCompare(b.name);
      return a.name.localeCompare(b.name, "zh-CN") * dir;
    });
  }, [remoteListing.entries, remoteFilter, remoteShowHidden, remoteSort]);

  const selectedLocalEntries = useMemo(
    () => localListing.entries.filter((e) => localSelected.includes(e.name)),
    [localListing.entries, localSelected]
  );
  const selectedRemoteEntries = useMemo(
    () => remoteListing.entries.filter((e) => remoteSelected.includes(e.name)),
    [remoteListing.entries, remoteSelected]
  );

  // 支持单选 / Ctrl 复选 / Shift 连续区间多选
  const selectRow = (
    side: PaneSide,
    name: string,
    e: { ctrlKey: boolean; metaKey: boolean; shiftKey: boolean }
  ) => {
    setActivePane(side);
    const items = side === "local" ? visibleLocal.map((x) => x.name) : visibleRemote.map((x) => x.name);
    const anchorRef = side === "local" ? localAnchorRef : remoteAnchorRef;
    const setter = side === "local" ? setLocalSelected : setRemoteSelected;

    if (e.shiftKey && anchorRef.current && items.includes(anchorRef.current)) {
      const a = items.indexOf(anchorRef.current);
      const b = items.indexOf(name);
      const [start, end] = a <= b ? [a, b] : [b, a];
      const range = items.slice(start, end + 1);
      setter((cur) => (e.ctrlKey || e.metaKey ? [...new Set([...cur, ...range])] : range));
      return;
    }

    anchorRef.current = name;
    if (e.ctrlKey || e.metaKey) {
      setter((cur) => (cur.includes(name) ? cur.filter((x) => x !== name) : [...cur, name]));
    } else {
      setter([name]);
    }
  };

  // XFTP 全局快捷键：F5 刷新、Backspace 上级、F2 重命名、Delete 删除、Ctrl+A 全选、Ctrl+L 地址栏
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (preview) {
        if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "s" && preview.editing) {
          e.preventDefault();
          void handleSaveRemoteText();
        } else if (e.key === "Escape") {
          setPreview(null);
        }
        return;
      }
      if (promptModal || chmodModal) {
        if (e.key === "Escape") {
          setPromptModal(null);
          setChmodModal(null);
        }
        return;
      }
      const tag = (e.target as HTMLElement)?.tagName;
      if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") {
        if (e.key === "Escape") {
          setLocalEditingPath(false);
          setRemoteEditingPath(false);
          (e.target as HTMLElement).blur();
        }
        return;
      }

      if (e.key === "F5") {
        e.preventDefault();
        if (activePane === "local") void loadLocal(undefined, false);
        else void loadRemote(undefined, false);
      } else if (e.key === "Backspace") {
        e.preventDefault();
        if (activePane === "local" && localListing.parent) void loadLocal(localListing.parent);
        else if (activePane === "remote" && remoteListing.path !== "/")
          void loadRemote(remoteJoin(remoteListing.path, ".."));
      } else if (e.key === "F2") {
        e.preventDefault();
        if (activePane === "local" && selectedLocalEntries.length === 1) handleLocalRename(selectedLocalEntries[0]);
        else if (activePane === "remote" && selectedRemoteEntries.length === 1)
          handleRemoteRename(selectedRemoteEntries[0]);
      } else if (e.key === "Delete") {
        e.preventDefault();
        if (activePane === "local" && selectedLocalEntries.length) void handleLocalDelete(selectedLocalEntries);
        else if (activePane === "remote" && selectedRemoteEntries.length)
          void handleRemoteDelete(selectedRemoteEntries);
      } else if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "a") {
        e.preventDefault();
        if (activePane === "local") setLocalSelected(visibleLocal.map((x) => x.name));
        else setRemoteSelected(visibleRemote.map((x) => x.name));
      } else if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "l") {
        e.preventDefault();
        if (activePane === "local") {
          setLocalEditingPath(true);
          setTimeout(() => localPathInputRef.current?.select(), 20);
        } else {
          setRemoteEditingPath(true);
          setTimeout(() => remotePathInputRef.current?.select(), 20);
        }
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [
    activePane,
    preview,
    promptModal,
    chmodModal,
    localListing.parent,
    remoteListing.path,
    selectedLocalEntries,
    selectedRemoteEntries,
    visibleLocal,
    visibleRemote,
    loadLocal,
    loadRemote,
  ]);

  const navigateHistory = (side: PaneSide, delta: -1 | 1) => {
    const state = side === "local" ? localHistory : remoteHistory;
    const targetIdx = state.index + delta;
    if (targetIdx < 0 || targetIdx >= state.stack.length) return;
    const targetPath = state.stack[targetIdx];
    if (side === "local") {
      setLocalHistory({ ...state, index: targetIdx });
      void loadLocal(targetPath, false);
    } else {
      setRemoteHistory({ ...state, index: targetIdx });
      void loadRemote(targetPath, false);
    }
  };

  const toggleSort = (side: PaneSide, field: SortField) => {
    const setter = side === "local" ? setLocalSort : setRemoteSort;
    setter((cur) =>
      cur.field === field ? { field, dir: cur.dir === "asc" ? "desc" : "asc" } : { field, dir: field === "name" ? "asc" : "desc" }
    );
  };

  const sortIndicator = (sort: { field: SortField; dir: SortDir }, field: SortField) =>
    sort.field === field ? (sort.dir === "asc" ? " ↑" : " ↓") : "";

  const isBookmarked = remoteListing.path.startsWith("/") && bookmarks.includes(remoteListing.path);
  const toggleBookmark = () => {
    const p = remoteListing.path;
    if (!p.startsWith("/")) return;
    if (bookmarks.includes(p)) {
      setBookmarks((prev) => prev.filter((x) => x !== p));
      setBanner({ text: `已取消收藏目录：${p}` });
    } else {
      setBookmarks((prev) => [...prev, p].slice(-12));
      setBanner({ text: `已收藏常用目录：${p}` });
    }
  };

  const openContextMenu = (
    e: React.MouseEvent,
    side: PaneSide,
    entry?: LocalEntry | RemoteEntry
  ) => {
    e.preventDefault();
    e.stopPropagation();
    setActivePane(side);
    if (side === "local" && entry) {
      const le = entry as LocalEntry;
      if (!localSelected.includes(le.name)) setLocalSelected([le.name]);
    } else if (side === "remote" && entry) {
      const re = entry as RemoteEntry;
      if (!remoteSelected.includes(re.name)) setRemoteSelected([re.name]);
    }
    const menuW = 200;
    const menuH = 310;
    setContextMenu({
      side,
      x: Math.max(8, Math.min(e.clientX, window.innerWidth - menuW - 8)),
      y: Math.max(8, Math.min(e.clientY, window.innerHeight - menuH - 8)),
      ...(side === "local" ? { localEntry: entry as LocalEntry | undefined } : { remoteEntry: entry as RemoteEntry | undefined }),
    });
  };

  const localCrumbs = useMemo(() => splitLocalBreadcrumbs(localListing.path), [localListing.path]);
  const remoteCrumbs = useMemo(() => splitRemoteBreadcrumbs(remoteListing.path), [remoteListing.path]);
  const runningCount = transfers.filter((t) => t.status === "running").length;
  const failedCount = transfers.filter((t) => t.status === "failed" || t.status === "unknown").length;

  return (
    <div className="h-screen flex flex-col bg-[#f2f4f7] text-[#1f2329] select-none">
      {/* 顶部 XFTP 工作台头栏 */}
      <header className="shrink-0 flex flex-wrap items-center justify-between gap-3 border-b border-[#dde2ea] bg-white px-4 py-2 shadow-[0_1px_2px_rgba(15,23,42,0.03)]">
        <div className="flex items-center gap-2.5 min-w-0">
          <span
            className={`inline-block h-2.5 w-2.5 rounded-full shrink-0 ${
              remoteConnected
                ? "bg-emerald-500 shadow-[0_0_0_3px_rgba(16,185,129,0.18)]"
                : remoteLoading
                  ? "bg-amber-400 animate-pulse"
                  : "bg-rose-500"
            }`}
          />
          <span className="text-sm font-semibold text-[#1f2329] truncate">
            {server?.name || "XFTP 文件管理"}
          </span>
          {server && (
            <code className="hidden sm:inline rounded-md bg-[#f5f6f8] border border-[#e2e6ec] px-2 py-0.5 font-mono text-xs text-[#475569] truncate select-text">
              {server.username}@{server.host}:{server.port}
            </code>
          )}
          <span className="rounded-md bg-[#fff3df] px-1.5 py-0.5 text-[11px] font-semibold text-[#92400e]">
            XFTP 双栏
          </span>
        </div>

        <div className="flex items-center gap-2">
          {banner && (
            <span
              className={`rounded-md px-2.5 py-1 text-xs font-medium ${
                banner.error ? "bg-rose-50 text-rose-600" : "bg-[#fff8ec] text-[#92400e]"
              }`}
            >
              {banner.text}
            </span>
          )}
          <button
            className={smallBtn}
            onClick={() =>
              void ipc.serverTerminal("open", serverId).catch((e) => setBanner({ text: String(e), error: true }))
            }
            title="同时打开该服务器的 SSH 命令终端窗口"
          >
            <Icon name="terminal" className="w-3.5 h-3.5 text-[#bc5228]" />
            SSH 终端
          </button>
          <button
            className={smallBtn}
            onClick={() => {
              void loadLocal(undefined, false);
              void loadRemote(undefined, false);
            }}
            title="同时刷新本机与远程目录"
          >
            <Icon name="refresh" className={`w-3.5 h-3.5 ${localLoading || remoteLoading ? "animate-spin" : ""}`} />
            刷新两侧
          </button>
          <button
            className={iconBtn}
            onClick={() => void getCurrentWindow().toggleMaximize().catch(() => {})}
            title={maximized ? "还原窗口" : "最大化窗口"}
          >
            <Icon name="maximize" className="w-3.5 h-3.5" />
          </button>
        </div>
      </header>

      {/* 主区域：左本机 + 中间拖拽分割与传输条 + 右远程 */}
      <div ref={splitContainerRef} className="flex flex-1 min-h-0 overflow-hidden p-2.5 gap-0">
        {/* ================= 左侧：本机文件 ================= */}
        <section
          aria-label="本机文件"
          onMouseDown={() => setActivePane("local")}
          onDragOver={(e) => {
            if (dragSource === "remote") {
              e.preventDefault();
              setDropTarget("local");
            }
          }}
          onDragLeave={(e) => {
            if (!e.currentTarget.contains(e.relatedTarget as Node)) {
              setDropTarget((cur) => (cur === "local" ? null : cur));
            }
          }}
          onDrop={(e) => {
            e.preventDefault();
            setDropTarget(null);
            if (dragSource === "remote" && selectedRemoteEntries.length) {
              void downloadEntries(selectedRemoteEntries);
            }
            setDragSource(null);
          }}
          className={`sftp-pane relative flex min-w-[320px] min-h-0 flex-col rounded-xl overflow-hidden ${
            activePane === "local" ? "is-active" : ""
          } ${dropTarget === "local" ? "is-drop-target" : ""}`}
          style={{ width: `${splitPct}%` }}
        >
          {/* 标题 + 快捷位置 + 盘符 */}
          <div className="shrink-0 flex flex-wrap items-center justify-between gap-2 border-b border-[#e5e9f0] bg-[#f8f9fb] px-3 py-1.5">
            <div className="flex items-center gap-2">
              <span className="text-xs font-semibold text-[#1f2329]">本机 (Windows)</span>
              {activePane === "local" && (
                <span className="rounded bg-[#fff3df] px-1.5 py-0.2 text-[10px] font-medium text-[#92400e]">当前焦点</span>
              )}
            </div>
            <div className="flex flex-wrap items-center gap-1">
              {roots.quick.map((q) => (
                <button
                  key={q.label}
                  type="button"
                  onClick={() => void loadLocal(q.path)}
                  className="rounded px-1.5 py-0.5 text-[11px] text-[#475569] hover:bg-[#fff3df] hover:text-[#92400e] transition"
                >
                  {q.label}
                </button>
              ))}
              {roots.drives.length > 0 && (
                <select
                  aria-label="切换磁盘"
                  className="ml-1 rounded border border-[#d6dde6] bg-white px-1.5 py-0.5 font-mono text-[11px] text-[#1f2329] focus:border-[#bc5228] focus:outline-none"
                  value={roots.drives.find((d) => localListing.path.toUpperCase().startsWith(d.toUpperCase())) ?? ""}
                  onChange={(e) => {
                    if (e.target.value) void loadLocal(e.target.value);
                  }}
                >
                  <option value="" disabled>
                    磁盘
                  </option>
                  {roots.drives.map((d) => (
                    <option key={d} value={d}>
                      {d}
                    </option>
                  ))}
                </select>
              )}
            </div>
          </div>

          {/* 导航 + 面包屑/路径栏 */}
          <div className="shrink-0 flex items-center gap-1 border-b border-[#edf0f4] px-2.5 py-1.5 bg-white">
            <button
              type="button"
              className={iconBtn}
              disabled={localHistory.index <= 0}
              onClick={() => navigateHistory("local", -1)}
              title="后退"
            >
              <Icon name="back" className="w-3.5 h-3.5" />
            </button>
            <button
              type="button"
              className={iconBtn}
              disabled={localHistory.index < 0 || localHistory.index >= localHistory.stack.length - 1}
              onClick={() => navigateHistory("local", 1)}
              title="前进"
            >
              <Icon name="forward" className="w-3.5 h-3.5" />
            </button>
            <button
              type="button"
              className={iconBtn}
              disabled={localLoading || !localListing.parent}
              onClick={() => localListing.parent && void loadLocal(localListing.parent)}
              title="上级目录 (Backspace)"
            >
              <Icon name="up" className="w-3.5 h-3.5" />
            </button>

            {localEditingPath ? (
              <form
                className="flex flex-1 min-w-0 items-center gap-1"
                onSubmit={(e) => {
                  e.preventDefault();
                  if (localAddress.trim()) void loadLocal(localAddress.trim());
                }}
              >
                <input
                  ref={localPathInputRef}
                  autoFocus
                  aria-label="本机目录路径"
                  className="min-w-0 flex-1 rounded-md border border-[#bc5228] bg-white px-2 py-1 font-mono text-xs text-[#1f2329] focus:outline-none"
                  value={localAddress}
                  onChange={(e) => setLocalAddress(e.target.value)}
                  onBlur={() => setLocalEditingPath(false)}
                />
                <button type="submit" className={smallBtn} onMouseDown={(e) => e.preventDefault()}>
                  前往
                </button>
              </form>
            ) : (
              <div
                onClick={() => {
                  setLocalEditingPath(true);
                  setTimeout(() => localPathInputRef.current?.select(), 20);
                }}
                className="flex flex-1 min-w-0 items-center gap-0.5 overflow-x-auto scrollbar-none rounded-md border border-[#dce1e8] bg-[#f8f9fb] px-2 py-1 text-xs cursor-text hover:border-[#c9d2de]"
                title="点击空白处手动输入路径 (Ctrl+L)"
              >
                {localCrumbs.map((c, idx) => (
                  <span key={c.path} className="inline-flex items-center shrink-0">
                    {idx > 0 && <Icon name="chevronRight" className="w-3 h-3 text-slate-400 mx-0.5" />}
                    <button
                      type="button"
                      onClick={(e) => {
                        e.stopPropagation();
                        void loadLocal(c.path);
                      }}
                      className="rounded px-1 py-0.2 font-mono text-[11px] text-[#334155] hover:bg-[#fff3df] hover:text-[#92400e] transition"
                    >
                      {c.label}
                    </button>
                  </span>
                ))}
              </div>
            )}

            <button type="button" className={iconBtn} onClick={handleLocalMkdir} title="新建本机文件夹">
              <Icon name="folderPlus" className="w-3.5 h-3.5" />
            </button>
            <button
              type="button"
              className={iconBtn}
              disabled={localLoading}
              onClick={() => void loadLocal(undefined, false)}
              title="刷新本机目录 (F5)"
            >
              <Icon name="refresh" className={`w-3.5 h-3.5 ${localLoading ? "animate-spin" : ""}`} />
            </button>
          </div>

          {/* 过滤 & 操作栏 */}
          <div className="shrink-0 flex flex-wrap items-center justify-between gap-2 border-b border-[#edf0f4] bg-[#fcfcfd] px-2.5 py-1.5">
            <div className="flex items-center gap-1.5 flex-1 min-w-[140px]">
              <div className="relative flex-1 max-w-[220px]">
                <Icon
                  name="search"
                  className="pointer-events-none absolute left-2 top-1/2 -translate-y-1/2 w-3 h-3 text-slate-400"
                />
                <input
                  aria-label="筛选本机文件"
                  placeholder="快速筛选…"
                  className="w-full rounded-md border border-[#dce1e8] bg-white pl-6 pr-2 py-1 text-xs focus:border-[#bc5228] focus:outline-none"
                  value={localFilter}
                  onChange={(e) => setLocalFilter(e.target.value)}
                />
              </div>
              <button
                type="button"
                onClick={() => setLocalShowHidden((v) => !v)}
                className={`rounded-md border px-1.5 py-1 text-[11px] transition ${
                  localShowHidden
                    ? "border-[#dfa658] bg-[#fff3df] text-[#92400e]"
                    : "border-[#dce1e8] bg-white text-[#64748b] hover:text-[#1f2329]"
                }`}
                title="显示或隐藏以 . 开头的隐藏文件"
              >
                隐藏项
              </button>
            </div>
            <div className="flex items-center gap-1">
              <button
                type="button"
                className={primaryBtn}
                disabled={!selectedLocalEntries.length || !remoteConnected}
                onClick={() => void uploadEntries(selectedLocalEntries)}
                title="上传选中文件/文件夹到右侧远程目录"
              >
                <Icon name="upload" className="w-3.5 h-3.5" />
                上传 →
              </button>
              <button
                type="button"
                className={smallBtn}
                disabled={selectedLocalEntries.length !== 1}
                onClick={() => selectedLocalEntries[0] && handleLocalRename(selectedLocalEntries[0])}
                title="重命名 (F2)"
              >
                重命名
              </button>
              <button
                type="button"
                className={smallBtn}
                disabled={!selectedLocalEntries.length}
                onClick={() => void handleLocalDelete(selectedLocalEntries)}
                title="移到回收站 (Delete)"
              >
                回收站
              </button>
              <button
                type="button"
                className={smallBtn}
                disabled={!localListing.path}
                onClick={() =>
                  void ipc
                    .revealInFolder(selectedLocalEntries[0]?.path || localListing.path)
                    .catch((e) => setBanner({ text: String(e), error: true }))
                }
                title="在 Windows 资源管理器中打开"
              >
                定位
              </button>
            </div>
          </div>

          {localError && (
            <div className="shrink-0 bg-rose-50 border-b border-rose-200 px-3 py-1.5 text-xs text-rose-600 break-all">
              {localError}
            </div>
          )}

          {/* 本机文件表格 */}
          <div
            className="min-h-0 flex-1 overflow-auto scrollbar-thin"
            onContextMenu={(e) => openContextMenu(e, "local")}
          >
            <table className="w-full table-fixed text-left text-xs border-collapse">
              <thead className="sticky top-0 z-10 bg-[#f5f7fa] text-[#64748b] border-b border-[#e2e6ec]">
                <tr>
                  <th className="w-7 pl-2.5 py-2">
                    <input
                      type="checkbox"
                      aria-label="全选本机文件"
                      checked={visibleLocal.length > 0 && visibleLocal.every((e) => localSelected.includes(e.name))}
                      onChange={(e) =>
                        setLocalSelected(e.target.checked ? visibleLocal.map((x) => x.name) : [])
                      }
                    />
                  </th>
                  <th className="py-2 font-semibold">
                    <button type="button" onClick={() => toggleSort("local", "name")} className="hover:text-[#1f2329]">
                      名称{sortIndicator(localSort, "name")}
                    </button>
                  </th>
                  <th className="w-20 pr-2 text-right font-semibold">
                    <button type="button" onClick={() => toggleSort("local", "size")} className="hover:text-[#1f2329]">
                      大小{sortIndicator(localSort, "size")}
                    </button>
                  </th>
                  <th className="w-32 pr-3 text-right font-semibold">
                    <button type="button" onClick={() => toggleSort("local", "mtime")} className="hover:text-[#1f2329]">
                      修改时间{sortIndicator(localSort, "mtime")}
                    </button>
                  </th>
                </tr>
              </thead>
              <tbody>
                {/* XFTP 标志性首行：.. 返回上级目录 */}
                {localListing.parent && (
                  <tr
                    className="sftp-row border-t border-[#f0f2f6] cursor-pointer"
                    onDoubleClick={() => localListing.parent && void loadLocal(localListing.parent)}
                  >
                    <td className="pl-2.5 py-1.5" />
                    <td className="py-1.5 pr-2">
                      <div className="flex items-center gap-2 text-[#64748b]">
                        <FileTypeIcon name=".." directory regular={false} />
                        <span className="font-mono font-semibold">..</span>
                        <span className="text-[11px] opacity-60">上级目录</span>
                      </div>
                    </td>
                    <td className="pr-2 text-right text-[#94a3b8]">—</td>
                    <td className="pr-3 text-right text-[#94a3b8]">—</td>
                  </tr>
                )}
                {visibleLocal.map((entry) => {
                  const selected = localSelected.includes(entry.name);
                  return (
                    <tr
                      key={entry.name}
                      draggable
                      onDragStart={() => {
                        setActivePane("local");
                        setDragSource("local");
                        if (!localSelected.includes(entry.name)) setLocalSelected([entry.name]);
                      }}
                      onDragEnd={() => {
                        setDragSource(null);
                        setDropTarget(null);
                      }}
                      className={`sftp-row border-t border-[#f0f2f6] cursor-pointer ${selected ? "is-selected" : ""}`}
                      onClick={(e) => selectRow("local", entry.name, e)}
                      onContextMenu={(e) => openContextMenu(e, "local", entry)}
                      onDoubleClick={() => {
                        if (entry.is_dir) void loadLocal(entry.path);
                        else if (remoteConnected) void uploadEntries([entry]);
                      }}
                    >
                      <td
                        className="pl-2.5 py-1.5"
                        onClick={(e) => {
                          e.stopPropagation();
                          setActivePane("local");
                          setLocalSelected((cur) =>
                            cur.includes(entry.name) ? cur.filter((x) => x !== entry.name) : [...cur, entry.name]
                          );
                        }}
                      >
                        <input type="checkbox" readOnly checked={selected} />
                      </td>
                      <td className="py-1.5 pr-2" title={entry.path}>
                        <div className="flex min-w-0 items-center gap-2">
                          <FileTypeIcon name={entry.name} directory={entry.is_dir} regular={entry.is_file} />
                          <span
                            className={`min-w-0 truncate ${
                              entry.is_dir ? "font-medium text-[#9a5514]" : "text-[#1f2329]"
                            }`}
                          >
                            {entry.name}
                          </span>
                        </div>
                      </td>
                      <td className="pr-2 text-right tabular-nums text-[#64748b]">
                        {entry.is_dir ? "文件夹" : fileSize(entry.size)}
                      </td>
                      <td className="pr-3 text-right tabular-nums text-[11px] text-[#64748b]">
                        {formatTime(entry.mtime)}
                      </td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
            {localLoading && <p className="px-3 py-8 text-center text-xs text-[#64748b]">正在读取本机目录…</p>}
            {!localLoading && !visibleLocal.length && (
              <p className="px-3 py-10 text-center text-xs text-[#94a3b8]">
                {localFilter ? "没有匹配的文件" : "此目录为空"}
              </p>
            )}
          </div>

          {dropTarget === "local" && (
            <div className="pointer-events-none absolute inset-0 z-20 flex items-center justify-center bg-emerald-500/10 backdrop-blur-[1px]">
              <div className="rounded-xl border-2 border-dashed border-emerald-600 bg-white/95 px-5 py-3 text-xs font-semibold text-emerald-700 shadow-lg">
                松开鼠标：下载 {selectedRemoteEntries.length} 项到此本机目录
              </div>
            </div>
          )}

          <div className="shrink-0 flex items-center justify-between border-t border-[#e5e9f0] bg-[#f8f9fb] px-3 py-1 text-[11px] text-[#64748b]">
            <span>
              共 {visibleLocal.length} 项{localListing.truncated ? "（前 2000 项）" : ""} · 已选 {localSelected.length} 项
            </span>
            <span>拖拽到右侧上传 · 右键更多操作</span>
          </div>
        </section>

        {/* ================= 中间拖拽分割条 + XFTP 双向传输按钮 ================= */}
        <div
          role="separator"
          aria-orientation="vertical"
          aria-label="调整左右面板宽度"
          className="w-10 shrink-0 flex flex-col items-center justify-center gap-2.5 cursor-col-resize select-none"
          onPointerDown={(e) => {
            if ((e.target as HTMLElement).closest("button")) return;
            dragging.current = true;
            e.currentTarget.setPointerCapture(e.pointerId);
          }}
          onPointerMove={(e) => {
            if (!dragging.current || !splitContainerRef.current) return;
            const rect = splitContainerRef.current.getBoundingClientRect();
            const pct = ((e.clientX - rect.left) / rect.width) * 100;
            setSplitPct(Math.max(25, Math.min(75, pct)));
          }}
          onPointerUp={() => {
            dragging.current = false;
          }}
          onPointerCancel={() => {
            dragging.current = false;
          }}
        >
          <button
            type="button"
            disabled={!selectedLocalEntries.length || !remoteConnected}
            onClick={() => void uploadEntries(selectedLocalEntries)}
            className="flex h-8 w-8 items-center justify-center rounded-lg border border-[#d6dde6] bg-white text-sm font-bold text-[#bc5228] shadow-sm hover:bg-[#fff3df] hover:border-[#dfa658] disabled:opacity-35 disabled:cursor-not-allowed transition"
            title="上传选中的本机文件到远程服务器 (→)"
          >
            →
          </button>
          <div className="h-12 w-1 rounded-full bg-[#cbd5e1]" />
          <button
            type="button"
            disabled={!selectedRemoteEntries.length || !localListing.path}
            onClick={() => void downloadEntries(selectedRemoteEntries)}
            className="flex h-8 w-8 items-center justify-center rounded-lg border border-[#d6dde6] bg-white text-sm font-bold text-emerald-600 shadow-sm hover:bg-emerald-50 hover:border-emerald-400 disabled:opacity-35 disabled:cursor-not-allowed transition"
            title="下载选中的远程文件到本机目录 (←)"
          >
            ←
          </button>
        </div>

        {/* ================= 右侧：远程服务器文件 ================= */}
        <section
          aria-label="远程服务器文件"
          onMouseDown={() => setActivePane("remote")}
          onDragOver={(e) => {
            if (dragSource === "local" && remoteConnected) {
              e.preventDefault();
              setDropTarget("remote");
            }
          }}
          onDragLeave={(e) => {
            if (!e.currentTarget.contains(e.relatedTarget as Node)) {
              setDropTarget((cur) => (cur === "remote" ? null : cur));
            }
          }}
          onDrop={(e) => {
            e.preventDefault();
            setDropTarget(null);
            if (dragSource === "local" && selectedLocalEntries.length && remoteConnected) {
              void uploadEntries(selectedLocalEntries);
            }
            setDragSource(null);
          }}
          className={`sftp-pane relative flex flex-1 min-w-[340px] min-h-0 flex-col rounded-xl overflow-hidden ${
            activePane === "remote" ? "is-active" : ""
          } ${dropTarget === "remote" ? "is-drop-target" : ""}`}
        >
          {/* 标题 + 快捷目录 + 收藏书签 */}
          <div className="shrink-0 flex flex-wrap items-center justify-between gap-2 border-b border-[#e5e9f0] bg-[#f8f9fb] px-3 py-1.5">
            <div className="flex items-center gap-2 min-w-0">
              <span className="text-xs font-semibold text-[#1f2329] truncate">
                远程 ({server?.host || "SFTP"})
              </span>
              {activePane === "remote" && (
                <span className="rounded bg-[#fff3df] px-1.5 py-0.2 text-[10px] font-medium text-[#92400e]">当前焦点</span>
              )}
            </div>
            <div className="flex flex-wrap items-center gap-1">
              {[
                { label: "~", path: "." },
                { label: "/", path: "/" },
                { label: "/tmp", path: "/tmp" },
                { label: "/var/log", path: "/var/log" },
              ].map((q) => (
                <button
                  key={q.path}
                  type="button"
                  onClick={() => void loadRemote(q.path)}
                  className="rounded px-1.5 py-0.5 font-mono text-[11px] text-[#475569] hover:bg-[#fff3df] hover:text-[#92400e] transition"
                >
                  {q.label}
                </button>
              ))}
              {bookmarks.map((bm) => (
                <button
                  key={bm}
                  type="button"
                  onClick={() => void loadRemote(bm)}
                  className="rounded bg-[#fff8ec] border border-[#ebd7b8] px-1.5 py-0.5 font-mono text-[11px] text-[#92400e] hover:bg-[#fff0d7] transition max-w-[120px] truncate"
                  title={`收藏目录：${bm}`}
                >
                  ★ {bm.split("/").filter(Boolean).pop() || "/"}
                </button>
              ))}
            </div>
          </div>

          {/* 远程导航 + 面包屑/路径栏 + 收藏按钮 */}
          <div className="shrink-0 flex items-center gap-1 border-b border-[#edf0f4] px-2.5 py-1.5 bg-white">
            <button
              type="button"
              className={iconBtn}
              disabled={remoteHistory.index <= 0}
              onClick={() => navigateHistory("remote", -1)}
              title="后退"
            >
              <Icon name="back" className="w-3.5 h-3.5" />
            </button>
            <button
              type="button"
              className={iconBtn}
              disabled={remoteHistory.index < 0 || remoteHistory.index >= remoteHistory.stack.length - 1}
              onClick={() => navigateHistory("remote", 1)}
              title="前进"
            >
              <Icon name="forward" className="w-3.5 h-3.5" />
            </button>
            <button
              type="button"
              className={iconBtn}
              disabled={remoteLoading || remoteListing.path === "/"}
              onClick={() => void loadRemote(remoteJoin(remoteListing.path, ".."))}
              title="上级目录 (Backspace)"
            >
              <Icon name="up" className="w-3.5 h-3.5" />
            </button>

            {remoteEditingPath ? (
              <form
                className="flex flex-1 min-w-0 items-center gap-1"
                onSubmit={(e) => {
                  e.preventDefault();
                  if (remoteAddress.trim()) void loadRemote(remoteAddress.trim());
                }}
              >
                <input
                  ref={remotePathInputRef}
                  autoFocus
                  aria-label="远程目录路径"
                  className="min-w-0 flex-1 rounded-md border border-[#bc5228] bg-white px-2 py-1 font-mono text-xs text-[#1f2329] focus:outline-none"
                  value={remoteAddress}
                  onChange={(e) => setRemoteAddress(e.target.value)}
                  onBlur={() => setRemoteEditingPath(false)}
                />
                <button type="submit" className={smallBtn} onMouseDown={(e) => e.preventDefault()}>
                  前往
                </button>
              </form>
            ) : (
              <div
                onClick={() => {
                  setRemoteEditingPath(true);
                  setTimeout(() => remotePathInputRef.current?.select(), 20);
                }}
                className="flex flex-1 min-w-0 items-center gap-0.5 overflow-x-auto scrollbar-none rounded-md border border-[#dce1e8] bg-[#f8f9fb] px-2 py-1 text-xs cursor-text hover:border-[#c9d2de]"
                title="点击空白处手动输入路径 (Ctrl+L)"
              >
                {remoteCrumbs.map((c, idx) => (
                  <span key={c.path} className="inline-flex items-center shrink-0">
                    {idx > 0 && <Icon name="chevronRight" className="w-3 h-3 text-slate-400 mx-0.5" />}
                    <button
                      type="button"
                      onClick={(e) => {
                        e.stopPropagation();
                        void loadRemote(c.path);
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
              className={`${iconBtn} ${isBookmarked ? "text-amber-500 border-amber-300 bg-[#fff8ec]" : ""}`}
              disabled={!remoteListing.path.startsWith("/")}
              onClick={toggleBookmark}
              title={isBookmarked ? "取消收藏当前远程目录" : "收藏当前远程目录到快捷书签"}
            >
              <Icon name="star" className="w-3.5 h-3.5" />
            </button>
            <button
              type="button"
              className={iconBtn}
              disabled={!remoteConnected}
              onClick={handleRemoteMkdir}
              title="新建远程文件夹"
            >
              <Icon name="folderPlus" className="w-3.5 h-3.5" />
            </button>
            <button
              type="button"
              className={iconBtn}
              disabled={remoteLoading}
              onClick={() => void loadRemote(undefined, false)}
              title="刷新远程目录 (F5)"
            >
              <Icon name="refresh" className={`w-3.5 h-3.5 ${remoteLoading ? "animate-spin" : ""}`} />
            </button>
          </div>

          {/* 远程过滤 & 操作栏 */}
          <div className="shrink-0 flex flex-wrap items-center justify-between gap-2 border-b border-[#edf0f4] bg-[#fcfcfd] px-2.5 py-1.5">
            <div className="flex items-center gap-1.5 flex-1 min-w-[140px]">
              <div className="relative flex-1 max-w-[220px]">
                <Icon
                  name="search"
                  className="pointer-events-none absolute left-2 top-1/2 -translate-y-1/2 w-3 h-3 text-slate-400"
                />
                <input
                  aria-label="筛选远程文件"
                  placeholder="快速筛选…"
                  className="w-full rounded-md border border-[#dce1e8] bg-white pl-6 pr-2 py-1 text-xs focus:border-[#bc5228] focus:outline-none"
                  value={remoteFilter}
                  onChange={(e) => setRemoteFilter(e.target.value)}
                />
              </div>
              <button
                type="button"
                onClick={() => setRemoteShowHidden((v) => !v)}
                className={`rounded-md border px-1.5 py-1 text-[11px] transition ${
                  remoteShowHidden
                    ? "border-[#dfa658] bg-[#fff3df] text-[#92400e]"
                    : "border-[#dce1e8] bg-white text-[#64748b] hover:text-[#1f2329]"
                }`}
                title="显示或隐藏 .env / .ssh 等隐藏文件"
              >
                隐藏项
              </button>
            </div>
            <div className="flex items-center gap-1">
              <button
                type="button"
                className={downloadBtn}
                disabled={!selectedRemoteEntries.length || !localListing.path}
                onClick={() => void downloadEntries(selectedRemoteEntries)}
                title="下载选中的远程文件/文件夹到左侧本机目录"
              >
                <Icon name="download" className="w-3.5 h-3.5" />
                ← 下载
              </button>
              <button
                type="button"
                className={smallBtn}
                disabled={selectedRemoteEntries.length !== 1 || !selectedRemoteEntries[0]?.stat.is_file || previewBusy}
                onClick={() => selectedRemoteEntries[0] && void handleRemotePreview(selectedRemoteEntries[0], false)}
                title="预览或在线编辑文本文件"
              >
                {previewBusy ? "读取…" : "预览/编辑"}
              </button>
              <button
                type="button"
                className={smallBtn}
                disabled={selectedRemoteEntries.length !== 1}
                onClick={() => {
                  const e = selectedRemoteEntries[0];
                  if (e) setChmodModal({ entry: e, mode: (e.stat.permissions ?? 0o644) & 0o777, busy: false });
                }}
                title="修改远程文件/目录权限 (chmod)"
              >
                权限
              </button>
              <button
                type="button"
                className={smallBtn}
                disabled={selectedRemoteEntries.length !== 1}
                onClick={() => selectedRemoteEntries[0] && handleRemoteRename(selectedRemoteEntries[0])}
                title="重命名 (F2)"
              >
                重命名
              </button>
              <button
                type="button"
                className={`${smallBtn} text-rose-600 hover:bg-rose-50 hover:border-rose-300 hover:text-rose-700`}
                disabled={!selectedRemoteEntries.length}
                onClick={() => void handleRemoteDelete(selectedRemoteEntries)}
                title="删除远程项目 (Delete)"
              >
                删除
              </button>
            </div>
          </div>

          {remoteError && (
            <div className="shrink-0 bg-rose-50 border-b border-rose-200 px-3 py-1.5 text-xs text-rose-600 break-all">
              {remoteError}
            </div>
          )}

          {/* 远程文件表格 */}
          <div
            className="min-h-0 flex-1 overflow-auto scrollbar-thin"
            onContextMenu={(e) => openContextMenu(e, "remote")}
          >
            <table className="w-full table-fixed text-left text-xs border-collapse">
              <thead className="sticky top-0 z-10 bg-[#f5f7fa] text-[#64748b] border-b border-[#e2e6ec]">
                <tr>
                  <th className="w-7 pl-2.5 py-2">
                    <input
                      type="checkbox"
                      aria-label="全选远程文件"
                      checked={visibleRemote.length > 0 && visibleRemote.every((e) => remoteSelected.includes(e.name))}
                      onChange={(e) =>
                        setRemoteSelected(e.target.checked ? visibleRemote.map((x) => x.name) : [])
                      }
                    />
                  </th>
                  <th className="py-2 font-semibold">
                    <button type="button" onClick={() => toggleSort("remote", "name")} className="hover:text-[#1f2329]">
                      名称{sortIndicator(remoteSort, "name")}
                    </button>
                  </th>
                  <th className="w-20 pr-2 text-right font-semibold">
                    <button type="button" onClick={() => toggleSort("remote", "size")} className="hover:text-[#1f2329]">
                      大小{sortIndicator(remoteSort, "size")}
                    </button>
                  </th>
                  <th className="w-24 pr-2 text-right font-semibold">权限</th>
                  <th className="w-32 pr-3 text-right font-semibold">
                    <button type="button" onClick={() => toggleSort("remote", "mtime")} className="hover:text-[#1f2329]">
                      修改时间{sortIndicator(remoteSort, "mtime")}
                    </button>
                  </th>
                </tr>
              </thead>
              <tbody>
                {/* XFTP 标志性首行：.. 返回上级目录 */}
                {remoteListing.path !== "/" && (
                  <tr
                    className="sftp-row border-t border-[#f0f2f6] cursor-pointer"
                    onDoubleClick={() => void loadRemote(remoteJoin(remoteListing.path, ".."))}
                  >
                    <td className="pl-2.5 py-1.5" />
                    <td className="py-1.5 pr-2">
                      <div className="flex items-center gap-2 text-[#64748b]">
                        <FileTypeIcon name=".." directory regular={false} />
                        <span className="font-mono font-semibold">..</span>
                        <span className="text-[11px] opacity-60">上级目录</span>
                      </div>
                    </td>
                    <td className="pr-2 text-right text-[#94a3b8]">—</td>
                    <td className="pr-2 text-right text-[#94a3b8]">—</td>
                    <td className="pr-3 text-right text-[#94a3b8]">—</td>
                  </tr>
                )}
                {visibleRemote.map((entry) => {
                  const selected = remoteSelected.includes(entry.name);
                  const oct =
                    entry.stat.permissions === null
                      ? "—"
                      : (entry.stat.permissions & 0o777).toString(8).padStart(3, "0");
                  const rwx = formatRwx(entry.stat.permissions);
                  return (
                    <tr
                      key={entry.name}
                      draggable
                      onDragStart={() => {
                        setActivePane("remote");
                        setDragSource("remote");
                        if (!remoteSelected.includes(entry.name)) setRemoteSelected([entry.name]);
                      }}
                      onDragEnd={() => {
                        setDragSource(null);
                        setDropTarget(null);
                      }}
                      className={`sftp-row border-t border-[#f0f2f6] cursor-pointer ${selected ? "is-selected" : ""}`}
                      onClick={(e) => selectRow("remote", entry.name, e)}
                      onContextMenu={(e) => openContextMenu(e, "remote", entry)}
                      onDoubleClick={() => {
                        if (entry.stat.is_dir) void loadRemote(remoteJoin(remoteListing.path, entry.name));
                        else if (localListing.path) void downloadEntries([entry]);
                      }}
                    >
                      <td
                        className="pl-2.5 py-1.5"
                        onClick={(e) => {
                          e.stopPropagation();
                          setActivePane("remote");
                          setRemoteSelected((cur) =>
                            cur.includes(entry.name) ? cur.filter((x) => x !== entry.name) : [...cur, entry.name]
                          );
                        }}
                      >
                        <input type="checkbox" readOnly checked={selected} />
                      </td>
                      <td className="py-1.5 pr-2" title={remoteJoin(remoteListing.path, entry.name)}>
                        <div className="flex min-w-0 items-center gap-2">
                          <FileTypeIcon
                            name={entry.name}
                            directory={entry.stat.is_dir}
                            regular={entry.stat.is_file}
                          />
                          <span
                            className={`min-w-0 truncate ${
                              entry.stat.is_dir ? "font-medium text-[#9a5514]" : "text-[#1f2329]"
                            }`}
                          >
                            {entry.name}
                          </span>
                        </div>
                      </td>
                      <td className="pr-2 text-right tabular-nums text-[#64748b]">
                        {entry.stat.is_dir ? "目录" : fileSize(entry.stat.size)}
                      </td>
                      <td
                        className="pr-2 text-right font-mono text-[11px] text-[#64748b]"
                        title={`${rwx} (${oct})`}
                      >
                        <span className="hidden xl:inline mr-1 opacity-75">{rwx}</span>
                        <span>{oct}</span>
                      </td>
                      <td className="pr-3 text-right tabular-nums text-[11px] text-[#64748b]">
                        {formatTime(entry.stat.mtime)}
                      </td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
            {remoteLoading && <p className="px-3 py-8 text-center text-xs text-[#64748b]">正在读取服务器目录…</p>}
            {!remoteLoading && !visibleRemote.length && (
              <p className="px-3 py-10 text-center text-xs text-[#94a3b8]">
                {remoteError ? "读取失败，请点击刷新重试" : remoteFilter ? "没有匹配的文件" : "此目录为空"}
              </p>
            )}
          </div>

          {dropTarget === "remote" && (
            <div className="pointer-events-none absolute inset-0 z-20 flex items-center justify-center bg-amber-500/10 backdrop-blur-[1px]">
              <div className="rounded-xl border-2 border-dashed border-[#bc5228] bg-white/95 px-5 py-3 text-xs font-semibold text-[#92400e] shadow-lg">
                松开鼠标：上传 {selectedLocalEntries.length} 项到 {remoteListing.path}
              </div>
            </div>
          )}

          <div className="shrink-0 flex items-center justify-between border-t border-[#e5e9f0] bg-[#f8f9fb] px-3 py-1 text-[11px] text-[#64748b]">
            <span>
              共 {visibleRemote.length} 项{remoteListing.truncated ? "（前 2000 项）" : ""} · 已选 {remoteSelected.length} 项
            </span>
            <span>拖拽到左侧下载 · 右键可预览编辑 / 改权限</span>
          </div>
        </section>
      </div>

      {/* 底部 XFTP 传输队列 */}
      <footer className="shrink-0 border-t border-[#dde2ea] bg-white">
        <div className="flex items-center justify-between px-4 py-1.5 bg-[#f8f9fb] border-b border-[#edf0f4]">
          <button
            type="button"
            onClick={() => setQueueOpen(!queueOpen)}
            className="flex items-center gap-2 text-xs font-semibold text-[#1f2329]"
          >
            <span>{queueOpen ? "▾" : "▸"} 传输队列</span>
            <span className="font-normal text-[#64748b]">
              {runningCount > 0 ? `进行中 ${runningCount} · ` : ""}
              {failedCount > 0 ? `失败 ${failedCount} · ` : ""}共 {transfers.length} 条
            </span>
          </button>
          <div className="flex items-center gap-3 text-[11px] text-[#64748b]">
            <span className="hidden md:inline">
              F5 刷新 · Backspace 上级 · F2 重命名 · Del 删除 · Ctrl+L 路径 · Shift 区间多选
            </span>
            {transfers.some((t) => t.status !== "running") && (
              <button
                type="button"
                className="text-xs text-[#64748b] hover:text-[#1f2329]"
                onClick={() => setTransfers((prev) => prev.filter((t) => t.status === "running"))}
              >
                清空已完成
              </button>
            )}
          </div>
        </div>
        {queueOpen && (
          <div className="max-h-40 overflow-auto scrollbar-thin">
            {!transfers.length ? (
              <div className="px-4 py-3 text-xs text-[#64748b]">
                暂无传输任务。可拖拽文件到对侧面板、双击文件或点击中间「→ / ←」发起双向传输（支持整个文件夹）。
              </div>
            ) : (
              <table className="w-full table-fixed text-left text-xs">
                <tbody>
                  {transfers.map((t) => (
                    <tr key={t.id} className="border-t border-[#f0f2f6]">
                      <td className="w-16 pl-4 py-1.5">
                        <span
                          className={`inline-block rounded px-1.5 py-0.5 text-[11px] font-medium ${
                            t.direction === "upload"
                              ? "bg-amber-50 text-amber-700"
                              : "bg-emerald-50 text-emerald-700"
                          }`}
                        >
                          {t.direction === "upload" ? "↑ 上传" : "↓ 下载"}
                        </span>
                      </td>
                      <td className="w-44 truncate pr-2 font-medium text-[#1f2329]" title={t.name}>
                        {t.name}
                      </td>
                      <td
                        className="truncate pr-2 font-mono text-[11px] text-[#64748b]"
                        title={`${t.local_path} ${t.direction === "upload" ? "→" : "←"} ${t.remote_path}`}
                      >
                        {t.local_path} {t.direction === "upload" ? "→" : "←"} {t.remote_path}
                      </td>
                      <td className="w-24 pr-2 text-right tabular-nums text-[#64748b]">{fileSize(t.bytes)}</td>
                      <td className="w-24 pr-2 text-right">
                        <span
                          className={
                            t.status === "done"
                              ? "text-emerald-600 font-medium"
                              : t.status === "running"
                                ? "text-amber-600 font-medium"
                                : "text-rose-600"
                          }
                          title={t.error ?? ""}
                        >
                          {({
                            running: "传输中…",
                            done: "已完成",
                            cancelled: "已取消",
                            failed: "失败",
                            unknown: "状态未知",
                          } as Record<string, string>)[t.status] || t.status}
                        </span>
                      </td>
                      <td className="w-20 pr-4 text-right">
                        {t.status === "running" ? (
                          <button
                            type="button"
                            className="text-rose-600 hover:underline"
                            onClick={() => void sftp("cancel_transfer", { task_id: t.id }).catch(() => {})}
                          >
                            取消
                          </button>
                        ) : t.status === "failed" || t.status === "cancelled" ? (
                          <button
                            type="button"
                            className="text-[#bc5228] hover:underline"
                            onClick={() => void retryTransfer(t)}
                          >
                            重试
                          </button>
                        ) : null}
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            )}
          </div>
        )}
      </footer>

      {/* 右键上下文菜单 */}
      {contextMenu && (
        <div
          className="wk-context-menu fixed z-50"
          style={{ left: contextMenu.x, top: contextMenu.y }}
          onClick={(e) => e.stopPropagation()}
        >
          {contextMenu.side === "local" ? (
            <>
              {contextMenu.localEntry && (
                <>
                  {contextMenu.localEntry.is_dir && (
                    <button
                      type="button"
                      onClick={() => {
                        const p = contextMenu.localEntry!.path;
                        setContextMenu(null);
                        void loadLocal(p);
                      }}
                    >
                      <span>打开文件夹</span>
                    </button>
                  )}
                  <button
                    type="button"
                    disabled={!remoteConnected}
                    onClick={() => {
                      const list = selectedLocalEntries.length ? selectedLocalEntries : [contextMenu.localEntry!];
                      setContextMenu(null);
                      void uploadEntries(list);
                    }}
                  >
                    <span className="flex items-center gap-2">
                      <Icon name="upload" className="w-3.5 h-3.5 text-[#bc5228]" />
                      上传到右侧远程目录
                    </span>
                  </button>
                  <button
                    type="button"
                    onClick={() => {
                      const p = contextMenu.localEntry!.path;
                      setContextMenu(null);
                      void navigator.clipboard.writeText(p);
                      setBanner({ text: "已复制本机路径" });
                    }}
                  >
                    <span className="flex items-center gap-2">
                      <Icon name="copy" className="w-3.5 h-3.5" />
                      复制完整路径
                    </span>
                  </button>
                  <button
                    type="button"
                    onClick={() => {
                      const e = contextMenu.localEntry!;
                      setContextMenu(null);
                      handleLocalRename(e);
                    }}
                  >
                    <span>重命名</span>
                    <span className="text-[10px] text-slate-400">F2</span>
                  </button>
                  <button
                    type="button"
                    onClick={() => {
                      const p = contextMenu.localEntry!.path;
                      setContextMenu(null);
                      void ipc.revealInFolder(p).catch((e) => setBanner({ text: String(e), error: true }));
                    }}
                  >
                    <span>在资源管理器中定位</span>
                  </button>
                  <div className="my-1 border-t border-[#edf0f4]" />
                  <button
                    type="button"
                    className="is-danger"
                    onClick={() => {
                      const list = selectedLocalEntries.length ? selectedLocalEntries : [contextMenu.localEntry!];
                      setContextMenu(null);
                      void handleLocalDelete(list);
                    }}
                  >
                    <span>移到回收站</span>
                    <span className="text-[10px]">Del</span>
                  </button>
                  <div className="my-1 border-t border-[#edf0f4]" />
                </>
              )}
              <button
                type="button"
                onClick={() => {
                  setContextMenu(null);
                  handleLocalMkdir();
                }}
              >
                <span>新建文件夹</span>
              </button>
              <button
                type="button"
                onClick={() => {
                  setContextMenu(null);
                  void loadLocal(undefined, false);
                }}
              >
                <span>刷新目录</span>
                <span className="text-[10px] text-slate-400">F5</span>
              </button>
            </>
          ) : (
            <>
              {contextMenu.remoteEntry && (
                <>
                  {contextMenu.remoteEntry.stat.is_dir && (
                    <button
                      type="button"
                      onClick={() => {
                        const target = remoteJoin(remoteListing.path, contextMenu.remoteEntry!.name);
                        setContextMenu(null);
                        void loadRemote(target);
                      }}
                    >
                      <span>打开目录</span>
                    </button>
                  )}
                  <button
                    type="button"
                    disabled={!localListing.path}
                    onClick={() => {
                      const list = selectedRemoteEntries.length ? selectedRemoteEntries : [contextMenu.remoteEntry!];
                      setContextMenu(null);
                      void downloadEntries(list);
                    }}
                  >
                    <span className="flex items-center gap-2">
                      <Icon name="download" className="w-3.5 h-3.5 text-emerald-600" />
                      下载到左侧本机目录
                    </span>
                  </button>
                  {contextMenu.remoteEntry.stat.is_file && (
                    <button
                      type="button"
                      onClick={() => {
                        const entry = contextMenu.remoteEntry!;
                        setContextMenu(null);
                        void handleRemotePreview(entry, true);
                      }}
                    >
                      <span className="flex items-center gap-2">
                        <Icon name="edit" className="w-3.5 h-3.5" />
                        预览 / 在线编辑
                      </span>
                    </button>
                  )}
                  <button
                    type="button"
                    onClick={() => {
                      const entry = contextMenu.remoteEntry!;
                      setContextMenu(null);
                      setChmodModal({
                        entry,
                        mode: (entry.stat.permissions ?? 0o644) & 0o777,
                        busy: false,
                      });
                    }}
                  >
                    <span className="flex items-center gap-2">
                      <Icon name="lock" className="w-3.5 h-3.5" />
                      修改权限 (chmod)
                    </span>
                  </button>
                  <button
                    type="button"
                    onClick={() => {
                      const full = remoteJoin(remoteListing.path, contextMenu.remoteEntry!.name);
                      setContextMenu(null);
                      void navigator.clipboard.writeText(full);
                      setBanner({ text: `已复制路径：${full}` });
                    }}
                  >
                    <span className="flex items-center gap-2">
                      <Icon name="copy" className="w-3.5 h-3.5" />
                      复制远程路径
                    </span>
                  </button>
                  <button
                    type="button"
                    onClick={() => {
                      const entry = contextMenu.remoteEntry!;
                      setContextMenu(null);
                      handleRemoteRename(entry);
                    }}
                  >
                    <span>重命名</span>
                    <span className="text-[10px] text-slate-400">F2</span>
                  </button>
                  <div className="my-1 border-t border-[#edf0f4]" />
                  <button
                    type="button"
                    className="is-danger"
                    onClick={() => {
                      const list = selectedRemoteEntries.length ? selectedRemoteEntries : [contextMenu.remoteEntry!];
                      setContextMenu(null);
                      void handleRemoteDelete(list);
                    }}
                  >
                    <span>永久删除</span>
                    <span className="text-[10px]">Del</span>
                  </button>
                  <div className="my-1 border-t border-[#edf0f4]" />
                </>
              )}
              <button
                type="button"
                disabled={!remoteConnected}
                onClick={() => {
                  setContextMenu(null);
                  handleRemoteMkdir();
                }}
              >
                <span>新建远程文件夹</span>
              </button>
              <button
                type="button"
                onClick={() => {
                  setContextMenu(null);
                  void loadRemote(undefined, false);
                }}
              >
                <span>刷新远程目录</span>
                <span className="text-[10px] text-slate-400">F5</span>
              </button>
            </>
          )}
        </div>
      )}

      {/* 文本预览 / 在线编辑弹窗 */}
      {preview && (
        <div
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/45 p-6"
          onClick={() => {
            if (!preview.saving && (preview.content === preview.original || window.confirm("有未保存的修改，确定关闭？"))) {
              setPreview(null);
            }
          }}
        >
          <div
            role="dialog"
            aria-modal="true"
            className="flex flex-col w-full max-w-4xl h-[84vh] rounded-2xl border border-[#d6dde6] bg-white shadow-2xl overflow-hidden"
            onClick={(e) => e.stopPropagation()}
          >
            <div className="flex flex-wrap items-center justify-between gap-3 border-b border-[#e5e9f0] bg-[#f8f9fb] px-4 py-3">
              <div className="min-w-0">
                <div className="flex items-center gap-2">
                  <span className="text-xs font-mono font-semibold text-[#1f2329] truncate" title={preview.path}>
                    {preview.path}
                  </span>
                  {preview.content !== preview.original && (
                    <span className="rounded bg-amber-100 px-1.5 py-0.5 text-[10px] font-medium text-amber-800">
                      未保存
                    </span>
                  )}
                </div>
                {preview.truncated && (
                  <div className="text-[11px] text-amber-600 mt-0.5">
                    文件超过 128 KB，仅只读预览前段内容（请下载到本地编辑后再上传）
                  </div>
                )}
              </div>
              <div className="flex items-center gap-2 shrink-0">
                {!preview.truncated && !preview.editing && (
                  <button
                    type="button"
                    className={smallBtn}
                    onClick={() => setPreview((p) => (p ? { ...p, editing: true } : p))}
                  >
                    <Icon name="edit" className="w-3.5 h-3.5" />
                    在线编辑
                  </button>
                )}
                {preview.editing && (
                  <button
                    type="button"
                    className={primaryBtn}
                    disabled={preview.saving || preview.content === preview.original}
                    onClick={() => void handleSaveRemoteText()}
                    title="保存到服务器 (Ctrl+S)"
                  >
                    {preview.saving ? "保存中…" : "保存 (Ctrl+S)"}
                  </button>
                )}
                <button
                  type="button"
                  className={smallBtn}
                  onClick={() => {
                    void navigator.clipboard.writeText(preview.content);
                    setBanner({ text: "已复制全文" });
                  }}
                >
                  复制全文
                </button>
                <button type="button" className={smallBtn} onClick={() => setPreview(null)}>
                  关闭
                </button>
              </div>
            </div>
            {preview.editing ? (
              <textarea
                autoFocus
                spellCheck={false}
                value={preview.content}
                onChange={(e) => setPreview((p) => (p ? { ...p, content: e.target.value } : p))}
                className="flex-1 min-h-0 w-full resize-none border-0 bg-[#fafbfc] p-4 font-mono text-xs leading-relaxed text-[#1f2329] focus:outline-none select-text"
              />
            ) : (
              <pre className="flex-1 min-h-0 overflow-auto p-4 font-mono text-xs leading-relaxed text-[#1f2329] whitespace-pre select-text">
                {preview.content || "（空文件）"}
              </pre>
            )}
          </div>
        </div>
      )}

      {/* 修改权限 (chmod) 弹窗 */}
      {chmodModal && (
        <div
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/45 p-4"
          onClick={() => !chmodModal.busy && setChmodModal(null)}
        >
          <div
            role="dialog"
            aria-modal="true"
            className="w-full max-w-md rounded-2xl border border-[#d6dde6] bg-white p-5 space-y-4 shadow-2xl"
            onClick={(e) => e.stopPropagation()}
          >
            <div>
              <h3 className="text-sm font-semibold text-[#1f2329]">修改权限 (chmod)</h3>
              <p className="text-xs font-mono text-[#64748b] mt-0.5 truncate">{chmodModal.entry.name}</p>
            </div>

            <div className="grid grid-cols-3 gap-3 text-xs">
              {[
                { title: "所有者 (Owner)", shift: 6 },
                { title: "用户组 (Group)", shift: 3 },
                { title: "其他 (Public)", shift: 0 },
              ].map((g) => (
                <div key={g.title} className="rounded-lg border border-[#e5e9f0] bg-[#f8f9fb] p-2.5 space-y-1.5">
                  <div className="font-semibold text-[#334155] text-[11px]">{g.title}</div>
                  {[
                    { label: "读取 (r)", bit: 4 },
                    { label: "写入 (w)", bit: 2 },
                    { label: "执行 (x)", bit: 1 },
                  ].map((perm) => {
                    const mask = perm.bit << g.shift;
                    const checked = (chmodModal.mode & mask) !== 0;
                    return (
                      <label key={perm.label} className="flex items-center gap-1.5 cursor-pointer text-[#475569]">
                        <input
                          type="checkbox"
                          checked={checked}
                          onChange={() =>
                            setChmodModal((m) => (m ? { ...m, mode: m.mode ^ mask } : m))
                          }
                        />
                        <span>{perm.label}</span>
                      </label>
                    );
                  })}
                </div>
              ))}
            </div>

            <div className="flex items-center justify-between gap-2 rounded-lg border border-[#e5e9f0] bg-[#fafbfc] px-3 py-2 text-xs">
              <div className="flex items-center gap-2">
                <span className="text-[#64748b]">八进制：</span>
                <input
                  value={chmodModal.mode.toString(8).padStart(3, "0")}
                  onChange={(e) => {
                    const clean = e.target.value.replace(/[^0-7]/g, "").slice(0, 3);
                    const parsed = parseInt(clean || "0", 8);
                    setChmodModal((m) => (m ? { ...m, mode: parsed } : m));
                  }}
                  className="w-16 rounded border border-[#d6dde6] bg-white px-2 py-0.5 font-mono text-center text-xs"
                />
                <code className="font-mono text-[#64748b]">{formatRwx(chmodModal.mode)}</code>
              </div>
              <div className="flex items-center gap-1">
                {[0o644, 0o755, 0o600].map((preset) => (
                  <button
                    key={preset}
                    type="button"
                    className="rounded border border-[#dce1e8] bg-white px-1.5 py-0.5 font-mono text-[11px] hover:border-[#dfa658]"
                    onClick={() => setChmodModal((m) => (m ? { ...m, mode: preset } : m))}
                  >
                    {preset.toString(8)}
                  </button>
                ))}
              </div>
            </div>

            <div className="flex justify-end gap-2">
              <button
                type="button"
                className={smallBtn}
                disabled={chmodModal.busy}
                onClick={() => setChmodModal(null)}
              >
                取消
              </button>
              <button
                type="button"
                className={primaryBtn}
                disabled={chmodModal.busy}
                onClick={() => void handleApplyChmod()}
              >
                {chmodModal.busy ? "应用中…" : "应用权限"}
              </button>
            </div>
          </div>
        </div>
      )}

      {/* 新建文件夹 / 重命名弹窗 */}
      {promptModal && (
        <div
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/45 p-4"
          onClick={() => !promptBusy && setPromptModal(null)}
        >
          <form
            role="dialog"
            aria-modal="true"
            className="w-full max-w-sm rounded-xl border border-[#d6dde6] bg-white p-5 space-y-4 shadow-2xl"
            onClick={(e) => e.stopPropagation()}
            onSubmit={(e) => {
              e.preventDefault();
              if (!promptValue.trim()) return;
              setPromptBusy(true);
              void promptModal
                .onConfirm(promptValue.trim())
                .then(() => setPromptModal(null))
                .catch((err) => setBanner({ text: String(err), error: true }))
                .finally(() => setPromptBusy(false));
            }}
          >
            <h3 className="text-sm font-semibold text-[#1f2329]">{promptModal.title}</h3>
            <label className="block space-y-1 text-xs text-[#64748b]">
              <span>{promptModal.label}</span>
              <input
                autoFocus
                required
                className="w-full rounded-lg border border-[#d6dde6] bg-white px-3 py-2 text-sm text-[#1f2329] focus:border-[#bc5228] focus:outline-none"
                value={promptValue}
                onChange={(e) => setPromptValue(e.target.value)}
              />
            </label>
            <div className="flex justify-end gap-2">
              <button type="button" className={smallBtn} disabled={promptBusy} onClick={() => setPromptModal(null)}>
                取消
              </button>
              <button type="submit" className={primaryBtn} disabled={promptBusy || !promptValue.trim()}>
                {promptBusy ? "处理中…" : "确定"}
              </button>
            </div>
          </form>
        </div>
      )}
    </div>
  );
}
