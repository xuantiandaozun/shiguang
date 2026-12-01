import { useEffect, useState } from "react";
import { ipc, onEvent } from "../lib/ipc";
import type { SkillProgramOption, StartupTask } from "../lib/ipc";

const INPUT_CLASS =
  "w-full bg-slate-800 text-sm rounded px-3 py-1.5 outline-none border border-slate-700 focus:border-sky-500 placeholder:text-slate-600";
const SELECT_CLASS =
  "w-full bg-slate-800 text-sm rounded px-3 py-1.5 outline-none border border-slate-700 focus:border-sky-500";

const KIND_LABELS: Record<StartupTask["kind"], string> = {
  skill_program: "技能脚本",
  command: "本地命令",
  ai_prompt: "AI 指令",
};

const NOTIFY_LABELS: Record<StartupTask["notify_mode"], string> = {
  always: "成功与失败都通知",
  on_error: "仅失败时通知",
  silent: "完全静默",
};

function emptyDraft(): StartupTask {
  return {
    id: "",
    name: "",
    description: "",
    enabled: true,
    kind: "skill_program",
    skill_name: "",
    skill_entry: "",
    skill_runtime: "powershell",
    skill_args: [],
    command: "",
    shell: "powershell",
    workdir: "",
    prompt: "",
    trigger_mode: "on_boot",
    delay_secs: 20,
    retry_count: 2,
    timeout_secs: 90,
    notify_mode: "always",
    last_status: "",
    last_run_at: null,
    last_boot_time: null,
    last_summary: "",
    last_output: "",
    run_count: 0,
    created_at: "",
    updated_at: "",
  };
}

function statusMeta(status: string): { label: string; cls: string } {
  switch (status) {
    case "running":
      return { label: "运行中", cls: "bg-sky-500/15 text-sky-300 border-sky-500/30" };
    case "success":
      return { label: "成功", cls: "bg-emerald-500/15 text-emerald-300 border-emerald-500/30" };
    case "failed":
      return { label: "失败", cls: "bg-rose-500/15 text-rose-300 border-rose-500/30" };
    default:
      return { label: "未运行", cls: "bg-slate-700/50 text-slate-400 border-slate-600/40" };
  }
}

