import React, { useEffect, useRef, useState } from "react";
import { api, extractUrlLoginToken, getToken, getTokenExpiresAt, setToken, streamDirectChat } from "./api";

type TabKey = "chat" | "tasks" | "schedules" | "cli" | "sync";

interface Health {
  status: string;
  server_id: string;
  version: string;
  uptime_secs: number;
  memory_rss_kb: number | null;
  active_tasks: number;
  connected_devices: number;
}

interface ChatSession {
  id: string;
  title: string;
  updated_at: string;
  msg_count: number;
}

interface ChatMessage {
  id: number;
  role: string;
  content: string;
  reasoning?: string;
  created_at: string;
}

interface ServerTaskSummary {
  id: string;
  title: string;
  goal: string;
  origin_device_id: string;
  origin_session_id: number;
  status: string;
  question?: string;
  result?: string;
  updated_at: string;
}

interface ServerTaskDetail {
  task: ServerTaskSummary;
  messages: { id: number; role: string; content: string; created_at: string }[];
  checkpoint?: Record<string, unknown> | null;
}

interface ScheduledJob {
  id: string;
  name: string;
  description: string;
  prompt: string;
  cron_expr: string;
  timezone: string;
  execution_target: "server" | "local_device";
  target_device_id?: string | null;
  target_device_name?: string | null;
  enabled: boolean;
  run_count: number;
  last_run_at?: string | null;
  next_run_at?: string | null;
}

interface JobRunRecord {
  id: string;
  job_id: string;
  job_name: string;
  runner_type: string;
  device_id: string;
  status: string;
  summary: string;
  started_at: string;
  finished_at?: string | null;
}

interface CliSpec {
  id: string;
  name: string;
  binary: string;
  description: string;
  sync_to_server: boolean;
  install_strategy: string;
  auth_mode: string;
}

interface CliStatus {
  tool_id: string;
  host_kind: string;
  installed: boolean;
  version: string;
  auth_ok: boolean;
  message: string;
  checked_at: string;
}

interface DeviceInfo {
  device_id: string;
  device_name: string;
  platform: string;
  arch: string;
  online: boolean;
  last_seen_at: string;
}

