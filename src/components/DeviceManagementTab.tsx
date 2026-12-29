import { useEffect, useMemo, useState } from "react";
import { confirm, open } from "@tauri-apps/plugin-dialog";
import {
  ipc,
  type RelayClientDownloadLink,
  type RelayClientInfo,
  type RelayDevice,
  type RelayGroup,
} from "../lib/ipc";
import Icon from "./Icon";

const btnBase =
  "inline-flex items-center justify-center gap-1.5 rounded-lg px-3 py-1.5 text-xs font-medium disabled:opacity-40 disabled:cursor-not-allowed transition";

function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return "0 B";
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(2)} MB`;
}

export default function DeviceManagementTab() {
  const [devices, setDevices] = useState<RelayDevice[] | null>(null);
  const [error, setError] = useState("");
  const [notice, setNotice] = useState("");
  const [filter, setFilter] = useState("");
  const [groups, setGroups] = useState<RelayGroup[]>();
  const [group, setGroup] = useState("*");
  const [state, setState] = useState("*");
  const [checked, setChecked] = useState<string[]>([]);
  const [editing, setEditing] = useState<{ kind: "group" | "rename"; id?: string; name: string }>();
  const [running, setRunning] = useState(false);
  const [results, setResults] = useState<Record<string, string>>({});
  const [problem, setProblem] = useState("");
  const [refresh, setRefresh] = useState(0);
  const [busyId, setBusyId] = useState<string | null>(null);

  // 目标端安装程序（shiguang-device.exe）下载状态
  const [clientInfo, setClientInfo] = useState<RelayClientInfo | null>(null);
  const [clientInfoErr, setClientInfoErr] = useState("");
  const [downloadLink, setDownloadLink] = useState<RelayClientDownloadLink | null>(null);
  const [downloadBusy, setDownloadBusy] = useState<"download" | "copy" | "refresh" | null>(null);
  const [copied, setCopied] = useState(false);

  useEffect(() => {
    let active = true;
    let next: number | undefined;
    async function load() {
      try {
        const result = await ipc.cloudRelayDevices();
        if (active) {
          setDevices(result.devices);
          setGroups(result.groups);
          setGroup((g) => (!g || g === "*" || result.groups?.some((x) => x.id === g) ? g : "*"));
          setError("");
        }
      } catch (e) {
        if (active) setError(String(e));
      } finally {
        if (active) next = window.setTimeout(load, 3500);
      }
    }
    void load();
    return () => {
      active = false;
      window.clearTimeout(next);
    };
  }, [refresh]);

  useEffect(() => {
    let active = true;
    async function loadClientInfo() {
      try {
        const info = await ipc.cloudRelayClientInfo();
        if (active) {
          setClientInfo(info);
          setClientInfoErr("");
        }
      } catch (e) {
        if (active) {
          setClientInfo(null);
          setClientInfoErr(String(e));
        }
      }
    }
    void loadClientInfo();
    return () => {
      active = false;
    };
  }, [refresh]);

  useEffect(() => {
    if (!notice) return;
    const t = window.setTimeout(() => setNotice(""), 3600);
    return () => window.clearTimeout(t);
  }, [notice]);

  useEffect(() => {
    if (!copied) return;
    const t = window.setTimeout(() => setCopied(false), 2200);
    return () => window.clearTimeout(t);
  }, [copied]);

  const filtered = useMemo(() => {
    if (!devices) return [];
    const q = filter.trim().toLowerCase();
    const list = q
      ? devices.filter((d) => d.name.toLowerCase().includes(q) || d.id.toLowerCase().includes(q))
      : devices;
    return list
      .filter(
        (d) =>
          (group === "*" || (d.group_id ?? "") === group) &&
          (state === "*" || (state === "online" ? d.online : state === "stopped" ? d.stopped : !d.online)),
      )
      .sort((a, b) => {
        if (a.online !== b.online) return a.online ? -1 : 1;
        return a.name.localeCompare(b.name, "zh-CN");
      });
  }, [devices, filter, group, state]);
  const selected = filtered.filter((d) => checked.includes(d.id));
  const activeGroup = groups?.find((g) => g.id === group);
  const control = `${btnBase} border border-[#d6dde6] bg-white text-[#334155] hover:border-[#dfa658]`;
  useEffect(() => setChecked([]), [filter, group, state]);

  async function manage(action: Record<string, unknown>, targets?: RelayDevice[]) {
    if (running) return;
    setProblem("");
    setRunning(true);
    try {
      if (!targets) {
        await ipc.relayManage(action);
        setEditing(undefined);
        setRefresh((v) => v + 1);
        return;
      }
      const names =
        targets
          .slice(0, 4)
          .map((d) => d.name)
          .join("、") + (targets.length > 4 ? "…" : "");
      if (
        action.kind === "stop" &&
        !(await confirm(
          `将停止 ${names}（${targets.length} 台）的访问并关闭自启。只能在目标电脑上手动重新启动。离线设备不会排队下线。`,
          { title: "确认下线", kind: "warning" },
        ))
      )
        return;
      if (action.kind === "update") {
        const path = await open({
          multiple: false,
          filters: [{ name: "已签名的拾光设备端", extensions: ["exe"] }],
        });
        if (typeof path !== "string") return;
        const release = await ipc.relayInspectUpdate(path);
        const same = targets.filter((d) => d.version === release.version).length;
        if (same === targets.length) {
          setNotice(`所选设备均已是 v${release.version}`);
          return;
        }
        if (
          !(await confirm(
            `将 ${names} 更新到 v${release.version}？共 ${targets.length} 台，跳过同版本 ${same} 台。\n${path}\n更新后设备端会重启。离线任务会保留到下次接入，旧版需先手动升级。`,
            { title: "确认更新" },
          ))
        )
          return;
        targets = targets.filter((d) => d.version !== release.version);
        action = { ...action, ...(await ipc.relayUploadUpdate(path, release.hash)) };
      }
      let failed = 0;
      for (const d of targets) {
        let message = "";
        try {
          const res = await ipc.relayManage({ ...action, id: d.id });
          if (res.error) throw Error(res.error);
          if (action.kind === "stop" && !res.stopped) throw Error("设备未确认下线");
          message = res.pending ? "" : "已完成";
        } catch (e) {
          message = String(e);
          failed++;
        }
        setResults((prev) => ({ ...prev, [d.id]: message }));
      }
      if (!failed) {
        setEditing(undefined);
        setChecked([]);
        setNotice(`${targets.length} 台设备已提交`);
      } else setProblem(`${failed} 台未能提交，请查看设备旁的提示`);
      setRefresh((v) => v + 1);
    } catch (e) {
      setProblem(String(e));
    } finally {
      setRunning(false);
    }
  }

  const onlineCount = useMemo(() => (devices ?? []).filter((d) => d.online).length, [devices]);

  async function ensureDownloadLink(forceNew = false): Promise<RelayClientDownloadLink> {
    if (!forceNew && downloadLink) {
      const expiresMs = Date.parse(downloadLink.expires_at);
      if (Number.isFinite(expiresMs) && expiresMs - Date.now() > 10 * 60 * 1000) {
        return downloadLink;
      }
    }
    const created = await ipc.cloudRelayCreateClientDownloadLink(24);
    setDownloadLink(created);
    return created;
  }

  async function handleDownloadClient() {
    setDownloadBusy("download");
    try {
      const link = await ensureDownloadLink(false);
      await ipc.openExternal(link.url);
      setNotice(`已在浏览器启动下载 ${link.filename}（链接 24 小时有效）`);
    } catch (e) {
      setError(String(e));
    } finally {
      setDownloadBusy(null);
    }
  }

  async function handleCopyDownloadLink(forceNew = false) {
    setDownloadBusy(forceNew ? "refresh" : "copy");
    try {
      const link = await ensureDownloadLink(forceNew);
      await navigator.clipboard.writeText(link.url);
      setCopied(true);
      setNotice(
        `已复制 ${link.filename} 下载链接（24 小时内有效，可直接发送到其他 Windows 电脑浏览器打开下载）`,
      );
    } catch (e) {
      setError(String(e));
    } finally {
      setDownloadBusy(null);
    }
  }

  async function openDevice(item: RelayDevice) {
    if (!item.online || error) return;
    setBusyId(item.id);
    try {
      await ipc.cloudRelayOpenWindow(item.id, item.name);
    } catch (e) {
      setError(String(e));
    } finally {
      setBusyId(null);
    }
  }

  async function removeDevice(item: RelayDevice) {
    const ok = await confirm(
      `确定移除设备「${item.name}」并吊销其访问凭证吗？\n目标电脑重新接入前将无法再连接。`,
      { title: "移除设备", kind: "warning" },
    );
    if (!ok) return;
    setBusyId(item.id);
    try {
      await ipc.cloudRelayRevoke(item.id);
      setNotice(`已移除设备：${item.name}`);
      setRefresh((v) => v + 1);
    } catch (e) {
      setError(String(e));
    } finally {
      setBusyId(null);
    }
  }

  const clientAvailable = Boolean(clientInfo?.available);

  return (
    <section className="flex min-h-0 flex-1 flex-col gap-4 overflow-auto p-5">
      {/* 顶部标题栏 + 统计 + 筛选 */}
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <div className="flex items-center gap-2.5">
            <h2 className="text-base font-semibold text-[#1f2329]">设备管理</h2>
            {devices && (
              <span className="inline-flex items-center gap-1.5 rounded-full bg-[#f5f7fa] border border-[#e2e6ec] px-2.5 py-0.5 text-xs text-[#475569]">
                <span
                  className={`h-1.5 w-1.5 rounded-full ${onlineCount > 0 ? "bg-emerald-500" : "bg-slate-400"}`}
                />
                在线 {onlineCount} / 共 {devices.length} 台
              </span>
            )}
          </div>
          <p className="mt-0.5 text-xs text-[#64748b]">
            双击或在右侧点击「打开工作台」，将在独立大窗口中打开目标设备文件管理与拾光 AI 协作。
          </p>
        </div>

        <div className="flex items-center gap-2">
          <div className="relative w-52">
            <Icon
              name="search"
              className="pointer-events-none absolute left-2.5 top-1/2 -translate-y-1/2 w-3.5 h-3.5 text-slate-400"
            />
            <input
              aria-label="搜索设备"
              placeholder="搜索设备名称或 ID…"
              value={filter}
              onChange={(e) => setFilter(e.target.value)}
              className="w-full rounded-lg border border-[#dce1e8] bg-white pl-8 pr-2.5 py-1.5 text-xs text-[#1f2329] focus:border-[#bc5228] focus:outline-none"
            />
          </div>
          <button
            type="button"
            className={`${btnBase} border border-[#d6dde6] bg-white text-[#334155] hover:bg-[#fff7eb] hover:border-[#dfa658] hover:text-[#7c3f12]`}
            onClick={() => setRefresh((v) => v + 1)}
          >
            <Icon name="refresh" className="w-3.5 h-3.5" />
            刷新
          </button>
        </div>
      </div>

      {/* 目标设备客户端安装程序下载卡片 */}
      <div className="rounded-xl border border-[#ebd7bb] bg-[#fffaf2] px-4 py-3">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <div className="flex min-w-0 items-center gap-3">
            <div className="flex h-9 w-9 shrink-0 items-center justify-center rounded-lg border border-[#f2cfa0] bg-[#fff2dc] text-[#bc5228]">
              <Icon name="download" className="w-4 h-4" />
            </div>
            <div className="min-w-0">
              <div className="flex flex-wrap items-center gap-2">
                <span className="text-xs font-semibold text-[#1f2329]">目标设备端程序</span>
                <code className="rounded bg-white/90 border border-[#eadbc7] px-1.5 py-0.5 font-mono text-[11px] text-[#7c3f12]">
                  {clientInfo?.filename || "shiguang-device.exe"}
                </code>
                {clientAvailable && clientInfo ? (
                  <span className="text-[11px] text-[#64748b]">
                    {formatBytes(clientInfo.size_bytes)} · 链接 24 小时有效（含鉴权令牌）
                  </span>
                ) : (
                  <span className="text-[11px] text-[#94a3b8]">
                    {clientInfoErr ? "暂不可用" : "服务端尚未上传安装包"}
                  </span>
                )}
              </div>
              <p className="mt-0.5 text-[11px] leading-4 text-[#64748b]">
                在其他 Windows 电脑打开下载链接即可获取并一键接入本服务端，无需公网暴露安装程序。
              </p>
            </div>
          </div>

          <div className="flex shrink-0 items-center gap-2">
            <button
              type="button"
              disabled={!clientAvailable || downloadBusy !== null}
              onClick={() => void handleDownloadClient()}
              className={`${btnBase} bg-[#bc5228] text-white hover:bg-[#a4451f] shadow-sm`}
            >
              <Icon name="download" className="w-3.5 h-3.5" />
              {downloadBusy === "download" ? "准备中…" : "点击下载"}
            </button>
            <button
              type="button"
              disabled={!clientAvailable || downloadBusy !== null}
              onClick={() => void handleCopyDownloadLink(false)}
              className={`${btnBase} border border-[#dfa658] bg-white text-[#7c3f12] hover:bg-[#fff3df]`}
            >
              <Icon name={copied ? "check" : "copy"} className="w-3.5 h-3.5" />
              {downloadBusy === "copy" ? "生成中…" : copied ? "已复制链接" : "复制下载链接"}
            </button>
          </div>
        </div>

        {downloadLink && (
          <div className="mt-2.5 flex flex-wrap items-center justify-between gap-2 rounded-lg border border-[#edd9bc] bg-white px-2.5 py-1.5">
            <span
              className="min-w-0 flex-1 truncate font-mono text-[11px] text-[#475569] select-all"
              title={downloadLink.url}
            >
              {downloadLink.url}
            </span>
            <div className="flex shrink-0 items-center gap-2 text-[11px] text-[#64748b]">
              <span>有效期至 {new Date(downloadLink.expires_at).toLocaleString()}</span>
              <button
                type="button"
                disabled={downloadBusy !== null}
                onClick={() => void handleCopyDownloadLink(true)}
                className="font-medium text-[#bc5228] hover:underline disabled:opacity-40"
              >
                {downloadBusy === "refresh" ? "刷新中…" : "重新生成"}
              </button>
            </div>
          </div>
        )}
      </div>

      {error && (
        <div
          role="alert"
          className="rounded-lg border border-rose-200 bg-rose-50 px-3 py-2 text-xs text-rose-700"
        >
          {error}
        </div>
      )}
      {notice && (
        <div
          role="status"
          className="rounded-lg border border-[#f0d3a5] bg-[#fff8ec] px-3 py-2 text-xs text-[#875318]"
        >
          {notice}
        </div>
      )}

      {groups ? (
        <fieldset disabled={running || !!error} className="flex flex-wrap items-center gap-2 text-xs">
          <select
            aria-label="分组筛选"
            className={control}
            value={group}
            onChange={(e) => setGroup(e.target.value)}
          >
            <option value="*">全部分组</option>
            <option value="">未分组</option>
            {groups.map((g) => (
              <option key={g.id} value={g.id}>
                {g.name}
              </option>
            ))}
          </select>
          <select
            aria-label="在线状态"
            className={control}
            value={state}
            onChange={(e) => setState(e.target.value)}
          >
            <option value="*">全部状态</option>
            <option value="online">在线</option>
            <option value="offline">离线</option>
            <option value="stopped">主动下线</option>
          </select>
          <button className={control} onClick={() => setEditing({ kind: "group", name: "" })}>
            新建分组
          </button>
          {activeGroup && (
            <>
              <button className={control} onClick={() => setEditing({ kind: "group", ...activeGroup })}>
                修改组名
              </button>
              <button
                className={control}
                onClick={async () => {
                  if (await confirm(`删除「${activeGroup.name}」？组内设备将移至未分组。`))
                    void manage({ kind: "delete_group", id: group });
                }}
              >
                删除分组
              </button>
            </>
          )}
          {filtered.length > 0 && (
            <label className="flex items-center gap-1 ml-auto">
              <input
                type="checkbox"
                checked={selected.length === filtered.length}
                onChange={(e) => setChecked(e.target.checked ? filtered.map((d) => d.id) : [])}
              />
              全选当前 {filtered.length} 台
            </label>
          )}
          {!!selected.length && (
            <div className="flex w-full items-center gap-2 flex-wrap">
              已选 {selected.length} 台
              <select
                className={control}
                aria-label="移动分组"
                value="*"
                onChange={(e) => void manage({ kind: "move", group: e.target.value || null }, selected)}
              >
                <option disabled value="*">
                  移动到…
                </option>
                <option value="">未分组</option>
                {groups.map((g) => (
                  <option key={g.id} value={g.id}>
                    {g.name}
                  </option>
                ))}
              </select>
              {[true, false].map((enabled) => (
                <button
                  key={String(enabled)}
                  className={control}
                  onClick={() => void manage({ kind: "autostart", enabled }, selected)}
                >
                  {enabled ? "开启" : "关闭"}自启
                </button>
              ))}
              <button className={control} onClick={() => void manage({ kind: "update" }, selected)}>
                更新设备端
              </button>
              <button
                className={`${control} text-rose-600`}
                onClick={() => void manage({ kind: "stop" }, selected)}
              >
                下线
              </button>
              <button onClick={() => setChecked([])}>取消选择</button>
            </div>
          )}
          {editing && (
            <form
              className="flex w-full gap-2 items-center"
              onSubmit={(e) => {
                e.preventDefault();
                void manage(editing);
              }}
            >
              {editing.kind === "rename" ? "设备名称" : "分组名称"}
              <input
                autoFocus
                required
                maxLength={80}
                className={control}
                value={editing.name}
                onChange={(e) => setEditing({ ...editing, name: e.target.value })}
              />
              <button className={control} disabled={!editing.name.trim()}>
                保存
              </button>
              <button type="button" onClick={() => setEditing(undefined)}>
                取消
              </button>
            </form>
          )}
        </fieldset>
      ) : (
        devices && (
          <p className="text-xs text-slate-500">
            当前服务端仅支持基础设备访问，升级服务端后可使用分组和批量操作。
          </p>
        )
      )}
      {running && (
        <p role="status" className="text-xs">
          正在处理，请稍候…
        </p>
      )}
      {problem && (
        <p role="alert" className="text-xs text-rose-600">
          {problem}
        </p>
      )}
      {/* 设备列表 */}
      <div className="min-h-[150px] flex-1 overflow-auto scrollbar-thin">
        {!devices ? (
          !error && <p className="py-12 text-center text-sm text-[#64748b]">正在读取设备列表…</p>
        ) : !devices.length ? (
          <div className="flex flex-col items-center justify-center rounded-xl border border-dashed border-[#d6dde6] bg-[#fafbfc] px-6 py-14 text-center">
            <div className="flex h-11 w-11 items-center justify-center rounded-xl bg-[#fff4e2] border border-[#f2cfa0] text-[#bc5228] mb-3">
              <Icon name="server" className="w-5 h-5" />
            </div>
            <p className="text-sm font-medium text-[#1f2329]">暂无已接入设备</p>
            <p className="mt-1 max-w-md text-xs leading-5 text-[#64748b]">
              点击上方按钮下载或复制链接，在目标 Windows 电脑上运行{" "}
              <code className="rounded bg-[#f1f3f6] px-1.5 py-0.5 font-mono text-[#1f2329]">
                shiguang-device.exe
              </code>
              ，连上同一个拾光服务端后会自动出现在这里。
            </p>
          </div>
        ) : !filtered.length ? (
          <p className="py-12 text-center text-xs text-[#64748b]">没有匹配的设备</p>
        ) : (
          <div className="grid grid-cols-1 gap-2">
            {filtered.map((item) => {
              const isOnline = item.online && !error;
              const isBusy = busyId === item.id;
              return (
                <div
                  key={item.id}
                  onDoubleClick={(e) =>
                    !(e.target as HTMLElement).closest("button,input") && isOnline && void openDevice(item)
                  }
                  className={`server-card flex items-center justify-between gap-3 rounded-xl p-4 ${
                    isOnline ? "is-connected cursor-pointer" : "opacity-80"
                  }`}
                >
                  <div className="flex min-w-0 items-center gap-3">
                    {groups && (
                      <input
                        type="checkbox"
                        disabled={running}
                        aria-label={`选择 ${item.name}`}
                        checked={checked.includes(item.id)}
                        onChange={(e) =>
                          setChecked(
                            e.target.checked ? [...checked, item.id] : checked.filter((id) => id !== item.id),
                          )
                        }
                      />
                    )}
                    <div
                      className={`flex h-10 w-10 shrink-0 items-center justify-center rounded-xl border ${
                        isOnline
                          ? "bg-[#fff4e2] border-[#f2cfa0] text-[#bc5228]"
                          : "bg-[#f5f7fa] border-[#e2e6ec] text-[#94a3b8]"
                      }`}
                    >
                      <Icon name="server" className="w-5 h-5" />
                    </div>
                    <div className="min-w-0">
                      <div className="flex items-center gap-2">
                        <span className="truncate text-sm font-semibold text-[#1f2329]" title={item.name}>
                          {item.name}
                        </span>
                        <span
                          className={`inline-flex shrink-0 items-center gap-1 rounded-full px-2 py-0.5 text-[11px] font-medium ${
                            isOnline
                              ? "bg-emerald-50 text-emerald-700 border border-emerald-200"
                              : "bg-slate-100 text-slate-500 border border-slate-200"
                          }`}
                        >
                          <span
                            className={`h-1.5 w-1.5 rounded-full ${
                              isOnline ? "bg-emerald-500 animate-pulse" : "bg-slate-400"
                            }`}
                          />
                          {error ? "未知" : isOnline ? "在线" : item.stopped ? "主动下线" : "离线"}
                        </span>
                      </div>
                      <div className="mt-1 truncate font-mono text-[11px] text-[#64748b]">
                        {groups?.find((g) => g.id === item.group_id)?.name || "未分组"} ·{" "}
                        {item.version ? `v${item.version}` : isOnline && groups ? "旧版设备端" : "版本未知"} ·
                        自启{item.autostart == null ? "未知" : item.autostart ? "已开" : "已关"} ·{" "}
                        {item.id.slice(0, 8)}
                      </div>
                      {item.tasks
                        ?.filter((t) => t.kind === "update" || t.status !== "已完成")
                        .map((t) => (
                          <div key={t.ticket} className="mt-1 text-xs text-amber-800">
                            {t.kind === "update"
                              ? `更新至 ${t.version}`
                              : t.kind === "rename"
                                ? "同步名称"
                                : `${t.enabled ? "开启" : "关闭"}自启`}
                            ：
                            {t.status === "待执行" && !item.version && isOnline
                              ? "需先手动升级旧版"
                              : t.status}
                            {!["执行中", "已完成", "等待重启", "待执行"].includes(t.status) && (
                              <button
                                className="ml-2 underline"
                                disabled={running}
                                onClick={() => void manage({ kind: "retry", ticket: t.ticket }, [item])}
                              >
                                重试
                              </button>
                            )}
                            {t.kind !== "rename" && !["执行中", "已完成", "等待重启"].includes(t.status) && (
                              <button
                                className="ml-2 underline"
                                disabled={running}
                                onClick={() => void manage({ kind: "cancel", ticket: t.ticket }, [item])}
                              >
                                取消
                              </button>
                            )}
                          </div>
                        ))}
                      {results[item.id] && (
                        <div className="text-xs text-slate-600">上次提交：{results[item.id]}</div>
                      )}
                    </div>
                  </div>

                  <div className="flex shrink-0 items-center gap-1.5">
                    {groups && (
                      <button
                        className={control}
                        disabled={running}
                        onClick={() => setEditing({ kind: "rename", id: item.id, name: item.name })}
                      >
                        改名
                      </button>
                    )}
                    <button
                      type="button"
                      disabled={!isOnline || isBusy}
                      onClick={() => void openDevice(item)}
                      className={`${btnBase} bg-[#bc5228] text-white hover:bg-[#a4451f] shadow-sm`}
                    >
                      <Icon name="newWindow" className="w-3.5 h-3.5" />
                      {isBusy ? "打开中…" : "打开工作台"}
                    </button>
                    <button
                      type="button"
                      disabled={isBusy}
                      onClick={() => void removeDevice(item)}
                      className={`${btnBase} border border-[#d6dde6] bg-white text-[#64748b] hover:border-rose-300 hover:bg-rose-50 hover:text-rose-600 px-2`}
                      title="移除此设备并吊销凭证"
                    >
                      <Icon name="trash" className="w-3.5 h-3.5" />
                    </button>
                  </div>
                </div>
              );
            })}
          </div>
        )}
      </div>
    </section>
  );
}
