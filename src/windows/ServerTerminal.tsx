import { useEffect, useMemo, useRef, useState } from "react";
import { open } from "@tauri-apps/plugin-dialog";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { Terminal, type ITheme } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import "@xterm/xterm/css/xterm.css";
import { ipc, type ServerConnection } from "../lib/ipc";
import Icon from "../components/Icon";
import ServerTerminalChat from "../components/ServerTerminalChat";
import { useTerminalFiles } from "../lib/useTerminalFiles";
import { useTerminalAgent } from "../lib/useTerminalAgent";
import {
  createTerminalInputQueue,
  terminalTabSequence,
  terminalCompletionStatus,
} from "../lib/terminalInput";

interface QuickCommand {
  id: string;
  label: string;
  command: string;
  autoEnter: boolean;
}

type ThemeKey = "midnight" | "obsidian" | "warm" | "light";

const TERMINAL_THEMES: Record<
  ThemeKey,
  { name: string; surface: string; chrome: string; border: string; light?: boolean; xterm: ITheme }
> = {
  midnight: {
    name: "深海夜蓝",
    surface: "#0b1120",
    chrome: "#111827",
    border: "#1e293b",
    xterm: {
      background: "#0b1120",
      foreground: "#e2e8f0",
      cursor: "#f59e0b",
      cursorAccent: "#0b1120",
      selectionBackground: "rgba(245, 158, 11, 0.32)",
      black: "#1e293b",
      red: "#f87171",
      green: "#34d399",
      yellow: "#fbbf24",
      blue: "#60a5fa",
      magenta: "#c084fc",
      cyan: "#22d3ee",
      white: "#e2e8f0",
      brightBlack: "#64748b",
      brightRed: "#fca5a5",
      brightGreen: "#6ee7b7",
      brightYellow: "#fde68a",
      brightBlue: "#93c5fd",
      brightMagenta: "#d8b4fe",
      brightCyan: "#67e8f9",
      brightWhite: "#f8fafc",
    },
  },
  obsidian: {
    name: "纯黑极客",
    surface: "#09090b",
    chrome: "#121216",
    border: "#27272a",
    xterm: {
      background: "#09090b",
      foreground: "#f4f4f5",
      cursor: "#22c55e",
      cursorAccent: "#09090b",
      selectionBackground: "rgba(56, 189, 248, 0.30)",
      black: "#27272a",
      red: "#ef4444",
      green: "#22c55e",
      yellow: "#eab308",
      blue: "#3b82f6",
      magenta: "#a855f7",
      cyan: "#06b6d4",
      white: "#e4e4e7",
      brightBlack: "#71717a",
      brightRed: "#f87171",
      brightGreen: "#4ade80",
      brightYellow: "#facc15",
      brightBlue: "#60a5fa",
      brightMagenta: "#c084fc",
      brightCyan: "#22d3ee",
      brightWhite: "#ffffff",
    },
  },
  warm: {
    name: "暖暗琥珀",
    surface: "#161412",
    chrome: "#1e1b18",
    border: "#322c26",
    xterm: {
      background: "#161412",
      foreground: "#ede6dc",
      cursor: "#e8a23a",
      cursorAccent: "#161412",
      selectionBackground: "rgba(232, 162, 58, 0.30)",
      black: "#2c2620",
      red: "#f07178",
      green: "#8cc570",
      yellow: "#e8b35a",
      blue: "#6cb6ff",
      magenta: "#d2a8ff",
      cyan: "#56d4dd",
      white: "#e7dfd5",
      brightBlack: "#7c7268",
      brightRed: "#ff999e",
      brightGreen: "#a7dc8b",
      brightYellow: "#f7ce82",
      brightBlue: "#96ccff",
      brightMagenta: "#e2c5ff",
      brightCyan: "#8ae6ec",
      brightWhite: "#fffaf2",
    },
  },
  light: {
    name: "护眼浅色",
    surface: "#fafaf8",
    chrome: "#f1f2f5",
    border: "#d8dee6",
    light: true,
    xterm: {
      background: "#fafaf8",
      foreground: "#1e293b",
      cursor: "#bc5228",
      cursorAccent: "#fafaf8",
      selectionBackground: "rgba(201, 122, 22, 0.25)",
      black: "#334155",
      red: "#dc2626",
      green: "#15803d",
      yellow: "#b45309",
      blue: "#2563eb",
      magenta: "#7c3aed",
      cyan: "#0e7490",
      white: "#cbd5e1",
      brightBlack: "#64748b",
      brightRed: "#ef4444",
      brightGreen: "#16a34a",
      brightYellow: "#d97706",
      brightBlue: "#3b82f6",
      brightMagenta: "#8b5cf6",
      brightCyan: "#06b6d4",
      brightWhite: "#0f172a",
    },
  },
};

const DEFAULT_QUICK_COMMANDS: QuickCommand[] = [
  { id: "ll", label: "ll", command: "ls -lah", autoEnter: true },
  { id: "df", label: "磁盘 df", command: "df -h", autoEnter: true },
  { id: "free", label: "内存 free", command: "free -h", autoEnter: true },
  { id: "ps", label: "进程 ps", command: "ps aux --sort=-%mem | head -n 20", autoEnter: true },
  { id: "ports", label: "端口 ss", command: "ss -tulpn", autoEnter: true },
  { id: "docker", label: "docker ps", command: "docker ps", autoEnter: true },
  { id: "top", label: "top", command: "top", autoEnter: true },
  { id: "tail", label: "tail -f", command: "tail -n 100 -f ", autoEnter: false },
];

const QUICK_CMD_KEY = "shiguang-terminal-quick-commands-v1";
const FONT_SIZE_KEY = "shiguang-terminal-font-size";
const THEME_KEY = "shiguang-terminal-theme";
const XSHELL_MOUSE_KEY = "shiguang-terminal-xshell-mouse";
const QUICK_BAR_OPEN_KEY = "shiguang-terminal-quick-bar";