export default function App() {
  const [authed, setAuthed] = useState(Boolean(getToken()));
  const [autoLoggingIn, setAutoLoggingIn] = useState(false);
  const [tokenExpiresAt, setTokenExpiresAt] = useState(getTokenExpiresAt());
  const [tokenInput, setTokenInput] = useState("");
  const [loginErr, setLoginErr] = useState("");
  const [tab, setTab] = useState<TabKey>("chat");
  const [health, setHealth] = useState<Health | null>(null);

  // Direct chat
  const [sessions, setSessions] = useState<ChatSession[]>([]);
  const [activeSession, setActiveSession] = useState<string>("");
  const [messages, setMessages] = useState<ChatMessage[]>([]);
  const [chatInput, setChatInput] = useState("");
  const [streaming, setStreaming] = useState(false);
  const [streamTool, setStreamTool] = useState("");

  // Delegated tasks
  const [tasks, setTasks] = useState<ServerTaskSummary[]>([]);
  const [selectedTask, setSelectedTask] = useState<ServerTaskDetail | null>(null);
  const [replyText, setReplyText] = useState("");

  // Schedules
  const [jobs, setJobs] = useState<ScheduledJob[]>([]);
  const [runs, setRuns] = useState<JobRunRecord[]>([]);

  // CLI
  const [cliSpecs, setCliSpecs] = useState<CliSpec[]>([]);
  const [cliStatuses, setCliStatuses] = useState<CliStatus[]>([]);
  const [cliBusy, setCliBusy] = useState<string>("");
  const [cliLog, setCliLog] = useState<string>("");

  // Sync & Devices
  const [syncSummary, setSyncSummary] = useState<{ latest_rev: number; counts: Record<string, number> } | null>(null);
  const [devices, setDevices] = useState<DeviceInfo[]>([]);

  const wsRef = useRef<WebSocket | null>(null);

  async function loginWithToken(rawToken: string) {
    setLoginErr("");
    const res = await api<{ session_token: string; expires_at?: string | null }>("/auth/web-login", {
      method: "POST",
      body: JSON.stringify({ token: rawToken.trim() }),
    });
    setToken(res.session_token, res.expires_at ?? null);
    setTokenExpiresAt(res.expires_at || "");
    setAuthed(true);
  }

  async function doLogin(e: React.FormEvent) {
    e.preventDefault();
    try {
      await loginWithToken(tokenInput);
    } catch (err: any) {
      setLoginErr(err?.message || "登录失败");
    }
  }

  // 支持带 #token=... 或 ?token=... 的免密链接自动登录（默认 24 小时有效）
  useEffect(() => {
    const urlToken = extractUrlLoginToken();
    if (!urlToken) return;
    setAutoLoggingIn(true);
    loginWithToken(urlToken)
      .catch((err: any) => {
        setToken("");
        setAuthed(false);
        setLoginErr(err?.message || "免密链接无效或已过期，请在拾光桌面端重新生成");
      })
      .finally(() => setAutoLoggingIn(false));
  }, []);

  async function refreshAll() {
    try {
      const [h, s, t, j, r, c, syn, dev] = await Promise.all([
        api<Health>("/health"),
        api<ChatSession[]>("/chat/sessions"),
        api<ServerTaskSummary[]>("/tasks"),
        api<ScheduledJob[]>("/schedules"),
        api<JobRunRecord[]>("/schedules/runs?limit=30"),
        api<{ specs: CliSpec[]; statuses: CliStatus[] }>("/cli/tools"),
        api<{ latest_rev: number; counts: Record<string, number> }>("/sync/summary"),
        api<DeviceInfo[]>("/devices"),
      ]);
      setHealth(h);
      setSessions(s);
      if (!activeSession && s.length > 0) setActiveSession(s[0].id);
      setTasks(t);
      setJobs(j);
      setRuns(r);
      setCliSpecs(c.specs);
      setCliStatuses(c.statuses);
      setSyncSummary(syn);
      setDevices(dev);
    } catch (err: any) {
      if (String(err?.message).includes("401")) {
        setToken("");
        setAuthed(false);
      }
    }
  }

  useEffect(() => {
    if (!authed) return;
    refreshAll();
    const proto = location.protocol === "https:" ? "wss:" : "ws:";
    const ws = new WebSocket(`${proto}//${location.host}/api/v1/ws?token=${encodeURIComponent(getToken())}`);
    wsRef.current = ws;
    ws.onmessage = () => {
      refreshAll();
    };
    const timer = setInterval(() => {
      api<Health>("/health").then(setHealth).catch(() => {});
    }, 15000);
    return () => {
      clearInterval(timer);
      ws.close();
    };
  }, [authed]);

  useEffect(() => {
    if (!authed || !activeSession) {
      setMessages([]);
      return;
    }
    api<ChatMessage[]>(`/chat/sessions/${encodeURIComponent(activeSession)}/messages`)
      .then(setMessages)
      .catch(() => {});
  }, [authed, activeSession]);

  async function handleNewSession() {
    const s = await api<ChatSession>("/chat/sessions", {
      method: "POST",
      body: JSON.stringify({}),
    });
    setSessions((prev) => [s, ...prev]);
    setActiveSession(s.id);
    setMessages([]);
  }

  async function handleSendChat(e: React.FormEvent) {
    e.preventDefault();
    if (!chatInput.trim() || streaming) return;
    let sid = activeSession;
    if (!sid) {
      const s = await api<ChatSession>("/chat/sessions", { method: "POST", body: JSON.stringify({}) });
      setSessions((prev) => [s, ...prev]);
      sid = s.id;
      setActiveSession(sid);
    }
    const text = chatInput.trim();
    setChatInput("");
    setStreaming(true);
    setStreamTool("");
    const now = new Date().toISOString();
    setMessages((prev) => [
      ...prev,
      { id: Date.now(), role: "user", content: text, created_at: now },
      { id: Date.now() + 1, role: "assistant", content: "", reasoning: "", created_at: now },
    ]);
    try {
      await streamDirectChat(sid, text, (ev) => {
        if (ev.type === "token" && ev.text) {
          setMessages((prev) => {
            const copy = [...prev];
            const last = copy[copy.length - 1];
            if (last) copy[copy.length - 1] = { ...last, content: last.content + ev.text };
            return copy;
          });
        } else if (ev.type === "tool") {
          setStreamTool(ev.status === "running" ? `正在调用工具: ${ev.name}...` : "");
        } else if (ev.type === "error") {
          setMessages((prev) => {
            const copy = [...prev];
            const last = copy[copy.length - 1];
            if (last) copy[copy.length - 1] = { ...last, content: `错误：${ev.message}` };
            return copy;
          });
        }
      });
    } catch (err: any) {
      setMessages((prev) => {
        const copy = [...prev];
        const last = copy[copy.length - 1];
        if (last) copy[copy.length - 1] = { ...last, content: `请求失败：${err?.message}` };
        return copy;
      });
    } finally {
      setStreaming(false);
      setStreamTool("");
      refreshAll();
    }
  }

  async function openTask(id: string) {
    const detail = await api<ServerTaskDetail>(`/tasks/${encodeURIComponent(id)}`);
    setSelectedTask(detail);
  }

  async function sendTaskReply(approve?: boolean) {
    if (!selectedTask) return;
    await api(`/tasks/${encodeURIComponent(selectedTask.task.id)}/reply`, {
      method: "POST",
      body: JSON.stringify({
        message: replyText.trim() || (approve ? "已同意继续执行" : "请按建议调整"),
        approve_checkpoint: approve,
      }),
    });
    setReplyText("");
    await openTask(selectedTask.task.id);
    await refreshAll();
  }

  async function handleInstallCli(id: string) {
    setCliBusy(id);
    setCliLog(`正在服务端安装 ${id}...`);
    try {
      const res = await api<{ success: boolean; stdout: string; stderr: string }>(`/cli/tools/${id}/install`, {
        method: "POST",
      });
      setCliLog(`${res.success ? "安装成功" : "安装未完全成功"}\n${res.stdout}\n${res.stderr}`.trim());
      await refreshAll();
    } catch (err: any) {
      setCliLog(`安装失败：${err?.message}`);
    } finally {
      setCliBusy("");
    }
  }

  async function handleProbeCli(id: string) {
    setCliBusy(id);
    try {
      await api(`/cli/tools/${id}/probe`, { method: "POST" });
      await refreshAll();
    } finally {
      setCliBusy("");
    }
  }

  if (!authed) {
    return (
      <div className="sg-login">
        <form className="sg-login-card" onSubmit={doLogin}>
          <div style={{ display: "flex", alignItems: "center", gap: 10, marginBottom: 14 }}>
            <div className="sg-brand-dot">拾</div>
            <div>
              <div style={{ fontWeight: 700, fontSize: 17 }}>拾光 · 服务端控制台</div>
              <div style={{ color: "var(--text-muted)", fontSize: 12 }}>
                {autoLoggingIn ? "正在通过免密链接自动登录..." : "可从拾光桌面端复制 24h 免密链接，或手动输入 Token 登录"}
              </div>
            </div>
          </div>
          <input
            type="password"
            className="sg-input"
            placeholder="sgweb_... / sg_... / sgdev_..."
            value={tokenInput}
            onChange={(e) => setTokenInput(e.target.value)}
            disabled={autoLoggingIn}
            autoFocus
          />
          {loginErr && <div style={{ color: "var(--red)", fontSize: 12, marginTop: 8 }}>{loginErr}</div>}
          <button className="sg-btn primary" style={{ width: "100%", marginTop: 14 }} type="submit" disabled={autoLoggingIn}>
            {autoLoggingIn ? "登录中..." : "进入控制台"}
          </button>
        </form>
      </div>
    );
  }

  const waitingCount = tasks.filter((t) => t.status === "waiting_peer").length;

  return (
    <div className="sg-shell">
      <aside className="sg-sidebar">
        <div className="sg-brand">
          <div className="sg-brand-dot">拾</div>
          <div>
            <div style={{ fontWeight: 700 }}>拾光服务端</div>
            <div style={{ fontSize: 11, color: "var(--text-muted)" }}>
              {health ? `v${health.version} · ${health.memory_rss_kb ? `${(health.memory_rss_kb / 1024).toFixed(1)} MB` : "低内存"}` : "连接中"}
            </div>
          </div>
        </div>
        <button className={`sg-nav-btn ${tab === "chat" ? "active" : ""}`} onClick={() => setTab("chat")}>
          <span>服务端对话</span>
        </button>
        <button className={`sg-nav-btn ${tab === "tasks" ? "active" : ""}`} onClick={() => setTab("tasks")}>
          <span>委托任务</span>
          {waitingCount > 0 && <span className="sg-badge amber">{waitingCount}</span>}
        </button>
        <button className={`sg-nav-btn ${tab === "schedules" ? "active" : ""}`} onClick={() => setTab("schedules")}>
          <span>定时任务</span>
          <span className="sg-badge">{jobs.length}</span>
        </button>
        <button className={`sg-nav-btn ${tab === "cli" ? "active" : ""}`} onClick={() => setTab("cli")}>
          <span>外部 CLI</span>
        </button>
        <button className={`sg-nav-btn ${tab === "sync" ? "active" : ""}`} onClick={() => setTab("sync")}>
          <span>同步与设备</span>
          <span className="sg-badge green">{devices.filter((d) => d.online).length}</span>
        </button>
        <div style={{ flex: 1 }} />
        {tokenExpiresAt && (
          <div style={{ fontSize: 11, color: "var(--text-muted)", padding: "4px 6px" }}>
            免密会话有效至<br />{new Date(tokenExpiresAt).toLocaleString()}
          </div>
        )}
        <button
          className="sg-btn"
          onClick={() => {
            setToken("");
            setTokenExpiresAt("");
            setAuthed(false);
          }}
        >
          退出登录
        </button>
      </aside>

      <main className="sg-main">
        <header className="sg-topbar">
          <div style={{ fontWeight: 600 }}>
            {tab === "chat" && "服务端 AI 直连对话（独立于桌面本地聊天）"}
            {tab === "tasks" && "桌面委托任务中心"}
            {tab === "schedules" && "双端定时任务（服务端 7×24 / 指定本机）"}
            {tab === "cli" && "外部 CLI 跨端同步与鉴权状态"}
            {tab === "sync" && "数据同步概览与设备管理"}
          </div>
          <div style={{ display: "flex", alignItems: "center", gap: 8 }}>
            {syncSummary && <span className="sg-badge blue">Rev #{syncSummary.latest_rev}</span>}
            <button className="sg-btn" onClick={refreshAll}>刷新</button>
          </div>
        </header>

        <div className="sg-body">
          {tab === "chat" && (
            <div className="sg-chat-layout">
              <div className="sg-chat-pane" style={{ padding: 10, gap: 6 }}>
                <button className="sg-btn primary" onClick={handleNewSession}>+ 新建服务端会话</button>
                <div style={{ overflowY: "auto", flex: 1, display: "flex", flexDirection: "column", gap: 4 }}>
                  {sessions.map((s) => (
                    <button
                      key={s.id}
                      className={`sg-nav-btn ${activeSession === s.id ? "active" : ""}`}
                      onClick={() => setActiveSession(s.id)}
                    >
                      <span style={{ overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }}>{s.title}</span>
                    </button>
                  ))}
                </div>
              </div>
              <div className="sg-chat-pane">
                <div className="sg-chat-msgs">
                  {messages.length === 0 && (
                    <div style={{ color: "var(--text-muted)", textAlign: "center", marginTop: 48 }}>
                      在这里可直接与服务端拾光交互，自动使用已同步的模型密钥、Skills 与外部 CLI。
                    </div>
                  )}
                  {messages.map((m) => (
                    <div key={m.id} className={`sg-bubble ${m.role === "user" ? "user" : "assistant"}`}>
                      {m.content || (streaming ? "思考中..." : "")}
                    </div>
                  ))}
                  {streamTool && <div className="sg-badge amber">{streamTool}</div>}
                </div>
                <form
                  onSubmit={handleSendChat}
                  style={{ display: "flex", gap: 8, padding: 12, borderTop: "1px solid var(--border)" }}
                >
                  <input
                    className="sg-input"
                    placeholder="发送消息给服务端拾光..."
                    value={chatInput}
                    onChange={(e) => setChatInput(e.target.value)}
                    disabled={streaming}
                  />
                  <button className="sg-btn primary" type="submit" disabled={streaming}>发送</button>
                </form>
              </div>
            </div>
          )}

          {tab === "tasks" && (
            <div style={{ display: "grid", gridTemplateColumns: selectedTask ? "1fr 1.2fr" : "1fr", gap: 16 }}>
              <div>
                {tasks.length === 0 && <div className="sg-card">暂无桌面委托任务。</div>}
                {tasks.map((t) => (
                  <div
                    key={t.id}
                    className="sg-card"
                    style={{ cursor: "pointer", borderColor: selectedTask?.task.id === t.id ? "var(--accent)" : undefined }}
                    onClick={() => openTask(t.id)}
                  >
                    <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center" }}>
                      <strong>{t.title}</strong>
                      <span className={`sg-badge ${t.status === "complete" ? "green" : t.status === "waiting_peer" ? "amber" : t.status === "error" ? "red" : "blue"}`}>
                        {t.status}
                      </span>
                    </div>
                    <div style={{ color: "var(--text-muted)", fontSize: 12, marginTop: 4 }}>
                      来源设备：{t.origin_device_id} · 会话 #{t.origin_session_id}
                    </div>
                    <div style={{ marginTop: 6 }}>{t.question || t.result || t.goal}</div>
                  </div>
                ))}
              </div>
              {selectedTask && (
                <div className="sg-card">
                  <div style={{ display: "flex", justifyContent: "space-between", marginBottom: 10 }}>
                    <strong>{selectedTask.task.title}</strong>
                    <button className="sg-btn" onClick={() => setSelectedTask(null)}>关闭</button>
                  </div>
                  <div style={{ maxHeight: 380, overflowY: "auto", display: "flex", flexDirection: "column", gap: 8 }}>
                    {selectedTask.messages.map((m) => (
                      <div key={m.id} style={{ background: "var(--surface-muted)", padding: 10, borderRadius: 8 }}>
                        <div style={{ fontSize: 11, color: "var(--text-muted)" }}>{m.role} · {m.created_at}</div>
                        <div style={{ whiteSpace: "pre-wrap" }}>{m.content}</div>
                      </div>
                    ))}
                  </div>
                  {(selectedTask.task.status === "waiting_peer" || selectedTask.task.status === "blocked") && (
                    <div style={{ marginTop: 12, display: "flex", flexDirection: "column", gap: 8 }}>
                      <textarea
                        className="sg-input"
                        rows={2}
                        placeholder="补充指示或审核意见..."
                        value={replyText}
                        onChange={(e) => setReplyText(e.target.value)}
                      />
                      <div style={{ display: "flex", gap: 8 }}>
                        <button className="sg-btn primary" onClick={() => sendTaskReply(true)}>批准并继续</button>
                        <button className="sg-btn" onClick={() => sendTaskReply(false)}>驳回/纠偏</button>
                      </div>
                    </div>
                  )}
                </div>
              )}
            </div>
          )}

          {tab === "schedules" && (
            <div>
              <div className="sg-grid">
                {jobs.map((j) => (
                  <div key={j.id} className="sg-card">
                    <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center" }}>
                      <strong>{j.name}</strong>
                      <span className={`sg-badge ${j.execution_target === "server" ? "blue" : "amber"}`}>
                        {j.execution_target === "server" ? "服务端 7×24" : `本机: ${j.target_device_name || j.target_device_id || "未绑定"}`}
                      </span>
                    </div>
                    <div style={{ fontSize: 12, color: "var(--text-muted)", marginTop: 4 }}>
                      Cron: <code>{j.cron_expr}</code> ({j.timezone}) · 已运行 {j.run_count} 次
                    </div>
                    <div style={{ marginTop: 6 }}>{j.prompt}</div>
                    {j.execution_target === "server" && (
                      <button
                        className="sg-btn"
                        style={{ marginTop: 10 }}
                        onClick={() => api(`/schedules/${j.id}/run`, { method: "POST" }).then(refreshAll)}
                      >
                        立即在服务端运行
                      </button>
                    )}
                  </div>
                ))}
              </div>
              <h3 style={{ marginTop: 20 }}>最近执行记录（双端汇总）</h3>
              {runs.map((r) => (
                <div key={r.id} className="sg-card">
                  <div style={{ display: "flex", justifyContent: "space-between" }}>
                    <strong>{r.job_name || r.job_id}</strong>
                    <div style={{ display: "flex", gap: 6 }}>
                      <span className="sg-badge">{r.runner_type === "server" ? "服务端" : `本机 ${r.device_id}`}</span>
                      <span className={`sg-badge ${r.status === "success" ? "green" : r.status === "error" ? "red" : "blue"}`}>
                        {r.status}
                      </span>
                    </div>
                  </div>
                  <div style={{ fontSize: 12, color: "var(--text-muted)", marginTop: 4 }}>{r.started_at}</div>
                  <div style={{ marginTop: 6, whiteSpace: "pre-wrap" }}>{r.summary}</div>
                </div>
              ))}
            </div>
          )}

          {tab === "cli" && (
            <div>
              {cliLog && (
                <pre className="sg-card" style={{ whiteSpace: "pre-wrap", fontSize: 12, background: "#1f1c18", color: "#f6f4ef" }}>
                  {cliLog}
                </pre>
              )}
              <div className="sg-grid">
                {cliSpecs.map((spec) => {
                  const srv = cliStatuses.find((s) => s.tool_id === spec.id && s.host_kind === "server");
                  const loc = cliStatuses.find((s) => s.tool_id === spec.id && s.host_kind === "local");
                  return (
                    <div key={spec.id} className="sg-card">
                      <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center" }}>
                        <strong>{spec.name}</strong>
                        <span className={`sg-badge ${srv?.installed && srv?.auth_ok ? "green" : srv?.installed ? "amber" : ""}`}>
                          {srv?.installed ? (srv.auth_ok ? "服务端就绪" : "已装待鉴权") : "服务端未装"}
                        </span>
                      </div>
                      <div style={{ fontSize: 12, color: "var(--text-muted)", marginTop: 4 }}>{spec.description}</div>
                      <div style={{ fontSize: 12, marginTop: 8 }}>
                        服务端：{srv ? `${srv.version || srv.message}` : "未探测"}
                      </div>
                      <div style={{ fontSize: 12, color: "var(--text-muted)" }}>
                        本机：{loc ? `${loc.installed ? "已安装" : "未安装"} ${loc.version}` : "未上报"}
                      </div>
                      <div style={{ display: "flex", gap: 8, marginTop: 10 }}>
                        <button
                          className="sg-btn primary"
                          disabled={cliBusy === spec.id}
                          onClick={() => handleInstallCli(spec.id)}
                        >
                          {cliBusy === spec.id ? "处理中..." : "服务端安装/更新"}
                        </button>
                        <button className="sg-btn" disabled={cliBusy === spec.id} onClick={() => handleProbeCli(spec.id)}>
                          重新探测
                        </button>
                      </div>
                    </div>
                  );
                })}
              </div>
            </div>
          )}

          {tab === "sync" && (
            <div>
              <div className="sg-card">
                <strong>同步资产统计（最新版本号 Rev #{syncSummary?.latest_rev ?? 0}）</strong>
                <div style={{ display: "flex", flexWrap: "wrap", gap: 8, marginTop: 10 }}>
                  {syncSummary &&
                    Object.entries(syncSummary.counts).map(([ns, count]) => (
                      <span key={ns} className="sg-badge blue">
                        {ns}: {count}
                      </span>
                    ))}
                </div>
              </div>
              <div className="sg-card">
                <strong>已注册设备</strong>
                <div style={{ display: "flex", flexDirection: "column", gap: 8, marginTop: 10 }}>
                  {devices.map((d) => (
                    <div
                      key={d.device_id}
                      style={{
                        display: "flex",
                        justifyContent: "space-between",
                        alignItems: "center",
                        padding: 10,
                        background: "var(--surface-muted)",
                        borderRadius: 8,
                      }}
                    >
                      <div>
                        <strong>{d.device_name}</strong>{" "}
                        <span className={`sg-badge ${d.online ? "green" : ""}`}>{d.online ? "在线" : "离线"}</span>
                        <div style={{ fontSize: 12, color: "var(--text-muted)" }}>
                          {d.device_id} · {d.platform}/{d.arch} · 最近活跃 {d.last_seen_at}
                        </div>
                      </div>
                      <button
                        className="sg-btn"
                        onClick={() => api(`/devices/${encodeURIComponent(d.device_id)}`, { method: "DELETE" }).then(refreshAll)}
                      >
                        吊销
                      </button>
                    </div>
                  ))}
                </div>
              </div>
            </div>
          )}
        </div>
      </main>
    </div>
  );
}
