import { FormEvent, useCallback, useEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import ReactMarkdown from "react-markdown";
import remarkGfm from "remark-gfm";
import {
  CliLocalInstallInfo,
  CliLoginBrowserAuth,
  CliLoginChatMessage,
  CliLoginInputField,
  CliSkillSyncResult,
  CliToolSpec,
  ipc,
  onEvent,
} from "../lib/ipc";
import CloudCliAuthModal from "./CloudCliAuthModal";

interface DisplayMessage {
  id: string;
  role: "user" | "assistant";
  content: string;
  activities?: string[];
}

interface Props {
  spec: CliToolSpec;
  accountId?: string;
  accountLabel?: string;
  localInstall?: CliLocalInstallInfo | null;
  onClose: () => void;
  onCompleted: (skillSync?: CliSkillSyncResult | null) => void;
  onRequestUninstallLocal?: (spec: CliToolSpec) => void;
}

export default function CloudCliLoginModal({
  spec,
  accountId = "default",
  accountLabel = "默认账户",
  localInstall,
  onClose,
  onCompleted,
  onRequestUninstallLocal,
}: Props) {
  const [displayMessages, setDisplayMessages] = useState<DisplayMessage[]>([]);
  const rawHistoryRef = useRef<CliLoginChatMessage[]>([]);
  const sessionIdRef = useRef<string | null>(null);
  const [busy, setBusy] = useState(false);
  const busyRef = useRef(false);
  const [status, setStatus] = useState<
    "idle" | "need_user_input" | "need_browser_auth" | "completed" | "error"
  >("idle");
  const [draft, setDraft] = useState("");
  const [inputFields, setInputFields] = useState<CliLoginInputField[]>([]);
  const [fieldValues, setFieldValues] = useState<Record<string, string>>({});
  const [browserAuth, setBrowserAuth] = useState<CliLoginBrowserAuth | null>(null);
  const [authModalOpen, setAuthModalOpen] = useState(false);
  const [skillSync, setSkillSync] = useState<CliSkillSyncResult | null>(null);
  const [liveProgress, setLiveProgress] = useState("");
  const [errorText, setErrorText] = useState("");
  const bottomRef = useRef<HTMLDivElement>(null);
  const startedRef = useRef(false);

  useEffect(() => {
    let unlisten: (() => void) | undefined;
    let active = true;
    onEvent<{ tool_id: string; account_id: string; text: string }>(
      "cloud-cli-login-progress",
      (payload) => {
        if (!active) return;
        if (payload.tool_id === spec.id && payload.account_id === accountId) {
          setLiveProgress(payload.text);
        }
      }
    )
      .then((fn) => {
        if (active) unlisten = fn;
        else fn();
      })
      .catch(() => {});
    return () => {
      active = false;
      unlisten?.();
    };
  }, [spec.id, accountId]);

  useEffect(() => {
    bottomRef.current?.scrollIntoView({ behavior: "smooth", block: "end" });
  }, [displayMessages, busy, liveProgress, inputFields, status]);

  const runStep = useCallback(
    async (rawUserText: string, displayUserText?: string) => {
      if (busyRef.current) return;
      busyRef.current = true;
      setBusy(true);
      setLiveProgress("");
      setErrorText("");
      setInputFields([]);
      setFieldValues({});

      const nextHistory: CliLoginChatMessage[] = [
        ...rawHistoryRef.current,
        { role: "user", content: rawUserText },
      ];
      rawHistoryRef.current = nextHistory;

      setDisplayMessages((prev) => [
        ...prev,
        {
          id: crypto.randomUUID(),
          role: "user",
          content: displayUserText !== undefined ? displayUserText : rawUserText,
        },
      ]);

      try {
        const res = await ipc.cloudCliLoginChatStep({
          tool_id: spec.id,
          account_id: accountId,
          account_label: accountLabel,
          messages: nextHistory,
          login_session_id: sessionIdRef.current,
        });

        sessionIdRef.current = res.login_session_id ?? null;
        setStatus(res.status);
        rawHistoryRef.current = [
          ...nextHistory,
          { role: "assistant", content: res.assistant_message },
        ];
        setDisplayMessages((prev) => [
          ...prev,
          {
            id: crypto.randomUUID(),
            role: "assistant",
            content: res.assistant_message,
            activities: res.activity_log,
          },
        ]);

        if (res.input_fields && res.input_fields.length > 0) {
          setInputFields(res.input_fields);
        }

        if (res.status === "need_browser_auth" && res.browser_auth) {
          setBrowserAuth(res.browser_auth);
          setAuthModalOpen(true);
        } else {
          setBrowserAuth(null);
          setAuthModalOpen(false);
        }

        if (res.status === "completed") {
          setSkillSync(res.skill_sync ?? null);
          onCompleted(res.skill_sync ?? null);
        }
      } catch (e: any) {
        setStatus("error");
        setErrorText(String(e));
      } finally {
        busyRef.current = false;
        setBusy(false);
        setLiveProgress("");
      }
    },
    [spec.id, accountId, accountLabel, onCompleted]
  );

  useEffect(() => {
    if (!startedRef.current) {
      startedRef.current = true;
      void runStep(
        `请帮我在云端服务端检查并安装 ${spec.name}（${spec.binary}），然后为账户「${accountLabel}」(account_id=${accountId}) 引导完成独立的云端登录并验证通过。`,
        `开始在云端为「${accountLabel}」登录 ${spec.name}`
      );
    }
    return () => {
      void ipc.cloudCliLoginStop(sessionIdRef.current).catch(() => {});
    };
  }, [spec.id, spec.name, spec.binary, accountId, accountLabel, runStep]);

  const handleBrowserAuthorized = useCallback(
    (callbackUrl?: string) => {
      setAuthModalOpen(false);
      if (callbackUrl) {
        void runStep(
          `浏览器授权已完成，拾光已捕获完整回调地址 callback_url=${callbackUrl} 。请立即使用 send_input 将该回调地址原样提交给当前活跃的登录会话，如有后续默认区域/语言提示一并补齐，最后调用 probe_server 验真。`,
          "已完成浏览器授权并捕获回调，正在云端完成验证…"
        );
      } else {
        void runStep(
          "我已在浏览器完成授权，请检查云端登录会话结果并执行 probe_server 登录验证。",
          "我已完成浏览器授权，请验证登录状态"
        );
      }
    },
    [runStep]
  );

  function handleTextSubmit(e?: FormEvent) {
    e?.preventDefault();
    const text = draft.trim();
    if (!text || busy) return;
    setDraft("");
    void runStep(text);
  }

  function handleFieldsSubmit(e: FormEvent) {
    e.preventDefault();
    if (busy) return;
    const rawLines: string[] = [];
    const maskedLines: string[] = [];
    for (const f of inputFields) {
      const val = (fieldValues[f.key] || "").trim();
      if (!val) continue;
      rawLines.push(`${f.key}: ${val}`);
      maskedLines.push(`${f.label}: ${f.secret ? "••••••••" : val}`);
    }
    if (rawLines.length === 0) return;
    const rawPrompt = `已填写登录配置参数如下，请在云端服务端完成配置并验证登录状态：\n${rawLines.join("\n")}`;
    const displayPrompt = `已提交配置：\n${maskedLines.join("\n")}`;
    void runStep(rawPrompt, displayPrompt);
  }

  async function handleClose() {
    await ipc.cloudCliLoginStop(sessionIdRef.current).catch(() => {});
    onClose();
  }

  const hasLocalResidue = Boolean(
    localInstall?.installed || (localInstall?.credential_paths?.length ?? 0) > 0
  );

  return createPortal(
    <>
      <div
        className="fixed inset-0 z-[100] flex items-center justify-center bg-black/45 p-4"
        style={{ margin: 0 }}
      >
        <div className="flex h-[min(82vh,680px)] w-full max-w-2xl flex-col rounded-2xl border border-slate-200 bg-white shadow-2xl text-slate-900 overflow-hidden">
          {/* Header */}
          <div className="flex items-center justify-between gap-3 border-b border-slate-200 px-5 py-3.5 bg-slate-50">
            <div className="min-w-0">
              <div className="flex items-center gap-2">
                <h3 className="text-sm font-semibold text-slate-900 truncate">
                  {spec.name} · 账户「{accountLabel}」
                </h3>
                <span
                  className={`rounded-full px-2 py-0.5 text-[11px] font-medium border ${
                    status === "completed"
                      ? "bg-emerald-50 text-emerald-700 border-emerald-200"
                      : status === "need_browser_auth"
                      ? "bg-amber-50 text-amber-800 border-amber-200"
                      : "bg-white text-slate-600 border-slate-200"
                  }`}
                >
                  {status === "completed"
                    ? "云端已登录"
                    : status === "need_browser_auth"
                    ? "等待浏览器授权"
                    : busy
                    ? "AI 正在操作服务端…"
                    : "引导中"}
                </span>
              </div>
              <p className="text-[11px] text-slate-500 mt-0.5">
                由 AI 直接在拾光云端服务端完成安装与登录；如需浏览器授权会自动弹窗给你点击。
              </p>
            </div>
            <button
              onClick={handleClose}
              className="rounded-lg border border-slate-200 bg-white hover:bg-slate-100 px-3 py-1.5 text-xs text-slate-700"
            >
              关闭
            </button>
          </div>

          {/* Messages */}
          <div className="flex-1 min-h-0 overflow-y-auto px-5 py-4 space-y-4 bg-white">
            {displayMessages.map((m) => (
              <div
                key={m.id}
                className={m.role === "user" ? "flex justify-end" : "space-y-1.5"}
              >
                {m.role === "user" ? (
                  <div className="max-w-[85%] rounded-xl bg-amber-50 border border-amber-200 px-3.5 py-2.5 text-xs text-slate-900 whitespace-pre-wrap">
                    {m.content}
                  </div>
                ) : (
                  <div className="max-w-[92%] space-y-1.5">
                    {m.activities && m.activities.length > 0 && (
                      <div className="rounded-lg bg-slate-50 border border-slate-200 px-3 py-2 text-[11px] text-slate-500 space-y-0.5">
                        {m.activities.map((a, idx) => (
                          <div key={idx}>• {a}</div>
                        ))}
                      </div>
                    )}
                    <div className="rounded-xl bg-slate-50 border border-slate-200 px-3.5 py-2.5 text-xs text-slate-800 prose prose-xs max-w-none break-words">
                      <ReactMarkdown remarkPlugins={[remarkGfm]}>{m.content}</ReactMarkdown>
                    </div>
                  </div>
                )}
              </div>
            ))}

            {busy && (
              <div className="flex items-center gap-2 text-xs text-amber-700">
                <span className="h-2 w-2 rounded-full bg-amber-500 animate-pulse" />
                <span>{liveProgress || "AI 正在服务端执行操作并检查状态…"}</span>
              </div>
            )}

            {errorText && (
              <div className="rounded-xl border border-red-200 bg-red-50 px-3.5 py-2.5 text-xs text-red-700">
                {errorText}
              </div>
            )}

            {/* 浏览器授权快捷恢复条 */}
            {status === "need_browser_auth" && browserAuth && !authModalOpen && (
              <div className="rounded-xl border border-amber-300 bg-amber-50 p-3.5 flex flex-wrap items-center justify-between gap-2 text-xs">
                <div className="text-amber-900">
                  等待你在浏览器完成授权
                  {browserAuth.user_code ? `（设备码：${browserAuth.user_code}）` : ""}
                </div>
                <div className="flex gap-2">
                  <button
                    onClick={() => setAuthModalOpen(true)}
                    className="rounded-lg bg-amber-600 hover:bg-amber-700 px-3 py-1.5 text-xs font-medium text-white"
                  >
                    打开授权弹窗
                  </button>
                  <button
                    onClick={() => handleBrowserAuthorized()}
                    disabled={busy}
                    className="rounded-lg bg-emerald-600 hover:bg-emerald-700 px-3 py-1.5 text-xs font-medium text-white disabled:opacity-40"
                  >
                    我已完成授权
                  </button>
                </div>
              </div>
            )}

            {/* 登录成功后的自动收尾卡片 */}
            {status === "completed" && (
              <div className="rounded-xl border border-emerald-200 bg-emerald-50 p-4 space-y-2.5 text-xs">
                <div className="font-semibold text-emerald-800">
                  {spec.name}（账户：{accountLabel}）已在云端登录就绪！
                </div>
                {skillSync?.message && (
                  <div className="text-emerald-700">{skillSync.message}</div>
                )}
                <div className="flex flex-wrap gap-2 pt-1">
                  {hasLocalResidue && onRequestUninstallLocal && (
                    <button
                      onClick={() => {
                        void handleClose();
                        onRequestUninstallLocal(spec);
                      }}
                      className="rounded-lg bg-amber-600 hover:bg-amber-700 px-3.5 py-1.5 text-xs font-medium text-white"
                    >
                      立即卸载本机 {spec.binary} 并清理凭据
                    </button>
                  )}
                  <button
                    onClick={handleClose}
                    className="rounded-lg bg-emerald-600 hover:bg-emerald-700 px-3.5 py-1.5 text-xs font-medium text-white"
                  >
                    完成并返回
                  </button>
                </div>
              </div>
            )}

            <div ref={bottomRef} />
          </div>

          {/* 结构化凭据表单 */}
          {inputFields.length > 0 && status !== "completed" && (
            <form
              onSubmit={handleFieldsSubmit}
              className="border-t border-slate-200 bg-slate-50 px-5 py-3 space-y-2.5"
            >
              <div className="text-[11px] text-slate-500">
                填写后将直接发送至你的云端服务端配置（聊天记录不留明文密钥）：
              </div>
              <div className="grid grid-cols-1 sm:grid-cols-2 gap-2">
                {inputFields.map((f) => (
                  <div key={f.key}>
                    <label className="block text-[11px] text-slate-700 mb-1">{f.label}</label>
                    <input
                      type={f.secret ? "password" : "text"}
                      className="w-full rounded-lg border border-slate-300 bg-white px-2.5 py-1.5 text-xs text-slate-900 focus:outline-none focus:border-amber-500"
                      placeholder={f.placeholder}
                      value={fieldValues[f.key] || ""}
                      onChange={(e) =>
                        setFieldValues((prev) => ({ ...prev, [f.key]: e.target.value }))
                      }
                    />
                  </div>
                ))}
              </div>
              <div className="flex justify-end">
                <button
                  type="submit"
                  disabled={busy}
                  className="rounded-lg bg-amber-600 hover:bg-amber-700 px-3.5 py-1.5 text-xs font-medium text-white disabled:opacity-40"
                >
                  提交并在云端配置
                </button>
              </div>
            </form>
          )}

          {/* 普通聊天输入框 */}
          {status !== "completed" && (
            <form
              onSubmit={handleTextSubmit}
              className="border-t border-slate-200 bg-slate-50 px-4 py-3 flex items-end gap-2"
            >
              <textarea
                rows={2}
                className="flex-1 resize-none rounded-xl border border-slate-300 bg-white px-3 py-2 text-xs text-slate-900 focus:outline-none focus:border-amber-500"
                placeholder="例如：用浏览器 OAuth 授权登录 / 用 AK-SK 登录 / 或粘贴回调地址…"
                value={draft}
                disabled={busy}
                onChange={(e) => setDraft(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing) {
                    e.preventDefault();
                    handleTextSubmit();
                  }
                }}
              />
              <button
                type="submit"
                disabled={busy || !draft.trim()}
                className="rounded-xl bg-amber-600 hover:bg-amber-700 px-4 py-2 text-xs font-medium text-white disabled:opacity-40"
              >
                发送
              </button>
            </form>
          )}
        </div>
      </div>

      {/* 浏览器授权弹窗 */}
      {authModalOpen && browserAuth && (
        <CloudCliAuthModal
          auth={browserAuth}
          onClose={() => setAuthModalOpen(false)}
          onConfirmAuthorized={handleBrowserAuthorized}
        />
      )}
    </>,
    document.body
  );
}