export function StartupTasksSection({
  autostart,
  onEnableAutostart,
}: {
  autostart: boolean;
  onEnableAutostart: () => void;
}) {
  const [tasks, setTasks] = useState<StartupTask[]>([]);
  const [programs, setPrograms] = useState<SkillProgramOption[]>([]);
  const [editing, setEditing] = useState<StartupTask | null>(null);
  const [argsText, setArgsText] = useState("");
  const [expandedLogId, setExpandedLogId] = useState<string | null>(null);
  const [confirmDeleteId, setConfirmDeleteId] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState("");

  const load = () => {
    ipc.listStartupTasks().then(setTasks).catch((e) => setError(String(e)));
  };

  const loadPrograms = () => {
    ipc.listSkillPrograms().then(setPrograms).catch(() => {});
  };

  useEffect(() => {
    load();
    loadPrograms();
    let stopTasks: (() => void) | undefined;
    let stopSkills: (() => void) | undefined;
    void onEvent("startup-tasks-changed", load).then((u) => {
      stopTasks = u;
    });
    void onEvent("skills-changed", loadPrograms).then((u) => {
      stopSkills = u;
    });
    return () => {
      stopTasks?.();
      stopSkills?.();
    };
  }, []);

  const openNew = () => {
    setError("");
    const draft = emptyDraft();
    if (programs.length > 0) {
      draft.skill_name = programs[0].skill_name;
      draft.skill_entry = programs[0].entry;
      draft.skill_runtime = programs[0].runtime;
    }
    setArgsText("");
    setEditing(draft);
  };

  const openEdit = (t: StartupTask) => {
    setError("");
    setArgsText((t.skill_args ?? []).join(" "));
    setEditing({ ...t });
  };

  const handleSave = async () => {
    if (!editing) return;
    setError("");
    setSaving(true);
    try {
      const parsedArgs = argsText
        .trim()
        .split(/\s+/)
        .filter((s) => s.length > 0);
      await ipc.saveStartupTask({
        ...editing,
        skill_args: editing.kind === "skill_program" ? parsedArgs : [],
      });
      setEditing(null);
      load();
    } catch (e) {
      setError(String(e));
    } finally {
      setSaving(false);
    }
  };

  const handleToggle = async (t: StartupTask, next: boolean) => {
    setError("");
    try {
      await ipc.toggleStartupTask(t.id, next);
      load();
    } catch (e) {
      setError(String(e));
    }
  };

  const handleDelete = async (id: string) => {
    setError("");
    try {
      await ipc.deleteStartupTask(id);
      setConfirmDeleteId(null);
      if (editing?.id === id) setEditing(null);
      if (expandedLogId === id) setExpandedLogId(null);
      load();
    } catch (e) {
      setError(String(e));
    }
  };

  const handleRunNow = async (id: string) => {
    setError("");
    try {
      await ipc.runStartupTaskNow(id);
      load();
    } catch (e) {
      setError(String(e));
    }
  };

  const hasEnabledTask = tasks.some((t) => t.enabled);

  return (
    <div className="pt-3 mt-2 border-t border-slate-700/50 space-y-3">
      <div className="flex items-start justify-between gap-3">
        <div>
          <div className="text-sm font-medium text-slate-100">开机自动后台执行</div>
          <div className="text-xs text-slate-500 mt-0.5 leading-5">
            开机启动拾光后自动在后台静默执行（不弹窗、不打断聊天），可随时关闭、立即运行或删除。
          </div>
        </div>
        <button
          type="button"
          onClick={openNew}
          className="shrink-0 px-3 py-1.5 rounded text-xs font-medium bg-sky-500/20 text-sky-300 border border-sky-500/30 hover:bg-sky-500/30 transition"
        >
          + 添加任务
        </button>
      </div>

      {!autostart && hasEnabledTask && (
        <div className="flex items-center justify-between gap-2 rounded-lg border border-amber-500/30 bg-amber-500/10 px-3 py-2 text-xs text-amber-200">
          <span>当前未勾选「开机自动启动」，电脑开机后需先开启拾光才会触发下列任务。</span>
          <button
            type="button"
            onClick={onEnableAutostart}
            className="shrink-0 px-2.5 py-1 rounded bg-amber-500/20 hover:bg-amber-500/30 text-amber-100 transition"
          >
            勾选开机自启
          </button>
        </div>
      )}

      {error && <div className="text-xs text-rose-400">{error}</div>}

      {editing && (
        <div className="rounded-xl border border-sky-500/30 bg-slate-900/70 p-3.5 space-y-3">
          <div className="flex items-center justify-between">
            <div className="text-xs font-medium text-sky-300">
              {editing.id ? "编辑开机任务" : "新增开机任务"}
            </div>
            <button
              type="button"
              onClick={() => setEditing(null)}
              className="text-xs text-slate-500 hover:text-slate-300"
            >
              取消
            </button>
          </div>

          <div className="grid grid-cols-1 sm:grid-cols-2 gap-2.5">
            <label className="block">
              <div className="text-xs text-slate-400 mb-1">任务名称</div>
              <input
                value={editing.name}
                onChange={(e) => setEditing({ ...editing, name: e.target.value })}
                placeholder="例如：刷新长虹白名单"
                className={INPUT_CLASS}
              />
            </label>
            <label className="block">
              <div className="text-xs text-slate-400 mb-1">备注说明（可选）</div>
              <input
                value={editing.description}
                onChange={(e) => setEditing({ ...editing, description: e.target.value })}
                placeholder="例如：自动放行当前公网 IP 到安全组 22 端口"
                className={INPUT_CLASS}
              />
            </label>
          </div>

          <div>
            <div className="text-xs text-slate-400 mb-1">执行方式</div>
            <div className="grid grid-cols-3 gap-1.5">
              {(
                [
                  ["skill_program", "技能脚本（推荐 · 零消耗）"],
                  ["command", "本地命令"],
                  ["ai_prompt", "AI 后台指令"],
                ] as const
              ).map(([k, label]) => (
                <button
                  key={k}
                  type="button"
                  onClick={() => setEditing({ ...editing, kind: k })}
                  className={`px-2.5 py-1.5 rounded text-xs border transition ${
                    editing.kind === k
                      ? "bg-sky-500/20 border-sky-500/50 text-sky-200 font-medium"
                      : "bg-slate-800/70 border-slate-700 text-slate-400 hover:text-slate-200"
                  }`}
                >
                  {label}
                </button>
              ))}
            </div>
          </div>

          {editing.kind === "skill_program" && (
            <div className="space-y-2.5">
              {programs.length > 0 && (
                <label className="block">
                  <div className="text-xs text-slate-400 mb-1">快速选择已有技能脚本</div>
                  <select
                    value={
                      programs.some(
                        (p) =>
                          p.skill_name === editing.skill_name && p.entry === editing.skill_entry
                      )
                        ? `${editing.skill_name}::${editing.skill_entry}`
                        : ""
                    }
                    onChange={(e) => {
                      const [sn, en] = e.target.value.split("::");
                      const found = programs.find((p) => p.skill_name === sn && p.entry === en);
                      if (found) {
                        setEditing({
                          ...editing,
                          skill_name: found.skill_name,
                          skill_entry: found.entry,
                          skill_runtime: found.runtime,
                        });
                      }
                    }}
                    className={SELECT_CLASS}
                  >
                    <option value="">-- 选择技能脚本 --</option>
                    {programs.map((p) => (
                      <option
                        key={`${p.skill_name}::${p.entry}`}
                        value={`${p.skill_name}::${p.entry}`}
                      >
                        {p.skill_name} · {p.entry} ({p.runtime})
                      </option>
                    ))}
                  </select>
                </label>
              )}
              <div className="grid grid-cols-1 sm:grid-cols-3 gap-2">
                <label className="block">
                  <div className="text-xs text-slate-400 mb-1">技能名称</div>
                  <input
                    value={editing.skill_name}
                    onChange={(e) => setEditing({ ...editing, skill_name: e.target.value })}
                    placeholder="如 aliyun-sg-ssh-ip-refresh-zh"
                    className={INPUT_CLASS}
                  />
                </label>
                <label className="block">
                  <div className="text-xs text-slate-400 mb-1">脚本路径</div>
                  <input
                    value={editing.skill_entry}
                    onChange={(e) => setEditing({ ...editing, skill_entry: e.target.value })}
                    placeholder="如 scripts/run.ps1"
                    className={INPUT_CLASS}
                  />
                </label>
                <label className="block">
                  <div className="text-xs text-slate-400 mb-1">运行环境</div>
                  <select
                    value={editing.skill_runtime}
                    onChange={(e) =>
                      setEditing({
                        ...editing,
                        skill_runtime: e.target.value as StartupTask["skill_runtime"],
                      })
                    }
                    className={SELECT_CLASS}
                  >
                    <option value="powershell">PowerShell (.ps1)</option>
                    <option value="python">Python (.py)</option>
                    <option value="node">Node.js (.js/.mjs)</option>
                    <option value="direct">直接执行 (.exe/.cmd/.bat)</option>
                  </select>
                </label>
              </div>
              <label className="block">
                <div className="text-xs text-slate-400 mb-1">附加参数（可选，空格分隔）</div>
                <input
                  value={argsText}
                  onChange={(e) => setArgsText(e.target.value)}
                  placeholder="留空则按默认参数执行"
                  className={INPUT_CLASS}
                />
              </label>
            </div>
          )}

          {editing.kind === "command" && (
            <div className="space-y-2.5">
              <div className="grid grid-cols-1 sm:grid-cols-3 gap-2">
                <label className="block">
                  <div className="text-xs text-slate-400 mb-1">Shell</div>
                  <select
                    value={editing.shell}
                    onChange={(e) =>
                      setEditing({ ...editing, shell: e.target.value as "powershell" | "cmd" })
                    }
                    className={SELECT_CLASS}
                  >
                    <option value="powershell">PowerShell</option>
                    <option value="cmd">CMD</option>
                  </select>
                </label>
                <label className="block sm:col-span-2">
                  <div className="text-xs text-slate-400 mb-1">工作目录（可选）</div>
                  <input
                    value={editing.workdir}
                    onChange={(e) => setEditing({ ...editing, workdir: e.target.value })}
                    placeholder="留空默认桌面目录"
                    className={INPUT_CLASS}
                  />
                </label>
              </div>
              <label className="block">
                <div className="text-xs text-slate-400 mb-1">命令内容</div>
                <textarea
                  rows={3}
                  value={editing.command}
                  onChange={(e) => setEditing({ ...editing, command: e.target.value })}
                  placeholder="输入要在后台静默执行的命令"
                  className={`${INPUT_CLASS} font-mono text-xs`}
                />
              </label>
            </div>
          )}

          {editing.kind === "ai_prompt" && (
            <label className="block">
              <div className="text-xs text-slate-400 mb-1">
                交给后台 AI 的指令
                <span className="ml-1.5 text-[11px] text-slate-500">
                  （在独立「开机自动任务」会话中静默执行，不打扰主聊天窗）
                </span>
              </div>
              <textarea
                rows={3}
                value={editing.prompt}
                onChange={(e) => setEditing({ ...editing, prompt: e.target.value })}
                placeholder="例如：帮我刷新安全组 SSH 白名单并测试连通性"
                className={INPUT_CLASS}
              />
            </label>
          )}

          <div className="grid grid-cols-2 sm:grid-cols-4 gap-2">
            <label className="block">
              <div className="text-xs text-slate-400 mb-1">触发频次</div>
              <select
                value={editing.trigger_mode}
                onChange={(e) =>
                  setEditing({
                    ...editing,
                    trigger_mode: e.target.value as "on_boot" | "every_launch",
                  })
                }
                className={SELECT_CLASS}
              >
                <option value="on_boot">每次开机一次</option>
                <option value="every_launch">每次启动拾光</option>
              </select>
            </label>
            <label className="block">
              <div className="text-xs text-slate-400 mb-1">启动延迟（秒）</div>
              <input
                type="number"
                min={0}
                max={600}
                value={editing.delay_secs}
                onChange={(e) =>
                  setEditing({ ...editing, delay_secs: Math.max(0, Number(e.target.value) || 0) })
                }
                className={INPUT_CLASS}
              />
            </label>
            <label className="block">
              <div className="text-xs text-slate-400 mb-1">失败重试次数</div>
              <input
                type="number"
                min={0}
                max={5}
                value={editing.retry_count}
                onChange={(e) =>
                  setEditing({
                    ...editing,
                    retry_count: Math.min(5, Math.max(0, Number(e.target.value) || 0)),
                  })
                }
                className={INPUT_CLASS}
              />
            </label>
            <label className="block">
              <div className="text-xs text-slate-400 mb-1">结果通知</div>
              <select
                value={editing.notify_mode}
                onChange={(e) =>
                  setEditing({
                    ...editing,
                    notify_mode: e.target.value as StartupTask["notify_mode"],
                  })
                }
                className={SELECT_CLASS}
              >
                <option value="always">{NOTIFY_LABELS.always}</option>
                <option value="on_error">{NOTIFY_LABELS.on_error}</option>
                <option value="silent">{NOTIFY_LABELS.silent}</option>
              </select>
            </label>
          </div>

          <div className="flex items-center justify-end gap-2 pt-1">
            <button
              type="button"
              onClick={() => setEditing(null)}
              className="px-3 py-1.5 rounded text-xs text-slate-400 hover:text-slate-200 transition"
            >
              取消
            </button>
            <button
              type="button"
              onClick={() => void handleSave()}
              disabled={saving}
              className="px-4 py-1.5 rounded text-xs font-medium bg-sky-500 text-white hover:bg-sky-400 disabled:opacity-50 transition"
            >
              {saving ? "保存中…" : "保存任务"}
            </button>
          </div>
        </div>
      )}

      {tasks.length === 0 ? (
        <div className="rounded-lg border border-dashed border-slate-700/70 px-3 py-4 text-xs text-slate-500 text-center">
          暂无开机自动后台任务。点击右上角「+ 添加任务」，或直接在聊天中让拾光帮你添加。
        </div>
      ) : (
        <div className="space-y-2">
          {tasks.map((t) => {
            const st = statusMeta(t.last_status);
            const isRunning = t.last_status === "running";
            const targetHint =
              t.kind === "skill_program"
                ? `${t.skill_name} / ${t.skill_entry}`
                : t.kind === "command"
                  ? `${t.shell}: ${t.command}`
                  : t.prompt;

            return (
              <div
                key={t.id}
                className={`rounded-lg border px-3 py-2.5 transition ${
                  t.enabled
                    ? "border-slate-700/70 bg-slate-800/45"
                    : "border-slate-800 bg-slate-900/40 opacity-70"
                }`}
              >
                <div className="flex items-center gap-2 flex-wrap">
                  <label
                    className="inline-flex items-center cursor-pointer shrink-0"
                    title={t.enabled ? "已开启，点击关闭" : "已关闭，点击开启"}
                  >
                    <input
                      type="checkbox"
                      checked={t.enabled}
                      onChange={(e) => void handleToggle(t, e.target.checked)}
                      className="w-4 h-4 accent-sky-500 cursor-pointer"
                    />
                  </label>
                  <span className="text-sm font-medium text-slate-100">{t.name}</span>
                  <span className="px-1.5 py-0.5 rounded text-[10px] bg-slate-700/70 text-slate-300">
                    {KIND_LABELS[t.kind] ?? t.kind}
                  </span>
                  <span className="px-1.5 py-0.5 rounded text-[10px] bg-slate-800 text-slate-400 border border-slate-700/60">
                    {t.trigger_mode === "every_launch" ? "每次启动" : "每次开机一次"}
                  </span>
                  <span
                    className={`inline-flex items-center gap-1 px-1.5 py-0.5 rounded text-[10px] border ${st.cls}`}
                  >
                    {isRunning && (
                      <span className="inline-block w-2.5 h-2.5 rounded-full border-2 border-sky-400 border-t-transparent animate-spin" />
                    )}
                    {st.label}
                  </span>

                  <div className="ml-auto flex items-center gap-1.5 shrink-0">
                    <button
                      type="button"
                      disabled={isRunning}
                      onClick={() => void handleRunNow(t.id)}
                      className="px-2 py-0.5 rounded text-xs bg-slate-700/80 text-slate-200 hover:bg-sky-500/30 hover:text-sky-200 disabled:opacity-40 transition"
                    >
                      立即执行
                    </button>
                    {t.last_output && (
                      <button
                        type="button"
                        onClick={() =>
                          setExpandedLogId((cur) => (cur === t.id ? null : t.id))
                        }
                        className="px-2 py-0.5 rounded text-xs text-slate-400 hover:text-sky-300 transition"
                      >
                        {expandedLogId === t.id ? "收起日志" : "日志"}
                      </button>
                    )}
                    <button
                      type="button"
                      onClick={() => openEdit(t)}
                      className="px-2 py-0.5 rounded text-xs text-slate-400 hover:text-slate-200 transition"
                    >
                      编辑
                    </button>
                    {confirmDeleteId === t.id ? (
                      <span className="inline-flex items-center gap-1">
                        <button
                          type="button"
                          onClick={() => void handleDelete(t.id)}
                          className="px-2 py-0.5 rounded text-xs bg-rose-500/25 text-rose-300 hover:bg-rose-500/40 transition"
                        >
                          确认删除
                        </button>
                        <button
                          type="button"
                          onClick={() => setConfirmDeleteId(null)}
                          className="px-1.5 py-0.5 rounded text-xs text-slate-500 hover:text-slate-300"
                        >
                          取消
                        </button>
                      </span>
                    ) : (
                      <button
                        type="button"
                        onClick={() => setConfirmDeleteId(t.id)}
                        className="px-2 py-0.5 rounded text-xs text-slate-500 hover:text-rose-400 transition"
                      >
                        删除
                      </button>
                    )}
                  </div>
                </div>

                {t.description && (
                  <div className="mt-1 text-xs text-slate-400">{t.description}</div>
                )}

                <div className="mt-1 flex flex-wrap items-center gap-x-3 gap-y-0.5 text-[11px] text-slate-500">
                  <span className="truncate max-w-md font-mono" title={targetHint}>
                    {targetHint}
                  </span>
                  <span>
                    延迟 {t.delay_secs}s · 重试 {t.retry_count} 次 ·{" "}
                    {NOTIFY_LABELS[t.notify_mode] ?? t.notify_mode}
                  </span>
                </div>

                {(t.last_run_at || t.last_summary) && (
                  <div className="mt-1.5 text-[11px] text-slate-400 flex flex-wrap items-center gap-x-2">
                    {t.last_run_at && (
                      <span className="text-slate-500">上次：{t.last_run_at}</span>
                    )}
                    {t.last_summary && (
                      <span
                        className={
                          t.last_status === "failed"
                            ? "text-rose-300"
                            : t.last_status === "success"
                              ? "text-emerald-300"
                              : "text-slate-300"
                        }
                      >
                        {t.last_summary}
                      </span>
                    )}
                  </div>
                )}

                {expandedLogId === t.id && t.last_output && (
                  <pre className="mt-2 max-h-48 overflow-y-auto whitespace-pre-wrap break-words text-[11px] leading-5 text-slate-300 bg-slate-950/70 rounded p-2 border border-slate-800">
                    {t.last_output}
                  </pre>
                )}
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
}
