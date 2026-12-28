import { useEffect, useMemo, useState } from "react";
import { confirm } from "@tauri-apps/plugin-dialog";
import { ipc, type RelayDevice } from "../lib/ipc";
import Icon from "./Icon";

const btnBase =
  "inline-flex items-center justify-center gap-1.5 rounded-lg px-3 py-1.5 text-xs font-medium disabled:opacity-40 disabled:cursor-not-allowed transition";

export default function DeviceManagementTab() {
  const [devices, setDevices] = useState<RelayDevice[] | null>(null);
  const [error, setError] = useState("");
  const [notice, setNotice] = useState("");
  const [filter, setFilter] = useState("");
  const [refresh, setRefresh] = useState(0);
  const [busyId, setBusyId] = useState<string | null>(null);

  useEffect(() => {
    let active = true;
    let next: number | undefined;
    async function load() {
      try {
        const result = await ipc.cloudRelayDevices();
        if (active) {
          setDevices(result.devices);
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
    if (!notice) return;
    const t = window.setTimeout(() => setNotice(""), 3200);
    return () => window.clearTimeout(t);
  }, [notice]);

  const filtered = useMemo(() => {
    if (!devices) return [];
    const q = filter.trim().toLowerCase();
    const list = q
      ? devices.filter((d) => d.name.toLowerCase().includes(q) || d.id.toLowerCase().includes(q))
      : devices;
    return [...list].sort((a, b) => {
      if (a.online !== b.online) return a.online ? -1 : 1;
      return a.name.localeCompare(b.name, "zh-CN");
    });
  }, [devices, filter]);

  const onlineCount = useMemo(() => (devices ?? []).filter((d) => d.online).length, [devices]);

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
      { title: "移除设备", kind: "warning" }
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

  return (
    <section className="flex min-h-0 flex-1 flex-col gap-4 p-5">
      {/* 顶部标题栏 + 统计 + 筛选 */}
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <div className="flex items-center gap-2.5">
            <h2 className="text-base font-semibold text-[#1f2329]">设备管理</h2>
            {devices && (
              <span className="inline-flex items-center gap-1.5 rounded-full bg-[#f5f7fa] border border-[#e2e6ec] px-2.5 py-0.5 text-xs text-[#475569]">
                <span className={`h-1.5 w-1.5 rounded-full ${onlineCount > 0 ? "bg-emerald-500" : "bg-slate-400"}`} />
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

      {error && (
        <div role="alert" className="rounded-lg border border-rose-200 bg-rose-50 px-3 py-2 text-xs text-rose-700">
          {error}
        </div>
      )}
      {notice && (
        <div role="status" className="rounded-lg border border-[#f0d3a5] bg-[#fff8ec] px-3 py-2 text-xs text-[#875318]">
          {notice}
        </div>
      )}

      {/* 设备列表 */}
      <div className="min-h-0 flex-1 overflow-auto scrollbar-thin">
        {!devices ? (
          !error && <p className="py-12 text-center text-sm text-[#64748b]">正在读取设备列表…</p>
        ) : !devices.length ? (
          <div className="flex flex-col items-center justify-center rounded-xl border border-dashed border-[#d6dde6] bg-[#fafbfc] px-6 py-14 text-center">
            <div className="flex h-11 w-11 items-center justify-center rounded-xl bg-[#fff4e2] border border-[#f2cfa0] text-[#bc5228] mb-3">
              <Icon name="server" className="w-5 h-5" />
            </div>
            <p className="text-sm font-medium text-[#1f2329]">暂无已接入设备</p>
            <p className="mt-1 max-w-md text-xs leading-5 text-[#64748b]">
              在目标 Windows 电脑上运行 <code className="rounded bg-[#f1f3f6] px-1.5 py-0.5 font-mono text-[#1f2329]">shiguang-device.exe</code>，连上同一个拾光服务端后会自动出现在这里。
            </p>
          </div>
        ) : !filtered.length ? (
          <p className="py-12 text-center text-xs text-[#64748b]">没有匹配的设备</p>
        ) : (
          <div className="grid grid-cols-1 gap-3 md:grid-cols-2">
            {filtered.map((item) => {
              const isOnline = item.online && !error;
              const isBusy = busyId === item.id;
              return (
                <div
                  key={item.id}
                  onDoubleClick={() => isOnline && void openDevice(item)}
                  className={`server-card flex items-center justify-between gap-3 rounded-xl p-4 ${
                    isOnline ? "is-connected cursor-pointer" : "opacity-80"
                  }`}
                >
                  <div className="flex min-w-0 items-center gap-3">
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
                          {error ? "未知" : isOnline ? "在线" : "离线"}
                        </span>
                      </div>
                      <div className="mt-1 truncate font-mono text-[11px] text-[#64748b]">
                        ID: {item.id.slice(0, 12)}… · Windows 远程设备
                      </div>
                    </div>
                  </div>

                  <div className="flex shrink-0 items-center gap-1.5">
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
