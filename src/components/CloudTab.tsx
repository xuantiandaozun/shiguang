import { useEffect, useState } from "react";
import { createPortal } from "react-dom";
import QRCode from "qrcode";
import {
  CliAccountProfile,
  CliOverview,
  CliToolSpec,
  CloudStatusSnapshot,
  DeployProbeResult,
  DeployServerResult,
  ipc,
  onEvent,
  ScheduledJob,
  ScheduledJobsView,
  ServerConnection,
  ServerTaskDetail,
  ServerTaskSummary,
} from "../lib/ipc";
import CloudCliLoginModal from "./CloudCliLoginModal";

type SubTab = "mode" | "deploy" | "tasks" | "cli" | "schedules";

const inputCls =
  "w-full rounded-lg border border-slate-600 bg-slate-900 px-3 py-2 text-sm text-slate-100 focus:outline-none focus:border-sky-400";
const btnCls =
  "ui-button inline-flex items-center justify-center gap-1.5 rounded-lg px-3 py-1.5 text-xs font-medium disabled:opacity-40 disabled:cursor-not-allowed transition";

export default function CloudTab() {
  const [subTab, setSubTab] = useState<SubTab>("mode");
  const [status, setStatus] = useState<CloudStatusSnapshot | null>(null);
  const [notice, setNotice] = useState<{ kind: "ok" | "err"; text: string } | null>(null);
  const [busy, setBusy] = useState(false);

  // Mode & Connect
  const [serverUrl, setServerUrl] = useState("");
  const [bootstrapToken, setBootstrapToken] = useState("");
  const [deviceName, setDeviceName] = useState("");
  const [strategy, setStrategy] = useState<"merge" | "push_local" | "pull_server">("merge");
  const [importLink, setImportLink] = useState("");
  const [importStrategy, setImportStrategy] = useState<"pull_server" | "merge">("pull_server");
  const [generatedInvite, setGeneratedInvite] = useState<{
    url: string;
    expires_at: string;
    synced_items: number;
    qrDataUrl?: string;
  } | null>(null);

  // Self-Deploy
  const [servers, setServers] = useState<ServerConnection[]>([]);
  const [deployServerId, setDeployServerId] = useState("");
  const [deployPort, setDeployPort] = useState(18790);
  const [deployPublicUrl, setDeployPublicUrl] = useState("");
  const [deployLocalBin, setDeployLocalBin] = useState("");
  const [deployDownloadUrl, setDeployDownloadUrl] = useState("");
  const [deployAutoSwitch, setDeployAutoSwitch] = useState(true);
  const [probeResult, setProbeResult] = useState<DeployProbeResult | null>(null);
  const [deployResult, setDeployResult] = useState<DeployServerResult | null>(null);

  // Delegated Server Tasks
  const [tasks, setTasks] = useState<ServerTaskSummary[]>([]);
  const [selectedTask, setSelectedTask] = useState<ServerTaskDetail | null>(null);
  const [taskReply, setTaskReply] = useState("");

  // CLI Tools
  const [cliOverview, setCliOverview] = useState<CliOverview | null>(null);
  const [loginTarget, setLoginTarget] = useState<{
    spec: CliToolSpec;
    accountId: string;
    accountLabel: string;
  } | null>(null);
  const [addAccountTool, setAddAccountTool] = useState<CliToolSpec | null>(null);
  const [newAccountLabel, setNewAccountLabel] = useState("");
  const [renameTarget, setRenameTarget] = useState<{
    toolId: string;
    account: CliAccountProfile;
    label: string;
  } | null>(null);
  const [uninstallModalSpec, setUninstallModalSpec] = useState<CliToolSpec | null>(null);
  const [uninstallRemoveBin, setUninstallRemoveBin] = useState(true);
  const [uninstallRemoveCreds, setUninstallRemoveCreds] = useState(true);
  const [cliLog, setCliLog] = useState("");

  // Scheduled Jobs
  const [scheduleView, setScheduleView] = useState<ScheduledJobsView | null>(null);
  const [jobName, setJobName] = useState("");
  const [jobPrompt, setJobPrompt] = useState("");
  const [jobCron, setJobCron] = useState("0 9 * * 1-5");
  const [jobTimezone, setJobTimezone] = useState("Asia/Shanghai");
  const [jobTarget, setJobTarget] = useState<"server" | "local_device">("server");
  const [jobMisfire, setJobMisfire] = useState<"skip" | "run_once_on_online" | "notify_missed">("skip");
  const [jobWebhook, setJobWebhook] = useState("");

  async function loadStatus() {
    try {
      const s = await ipc.cloudGetStatus();
      setStatus(s);
      if (!serverUrl && s.config.server_url) setServerUrl(s.config.server_url);
      if (!deviceName && s.config.device_name) setDeviceName(s.config.device_name);
    } catch (e: any) {
      setNotice({ kind: "err", text: String(e) });
    }
  }

  async function loadServers() {
    try {
      const list = await ipc.serverAction<ServerConnection[]>("list_servers");
      setServers(list);
      if (!deployServerId && list.length > 0) setDeployServerId(list[0].id);
    } catch { /* ignore */ }
  }

  async function loadTasks() {
    try {
      const list = await ipc.cloudListServerTasks();
      setTasks(list);
    } catch {
      setTasks([]);
    }
  }

  async function loadCli() {
    try {
      const ov = await ipc.cloudListCliTools();
      setCliOverview(ov);
    } catch (e: any) {
      setNotice({ kind: "err", text: String(e) });
    }
  }

  async function loadSchedules() {
    try {
      const view = await ipc.cloudListScheduledJobs();
      setScheduleView(view);
    } catch (e: any) {
      setNotice({ kind: "err", text: String(e) });
    }
  }

  useEffect(() => {
    loadStatus();
    loadServers();
    loadCli();
    loadSchedules();
    const unsubs: Promise<() => void>[] = [
      onEvent<CloudStatusSnapshot>("cloud-status-changed", (s) => setStatus(s)),
      onEvent("cloud-task-updated", () => loadTasks()),
      onEvent("cloud-cli-changed", () => loadCli()),
      onEvent("cloud-schedules-changed", () => loadSchedules()),
    ];
    return () => {
      unsubs.forEach((p) => p.then((fn) => fn()));
    };
  }, []);

  useEffect(() => {
    if (subTab === "tasks" && status?.config.app_mode === "server") loadTasks();
    if (subTab === "deploy") loadServers();
    if (subTab === "cli") loadCli();
    if (subTab === "schedules") loadSchedules();
  }, [subTab, status?.config.app_mode]);

  async function handleConnect() {
    if (!serverUrl.trim() || !bootstrapToken.trim()) {
      setNotice({ kind: "err", text: "请填写服务端地址与 Bootstrap Token" });
      return;
    }
    setBusy(true);
    setNotice(null);
    try {
      const s = await ipc.cloudConnectServer({
        serverUrl: serverUrl.trim(),
        bootstrapToken: bootstrapToken.trim(),
        deviceName: deviceName.trim() || undefined,
        initialStrategy: strategy,
      });
      setStatus(s);
      setNotice({ kind: "ok", text: "已成功连接并切换至服务端模式，完成首次数据同步。" });
    } catch (e: any) {
      setNotice({ kind: "err", text: String(e) });
    } finally {
      setBusy(false);
    }
  }

  async function handleSwitchLocal() {
    setBusy(true);
    setNotice(null);
    try {
      const s = await ipc.cloudSwitchLocal(false);
      setStatus(s);
      setNotice({ kind: "ok", text: "已切回本地模式（本地已同步的配置、密钥与 Skills 完整保留）。" });
    } catch (e: any) {
      setNotice({ kind: "err", text: String(e) });
    } finally {
      setBusy(false);
    }
  }

  async function handleSyncNow(forcePush = false) {
    setBusy(true);
    setNotice(null);
    try {
      const rep = await ipc.cloudSyncNow(forcePush);
      setNotice({
        kind: "ok",
        text: `同步完成：推送 ${rep.pushed} 项 · 拉取 ${rep.pulled} 项 · 冲突 ${rep.conflicts} 项 · Rev #${rep.latest_rev}`,
      });
      await loadStatus();
    } catch (e: any) {
      setNotice({ kind: "err", text: String(e) });
    } finally {
      setBusy(false);
    }
  }

  async function handleProbeTarget() {
    if (!deployServerId) return;
    setBusy(true);
    setNotice(null);
    try {
      const res = await ipc.cloudProbeDeployTarget(deployServerId);
      setProbeResult(res);
      if (!deployPublicUrl) setDeployPublicUrl(res.suggested_url);
      setNotice({ kind: "ok", text: `探测成功：${res.os}/${res.arch} · 内存 ${res.mem_total_mb} MB` });
    } catch (e: any) {
      setNotice({ kind: "err", text: String(e) });
    } finally {
      setBusy(false);
    }
  }

  async function handleDeploy() {
    if (!deployServerId) return;
    setBusy(true);
    setNotice(null);
    setDeployResult(null);
    try {
      const res = await ipc.cloudDeployServer({
        server_id: deployServerId,
        port: deployPort,
        public_url: deployPublicUrl.trim(),
        local_binary_path: deployLocalBin.trim(),
        download_url: deployDownloadUrl.trim(),
        auto_switch_mode: deployAutoSwitch,
      });
      setDeployResult(res);
      setServerUrl(res.server_url);
      setBootstrapToken(res.bootstrap_token);
      await loadStatus();
      setNotice({
        kind: "ok",
        text: res.switched_to_server_mode
          ? "部署成功并已自动切换至服务端模式！"
          : "部署完成，请核对上方日志中的公网端口连通状态。",
      });
    } catch (e: any) {
      setNotice({ kind: "err", text: String(e) });
    } finally {
      setBusy(false);
    }
  }

  async function handleConfirmUninstallLocal() {
    if (!uninstallModalSpec) return;
    setBusy(true);
    setNotice(null);
    try {
      const res = await ipc.cloudUninstallLocalCli(
        uninstallModalSpec.id,
        uninstallRemoveBin,
        uninstallRemoveCreds,
        false
      );
      setUninstallModalSpec(null);
      await loadCli();
      const parts: string[] = [];
      if (uninstallRemoveBin) {
        parts.push(res.binary_removed ? "本机程序已卸载" : "本机程序未完全自动卸载（请查看下方说明）");
      }
      if (uninstallRemoveCreds) {
        parts.push(
          res.credentials_removed.length > 0
            ? `已清理 ${res.credentials_removed.length} 处本机凭据`
            : "本机无残留凭据目录"
        );
      }
      if (res.stderr.trim() || res.stdout.trim()) {
        setCliLog(`${res.stdout}\n${res.stderr}`.trim());
      } else {
        setCliLog("");
      }
      setNotice({
        kind: res.binary_removed || !uninstallRemoveBin ? "ok" : "err",
        text: `${uninstallModalSpec.name}：${parts.join(" · ")}`,
      });
    } catch (e: any) {
      setNotice({ kind: "err", text: String(e) });
    } finally {
      setBusy(false);
    }
  }

  async function handleToggleKeepLocal(toolId: string, keep: boolean) {
    setBusy(true);
    try {
      await ipc.cloudSetCliKeepLocal(toolId, keep);
      await loadCli();
    } catch (e: any) {
      setNotice({ kind: "err", text: String(e) });
    } finally {
      setBusy(false);
    }
  }

  async function handleProbeCli(toolId: string) {
    setBusy(true);
    setNotice(null);
    try {
      const res = await ipc.cloudProbeCli(toolId);
      await loadCli();
      if (res.skill_sync?.created_skills.length || res.skill_sync?.updated_skills.length) {
        setNotice({ kind: "ok", text: res.skill_sync.message });
      }
    } catch (e: any) {
      setNotice({ kind: "err", text: String(e) });
    } finally {
      setBusy(false);
    }
  }

  async function handleCreateAccountAndLogin() {
    if (!addAccountTool || !newAccountLabel.trim()) return;
    setBusy(true);
    setNotice(null);
    try {
      const acc = await ipc.cloudUpsertCliAccount(
        addAccountTool.id,
        newAccountLabel.trim(),
        undefined,
        false
      );
      const spec = addAccountTool;
      setAddAccountTool(null);
      setNewAccountLabel("");
      await loadCli();
      setLoginTarget({ spec, accountId: acc.id, accountLabel: acc.label });
    } catch (e: any) {
      setNotice({ kind: "err", text: String(e) });
    } finally {
      setBusy(false);
    }
  }

  async function handleRenameAccount() {
    if (!renameTarget || !renameTarget.label.trim()) return;
    setBusy(true);
    setNotice(null);
    try {
      await ipc.cloudUpsertCliAccount(
        renameTarget.toolId,
        renameTarget.label.trim(),
        renameTarget.account.id,
        renameTarget.account.is_default
      );
      setRenameTarget(null);
      await loadCli();
    } catch (e: any) {
      setNotice({ kind: "err", text: String(e) });
    } finally {
      setBusy(false);
    }
  }

  async function handleSetDefaultAccount(toolId: string, accountId: string) {
    setBusy(true);
    setNotice(null);
    try {
      await ipc.cloudSetDefaultCliAccount(toolId, accountId);
      await loadCli();
      setNotice({ kind: "ok", text: "已切换默认云端账户并同步关联外部 Skill。" });
    } catch (e: any) {
      setNotice({ kind: "err", text: String(e) });
    } finally {
      setBusy(false);
    }
  }

  async function handleDeleteAccount(toolId: string, acc: CliAccountProfile) {
    setBusy(true);
    setNotice(null);
    try {
      await ipc.cloudDeleteCliAccount(toolId, acc.id);
      await loadCli();
      setNotice({ kind: "ok", text: `已删除云端账户「${acc.label}」及其隔离目录。` });
    } catch (e: any) {
      setNotice({ kind: "err", text: String(e) });
    } finally {
      setBusy(false);
    }
  }

  async function handleCreateJob() {
    if (!jobName.trim() || !jobPrompt.trim()) {
      setNotice({ kind: "err", text: "请填写定时任务名称和执行指令" });
      return;
    }
    setBusy(true);
    setNotice(null);
    try {
      const job: ScheduledJob = {
        id: "",
        name: jobName.trim(),
        description: "",
        prompt: jobPrompt.trim(),
        cron_expr: jobCron.trim(),
        timezone: jobTimezone.trim() || "Asia/Shanghai",
        execution_target: jobTarget,
        target_device_id: jobTarget === "local_device" ? scheduleView?.current_device_id ?? null : null,
        target_device_name: jobTarget === "local_device" ? scheduleView?.current_device_name ?? null : null,
        required_capabilities: [],
        misfire_policy: jobMisfire,
        notify_policy: jobWebhook.trim() ? "webhook" : "always_desktop",
        webhook_url: jobWebhook.trim() || null,
        enabled: true,
        run_count: 0,
        last_run_at: null,
        next_run_at: null,
        created_at: "",
        updated_at: "",
      };
      await ipc.cloudSaveScheduledJob(job);
      setJobName("");
      setJobPrompt("");
      await loadSchedules();
      setNotice({
        kind: "ok",
        text: `已创建定时任务「${job.name}」（归属：${jobTarget === "server" ? "服务端 7×24" : "本机执行"}）`,
      });
    } catch (e: any) {
      setNotice({ kind: "err", text: String(e) });
    } finally {
      setBusy(false);
    }
  }

  async function handleOpenWebWithToken() {
    setBusy(true);
    setNotice(null);
    try {
      const link = await ipc.cloudCreateWebLoginLink(24);
      await ipc.openExternal(link.url);
      setNotice({
        kind: "ok",
        text: `已在浏览器打开免密 Web 控制台（有效期 24 小时，截止 ${new Date(link.expires_at).toLocaleString()}）`,
      });
    } catch (e: any) {
      // 兼容旧版服务端：若服务端尚未升级，回退打开普通地址并提示升级
      if (status?.config.server_url) {
        await ipc.openExternal(status.config.server_url);
      }
      setNotice({ kind: "err", text: String(e) });
    } finally {
      setBusy(false);
    }
  }

  async function handleCopyWebLoginLink() {
    setBusy(true);
    setNotice(null);
    try {
      const link = await ipc.cloudCreateWebLoginLink(24);
      await navigator.clipboard.writeText(link.url);
      setNotice({
        kind: "ok",
        text: `已复制 24 小时 Web 免密登录链接（截止 ${new Date(link.expires_at).toLocaleString()}），仅用于手机/浏览器访问控制台，不能导入新设备。`,
      });
    } catch (e: any) {
      setNotice({ kind: "err", text: String(e) });
    } finally {
      setBusy(false);
    }
  }

  async function handleCreateDeviceInviteLink() {
    setBusy(true);
    setNotice(null);
    try {
      const inv = await ipc.cloudCreateDeviceInviteLink(60);
      let qrDataUrl: string | undefined;
      try {
        qrDataUrl = await QRCode.toDataURL(inv.url, {
          width: 220,
          margin: 2,
          color: { dark: "#0f172a", light: "#ffffff" },
        });
      } catch { /* ignore qr error */ }
      setGeneratedInvite({
        url: inv.url,
        expires_at: inv.expires_at,
        synced_items: inv.synced_items,
        qrDataUrl,
      });
      try {
        await navigator.clipboard.writeText(inv.url);
      } catch { /* ignore clipboard failure */ }
      await loadStatus();
      setNotice({
        kind: "ok",
        text: `已将本机最新配置与插件同步至服务端（推送 ${inv.synced_items} 项），并复制一次性设备导入链接（有效期 ${inv.ttl_minutes} 分钟，导入一次后立即失效）。`,
      });
    } catch (e: any) {
      setNotice({ kind: "err", text: String(e) });
    } finally {
      setBusy(false);
    }
  }

  async function handleImportFromLink() {
    if (!importLink.trim()) {
      setNotice({ kind: "err", text: "请粘贴原电脑生成的一次性设备导入链接（#invite=sginv_...）" });
      return;
    }
    setBusy(true);
    setNotice(null);
    try {
      const res = await ipc.cloudImportFromLink({
        link: importLink.trim(),
        deviceName: deviceName.trim() || undefined,
        initialStrategy: importStrategy,
      });
      setStatus(res.status);
      if (res.status.config.server_url) setServerUrl(res.status.config.server_url);
      setImportLink("");
      await Promise.all([loadServers(), loadCli(), loadSchedules()]);
      setNotice({
        kind: "ok",
        text: `导入成功！已自动绑定当前电脑并拉取 ${res.pulled} 项配置、服务器与用户插件${res.pushed ? `（同时合并推送本地 ${res.pushed} 项）` : ""}，无需重启即可使用。`,
      });
    } catch (e: any) {
      setNotice({ kind: "err", text: String(e) });
    } finally {
      setBusy(false);
    }
  }

  const isServer = status?.config.app_mode === "server";

  return (
    <div className="h-full overflow-y-auto p-5 text-slate-100 space-y-4">
      {/* 顶部模式状态条 */}
      <div className="rounded-xl border border-slate-700 bg-slate-800/70 p-4 flex flex-wrap items-center justify-between gap-3">
        <div>
          <div className="flex items-center gap-2">
            <span className="text-base font-semibold">拾光运行模式</span>
            <span
              className={`rounded-full px-2.5 py-0.5 text-xs font-medium ${
                isServer
                  ? status?.connected
                    ? "bg-emerald-500/20 text-emerald-300 border border-emerald-500/30"
                    : "bg-amber-500/20 text-amber-300 border border-amber-500/30"
                  : "bg-slate-700 text-slate-300"
              }`}
            >
              {isServer ? (status?.connected ? "服务端模式 · 在线" : "服务端模式 · 离线缓存") : "本地模式"}
            </span>
            {status?.server_health?.memory_rss_kb ? (
              <span className="rounded-full bg-sky-500/15 px-2 py-0.5 text-xs text-sky-300">
                服务端内存 {(status.server_health.memory_rss_kb / 1024).toFixed(1)} MB
              </span>
            ) : null}
          </div>
          <div className="text-xs text-slate-400 mt-1">
            设备：{status?.config.device_name || "-"} ({status?.config.device_id || "-"})
            {isServer && status?.config.server_url ? ` · 服务端：${status.config.server_url} · Rev #${status.config.last_pulled_rev}` : " · 聊天记录始终仅存本地，不跨设备同步"}
          </div>
          {status?.last_error && (
            <div className="text-xs text-amber-300 mt-1">{status.last_error}</div>
          )}
        </div>
        <div className="flex flex-wrap items-center gap-2">
          {isServer && status?.config.server_url && (
            <>
              <button
                className={`${btnCls} bg-slate-700 hover:bg-slate-600 text-slate-100`}
                disabled={busy}
                onClick={handleOpenWebWithToken}
              >
                打开 Web 控制台（免密）
              </button>
              <button
                className={`${btnCls} bg-slate-700 hover:bg-slate-600 text-sky-200`}
                disabled={busy}
                onClick={handleCopyWebLoginLink}
              >
                复制 Web 免密链接 (24h)
              </button>
              <button
                className={`${btnCls} bg-emerald-600 hover:bg-emerald-500 text-white`}
                disabled={busy}
                onClick={handleCreateDeviceInviteLink}
              >
                扫码配对 / 导入链接（一次性）
              </button>
            </>
          )}
          {isServer && (
            <button
              className={`${btnCls} bg-sky-600 hover:bg-sky-500 text-white`}
              disabled={busy}
              onClick={() => handleSyncNow(false)}
            >
              立即同步 {status?.pending_outbox ? `(${status.pending_outbox})` : ""}
            </button>
          )}
        </div>
      </div>

      {notice && (
        <div
          className={`rounded-lg px-3.5 py-2.5 text-xs border ${
            notice.kind === "ok"
              ? "bg-emerald-500/15 border-emerald-500/30 text-emerald-200"
              : "bg-rose-500/15 border-rose-500/30 text-rose-200"
          }`}
        >
          {notice.text}
        </div>
      )}

      {generatedInvite && (
        <div className="rounded-xl border border-emerald-500/35 bg-emerald-500/10 p-3.5 space-y-3 text-xs">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <span className="font-semibold text-emerald-300">
              一次性设备导入码已就绪（用完即废 · 截止 {new Date(generatedInvite.expires_at).toLocaleString()}）
            </span>
            <div className="flex items-center gap-2">
              <button
                className={`${btnCls} bg-emerald-600 hover:bg-emerald-500 text-white`}
                onClick={async () => {
                  try {
                    await navigator.clipboard.writeText(generatedInvite.url);
                    setNotice({ kind: "ok", text: "已重新复制一次性设备导入链接到剪贴板。" });
                  } catch { /* ignore */ }
                }}
              >
                复制链接
              </button>
              <button
                className={`${btnCls} bg-slate-700 hover:bg-slate-600 text-slate-200`}
                onClick={() => setGeneratedInvite(null)}
              >
                收起
              </button>
            </div>
          </div>
          <div className="flex flex-col sm:flex-row items-start sm:items-center gap-4">
            {generatedInvite.qrDataUrl && (
              <div className="shrink-0 rounded-xl bg-white p-2 shadow-sm">
                <img
                  src={generatedInvite.qrDataUrl}
                  alt="设备导入二维码"
                  className="h-44 w-44 block"
                />
              </div>
            )}
            <div className="flex-1 min-w-0 space-y-2">
              <div className="rounded-lg bg-slate-900/90 border border-slate-700 px-3 py-2 font-mono text-[11px] text-emerald-200 break-all select-all">
                {generatedInvite.url}
              </div>
              <div className="text-slate-300 leading-relaxed">
                • <b>手机端（拾光运维 App）</b>：打开 App → 点击「扫描桌面端一次性导入二维码」直接扫左侧二维码即可免密配对。
              </div>
              <div className="text-slate-400 leading-relaxed">
                • <b>新电脑（桌面端）</b>：打开「云端模式」→ 粘贴上方链接点击导入，即可自动拉取全部模型配置、服务器（含 SSH 私钥）、数据库、工作区与用户插件。
              </div>
            </div>
          </div>
        </div>
      )}

      {/* 子导航 */}
      <div className="flex flex-wrap gap-2 border-b border-slate-700 pb-2">
        {(
          [
            ["mode", "模式与同步"],
            ["deploy", "一键自部署"],
            ["tasks", "服务端委托"],
            ["cli", "外部 CLI 管理"],
            ["schedules", "双端定时任务"],
          ] as [SubTab, string][]
        ).map(([k, label]) => (
          <button
            key={k}
            onClick={() => setSubTab(k)}
            className={`inline-flex items-center gap-1.5 rounded-lg px-3 py-1.5 text-xs font-medium transition ${
              subTab === k
                ? "bg-sky-600 text-white"
                : "bg-slate-800 text-slate-300 hover:bg-slate-700"
            }`}
          >
            <span>{label}</span>
            {k === "cli" && isServer && (cliOverview?.pending_attention_count ?? 0) > 0 && (
              <span className="rounded-full bg-amber-500/25 border border-amber-400/40 px-1.5 py-0 text-[10px] text-amber-200">
                {cliOverview?.pending_attention_count}
              </span>
            )}
          </button>
        ))}
      </div>

      {/* 1. 模式与同步 */}
      {subTab === "mode" && (
        <div className="grid grid-cols-1 lg:grid-cols-2 gap-4">
          <div className="lg:col-span-2 rounded-xl border border-emerald-500/30 bg-slate-800/60 p-4 space-y-3">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <div>
                <h3 className="text-sm font-semibold text-emerald-300">
                  通过一次性导入链接快速同步（新电脑 / 重装推荐）
                </h3>
                <p className="text-xs text-slate-400 mt-0.5">
                  在原电脑顶部点击「生成设备导入链接（一次性）」后，把链接粘贴到下方即可自动绑定服务端并拉齐全部配置、服务器凭据与云盘等用户插件；链接导入一次后立即失效。
                </p>
              </div>
            </div>
            <div className="grid grid-cols-1 md:grid-cols-12 gap-2.5 items-end">
              <div className="md:col-span-6">
                <label className="block text-xs text-slate-300 mb-1">一次性设备导入链接</label>
                <input
                  type="password"
                  className={inputCls}
                  placeholder="http://你的服务器IP:18790/#invite=sginv_..."
                  value={importLink}
                  onChange={(e) => setImportLink(e.target.value)}
                />
              </div>
              <div className="md:col-span-3">
                <label className="block text-xs text-slate-300 mb-1">本机设备名称</label>
                <input
                  className={inputCls}
                  value={deviceName}
                  onChange={(e) => setDeviceName(e.target.value)}
                />
              </div>
              <div className="md:col-span-3">
                <label className="block text-xs text-slate-300 mb-1">导入策略</label>
                <select
                  className={inputCls}
                  value={importStrategy}
                  onChange={(e) => setImportStrategy(e.target.value as "pull_server" | "merge")}
                >
                  <option value="pull_server">以服务端为准全量拉取（推荐）</option>
                  <option value="merge">先拉取再合并本机已有项</option>
                </select>
              </div>
            </div>
            <div className="flex flex-wrap items-center gap-2">
              <button
                className={`${btnCls} bg-emerald-600 hover:bg-emerald-500 text-white`}
                disabled={busy || !importLink.trim()}
                onClick={handleImportFromLink}
              >
                导入链接并拉取全部配置与插件
              </button>
              <span className="text-[11px] text-slate-400">
                安全隔离：Web 控制台 24h 免密链接仅限浏览器使用，无法用于导入新设备。
              </span>
            </div>
          </div>

          <div className="rounded-xl border border-slate-700 bg-slate-800/50 p-4 space-y-3">
            <h3 className="text-sm font-semibold">手动连接拾光服务端（Bootstrap Token）</h3>
            <p className="text-xs text-slate-400">
              服务端模式下：密钥、模型配置、Skills、服务器凭据、用户插件本体与插件数据、外部 CLI、定时任务和待办会自动双向同步；聊天消息严格仅保存于本机。
            </p>
            <div className="space-y-2">
              <label className="block text-xs text-slate-300">服务端地址</label>
              <input
                className={inputCls}
                placeholder="http://你的服务器IP:18790 或 https://sg.example.com"
                value={serverUrl}
                onChange={(e) => setServerUrl(e.target.value)}
              />
            </div>
            <div className="space-y-2">
              <label className="block text-xs text-slate-300">Bootstrap Token（服务端 .env 中的 SHIGUANG_BOOTSTRAP_TOKEN）</label>
              <input
                type="password"
                className={inputCls}
                placeholder="sg_..."
                value={bootstrapToken}
                onChange={(e) => setBootstrapToken(e.target.value)}
              />
            </div>
            <div className="grid grid-cols-2 gap-2">
              <div>
                <label className="block text-xs text-slate-300 mb-1">本机设备名称</label>
                <input
                  className={inputCls}
                  value={deviceName}
                  onChange={(e) => setDeviceName(e.target.value)}
                />
              </div>
              <div>
                <label className="block text-xs text-slate-300 mb-1">首次同步策略</label>
                <select
                  className={inputCls}
                  value={strategy}
                  onChange={(e) => setStrategy(e.target.value as any)}
                >
                  <option value="merge">智能合并（推荐）</option>
                  <option value="push_local">以本机覆盖服务端</option>
                  <option value="pull_server">从服务端拉取覆盖本机</option>
                </select>
              </div>
            </div>
            <div className="flex flex-wrap gap-2 pt-1">
              <button
                className={`${btnCls} bg-sky-600 hover:bg-sky-500 text-white`}
                disabled={busy}
                onClick={handleConnect}
              >
                连接并切换至服务端模式
              </button>
              {isServer && (
                <button
                  className={`${btnCls} bg-slate-700 hover:bg-slate-600 text-slate-200`}
                  disabled={busy}
                  onClick={handleSwitchLocal}
                >
                  切回本地模式
                </button>
              )}
            </div>
          </div>

          <div className="rounded-xl border border-slate-700 bg-slate-800/50 p-4 space-y-2.5 text-xs text-slate-300">
            <h3 className="text-sm font-semibold text-slate-100">同步边界说明</h3>
            <div>
              <span className="text-emerald-400 font-medium">自动同步：</span>
              大模型档案与 API Key、通用偏好与个人信息、外部 Skills 与启停、服务器列表与 SSH 密码/私钥原文、用户插件本体（如云盘）及其设置/启停/私有存储（均服务端加密）、待办、浏览器配方、外部 CLI 清单与凭据、定时任务定义。
            </div>
            <div>
              <span className="text-amber-300 font-medium">严格留本地：</span>
              聊天记录与会话历史（仅在委托任务时按需打包指定会话快照发给服务端）、本机桌面路径/开机自启/工作区盘符路径/本地索引与临时截图。
            </div>
            {isServer && (
              <div className="pt-2 flex gap-2">
                <button
                  className={`${btnCls} bg-slate-700 hover:bg-slate-600 text-slate-100`}
                  disabled={busy}
                  onClick={() => handleSyncNow(true)}
                >
                  强制全量覆盖推送到服务端
                </button>
              </div>
            )}
          </div>
        </div>
      )}

      {/* 2. 一键自部署 */}
      {subTab === "deploy" && (
        <div className="rounded-xl border border-slate-700 bg-slate-800/50 p-4 space-y-3">
          <h3 className="text-sm font-semibold">借助现有「服务器管理」一键部署拾光服务端</h3>
          <p className="text-xs text-slate-400">
            选择一台已在「服务器」标签页配置好的 Linux 主机，拾光会通过 SSH/SFTP 自动安装低内存 Rust 服务端（内嵌 Web 控制台，systemd 内存上限 256M）并切换至服务端模式。
          </p>
          <div className="grid grid-cols-1 md:grid-cols-2 gap-3">
            <div>
              <label className="block text-xs text-slate-300 mb-1">目标 Linux 服务器</label>
              <select
                className={inputCls}
                value={deployServerId}
                onChange={(e) => setDeployServerId(e.target.value)}
              >
                {servers.length === 0 && <option value="">请先在「服务器」页添加一台 Linux 主机</option>}
                {servers.map((s) => (
                  <option key={s.id} value={s.id}>
                    {s.name} ({s.username}@{s.host}:{s.port})
                  </option>
                ))}
              </select>
            </div>
            <div>
              <label className="block text-xs text-slate-300 mb-1">监听端口</label>
              <input
                type="number"
                className={inputCls}
                value={deployPort}
                onChange={(e) => setDeployPort(Number(e.target.value) || 18790)}
              />
            </div>
            <div>
              <label className="block text-xs text-slate-300 mb-1">本机 Linux 二进制路径（SFTP 直传，可选）</label>
              <input
                className={inputCls}
                placeholder="例如 D:/openspace/deskHelper/server/target/x86_64-unknown-linux-musl/release/shiguang-server"
                value={deployLocalBin}
                onChange={(e) => setDeployLocalBin(e.target.value)}
              />
            </div>
            <div>
              <label className="block text-xs text-slate-300 mb-1">或远程下载地址（Release URL，可选）</label>
              <input
                className={inputCls}
                placeholder="https://.../shiguang-server-linux-amd64"
                value={deployDownloadUrl}
                onChange={(e) => setDeployDownloadUrl(e.target.value)}
              />
            </div>
            <div>
              <label className="block text-xs text-slate-300 mb-1">外部访问地址（可选，留空按 IP:端口）</label>
              <input
                className={inputCls}
                placeholder="https://sg.example.com"
                value={deployPublicUrl}
                onChange={(e) => setDeployPublicUrl(e.target.value)}
              />
            </div>
            <div className="flex items-end pb-2">
              <label className="flex items-center gap-2 text-xs text-slate-200 cursor-pointer">
                <input
                  type="checkbox"
                  checked={deployAutoSwitch}
                  onChange={(e) => setDeployAutoSwitch(e.target.checked)}
                />
                部署成功后自动推送配置并切换至服务端模式
              </label>
            </div>
          </div>
          <div className="flex gap-2">
            <button
              className={`${btnCls} bg-slate-700 hover:bg-slate-600 text-slate-100`}
              disabled={busy || !deployServerId}
              onClick={handleProbeTarget}
            >
              1. 探测目标环境
            </button>
            <button
              className={`${btnCls} bg-sky-600 hover:bg-sky-500 text-white`}
              disabled={busy || !deployServerId}
              onClick={handleDeploy}
            >
              2. 开始一键部署
            </button>
          </div>
          {probeResult && (
            <div className="rounded-lg bg-slate-900/80 border border-slate-700 p-3 text-xs text-slate-300">
              目标环境：{probeResult.os} / {probeResult.arch} · 内存 {probeResult.mem_total_mb} MB ·
              systemd={probeResult.has_systemd ? "可用" : "无"} · 推荐地址 {probeResult.suggested_url}
            </div>
          )}
          {deployResult && (
            <div className="rounded-lg bg-slate-950 border border-slate-700 p-3 text-xs space-y-1">
              <div className="text-emerald-300 font-medium">
                服务端地址：{deployResult.server_url} · Web 登录 Token：{deployResult.bootstrap_token}
              </div>
              {deployResult.steps_log.map((line, i) => (
                <div key={i} className="text-slate-300">
                  {i + 1}. {line}
                </div>
              ))}
            </div>
          )}
        </div>
      )}

      {/* 3. 服务端委托任务 */}
      {subTab === "tasks" && (
        <div className="space-y-3">
          {!isServer ? (
            <div className="rounded-xl border border-slate-700 bg-slate-800/50 p-4 text-xs text-slate-400">
              请先切换至服务端模式。在聊天窗输入 <code>/server 任务内容</code> 或由 AI 调用 <code>delegate_to_server</code> 即可携带当前会话上下文委托服务端后台执行。
            </div>
          ) : (
            <div className="grid grid-cols-1 lg:grid-cols-2 gap-4">
              <div className="space-y-2">
                {tasks.length === 0 && (
                  <div className="rounded-xl border border-slate-700 bg-slate-800/50 p-4 text-xs text-slate-400">
                    暂无服务端委托任务。
                  </div>
                )}
                {tasks.map((t) => (
                  <div
                    key={t.id}
                    onClick={() => ipc.cloudGetServerTask(t.id).then(setSelectedTask)}
                    className="rounded-xl border border-slate-700 hover:border-sky-500/60 bg-slate-800/60 p-3 cursor-pointer space-y-1"
                  >
                    <div className="flex items-center justify-between">
                      <span className="text-sm font-medium">{t.title}</span>
                      <span className="rounded-full bg-slate-700 px-2 py-0.5 text-[11px]">{t.status}</span>
                    </div>
                    <div className="text-xs text-slate-400">
                      来源设备 {t.origin_device_id} · 会话 #{t.origin_session_id}
                    </div>
                    <div className="text-xs text-slate-200 line-clamp-2">{t.question || t.result || t.goal}</div>
                  </div>
                ))}
              </div>
              {selectedTask && (
                <div className="rounded-xl border border-slate-700 bg-slate-800/60 p-4 space-y-3">
                  <div className="flex items-center justify-between">
                    <strong className="text-sm">{selectedTask.task.title}</strong>
                    <div className="flex gap-2">
                      {selectedTask.task.status === "running" && (
                        <button
                          className={`${btnCls} bg-rose-600/80 text-white`}
                          onClick={() => ipc.cloudCancelServerTask(selectedTask.task.id).then(loadTasks)}
                        >
                          取消任务
                        </button>
                      )}
                      <button
                        className={`${btnCls} bg-slate-700 text-slate-200`}
                        onClick={() => setSelectedTask(null)}
                      >
                        关闭
                      </button>
                    </div>
                  </div>
                  <div className="max-h-72 overflow-y-auto space-y-2">
                    {selectedTask.messages.map((m) => (
                      <div key={m.id} className="rounded-lg bg-slate-900/80 p-2.5 text-xs">
                        <div className="text-slate-400 mb-1">{m.role} · {m.created_at}</div>
                        <div className="whitespace-pre-wrap text-slate-200">{m.content}</div>
                      </div>
                    ))}
                  </div>
                  {(selectedTask.task.status === "waiting_peer" || selectedTask.task.status === "blocked") && (
                    <div className="space-y-2 pt-1">
                      <textarea
                        rows={2}
                        className={inputCls}
                        placeholder="输入补充说明或审批意见（将自动附带原会话新增消息）..."
                        value={taskReply}
                        onChange={(e) => setTaskReply(e.target.value)}
                      />
                      <div className="flex gap-2">
                        <button
                          className={`${btnCls} bg-emerald-600 text-white`}
                          onClick={async () => {
                            await ipc.cloudReplyServerTask(
                              selectedTask.task.id,
                              taskReply || "同意继续",
                              selectedTask.task.origin_session_id,
                              true
                            );
                            setTaskReply("");
                            setSelectedTask(await ipc.cloudGetServerTask(selectedTask.task.id));
                          }}
                        >
                          批准并继续
                        </button>
                        <button
                          className={`${btnCls} bg-slate-700 text-slate-200`}
                          onClick={async () => {
                            await ipc.cloudReplyServerTask(
                              selectedTask.task.id,
                              taskReply || "请按调整方向重做",
                              selectedTask.task.origin_session_id,
                              false
                            );
                            setTaskReply("");
                            setSelectedTask(await ipc.cloudGetServerTask(selectedTask.task.id));
                          }}
                        >
                          纠偏回复
                        </button>
                      </div>
                    </div>
                  )}
                </div>
              )}
            </div>
          )}
        </div>
      )}

      {/* 4. 外部 CLI 云管理（服务端安装 / 云端登录 / 本机卸载 + 外部 Skill 自动云化） */}
      {subTab === "cli" && (
        <div className="space-y-3">
          <div className="rounded-xl border border-slate-700 bg-slate-800/60 p-3.5 flex flex-wrap items-center justify-between gap-2 text-xs">
            <div className="space-y-0.5 text-slate-300">
              <div className="font-medium text-slate-100">
                {isServer
                  ? "远端模式：CLI 统一在云端安装并独立登录"
                  : "单机本地模式：CLI 直接在本机运行"}
              </div>
              <div className="text-slate-400">
                {isServer
                  ? "点击「云端登录」由 AI 在服务端安装并引导完成登录（含浏览器授权弹窗）；登录成功后会自动静默改造/封装外部 Skill 切换至云端交互，随后可一键卸载本机 CLI 并清理本地凭据。"
                  : "切换到远端模式后，可逐个将本机已装 CLI 迁移到云端并卸载本机残留；切回单机模式时关联外部 Skill 会自动还原为本机模式。"}
              </div>
            </div>
            <button
              className={`${btnCls} bg-slate-700 hover:bg-slate-600 text-slate-100`}
              disabled={busy}
              onClick={() => void loadCli()}
            >
              刷新状态
            </button>
          </div>

          {cliLog && (
            <pre className="rounded-xl border border-slate-700 bg-slate-950 p-3 text-xs text-slate-200 whitespace-pre-wrap max-h-48 overflow-y-auto">
              {cliLog}
            </pre>
          )}

          <div className="grid grid-cols-1 md:grid-cols-2 gap-3">
            {cliOverview?.specs.map((spec) => {
              const loc = cliOverview.local_statuses.find((s) => s.tool_id === spec.id);
              const srv = cliOverview.server_statuses.find((s) => s.tool_id === spec.id);
              const accounts = cliOverview.server_accounts?.[spec.id] || [];
              const loggedAccounts = accounts.filter((a) => a.auth_ok);
              const defaultAcc = accounts.find((a) => a.is_default) || accounts[0];
              const localInfo = cliOverview.local_installs?.[spec.id];
              const mstate = cliOverview.migration_states?.[spec.id];
              const skills = cliOverview.linked_skills?.[spec.id] || [];
              const serverReady = Boolean(srv?.installed && (srv?.auth_ok || loggedAccounts.length > 0));
              const hasLocalResidue = Boolean(
                localInfo?.installed || (localInfo?.credential_paths?.length ?? 0) > 0
              );

              return (
                <div
                  key={spec.id}
                  className={`rounded-xl border p-4 space-y-2.5 transition ${
                    mstate === "cloud_ready_local_redundant"
                      ? "border-amber-500/45 bg-amber-500/5"
                      : mstate === "cloud_only"
                      ? "border-emerald-500/35 bg-emerald-500/5"
                      : "border-slate-700 bg-slate-800/50"
                  }`}
                >
                  <div className="flex items-start justify-between gap-2">
                    <div>
                      <strong className="text-sm text-slate-100">{spec.name}</strong>
                      <p className="text-xs text-slate-400 mt-0.5">{spec.description}</p>
                    </div>
                    {isServer && (
                      <span
                        className={`shrink-0 rounded-full px-2 py-0.5 text-[11px] font-medium ${
                          mstate === "cloud_only"
                            ? "bg-emerald-500/20 text-emerald-300 border border-emerald-500/30"
                            : mstate === "cloud_ready_local_redundant"
                            ? "bg-amber-500/20 text-amber-200 border border-amber-500/35"
                            : mstate === "cloud_and_local_kept"
                            ? "bg-sky-500/20 text-sky-200 border border-sky-500/30"
                            : mstate === "pending_migration" || mstate === "awaiting_cloud_login"
                            ? "bg-sky-500/15 text-sky-300"
                            : "bg-slate-700 text-slate-300"
                        }`}
                      >
                        {mstate === "cloud_only"
                          ? "云端托管中"
                          : mstate === "cloud_ready_local_redundant"
                          ? "可卸载本机"
                          : mstate === "cloud_and_local_kept"
                          ? "云端就绪·保留本机"
                          : mstate === "pending_migration"
                          ? "待上云登录"
                          : mstate === "awaiting_cloud_login"
                          ? "待云端登录"
                          : "未启用"}
                      </span>
                    )}
                  </div>

                  {/* 三态核心状态行：服务端安装 / 云端登录 / 本机状态 */}
                  <div className="grid grid-cols-3 gap-2 pt-1 text-[11px]">
                    <div className="rounded-lg bg-slate-900/70 border border-slate-700/70 px-2.5 py-1.5">
                      <div className="text-slate-400">服务端安装</div>
                      <div className={`mt-0.5 font-medium truncate ${srv?.installed ? "text-emerald-300" : "text-slate-400"}`}>
                        {srv?.installed ? `已安装 ${srv.version ? `(${srv.version})` : ""}` : "未安装"}
                      </div>
                    </div>
                    <div className="rounded-lg bg-slate-900/70 border border-slate-700/70 px-2.5 py-1.5">
                      <div className="text-slate-400">云端登录</div>
                      <div
                        className={`mt-0.5 font-medium truncate ${
                          serverReady ? "text-emerald-300" : srv?.installed ? "text-amber-300" : "text-slate-400"
                        }`}
                      >
                        {loggedAccounts.length > 0
                          ? `已登录 ${loggedAccounts.length} 个账户`
                          : srv?.auth_ok
                          ? "已登录"
                          : "未登录"}
                      </div>
                    </div>
                    <div className="rounded-lg bg-slate-900/70 border border-slate-700/70 px-2.5 py-1.5">
                      <div className="text-slate-400">本机状态</div>
                      <div
                        className={`mt-0.5 font-medium truncate ${
                          !hasLocalResidue
                            ? "text-emerald-300"
                            : localInfo?.kept_local
                            ? "text-sky-300"
                            : serverReady
                            ? "text-amber-300"
                            : "text-slate-200"
                        }`}
                      >
                        {!hasLocalResidue
                          ? "已卸载"
                          : localInfo?.kept_local
                          ? "已保留本机"
                          : localInfo?.installed
                          ? `已安装 (${localInfo.install_source})`
                          : "残余本地凭据"}
                      </div>
                    </div>
                  </div>

                  {/* 云端多账户列表（按账户隔离 HOME，清晰展示云端已登录账户与身份） */}
                  {isServer && (
                    <div className="rounded-lg border border-slate-700/80 bg-slate-900/60 p-2.5 space-y-2">
                      <div className="flex items-center justify-between gap-2">
                        <span className="text-[11px] font-medium text-slate-300">
                          云端账户（已登录 {loggedAccounts.length}/{accounts.length || 1}）
                        </span>
                        <button
                          className="rounded-md bg-sky-600/25 hover:bg-sky-600/40 border border-sky-500/35 px-2 py-0.5 text-[11px] font-medium text-sky-200 disabled:opacity-40"
                          disabled={busy}
                          onClick={() => {
                            setAddAccountTool(spec);
                            setNewAccountLabel("");
                          }}
                        >
                          + 添加账户
                        </button>
                      </div>
                      {accounts.length === 0 ? (
                        <div className="text-[11px] text-slate-400">
                          尚未初始化云端账户，点击下方「云端登录」或「+ 添加账户」开始。
                        </div>
                      ) : (
                        <div className="space-y-1.5">
                          {accounts.map((acc) => (
                            <div
                              key={acc.id}
                              className="rounded-md bg-slate-950/75 border border-slate-800 px-2.5 py-1.5 flex flex-wrap items-center justify-between gap-2 text-[11px]"
                            >
                              <div className="min-w-0 flex-1">
                                <div className="flex items-center gap-1.5 flex-wrap">
                                  <span className="font-medium text-slate-100">{acc.label}</span>
                                  {acc.is_default && (
                                    <span className="rounded bg-sky-500/20 px-1.5 py-0 text-[10px] text-sky-300">
                                      默认
                                    </span>
                                  )}
                                  <span
                                    className={`rounded px-1.5 py-0 text-[10px] ${
                                      acc.auth_ok
                                        ? "bg-emerald-500/20 text-emerald-300"
                                        : "bg-slate-800 text-slate-400"
                                    }`}
                                  >
                                    {acc.auth_ok ? "已登录" : "未登录"}
                                  </span>
                                  <span className="font-mono text-[10px] text-slate-500">
                                    #{acc.id}
                                  </span>
                                </div>
                                {(acc.identity || acc.message) && (
                                  <div className="text-[10px] text-slate-400 truncate mt-0.5" title={acc.identity || acc.message}>
                                    {acc.identity || acc.message}
                                  </div>
                                )}
                              </div>
                              <div className="flex items-center gap-1 shrink-0">
                                <button
                                  className="rounded bg-slate-800 hover:bg-sky-600/80 px-2 py-0.5 text-[10px] text-slate-200 hover:text-white"
                                  disabled={busy}
                                  onClick={() =>
                                    setLoginTarget({
                                      spec,
                                      accountId: acc.id,
                                      accountLabel: acc.label,
                                    })
                                  }
                                >
                                  {acc.auth_ok ? "重登" : "登录"}
                                </button>
                                <button
                                  className="rounded bg-slate-800 hover:bg-slate-700 px-1.5 py-0.5 text-[10px] text-slate-300"
                                  disabled={busy}
                                  onClick={() =>
                                    setRenameTarget({
                                      toolId: spec.id,
                                      account: acc,
                                      label: acc.label,
                                    })
                                  }
                                >
                                  改名
                                </button>
                                {!acc.is_default && acc.auth_ok && (
                                  <button
                                    className="rounded bg-slate-800 hover:bg-slate-700 px-1.5 py-0.5 text-[10px] text-sky-300"
                                    disabled={busy}
                                    onClick={() => void handleSetDefaultAccount(spec.id, acc.id)}
                                  >
                                    设默认
                                  </button>
                                )}
                                {!acc.is_primary_home && (
                                  <button
                                    className="rounded bg-slate-800 hover:bg-rose-600/80 px-1.5 py-0.5 text-[10px] text-rose-300 hover:text-white"
                                    disabled={busy}
                                    onClick={() => void handleDeleteAccount(spec.id, acc)}
                                  >
                                    删
                                  </button>
                                )}
                              </div>
                            </div>
                          ))}
                        </div>
                      )}
                    </div>
                  )}

                  {/* 关联外部 Skill 状态 */}
                  {skills.length > 0 && (
                    <div className="flex flex-wrap items-center gap-1.5 text-[11px] text-slate-300">
                      <span className="text-slate-400">外部 Skill：</span>
                      {skills.map((sk) => (
                        <span
                          key={sk.name}
                          className={`rounded-md px-1.5 py-0.5 border ${
                            sk.cloud_adapted
                              ? "bg-emerald-500/15 border-emerald-500/30 text-emerald-200"
                              : "bg-slate-800 border-slate-700 text-slate-300"
                          }`}
                        >
                          {sk.name}
                          {sk.cloud_adapted ? " · 云端" : " · 本地"}
                        </span>
                      ))}
                    </div>
                  )}

                  {/* 主操作区：收敛为最少最直观的按钮 */}
                  <div className="flex flex-wrap items-center gap-2 pt-1">
                    {isServer && (
                      <button
                        className={`${btnCls} ${
                          serverReady
                            ? "bg-slate-700 hover:bg-slate-600 text-slate-200"
                            : "bg-sky-600 hover:bg-sky-500 text-white"
                        }`}
                        disabled={busy}
                        onClick={() =>
                          setLoginTarget({
                            spec,
                            accountId: defaultAcc?.id || "default",
                            accountLabel: defaultAcc?.label || "默认账户",
                          })
                        }
                      >
                        {serverReady ? "云端登录 / 重登默认" : "云端登录"}
                      </button>
                    )}

                    {isServer && serverReady && hasLocalResidue && !localInfo?.kept_local && (
                      <>
                        <button
                          className={`${btnCls} bg-amber-600 hover:bg-amber-500 text-white`}
                          disabled={busy}
                          onClick={() => {
                            setUninstallRemoveBin(Boolean(localInfo?.installed));
                            setUninstallRemoveCreds((localInfo?.credential_paths?.length ?? 0) > 0);
                            setUninstallModalSpec(spec);
                          }}
                        >
                          卸载本机并清理凭据
                        </button>
                        <button
                          className={`${btnCls} bg-slate-700 hover:bg-slate-600 text-slate-300`}
                          disabled={busy}
                          onClick={() => void handleToggleKeepLocal(spec.id, true)}
                        >
                          保留本机
                        </button>
                      </>
                    )}

                    {isServer && localInfo?.kept_local && (
                      <button
                        className={`${btnCls} bg-slate-700 hover:bg-slate-600 text-slate-300`}
                        disabled={busy}
                        onClick={() => void handleToggleKeepLocal(spec.id, false)}
                      >
                        取消保留
                      </button>
                    )}

                    <button
                      className={`${btnCls} bg-slate-800 hover:bg-slate-700 border border-slate-700 text-slate-300`}
                      disabled={busy}
                      onClick={() => void handleProbeCli(spec.id)}
                    >
                      检查状态
                    </button>

                    {!isServer && loc?.installed && (
                      <span className="text-[11px] text-emerald-300">
                        本机可用{loc.version ? ` (${loc.version})` : ""}
                      </span>
                    )}
                  </div>
                </div>
              );
            })}
          </div>
        </div>
      )}

      {/* 5. 双端定时任务 */}
      {subTab === "schedules" && (
        <div className="space-y-4">
          <div className="rounded-xl border border-slate-700 bg-slate-800/50 p-4 space-y-3">
            <h3 className="text-sm font-semibold">新建定时任务（明确区分执行位置）</h3>
            <div className="grid grid-cols-1 md:grid-cols-2 gap-3">
              <div>
                <label className="block text-xs text-slate-300 mb-1">任务名称</label>
                <input
                  className={inputCls}
                  placeholder="例如：每日 9 点阿里云账单巡检发飞书"
                  value={jobName}
                  onChange={(e) => setJobName(e.target.value)}
                />
              </div>
              <div>
                <label className="block text-xs text-slate-300 mb-1">执行归属（关键区分）</label>
                <select
                  className={inputCls}
                  value={jobTarget}
                  onChange={(e) => setJobTarget(e.target.value as "server" | "local_device")}
                >
                  <option value="server">服务端 7×24 执行（云CLI、飞书、SSH、网页监控，关机照常跑）</option>
                  <option value="local_device">
                    绑定本机执行（{scheduleView?.current_device_name || "本机"}：桌面整理、本地软件/文件）
                  </option>
                </select>
              </div>
              <div>
                <label className="block text-xs text-slate-300 mb-1">Cron 表达式（分 时 日 月 周）</label>
                <input
                  className={inputCls}
                  placeholder="0 9 * * 1-5"
                  value={jobCron}
                  onChange={(e) => setJobCron(e.target.value)}
                />
              </div>
              <div className="grid grid-cols-2 gap-2">
                <div>
                  <label className="block text-xs text-slate-300 mb-1">时区</label>
                  <input
                    className={inputCls}
                    value={jobTimezone}
                    onChange={(e) => setJobTimezone(e.target.value)}
                  />
                </div>
                <div>
                  <label className="block text-xs text-slate-300 mb-1">本机漏跑策略</label>
                  <select
                    className={inputCls}
                    value={jobMisfire}
                    onChange={(e) => setJobMisfire(e.target.value as any)}
                    disabled={jobTarget === "server"}
                  >
                    <option value="skip">跳过等下次</option>
                    <option value="run_once_on_online">上线补跑一次</option>
                    <option value="notify_missed">仅通知已错过</option>
                  </select>
                </div>
              </div>
            </div>
            <div>
              <label className="block text-xs text-slate-300 mb-1">AI 执行指令</label>
              <textarea
                rows={2}
                className={inputCls}
                placeholder="描述到点后 AI 需要执行的步骤与输出要求..."
                value={jobPrompt}
                onChange={(e) => setJobPrompt(e.target.value)}
              />
            </div>
            {jobTarget === "server" && (
              <div>
                <label className="block text-xs text-slate-300 mb-1">结果推送 Webhook（可选，支持飞书自定义机器人）</label>
                <input
                  className={inputCls}
                  placeholder="https://open.feishu.cn/open-apis/bot/v2/hook/..."
                  value={jobWebhook}
                  onChange={(e) => setJobWebhook(e.target.value)}
                />
              </div>
            )}
            <button
              className={`${btnCls} bg-sky-600 hover:bg-sky-500 text-white`}
              disabled={busy}
              onClick={handleCreateJob}
            >
              保存定时任务
            </button>
          </div>

          <div className="grid grid-cols-1 md:grid-cols-2 gap-3">
            {scheduleView?.jobs.map((j) => (
              <div key={j.id} className="rounded-xl border border-slate-700 bg-slate-800/50 p-4 space-y-2">
                <div className="flex items-center justify-between gap-2">
                  <strong className="text-sm">{j.name}</strong>
                  <span
                    className={`rounded-full px-2 py-0.5 text-[11px] font-medium ${
                      j.execution_target === "server"
                        ? "bg-sky-500/20 text-sky-300"
                        : "bg-amber-500/20 text-amber-300"
                    }`}
                  >
                    {j.execution_target === "server"
                      ? "服务端 7×24"
                      : `本机：${j.target_device_name || j.target_device_id || "未绑定"}`}
                  </span>
                </div>
                <div className="text-xs text-slate-400">
                  Cron: <code>{j.cron_expr}</code> ({j.timezone}) · 下次：{j.next_run_at || "-"}
                </div>
                <div className="text-xs text-slate-200">{j.prompt}</div>
                <div className="flex flex-wrap gap-2 pt-1">
                  <button
                    className={`${btnCls} bg-slate-700 hover:bg-slate-600 text-slate-100`}
                    onClick={() => ipc.cloudSaveScheduledJob({ ...j, enabled: !j.enabled }).then(loadSchedules)}
                  >
                    {j.enabled ? "暂停" : "启用"}
                  </button>
                  <button
                    className={`${btnCls} bg-sky-600/80 hover:bg-sky-600 text-white`}
                    onClick={() =>
                      ipc
                        .cloudRunScheduledJobNow(j.id)
                        .then(() => {
                          setNotice({ kind: "ok", text: `已触发定时任务「${j.name}」` });
                          loadSchedules();
                        })
                        .catch((e) => setNotice({ kind: "err", text: String(e) }))
                    }
                  >
                    立即执行
                  </button>
                  <button
                    className={`${btnCls} bg-rose-600/70 hover:bg-rose-600 text-white`}
                    onClick={() => ipc.cloudDeleteScheduledJob(j.id).then(loadSchedules)}
                  >
                    删除
                  </button>
                </div>
              </div>
            ))}
          </div>

          {scheduleView && scheduleView.runs.length > 0 && (
            <div className="rounded-xl border border-slate-700 bg-slate-800/50 p-4 space-y-2">
              <h3 className="text-sm font-semibold">最近执行记录（服务端 + 本机聚合）</h3>
              {scheduleView.runs.slice(0, 15).map((r) => (
                <div key={r.id} className="rounded-lg bg-slate-900/70 p-2.5 text-xs flex flex-col gap-1">
                  <div className="flex items-center justify-between">
                    <span className="font-medium text-slate-200">{r.job_name || r.job_id}</span>
                    <div className="flex gap-1.5">
                      <span className="rounded bg-slate-700 px-1.5 py-0.5 text-[11px]">
                        {r.runner_type === "server" ? "服务端" : `本机 ${r.device_id}`}
                      </span>
                      <span
                        className={`rounded px-1.5 py-0.5 text-[11px] ${
                          r.status === "success"
                            ? "bg-emerald-500/20 text-emerald-300"
                            : r.status === "error"
                            ? "bg-rose-500/20 text-rose-300"
                            : "bg-amber-500/20 text-amber-300"
                        }`}
                      >
                        {r.status}
                      </span>
                    </div>
                  </div>
                  <div className="text-slate-400">{r.started_at}</div>
                  <div className="text-slate-300 whitespace-pre-wrap">{r.summary}</div>
                </div>
              ))}
            </div>
          )}
        </div>
      )}

      {/* 云端 CLI AI 登录聊天弹窗 */}
      {loginTarget && (
        <CloudCliLoginModal
          spec={loginTarget.spec}
          accountId={loginTarget.accountId}
          accountLabel={loginTarget.accountLabel}
          localInstall={cliOverview?.local_installs?.[loginTarget.spec.id]}
          onClose={() => setLoginTarget(null)}
          onCompleted={(syncRes) => {
            void loadCli();
            if (syncRes?.message) {
              setNotice({ kind: "ok", text: syncRes.message });
            }
          }}
          onRequestUninstallLocal={(spec) => {
            const info = cliOverview?.local_installs?.[spec.id];
            setUninstallRemoveBin(Boolean(info?.installed));
            setUninstallRemoveCreds((info?.credential_paths?.length ?? 0) > 0);
            setUninstallModalSpec(spec);
          }}
        />
      )}

      {/* 新增云端隔离账户弹窗 */}
      {addAccountTool &&
        createPortal(
          <div
            className="fixed inset-0 z-[100] flex items-center justify-center bg-black/45 p-4"
            style={{ margin: 0 }}
          >
            <div className="w-full max-w-md rounded-2xl border border-slate-200 bg-white shadow-2xl text-slate-900 overflow-hidden">
              <div className="border-b border-slate-200 bg-slate-50 px-5 py-3.5">
                <h3 className="text-sm font-semibold text-slate-900">
                  为 {addAccountTool.name} 添加云端新账户
                </h3>
                <p className="text-[11px] text-slate-500 mt-0.5">
                  新账户拥有完全独立的云端隔离目录，不会覆盖或影响已登录的个人/公司账户。
                </p>
              </div>
              <div className="p-5 space-y-3 text-xs">
                <div>
                  <label className="block text-slate-700 font-medium mb-1">账户名称</label>
                  <input
                    autoFocus
                    className="w-full rounded-lg border border-slate-300 bg-white px-3 py-2 text-sm text-slate-900 focus:outline-none focus:border-amber-500"
                    placeholder="例如：个人、公司、客户A、测试环境"
                    value={newAccountLabel}
                    onChange={(e) => setNewAccountLabel(e.target.value)}
                    onKeyDown={(e) => {
                      if (e.key === "Enter" && newAccountLabel.trim()) {
                        void handleCreateAccountAndLogin();
                      }
                    }}
                  />
                </div>
                <div className="flex flex-wrap gap-1.5">
                  {["个人", "公司", "测试"].map((preset) => (
                    <button
                      key={preset}
                      type="button"
                      onClick={() => setNewAccountLabel(preset)}
                      className="rounded-md bg-slate-100 hover:bg-amber-50 border border-slate-200 hover:border-amber-300 px-2.5 py-1 text-[11px] text-slate-700"
                    >
                      {preset}
                    </button>
                  ))}
                </div>
              </div>
              <div className="flex justify-end gap-2 border-t border-slate-200 bg-slate-50 px-5 py-3">
                <button
                  className="rounded-lg border border-slate-200 bg-white hover:bg-slate-100 px-3.5 py-1.5 text-xs text-slate-600"
                  disabled={busy}
                  onClick={() => setAddAccountTool(null)}
                >
                  取消
                </button>
                <button
                  className="rounded-lg bg-amber-600 hover:bg-amber-700 px-4 py-1.5 text-xs font-medium text-white disabled:opacity-40"
                  disabled={busy || !newAccountLabel.trim()}
                  onClick={() => void handleCreateAccountAndLogin()}
                >
                  创建并立即云端登录
                </button>
              </div>
            </div>
          </div>,
          document.body
        )}

      {/* 重命名云端账户弹窗 */}
      {renameTarget &&
        createPortal(
          <div
            className="fixed inset-0 z-[100] flex items-center justify-center bg-black/45 p-4"
            style={{ margin: 0 }}
          >
            <div className="w-full max-w-sm rounded-2xl border border-slate-200 bg-white shadow-2xl text-slate-900 overflow-hidden">
              <div className="border-b border-slate-200 bg-slate-50 px-5 py-3.5">
                <h3 className="text-sm font-semibold text-slate-900">重命名云端账户</h3>
              </div>
              <div className="p-5 text-xs">
                <input
                  autoFocus
                  className="w-full rounded-lg border border-slate-300 bg-white px-3 py-2 text-sm text-slate-900 focus:outline-none focus:border-amber-500"
                  placeholder="例如：个人、公司"
                  value={renameTarget.label}
                  onChange={(e) =>
                    setRenameTarget((prev) => (prev ? { ...prev, label: e.target.value } : null))
                  }
                  onKeyDown={(e) => {
                    if (e.key === "Enter" && renameTarget.label.trim()) {
                      void handleRenameAccount();
                    }
                  }}
                />
              </div>
              <div className="flex justify-end gap-2 border-t border-slate-200 bg-slate-50 px-5 py-3">
                <button
                  className="rounded-lg border border-slate-200 bg-white hover:bg-slate-100 px-3.5 py-1.5 text-xs text-slate-600"
                  disabled={busy}
                  onClick={() => setRenameTarget(null)}
                >
                  取消
                </button>
                <button
                  className="rounded-lg bg-amber-600 hover:bg-amber-700 px-4 py-1.5 text-xs font-medium text-white disabled:opacity-40"
                  disabled={busy || !renameTarget.label.trim()}
                  onClick={() => void handleRenameAccount()}
                >
                  保存
                </button>
              </div>
            </div>
          </div>,
          document.body
        )}

      {/* 卸载本机 CLI 并清理凭据确认弹窗 */}
      {uninstallModalSpec &&
        (() => {
          const info = cliOverview?.local_installs?.[uninstallModalSpec.id];
          return createPortal(
            <div
              className="fixed inset-0 z-[100] flex items-center justify-center bg-black/45 p-4"
              style={{ margin: 0 }}
            >
              <div className="w-full max-w-lg rounded-2xl border border-slate-200 bg-white shadow-2xl text-slate-900 overflow-hidden">
                <div className="border-b border-slate-200 bg-slate-50 px-5 py-3.5">
                  <h3 className="text-sm font-semibold text-amber-800">
                    卸载本机 {uninstallModalSpec.name} 并清理本地凭据
                  </h3>
                  <p className="text-[11px] text-slate-500 mt-0.5">
                    云端服务端已完成登录且关联外部 Skill 已切至云端执行，可安全清理本机残留。
                  </p>
                </div>
                <div className="p-5 space-y-3 text-xs">
                  {info?.installed && (
                    <label className="flex items-start gap-2.5 rounded-xl border border-slate-200 bg-slate-50 p-3 cursor-pointer">
                      <input
                        type="checkbox"
                        className="mt-0.5"
                        checked={uninstallRemoveBin}
                        onChange={(e) => setUninstallRemoveBin(e.target.checked)}
                      />
                      <div className="space-y-1 min-w-0">
                        <div className="font-medium text-slate-900">
                          卸载本机 CLI 程序（来源：{info.install_source}）
                        </div>
                        <div className="text-[11px] text-slate-500 break-all">
                          路径：{info.binary_path}
                        </div>
                        {info.can_auto_uninstall && info.uninstall_cmd ? (
                          <div className="rounded bg-white border border-slate-200 px-2 py-1 font-mono text-[11px] text-slate-700 break-all">
                            {info.uninstall_cmd}
                          </div>
                        ) : (
                          <div className="text-[11px] text-amber-700">
                            未能识别自动卸载器，勾选后将提示手动删除路径，不会误删系统运行时。
                          </div>
                        )}
                      </div>
                    </label>
                  )}

                  {(info?.credential_paths?.length ?? 0) > 0 && (
                    <label className="flex items-start gap-2.5 rounded-xl border border-slate-200 bg-slate-50 p-3 cursor-pointer">
                      <input
                        type="checkbox"
                        className="mt-0.5"
                        checked={uninstallRemoveCreds}
                        onChange={(e) => setUninstallRemoveCreds(e.target.checked)}
                      />
                      <div className="space-y-1 min-w-0">
                        <div className="font-medium text-slate-900">
                          同时清理本机旧凭据目录/文件（共 {info?.credential_paths.length} 处）
                        </div>
                        <div className="space-y-0.5 font-mono text-[11px] text-slate-600 break-all">
                          {info?.credential_paths.map((p) => (
                            <div key={p}>• {p}</div>
                          ))}
                        </div>
                      </div>
                    </label>
                  )}
                </div>
                <div className="flex items-center justify-end gap-2 border-t border-slate-200 bg-slate-50 px-5 py-3">
                  <button
                    className="rounded-lg border border-slate-200 bg-white hover:bg-slate-100 px-3.5 py-1.5 text-xs text-slate-600"
                    disabled={busy}
                    onClick={() => setUninstallModalSpec(null)}
                  >
                    取消
                  </button>
                  <button
                    className="rounded-lg bg-amber-600 hover:bg-amber-700 px-4 py-1.5 text-xs font-medium text-white disabled:opacity-40"
                    disabled={busy || (!uninstallRemoveBin && !uninstallRemoveCreds)}
                    onClick={() => void handleConfirmUninstallLocal()}
                  >
                    确认卸载并清理
                  </button>
                </div>
              </div>
            </div>,
            document.body
          );
        })()}
    </div>
  );
}