function loadQuickCommands(): QuickCommand[] {
  try {
    const raw = localStorage.getItem(QUICK_CMD_KEY);
    if (!raw) return DEFAULT_QUICK_COMMANDS;
    const parsed = JSON.parse(raw);
    if (Array.isArray(parsed) && parsed.length > 0) return parsed;
  } catch {
    /* ignore */
  }
  return DEFAULT_QUICK_COMMANDS;
}

function formatDuration(sec: number): string {
  const h = Math.floor(sec / 3600);
  const m = Math.floor((sec % 3600) / 60);
  const s = sec % 60;
  const pad = (n: number) => String(n).padStart(2, "0");
  return h > 0 ? `${pad(h)}:${pad(m)}:${pad(s)}` : `${pad(m)}:${pad(s)}`;
}

export default function ServerTerminal() {
  const serverId = new URLSearchParams(window.location.hash.split("?")[1]).get("server") || "";
  const container = useRef<HTMLDivElement>(null);
  const terminal = useRef<Terminal>();
  const fitAddon = useRef<FitAddon>();
  const [server, setServer] = useState<ServerConnection | null>(null);
  const [status, setStatus] = useState("connecting");
  const [connectedSince, setConnectedSince] = useState<number | null>(null);
  const [uptimeSec, setUptimeSec] = useState(0);
  const [dims, setDims] = useState<{ cols: number; rows: number }>({ cols: 0, rows: 0 });
  const [error, setError] = useState("");
  const [notice, setNotice] = useState("");
  const [completionHint, setCompletionHint] = useState("");
  const [completionStatus, setCompletionStatus] = useState("checking");
  const completionInfo = terminalCompletionStatus(completionStatus);
  const lastTab = useRef(0);
  const [aiMode, setAiMode] = useState(false);
  const aiModeRef = useRef(false);
  const [switching, setSwitching] = useState(false);
  const switchingRef = useRef(false);
  const [maximized, setMaximized] = useState(true);
  const [windowBusy, setWindowBusy] = useState(false);

  // Xshell 偏好设置
  const [fontSize, setFontSize] = useState<number>(() => {
    try {
      const v = Number(localStorage.getItem(FONT_SIZE_KEY));
      return v >= 11 && v <= 24 ? v : 14;
    } catch {
      return 14;
    }
  });
  const [themeKey, setThemeKey] = useState<ThemeKey>(() => {
    try {
      const v = localStorage.getItem(THEME_KEY) as ThemeKey | null;
      return v && v in TERMINAL_THEMES ? v : "midnight";
    } catch {
      return "midnight";
    }
  });
  const [xshellMouse, setXshellMouse] = useState<boolean>(() => {
    try {
      return localStorage.getItem(XSHELL_MOUSE_KEY) !== "0";
    } catch {
      return true;
    }
  });
  const xshellMouseRef = useRef(xshellMouse);
  xshellMouseRef.current = xshellMouse;

  // 快捷命令栏
  const [quickBarOpen, setQuickBarOpen] = useState<boolean>(() => {
    try {
      return localStorage.getItem(QUICK_BAR_OPEN_KEY) !== "0";
    } catch {
      return true;
    }
  });
  const [quickCommands, setQuickCommands] = useState<QuickCommand[]>(loadQuickCommands);
  const [addingCmd, setAddingCmd] = useState(false);
  const [newCmdLabel, setNewCmdLabel] = useState("");
  const [newCmdText, setNewCmdText] = useState("");
  const [newCmdEnter, setNewCmdEnter] = useState(true);

  // 终端内搜索
  const [searchOpen, setSearchOpen] = useState(false);
  const [searchQuery, setSearchQuery] = useState("");
  const [searchMatches, setSearchMatches] = useState<Array<{ line: number; col: number }>>([]);
  const [searchIndex, setSearchIndex] = useState(-1);
  const searchInputRef = useRef<HTMLInputElement>(null);

  // 右键菜单
  const [contextMenu, setContextMenu] = useState<{ x: number; y: number } | null>(null);

  const localFiles = useRef<string[]>([]);
  const output = useRef("");
  // 文件管理已拆分为独立 XFTP 窗口；此处保留上传句柄供 AI 模式使用，不后台轮询目录。
  const files = useTerminalFiles(serverId, false);
  const agent = useTerminalAgent({ serverId, status, output, files, localFiles });
  const inputQueue = useRef<ReturnType<typeof createTerminalInputQueue>>();
  if (!inputQueue.current) {
    inputQueue.current = createTerminalInputQueue((data) => ipc.serverTerminal("write", serverId, { data }));
  }
  const call = <T,>(action: string, extra: Record<string, unknown> = {}) =>
    action === "write"
      ? (inputQueue.current!(String(extra.data ?? "")) as Promise<T>)
      : ipc.serverTerminal<T>(action, serverId, extra);

  const theme = TERMINAL_THEMES[themeKey];
  const isLight = Boolean(theme.light);

  // 拉取服务器信息
  useEffect(() => {
    let dead = false;
    void ipc
      .serverTerminal<ServerConnection>("server_info", serverId)
      .then((info) => {
        if (!dead) setServer(info);
      })
      .catch(() => {});
    return () => {
      dead = true;
    };
  }, [serverId]);

  // 在线计时器
  useEffect(() => {
    if (status === "connected") {
      setConnectedSince((cur) => cur ?? Date.now());
    } else {
      setConnectedSince(null);
      setUptimeSec(0);
    }
  }, [status]);

  useEffect(() => {
    if (!connectedSince) return;
    const tick = () => setUptimeSec(Math.floor((Date.now() - connectedSince) / 1000));
    tick();
    const id = window.setInterval(tick, 1000);
    return () => window.clearInterval(id);
  }, [connectedSince]);

  useEffect(() => {
    if (!notice) return;
    const t = window.setTimeout(() => setNotice(""), 2600);
    return () => window.clearTimeout(t);
  }, [notice]);

  // 持久化偏好
  useEffect(() => {
    try {
      localStorage.setItem(FONT_SIZE_KEY, String(fontSize));
      localStorage.setItem(THEME_KEY, themeKey);
      localStorage.setItem(XSHELL_MOUSE_KEY, xshellMouse ? "1" : "0");
      localStorage.setItem(QUICK_BAR_OPEN_KEY, quickBarOpen ? "1" : "0");
      localStorage.setItem(QUICK_CMD_KEY, JSON.stringify(quickCommands));
    } catch {
      /* ignore */
    }
  }, [fontSize, themeKey, xshellMouse, quickBarOpen, quickCommands]);

  // 应用字号与主题变化
  useEffect(() => {
    const term = terminal.current;
    if (!term) return;
    term.options.fontSize = fontSize;
    term.options.theme = theme.xterm;
    requestAnimationFrame(() => {
      if (!aiModeRef.current && container.current?.clientWidth && container.current?.clientHeight) {
        fitAddon.current?.fit();
        setDims({ cols: term.cols, rows: term.rows });
        void call("resize", { cols: term.cols, rows: term.rows }).catch(() => {});
      }
    });
  }, [fontSize, themeKey]);

  // 关闭右键菜单
  useEffect(() => {
    if (!contextMenu) return;
    const close = () => setContextMenu(null);
    window.addEventListener("click", close);
    window.addEventListener("blur", close);
    return () => {
      window.removeEventListener("click", close);
      window.removeEventListener("blur", close);
    };
  }, [contextMenu]);

  // 窗口最大化监听
  useEffect(() => {
    let dead = false;
    let sequence = 0;
    const win = getCurrentWindow();
    const update = async () => {
      const version = ++sequence;
      try {
        const value = await win.isMaximized();
        if (!dead && version === sequence) setMaximized(value);
      } catch (e) {
        if (!dead) setError(String(e));
      }
    };
    void update();
    const listener = win.onResized(() => {
      void update();
    });
    return () => {
      dead = true;
      void listener.then((unlisten) => unlisten()).catch(() => {});
    };
  }, []);

  // 全局快捷键：Ctrl+Shift+F 搜索、Ctrl+=/Ctrl+-/Ctrl+0 缩放字体
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.ctrlKey && e.shiftKey && (e.key === "F" || e.key === "f")) {
        if (!aiModeRef.current) {
          e.preventDefault();
          setSearchOpen(true);
          setTimeout(() => searchInputRef.current?.focus(), 20);
        }
      } else if (e.ctrlKey && !e.altKey && !e.shiftKey) {
        if (e.key === "=" || e.key === "+") {
          e.preventDefault();
          setFontSize((s) => Math.min(24, s + 1));
        } else if (e.key === "-") {
          e.preventDefault();
          setFontSize((s) => Math.max(11, s - 1));
        } else if (e.key === "0") {
          e.preventDefault();
          setFontSize(14);
        }
      } else if (e.key === "Escape" && searchOpen) {
        setSearchOpen(false);
        terminal.current?.focus();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [searchOpen]);

  const toggleMaximize = async () => {
    if (windowBusy) return;
    setWindowBusy(true);
    try {
      const win = getCurrentWindow();
      await win.toggleMaximize();
      setMaximized(await win.isMaximized());
    } catch (e) {
      setError(String(e));
    } finally {
      setWindowBusy(false);
    }
  };

  const openSftpWindow = async () => {
    setError("");
    try {
      await ipc.serverSftp("open", serverId);
    } catch (e) {
      setError(String(e));
    }
  };

  const pickLocalFilesForAi = async () => {
    try {
      const result = await open({ multiple: true, directory: false, title: "选择供 AI 上传的本机文件" });
      const paths = typeof result === "string" ? [result] : result;
      if (!paths?.length) return;
      localFiles.current = [...new Set([...localFiles.current, ...paths])].slice(-50);
      setNotice(`已向 AI 提供 ${paths.length} 个本机文件路径，可在输入框说明目标位置`);
    } catch (e) {
      setError(String(e));
    }
  };

  const pasteClipboard = async () => {
    if (aiModeRef.current || switchingRef.current || status !== "connected") return;
    try {
      const text = await navigator.clipboard.readText();
      if (!text) return;
      const normalized = text.replace(/\r\n/g, "\r").replace(/\n/g, "\r");
      await call("write", { data: normalized });
      terminal.current?.focus();
    } catch (e) {
      setError(`粘贴失败：${String(e)}`);
    }
  };

  const copySelection = async (clearAfter = false) => {
    const term = terminal.current;
    if (!term || !term.hasSelection()) return false;
    const text = term.getSelection();
    if (!text) return false;
    try {
      await navigator.clipboard.writeText(text);
      if (clearAfter) term.clearSelection();
      setNotice("已复制选中文本");
      return true;
    } catch {
      return false;
    }
  };

  const sendQuickCommand = (cmd: QuickCommand) => {
    if (status !== "connected" || aiModeRef.current || switchingRef.current) return;
    const payload = cmd.autoEnter ? `${cmd.command}\r` : cmd.command;
    void call("write", { data: payload }).catch((e) => setError(String(e)));
    terminal.current?.focus();
  };

  const connect = async () => {
    setError("");
    setStatus("connecting");
    setCompletionStatus("checking");
    try {
      await call("connect", { cols: terminal.current?.cols, rows: terminal.current?.rows });
    } catch (e) {
      setError(String(e));
      setStatus("disconnected");
    }
  };

  const switchMode = async () => {
    if (switchingRef.current) return;
    switchingRef.current = true;
    setSwitching(true);
    setError("");
    try {
      if (!aiModeRef.current) {
        if (status === "connected") await call("write", { data: "\u0003\r" });
        aiModeRef.current = true;
        setAiMode(true);
        output.current = "";
      } else {
        await agent.stop(false);
        if (status === "connected") await call("write", { data: "\u0003" }).catch((e) => setError(String(e)));
        await new Promise((resolve) => setTimeout(resolve, 250));
        terminal.current?.reset();
        output.current = "";
        aiModeRef.current = false;
        setAiMode(false);
      }
    } catch (e) {
      setError(String(e));
    } finally {
      switchingRef.current = false;
      setSwitching(false);
      if (!aiModeRef.current && status === "connected") {
        void call("write", { data: "\r" }).catch((e) => setError(String(e)));
      }
    }
  };

  // 搜索终端缓冲区
  const runSearch = (query: string, jumpTo = 0) => {
    const term = terminal.current;
    if (!term || !query.trim()) {
      setSearchMatches([]);
      setSearchIndex(-1);
      return;
    }
    const q = query.toLowerCase();
    const buf = term.buffer.active;
    const hits: Array<{ line: number; col: number }> = [];
    for (let i = 0; i < buf.length; i++) {
      const lineObj = buf.getLine(i);
      if (!lineObj) continue;
      const text = lineObj.translateToString(true);
      const lower = text.toLowerCase();
      let from = 0;
      while (true) {
        const idx = lower.indexOf(q, from);
        if (idx === -1) break;
        hits.push({ line: i, col: idx });
        from = idx + Math.max(1, q.length);
        if (hits.length >= 500) break;
      }
      if (hits.length >= 500) break;
    }
    setSearchMatches(hits);
    if (!hits.length) {
      setSearchIndex(-1);
      return;
    }
    const nextIdx = ((jumpTo % hits.length) + hits.length) % hits.length;
    setSearchIndex(nextIdx);
    const hit = hits[nextIdx];
    term.scrollToLine(Math.max(0, hit.line - Math.floor(term.rows / 3)));
    term.select(hit.col, hit.line, query.length);
  };

  const jumpSearch = (delta: number) => {
    if (!searchMatches.length) {
      runSearch(searchQuery, 0);
      return;
    }
    const term = terminal.current;
    if (!term) return;
    const nextIdx = (searchIndex + delta + searchMatches.length) % searchMatches.length;
    setSearchIndex(nextIdx);
    const hit = searchMatches[nextIdx];
    term.scrollToLine(Math.max(0, hit.line - Math.floor(term.rows / 3)));
    term.select(hit.col, hit.line, searchQuery.length);
  };

  useEffect(() => {
    let dead = false;
    let polling = false;
    const term = new Terminal({
      cursorBlink: true,
      cursorStyle: "bar",
      fontSize,
      lineHeight: 1.24,
      fontFamily: '"JetBrains Mono", "Cascadia Code", "Cascadia Mono", Consolas, "Microsoft YaHei", monospace',
      scrollback: 15000,
      rightClickSelectsWord: false,
      theme: TERMINAL_THEMES[themeKey].xterm,
    });
    const fit = new FitAddon();
    term.loadAddon(fit);
    term.open(container.current!);
    terminal.current = term;
    fitAddon.current = fit;

    const report = (e: unknown) => {
      if (!dead) setError(String(e));
    };

    // Xshell 智能键盘：Tab 补全 + 智能 Ctrl+C / Ctrl+V + Ctrl+Shift+C/V
    term.attachCustomKeyEventHandler((event) => {
      const tabData = terminalTabSequence(event);
      if (tabData !== undefined) {
        event.preventDefault();
        event.stopPropagation();
        lastTab.current = Date.now();
        setCompletionHint("");
        if (!aiModeRef.current && !switchingRef.current) void call("write", { data: tabData }).catch(report);
        return false;
      }

      if (event.type === "keydown" && event.ctrlKey && !event.altKey) {
        const key = event.key.toLowerCase();
        // Ctrl+Shift+C 或 有选区时的 Ctrl+C -> 复制
        if (key === "c" && (event.shiftKey || term.hasSelection())) {
          if (term.hasSelection()) {
            event.preventDefault();
            const sel = term.getSelection();
            if (sel) {
              void navigator.clipboard.writeText(sel).then(() => {
                term.clearSelection();
                if (!dead) setNotice("已复制选中文本");
              });
            }
            return false;
          }
          if (event.shiftKey) return false;
        }
        // Ctrl+V 或 Ctrl+Shift+V -> 粘贴
        if (key === "v") {
          event.preventDefault();
          void navigator.clipboard.readText().then((text) => {
            if (!text || aiModeRef.current || switchingRef.current) return;
            const normalized = text.replace(/\r\n/g, "\r").replace(/\n/g, "\r");
            void call("write", { data: normalized }).catch(report);
          });
          return false;
        }
        // Ctrl+Shift+F -> 交由全局搜索处理
        if (key === "f" && event.shiftKey) {
          return false;
        }
      }
      return true;
    });

    // Xshell 选中自动复制（在鼠标抬起时复制，避免拖拽过程高频触发）
    const hostEl = container.current!;
    const onMouseUp = () => {
      if (!xshellMouseRef.current || aiModeRef.current) return;
      if (term.hasSelection()) {
        const sel = term.getSelection();
        if (sel) {
          void navigator.clipboard.writeText(sel).then(() => {
            if (!dead) setNotice("已自动复制选中内容");
          });
        }
      }
    };
    hostEl.addEventListener("mouseup", onMouseUp);

    const resize = () => {
      if (aiModeRef.current || !container.current?.clientWidth || !container.current?.clientHeight) return;
      fit.fit();
      setDims({ cols: term.cols, rows: term.rows });
      void call("resize", { cols: term.cols, rows: term.rows }).catch(() => {});
    };
    resize();
    const observer = new ResizeObserver(resize);
    observer.observe(container.current!);

    const decoder = new TextDecoder();
    const bell = term.onBell(() => {
      if (!aiModeRef.current && term.buffer.active.type === "normal" && Date.now() - lastTab.current < 1500) {
        setCompletionHint("服务器没有给出唯一匹配，可再按 Tab 查看候选；也可能没有匹配项。");
      }
    });
    const input = term.onData((data) => {
      if (data === "\t") lastTab.current = Date.now();
      else {
        lastTab.current = 0;
        setCompletionHint("");
      }
      if (!aiModeRef.current && !switchingRef.current) void call("write", { data }).catch(report);
    });

    let pollReady = false;
    void connect().finally(() => {
      pollReady = true;
    });
    term.focus();

    const timer = window.setInterval(async () => {
      if (polling || !pollReady) return;
      polling = true;
      try {
        const result = await call<{ status: string; error: string | null; completion?: string; output: number[] }>("poll");
        if (!dead) {
          setStatus(result.status);
          setCompletionStatus(result.completion || "unknown");
          if (result.error) setError(result.error);
          if (result.output.length) {
            const bytes = new Uint8Array(result.output);
            output.current = (output.current + decoder.decode(bytes, { stream: true })).slice(-48000);
            if (!aiModeRef.current && !switchingRef.current) term.write(bytes);
          }
        }
      } catch (e) {
        report(e);
      } finally {
        polling = false;
      }
    }, 60);

    return () => {
      dead = true;
      clearInterval(timer);
      hostEl.removeEventListener("mouseup", onMouseUp);
      observer.disconnect();
      input.dispose();
      bell.dispose();
      term.dispose();
      terminal.current = undefined;
      fitAddon.current = undefined;
    };
  }, [serverId]);

  useEffect(() => {
    if (aiMode) return;
    const frame = requestAnimationFrame(() => {
      if (container.current?.clientWidth && container.current?.clientHeight) {
        fitAddon.current?.fit();
        if (terminal.current) setDims({ cols: terminal.current.cols, rows: terminal.current.rows });
      }
      terminal.current?.focus();
    });
    return () => cancelAnimationFrame(frame);
  }, [aiMode, quickBarOpen, searchOpen]);

  const handleTerminalContextMenu = (e: React.MouseEvent) => {
    e.preventDefault();
    if (aiMode) return;
    // Xshell 鼠标模式：右键直接粘贴（如有选区则先复制）；按住 Shift+右键 弹出菜单
    if (xshellMouse && !e.shiftKey) {
      if (terminal.current?.hasSelection()) {
        void copySelection(true);
      } else {
        void pasteClipboard();
      }
      return;
    }
    const menuW = 190;
    const menuH = 260;
    setContextMenu({
      x: Math.min(e.clientX, window.innerWidth - menuW - 8),
      y: Math.min(e.clientY, window.innerHeight - menuH - 8),
    });
  };

  const sshCmdText = useMemo(() => {
    if (!server) return "";
    return server.port === 22
      ? `ssh ${server.username}@${server.host}`
      : `ssh ${server.username}@${server.host} -p ${server.port}`;
  }, [server]);

  const chromeBtn = isLight
    ? "inline-flex items-center gap-1.5 rounded-md border border-[#d5dce6] bg-white px-2.5 py-1 text-xs text-slate-700 hover:bg-[#fff3df] hover:border-[#dfa658] hover:text-[#7c3f12] disabled:opacity-40 transition"
    : "inline-flex items-center gap-1.5 rounded-md border border-slate-700/80 bg-slate-800/70 px-2.5 py-1 text-xs text-slate-200 hover:bg-slate-700/80 hover:border-amber-400/50 hover:text-amber-200 disabled:opacity-40 transition";

  const chromeBtnActive = isLight
    ? "inline-flex items-center gap-1.5 rounded-md border border-[#bc5228] bg-[#fff3df] px-2.5 py-1 text-xs font-medium text-[#92400e] transition"
    : "inline-flex items-center gap-1.5 rounded-md border border-amber-400/70 bg-amber-500/20 px-2.5 py-1 text-xs font-medium text-amber-200 transition";

  return (
    <div
      className={`h-screen flex flex-col ${isLight ? "text-slate-800" : "text-slate-200"}`}
      style={{ backgroundColor: theme.surface }}
    >
      {/* 顶部 Xshell 风格会话头栏 */}
      <header
        className="shrink-0 flex flex-wrap items-center justify-between gap-2 px-3.5 py-2 text-xs select-none"
        style={{ backgroundColor: theme.chrome, borderBottom: `1px solid ${theme.border}` }}
      >
        <div className="flex items-center gap-2.5 min-w-0">
          <span
            className={`inline-block h-2.5 w-2.5 shrink-0 rounded-full ${
              status === "connected"
                ? "bg-emerald-400 shadow-[0_0_8px_rgba(52,211,153,0.6)]"
                : status === "connecting"
                  ? "bg-amber-400 animate-pulse"
                  : "bg-rose-500"
            }`}
            title={status === "connected" ? "已连接" : status === "connecting" ? "连接中…" : "已断开"}
          />
          <span className="font-semibold text-sm truncate max-w-[220px]" title={server?.name}>
            {server?.name || "SSH 终端"}
          </span>
          {server && (
            <button
              type="button"
              onClick={() => {
                void navigator.clipboard.writeText(sshCmdText);
                setNotice(`已复制：${sshCmdText}`);
              }}
              className={`hidden md:inline-flex items-center gap-1.5 rounded-md px-2 py-0.5 font-mono text-[11px] transition ${
                isLight
                  ? "bg-white border border-[#d8dee6] text-slate-600 hover:border-[#bc5228]"
                  : "bg-black/30 border border-slate-700/80 text-slate-300 hover:border-amber-400/60"
              }`}
              title="点击复制 SSH 连接命令"
            >
              <span>
                {server.username}@{server.host}:{server.port}
              </span>
              <Icon name="copy" className="w-3 h-3 opacity-70" />
            </button>
          )}
          {server?.group && (
            <span
              className={`hidden xl:inline rounded px-1.5 py-0.5 text-[11px] ${
                isLight ? "bg-[#fff3df] text-[#92400e]" : "bg-amber-500/15 text-amber-300"
              }`}
            >
              {server.group}
            </span>
          )}
          {status === "connected" && (
            <span className={`hidden lg:inline font-mono text-[11px] tabular-nums ${isLight ? "text-emerald-700" : "text-emerald-400/90"}`}>
              {formatDuration(uptimeSec)}
            </span>
          )}
          {aiMode && (
            <span className="rounded bg-sky-500/20 px-1.5 py-0.5 text-[11px] font-medium text-sky-300">
              AI 协同模式
            </span>
          )}
        </div>

        {/* 右侧清晰带文案的工具组 */}
        <div className="flex flex-wrap items-center gap-1.5">
          {aiMode && (
            <button type="button" className={chromeBtn} onClick={() => void pickLocalFilesForAi()} title="选择本机文件供 AI 上传">
              <Icon name="upload" className="w-3.5 h-3.5" />
              选本机文件
            </button>
          )}
          <button
            type="button"
            className={chromeBtn}
            onClick={() => void openSftpWindow()}
            title="打开该服务器的 XFTP 左右双栏文件管理窗口"
          >
            <Icon name="files" className="w-3.5 h-3.5 text-emerald-400" />
            XFTP 文件
          </button>
          <button
            type="button"
            disabled={switching}
            className={aiMode ? chromeBtnActive : chromeBtn}
            aria-pressed={aiMode}
            onClick={() => void switchMode()}
            title={aiMode ? "退出 AI 模式，返回交互终端" : "切换到 AI 协同操作模式"}
          >
            <Icon name="ai" className="w-3.5 h-3.5" />
            {switching ? "切换中…" : aiMode ? "返回终端" : "AI 助手"}
          </button>

          {!aiMode && (
            <>
              <button
                type="button"
                className={quickBarOpen ? chromeBtnActive : chromeBtn}
                onClick={() => setQuickBarOpen((v) => !v)}
                title="显示 / 隐藏底部 Xshell 快捷命令栏"
              >
                <Icon name="command" className="w-3.5 h-3.5" />
                快捷命令
              </button>
              <button
                type="button"
                className={searchOpen ? chromeBtnActive : chromeBtn}
                onClick={() => {
                  setSearchOpen((v) => {
                    const next = !v;
                    if (next) setTimeout(() => searchInputRef.current?.focus(), 20);
                    return next;
                  });
                }}
                title="在终端缓冲区搜索 (Ctrl+Shift+F)"
              >
                <Icon name="search" className="w-3.5 h-3.5" />
              </button>

              {/* 字号调节 */}
              <div
                className={`inline-flex items-center rounded-md border ${
                  isLight ? "border-[#d5dce6] bg-white" : "border-slate-700/80 bg-slate-800/70"
                }`}
              >
                <button
                  type="button"
                  className="px-1.5 py-1 text-[11px] hover:text-amber-400 disabled:opacity-40"
                  disabled={fontSize <= 11}
                  onClick={() => setFontSize((s) => Math.max(11, s - 1))}
                  title="缩小字号 (Ctrl -)"
                >
                  A-
                </button>
                <span className="px-1 font-mono text-[11px] opacity-70 tabular-nums">{fontSize}</span>
                <button
                  type="button"
                  className="px-1.5 py-1 text-[11px] hover:text-amber-400 disabled:opacity-40"
                  disabled={fontSize >= 24}
                  onClick={() => setFontSize((s) => Math.min(24, s + 1))}
                  title="放大字号 (Ctrl +)"
                >
                  A+
                </button>
              </div>

              {/* 配色方案选择 */}
              <select
                aria-label="终端配色方案"
                value={themeKey}
                onChange={(e) => setThemeKey(e.target.value as ThemeKey)}
                className={`rounded-md border px-2 py-1 text-xs focus:outline-none ${
                  isLight
                    ? "border-[#d5dce6] bg-white text-slate-700"
                    : "border-slate-700/80 bg-slate-800/90 text-slate-200"
                }`}
                title="切换终端配色主题"
              >
                {(Object.keys(TERMINAL_THEMES) as ThemeKey[]).map((k) => (
                  <option key={k} value={k}>
                    {TERMINAL_THEMES[k].name}
                  </option>
                ))}
              </select>

              <button
                type="button"
                className={chromeBtn}
                onClick={() => {
                  terminal.current?.clear();
                  terminal.current?.focus();
                }}
                title="清屏"
              >
                <Icon name="clear" className="w-3.5 h-3.5" />
                清屏
              </button>
            </>
          )}

          {aiMode && (
            <button
              type="button"
              disabled={agent.busy || !!agent.pending}
              className={chromeBtn}
              onClick={agent.clear}
              title="清空对话记录"
            >
              <Icon name="clear" className="w-3.5 h-3.5" />
              清空对话
            </button>
          )}

          {status === "disconnected" ? (
            <button
              type="button"
              disabled={switching}
              className="inline-flex items-center gap-1 rounded-md bg-[#bc5228] px-2.5 py-1 text-xs font-medium text-white hover:bg-[#a4451f] disabled:opacity-40 transition"
              onClick={() => void connect()}
              title="重新建立 SSH 连接"
            >
              <Icon name="refresh" className="w-3.5 h-3.5" />
              重连
            </button>
          ) : (
            <button
              type="button"
              disabled={switching}
              className={chromeBtn}
              onClick={() => {
                void agent
                  .stop(false)
                  .then(() => call("disconnect"))
                  .catch((e) => setError(String(e)));
              }}
              title="断开当前 SSH 连接"
            >
              <Icon name="plug" className="w-3.5 h-3.5 text-rose-400" />
              断开
            </button>
          )}

          <button
            type="button"
            disabled={windowBusy}
            className={chromeBtn}
            onClick={() => void toggleMaximize()}
            title={maximized ? "还原窗口" : "最大化窗口"}
          >
            <Icon name="maximize" className="w-3.5 h-3.5" />
          </button>
        </div>
      </header>

      {/* 终端内搜索条 (Ctrl+Shift+F) */}
      {!aiMode && searchOpen && (
        <div
          className="shrink-0 flex items-center justify-between gap-2 px-3.5 py-1.5 text-xs select-none"
          style={{ backgroundColor: theme.chrome, borderBottom: `1px solid ${theme.border}` }}
        >
          <div className="flex items-center gap-2 flex-1 max-w-lg">
            <Icon name="search" className="w-3.5 h-3.5 opacity-60" />
            <input
              ref={searchInputRef}
              value={searchQuery}
              onChange={(e) => {
                setSearchQuery(e.target.value);
                runSearch(e.target.value, 0);
              }}
              onKeyDown={(e) => {
                if (e.key === "Enter") {
                  e.preventDefault();
                  jumpSearch(e.shiftKey ? -1 : 1);
                } else if (e.key === "Escape") {
                  setSearchOpen(false);
                  terminal.current?.focus();
                }
              }}
              placeholder="在终端历史输出中查找…（Enter 下一个 / Shift+Enter 上一个）"
              className={`flex-1 rounded border px-2 py-1 text-xs focus:outline-none ${
                isLight
                  ? "border-[#d5dce6] bg-white text-slate-800 focus:border-[#bc5228]"
                  : "border-slate-700 bg-slate-900 text-slate-100 focus:border-amber-400"
              }`}
            />
            <span className="tabular-nums opacity-70 min-w-[56px] text-center">
              {searchQuery
                ? searchMatches.length > 0
                  ? `${searchIndex + 1} / ${searchMatches.length}`
                  : "无匹配"
                : ""}
            </span>
            <button type="button" className={chromeBtn} disabled={!searchMatches.length} onClick={() => jumpSearch(-1)}>
              上一个
            </button>
            <button type="button" className={chromeBtn} disabled={!searchMatches.length} onClick={() => jumpSearch(1)}>
              下一个
            </button>
          </div>
          <button
            type="button"
            className="opacity-70 hover:opacity-100"
            onClick={() => {
              setSearchOpen(false);
              terminal.current?.focus();
            }}
          >
            <Icon name="close" className="w-4 h-4" />
          </button>
        </div>
      )}

      {/* 断线重连提示条 */}
      {status === "disconnected" && (
        <div
          role="status"
          className="shrink-0 flex items-center justify-between gap-3 border-b border-amber-500/30 bg-amber-500/15 px-4 py-1.5 text-xs text-amber-200"
        >
          <span>SSH 会话已断开，可点击右侧按钮一键重连。</span>
          <button
            disabled={switching}
            className="shrink-0 rounded bg-[#bc5228] px-3 py-1 text-xs font-medium text-white hover:bg-[#a4451f] disabled:opacity-40"
            onClick={() => void connect()}
          >
            重新连接
          </button>
        </div>
      )}

      {error && (
        <div
          role="alert"
          className="shrink-0 flex items-center justify-between gap-2 max-h-24 overflow-auto border-b border-rose-500/30 bg-rose-950/50 px-4 py-1.5 text-xs text-rose-200 whitespace-pre-wrap break-all"
        >
          <span>{error}</span>
          <button type="button" className="shrink-0 hover:text-white" onClick={() => setError("")}>
            <Icon name="close" className="w-3.5 h-3.5" />
          </button>
        </div>
      )}

      {/* 主体：终端画布 / AI 对话 */}
      <div className="relative flex flex-1 min-h-0 flex-col overflow-hidden">
        <div
          ref={container}
          aria-hidden={aiMode}
          onContextMenu={handleTerminalContextMenu}
          className={aiMode ? "hidden" : "flex-1 min-h-0 px-2.5 py-2"}
        />
        {aiMode && <ServerTerminalChat agent={agent} connected={status === "connected" && !switching} />}
      </div>

      {!aiMode && completionHint && (
        <p
          role="status"
          className="shrink-0 px-3.5 py-1 text-xs text-amber-300"
          style={{ backgroundColor: theme.chrome, borderTop: `1px solid ${theme.border}` }}
        >
          {completionHint}
        </p>
      )}

      {/* Xshell 风格底部快捷命令栏 */}
      {!aiMode && quickBarOpen && (
        <div
          className="shrink-0 flex flex-wrap items-center gap-1.5 px-3 py-1.5 text-xs select-none"
          style={{ backgroundColor: theme.chrome, borderTop: `1px solid ${theme.border}` }}
        >
          <span className="text-[11px] opacity-60 mr-1">快捷命令:</span>
          {quickCommands.map((cmd) => (
            <div key={cmd.id} className="group inline-flex items-center">
              <button
                type="button"
                disabled={status !== "connected"}
                onClick={() => sendQuickCommand(cmd)}
                title={`${cmd.command}${cmd.autoEnter ? " (点击自动回车执行)" : " (仅输入不回车)"}`}
                className={`rounded-md border px-2 py-0.5 text-[11px] font-mono transition disabled:opacity-40 ${
                  isLight
                    ? "border-[#d5dce6] bg-white text-slate-700 hover:border-[#bc5228] hover:bg-[#fff3df]"
                    : "border-slate-700 bg-slate-800/80 text-slate-200 hover:border-amber-400/60 hover:text-amber-200"
                }`}
              >
                {cmd.label}
              </button>
              <button
                type="button"
                onClick={() => setQuickCommands((prev) => prev.filter((x) => x.id !== cmd.id))}
                title={`移除「${cmd.label}」`}
                className="ml-0.5 hidden group-hover:inline-flex items-center justify-center rounded px-1 text-[10px] text-rose-400 hover:bg-rose-500/20"
              >
                ×
              </button>
            </div>
          ))}

          {addingCmd ? (
            <form
              className="inline-flex flex-wrap items-center gap-1.5 ml-1"
              onSubmit={(e) => {
                e.preventDefault();
                if (!newCmdLabel.trim() || !newCmdText.trim()) return;
                setQuickCommands((prev) => [
                  ...prev,
                  {
                    id: `${Date.now()}`,
                    label: newCmdLabel.trim(),
                    command: newCmdText,
                    autoEnter: newCmdEnter,
                  },
                ]);
                setNewCmdLabel("");
                setNewCmdText("");
                setNewCmdEnter(true);
                setAddingCmd(false);
              }}
            >
              <input
                autoFocus
                placeholder="按钮名"
                value={newCmdLabel}
                onChange={(e) => setNewCmdLabel(e.target.value)}
                className={`w-20 rounded border px-1.5 py-0.5 text-[11px] focus:outline-none ${
                  isLight ? "border-[#d5dce6] bg-white" : "border-slate-600 bg-slate-900 text-slate-100"
                }`}
              />
              <input
                placeholder="Shell 命令，如 journalctl -u nginx -n 50"
                value={newCmdText}
                onChange={(e) => setNewCmdText(e.target.value)}
                className={`w-56 rounded border px-1.5 py-0.5 font-mono text-[11px] focus:outline-none ${
                  isLight ? "border-[#d5dce6] bg-white" : "border-slate-600 bg-slate-900 text-slate-100"
                }`}
              />
              <label className="inline-flex items-center gap-1 text-[11px] opacity-80">
                <input type="checkbox" checked={newCmdEnter} onChange={(e) => setNewCmdEnter(e.target.checked)} />
                回车
              </label>
              <button type="submit" className="rounded bg-[#bc5228] px-2 py-0.5 text-[11px] text-white">
                添加
              </button>
              <button
                type="button"
                className="text-[11px] opacity-70 hover:opacity-100"
                onClick={() => setAddingCmd(false)}
              >
                取消
              </button>
            </form>
          ) : (
            <button
              type="button"
              onClick={() => setAddingCmd(true)}
              className="rounded-md border border-dashed border-slate-500/60 px-2 py-0.5 text-[11px] opacity-75 hover:opacity-100 hover:border-amber-400"
              title="添加自定义快捷命令按钮"
            >
              + 自定义
            </button>
          )}
        </div>
      )}

      {/* 紧凑底部状态栏 */}
      <footer
        className="shrink-0 flex flex-wrap items-center justify-between gap-2 px-3.5 py-1 text-[11px] select-none"
        style={{ backgroundColor: theme.chrome, borderTop: `1px solid ${theme.border}` }}
      >
        <div className="flex items-center gap-3 min-w-0 truncate">
          {notice ? (
            <span className="font-medium text-amber-400">{notice}</span>
          ) : aiMode ? (
            <span className="opacity-70">
              AI 通过当前 SSH 会话执行操作；操作目标与结果会发送给已配置模型。
            </span>
          ) : (
            <>
              {status === "connected" && (
                <span className={completionInfo.enhanced ? "text-emerald-400" : "text-amber-400"}>
                  {completionInfo.label}
                </span>
              )}
              <button
                type="button"
                onClick={() => setXshellMouse((v) => !v)}
                className={`rounded px-1.5 py-0.5 transition ${
                  xshellMouse
                    ? isLight
                      ? "bg-[#fff3df] text-[#92400e]"
                      : "bg-amber-500/15 text-amber-300"
                    : "opacity-60 hover:opacity-100"
                }`}
                title="点击切换 Xshell 鼠标习惯（开启：选中即复制、右键粘贴、Shift+右键菜单；关闭：右键弹出菜单）"
              >
                {xshellMouse ? "Xshell 鼠标：选中复制 / 右键粘贴" : "右键菜单模式"}
              </button>
            </>
          )}
        </div>
        <div className="flex items-center gap-3 shrink-0 opacity-70 font-mono tabular-nums">
          {!aiMode && dims.cols > 0 && (
            <span>
              {dims.cols}×{dims.rows}
            </span>
          )}
          <span className="hidden sm:inline font-sans">
            Ctrl+C 智能复制/中断 · Ctrl+V 粘贴 · Ctrl+Shift+F 查找 · Ctrl± 缩放
          </span>
        </div>
      </footer>

      {/* 终端右键菜单（关闭 Xshell 鼠标模式 或 Shift+右键 时显示） */}
      {contextMenu && (
        <div
          className={`${isLight ? "wk-context-menu" : "wk-context-menu-dark"} fixed z-50`}
          style={{ left: contextMenu.x, top: contextMenu.y }}
          onClick={(e) => e.stopPropagation()}
        >
          <button
            type="button"
            disabled={!terminal.current?.hasSelection()}
            onClick={() => {
              setContextMenu(null);
              void copySelection(true);
            }}
          >
            <span>复制选区</span>
            <span className="text-[10px] opacity-60">Ctrl+Shift+C</span>
          </button>
          <button
            type="button"
            disabled={status !== "connected"}
            onClick={() => {
              setContextMenu(null);
              void pasteClipboard();
            }}
          >
            <span>粘贴</span>
            <span className="text-[10px] opacity-60">Ctrl+V</span>
          </button>
          <button
            type="button"
            onClick={() => {
              setContextMenu(null);
              terminal.current?.selectAll();
            }}
          >
            <span>全选缓冲区</span>
          </button>
          <div className={`my-1 border-t ${isLight ? "border-[#edf0f4]" : "border-slate-700"}`} />
          <button
            type="button"
            disabled={status !== "connected"}
            onClick={() => {
              setContextMenu(null);
              void call("write", { data: "\u0003" }).catch((e) => setError(String(e)));
              terminal.current?.focus();
            }}
          >
            <span>发送中断信号 (Ctrl+C)</span>
          </button>
          <button
            type="button"
            onClick={() => {
              setContextMenu(null);
              setSearchOpen(true);
              setTimeout(() => searchInputRef.current?.focus(), 20);
            }}
          >
            <span>查找输出…</span>
            <span className="text-[10px] opacity-60">Ctrl+Shift+F</span>
          </button>
          <button
            type="button"
            onClick={() => {
              setContextMenu(null);
              terminal.current?.clear();
              terminal.current?.focus();
            }}
          >
            <span>清屏</span>
          </button>
          <div className={`my-1 border-t ${isLight ? "border-[#edf0f4]" : "border-slate-700"}`} />
          <button
            type="button"
            onClick={() => {
              setContextMenu(null);
              setXshellMouse((v) => !v);
            }}
          >
            <span>{xshellMouse ? "切换为右键菜单模式" : "开启选中复制/右键粘贴"}</span>
          </button>
        </div>
      )}
    </div>
  );
}
