// 拾光插件界面 SDK。插件页面里这样引入：
//   <link rel="stylesheet" href="/__sdk/theme.css">
//   <script src="/__sdk/sdk.js"></script>
// 页面运行在隔离的 iframe 里，不能直接访问 IPC、本机文件或网络；一切经宿主转发并检查权限。
(function () {
  const pending = new Map();
  const listeners = new Map();
  let seq = 0;
  let info = null;
  let readyResolve;
  const ready = new Promise((r) => (readyResolve = r));

  function call(method, params) {
    const id = ++seq;
    return new Promise((resolve, reject) => {
      pending.set(id, { resolve, reject });
      window.parent.postMessage({ __sg: true, type: "call", id, method, params }, "*");
    });
  }

  window.addEventListener("message", (event) => {
    if (event.source !== window.parent) return;
    const msg = event.data;
    if (!msg || msg.__sg !== true) return;
    if (msg.type === "result") {
      const p = pending.get(msg.id);
      if (!p) return;
      pending.delete(msg.id);
      if (msg.error) p.reject(new Error(msg.error));
      else p.resolve(msg.value);
    } else if (msg.type === "init") {
      info = msg.info;
      applyTheme(msg.theme);
      readyResolve(info);
    } else if (msg.type === "event") {
      (listeners.get(msg.name) || []).forEach((cb) => {
        try { cb(msg.payload); } catch (e) { console.error(e); }
      });
    } else if (msg.type === "theme") {
      applyTheme(msg.theme);
    }
  });

  function applyTheme(theme) {
    if (!theme) return;
    for (const [k, v] of Object.entries(theme)) document.documentElement.style.setProperty(k, v);
  }

  // 内容高度变化时通知宿主，iframe 自动撑开。
  const reportSize = () => window.parent.postMessage({ __sg: true, type: "resize", height: document.documentElement.scrollHeight }, "*");
  new ResizeObserver(reportSize).observe(document.documentElement);

  // 运行时诊断：自动把 JS 报错、CSP 拦截、console.error 和 DOM 渲染摘要回传宿主，方便排查界面问题。
  const sendDiag = (payload) => {
    try {
      window.parent.postMessage({ __sg: true, type: "diag", payload }, "*");
    } catch (_) {}
  };
  const clip = (s, n) => String(s == null ? "" : s).slice(0, n || 320);

  window.addEventListener("error", (ev) => {
    if (ev && ev.target && ev.target !== window && ev.target.tagName) {
      const tag = String(ev.target.tagName).toLowerCase();
      const src = ev.target.currentSrc || ev.target.src || ev.target.href || "";
      sendDiag({ kind: "resource_error", tag, src: clip(src, 240) });
      return;
    }
    sendDiag({
      kind: "js_error",
      message: clip(ev && ev.message, 320),
      source: clip(ev && ev.filename, 200),
      line: ev && ev.lineno,
      col: ev && ev.colno,
    });
  }, true);

  window.addEventListener("unhandledrejection", (ev) => {
    const r = ev && ev.reason;
    sendDiag({
      kind: "unhandled_rejection",
      message: clip(r && (r.stack || r.message || r), 360),
    });
  });

  document.addEventListener("securitypolicyviolation", (ev) => {
    sendDiag({
      kind: "csp_violation",
      directive: clip(ev.violatedDirective || ev.effectiveDirective, 120),
      blocked_uri: clip(ev.blockedURI, 240),
      source: clip(ev.sourceFile, 160),
      line: ev.lineNumber,
    });
  });

  const origConsoleError = console.error;
  console.error = function () {
    try {
      const msg = Array.from(arguments).map((a) => {
        if (a instanceof Error) return a.stack || a.message;
        if (typeof a === "object" && a !== null) {
          try { return JSON.stringify(a); } catch (_) { return String(a); }
        }
        return String(a);
      }).join(" ");
      sendDiag({ kind: "console_error", message: clip(msg, 360) });
    } catch (_) {}
    return origConsoleError.apply(console, arguments);
  };

  const reportDomSummary = () => {
    try {
      const imgs = Array.from(document.querySelectorAll("img"));
      const broken = imgs.filter((img) => img.complete && img.naturalWidth === 0);
      const text = (document.body && document.body.innerText ? document.body.innerText : "")
        .replace(/\s+/g, " ")
        .trim();
      sendDiag({
        kind: "dom",
        title: clip(document.title, 120),
        body_height: document.documentElement ? document.documentElement.scrollHeight : 0,
        element_count: document.querySelectorAll("*").length,
        total_images: imgs.length,
        broken_images: broken.length,
        broken_image_srcs: broken.slice(0, 5).map((img) => clip(img.currentSrc || img.src, 180)),
        text_preview: clip(text, 420),
      });
    } catch (_) {}
  };
  window.addEventListener("load", () => {
    setTimeout(reportDomSummary, 800);
    setTimeout(reportDomSummary, 2500);
  });

  window.shiguang = {
    /** 宿主就绪后返回 { pluginId, slot, item, params } */
    ready: () => ready,
    get info() { return info; },
    /** 调用本插件的工具，或 permissions 声明过的 tools:<name> */
    callTool: (name, args) => call("callTool", { name, args: args || {} }),
    /** 插件设置（按 settings schema，含默认值） */
    getSettings: () => call("getSettings", {}),
    saveSettings: (values) => call("saveSettings", { values }),
    /** 发一条消息给拾光（需要 chat 权限） */
    sendChat: (text) => call("sendChat", { text }),
    /** 用系统浏览器打开 http(s) 链接（需要 open_url 权限） */
    openUrl: (url) => call("openUrl", { url }),
    /** 打开本插件声明的独立窗口（ui.windows 的 route），query 形如 "id=1" */
    openWindow: (route, query) => call("openWindow", { route, query }),
    /** 页内提示 */
    toast: (text) => call("toast", { text }),
    /** 订阅宿主事件：plugins-changed，或本插件通过 sg 事件发出的 plugin:<id>:<name> */
    on: (name, cb) => {
      if (!listeners.has(name)) listeners.set(name, []);
      listeners.get(name).push(cb);
      call("subscribe", { name }).catch(() => {});
      return () => listeners.set(name, (listeners.get(name) || []).filter((x) => x !== cb));
    },
  };
  window.parent.postMessage({ __sg: true, type: "hello" }, "*");
})();
