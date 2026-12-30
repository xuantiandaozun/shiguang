import { useEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import QRCode from "qrcode";
import { CliLoginBrowserAuth, ipc, onEvent } from "../lib/ipc";

interface Props {
  auth: CliLoginBrowserAuth;
  onConfirmAuthorized: (callbackUrl?: string) => void;
  onClose: () => void;
}

export default function CloudCliAuthModal({ auth, onConfirmAuthorized, onClose }: Props) {
  const [qrUrl, setQrUrl] = useState<string>("");
  const [copied, setCopied] = useState<"" | "code" | "url">("");
  const [opened, setOpened] = useState(false);
  const [manualCallbackUrl, setManualCallbackUrl] = useState("");
  const [capturedUrl, setCapturedUrl] = useState("");
  const submittedRef = useRef(false);

  useEffect(() => {
    if (!auth.auth_url) {
      setQrUrl("");
      return;
    }
    let alive = true;
    QRCode.toDataURL(auth.auth_url, {
      width: 168,
      margin: 2,
      color: { dark: "#0f172a", light: "#ffffff" },
    })
      .then((data) => {
        if (alive) setQrUrl(data);
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, [auth.auth_url]);

  // 监听本机 127.0.0.1:<port> 自动捕获到的 OAuth 回调地址（如阿里云 --no-browser）
  useEffect(() => {
    if (auth.callback_mode !== "capture") return;
    let unlisten: (() => void) | undefined;
    let active = true;
    onEvent<{ port: number; callback_url: string }>("cloud-cli-oauth-callback", (payload) => {
      if (!active || submittedRef.current) return;
      if (auth.callback_port && payload.port !== auth.callback_port) return;
      if (payload.callback_url) {
        submittedRef.current = true;
        setCapturedUrl(payload.callback_url);
        onConfirmAuthorized(payload.callback_url);
      }
    })
      .then((fn) => {
        if (active) unlisten = fn;
        else fn();
      })
      .catch(() => {});
    return () => {
      active = false;
      unlisten?.();
    };
  }, [auth.callback_mode, auth.callback_port, onConfirmAuthorized]);

  async function handleOpenBrowser() {
    if (!auth.auth_url) return;
    if (auth.user_code) {
      try {
        await navigator.clipboard.writeText(auth.user_code);
        setCopied("code");
      } catch {
        /* ignore */
      }
    }
    try {
      await ipc.openExternal(auth.auth_url);
      setOpened(true);
    } catch {
      /* ignore */
    }
  }

  async function handleCopy(kind: "code" | "url", text: string) {
    try {
      await navigator.clipboard.writeText(text);
      setCopied(kind);
      setTimeout(() => setCopied(""), 2000);
    } catch {
      /* ignore */
    }
  }

  function handleConfirm() {
    if (submittedRef.current) return;
    submittedRef.current = true;
    const cb = (capturedUrl || manualCallbackUrl).trim();
    onConfirmAuthorized(cb || undefined);
  }

  const isCaptureMode = auth.callback_mode === "capture";

  return createPortal(
    <div
      className="fixed inset-0 z-[120] flex items-center justify-center bg-black/45 p-4"
      style={{ margin: 0 }}
    >
      <div className="w-full max-w-lg rounded-2xl border border-slate-200 bg-white shadow-2xl overflow-hidden text-slate-900">
        <div className="flex items-center justify-between border-b border-slate-200 px-5 py-3.5 bg-slate-50">
          <div>
            <h3 className="text-sm font-semibold text-slate-900">
              {auth.title || "云端 CLI 浏览器授权"}
            </h3>
            <p className="text-[11px] text-slate-500 mt-0.5">
              在云端服务端登录需要由你本人通过浏览器完成一次安全授权
            </p>
          </div>
          <button
            onClick={onClose}
            className="rounded-lg border border-slate-200 bg-white px-2.5 py-1 text-xs text-slate-600 hover:bg-slate-100"
          >
            稍后
          </button>
        </div>

        <div className="p-5 space-y-4 text-xs">
          {auth.instructions && (
            <div className="rounded-xl bg-slate-50 border border-slate-200 p-3 text-slate-700 leading-relaxed whitespace-pre-wrap">
              {auth.instructions}
            </div>
          )}

          {auth.user_code && (
            <div className="rounded-xl border border-amber-300 bg-amber-50 p-3.5 flex items-center justify-between gap-3">
              <div>
                <div className="text-[11px] text-amber-800">一次性设备授权码</div>
                <div className="mt-1 font-mono text-2xl font-bold tracking-widest text-amber-950 select-all">
                  {auth.user_code}
                </div>
              </div>
              <button
                onClick={() => handleCopy("code", auth.user_code)}
                className="rounded-lg bg-amber-600 hover:bg-amber-700 px-3 py-1.5 text-xs font-medium text-white"
              >
                {copied === "code" ? "已复制" : "复制设备码"}
              </button>
            </div>
          )}

          {auth.auth_url && (
            <div className="flex flex-col sm:flex-row items-center gap-4 rounded-xl border border-slate-200 bg-slate-50 p-3.5">
              {qrUrl && (
                <div className="shrink-0 rounded-lg border border-slate-200 bg-white p-1.5">
                  <img src={qrUrl} alt="授权二维码" className="h-32 w-32 block" />
                </div>
              )}
              <div className="flex-1 min-w-0 space-y-2 w-full">
                <div className="text-[11px] text-slate-500">授权链接（也可手机扫码打开）：</div>
                <div className="rounded-lg bg-white border border-slate-200 px-2.5 py-2 font-mono text-[11px] text-slate-700 break-all select-all max-h-24 overflow-y-auto">
                  {auth.auth_url}
                </div>
                <div className="flex flex-wrap gap-2">
                  <button
                    onClick={handleOpenBrowser}
                    className="rounded-lg bg-amber-600 hover:bg-amber-700 px-3.5 py-1.5 text-xs font-medium text-white shadow-sm"
                  >
                    {opened ? "重新在浏览器打开" : "去浏览器授权"}
                  </button>
                  <button
                    onClick={() => handleCopy("url", auth.auth_url)}
                    className="rounded-lg border border-slate-300 bg-white hover:bg-slate-100 px-3 py-1.5 text-xs text-slate-700"
                  >
                    {copied === "url" ? "已复制链接" : "复制链接"}
                  </button>
                </div>
              </div>
            </div>
          )}

          {auth.forward_note && (
            <div
              className={`rounded-lg px-3 py-2 text-[11px] border ${
                auth.forward_active
                  ? "bg-emerald-50 border-emerald-200 text-emerald-800"
                  : "bg-amber-50 border-amber-200 text-amber-800"
              }`}
            >
              {auth.forward_note}
            </div>
          )}

          {isCaptureMode && (
            <div className="space-y-1.5">
              <label className="block text-[11px] text-slate-600">
                备用：若未自动捕获，可把浏览器跳转后的回调地址粘贴到此处
              </label>
              <input
                className="w-full rounded-lg border border-slate-300 bg-white px-3 py-1.5 text-xs text-slate-900 focus:outline-none focus:border-amber-500"
                placeholder={`http://127.0.0.1:${auth.callback_port || 12345}/cli/callback?code=...`}
                value={manualCallbackUrl}
                onChange={(e) => setManualCallbackUrl(e.target.value)}
              />
            </div>
          )}
        </div>

        <div className="flex items-center justify-end gap-2 border-t border-slate-200 bg-slate-50 px-5 py-3">
          <button
            onClick={onClose}
            className="rounded-lg border border-slate-200 bg-white hover:bg-slate-100 px-3.5 py-1.5 text-xs text-slate-600"
          >
            先回聊天框
          </button>
          <button
            onClick={handleConfirm}
            className="rounded-lg bg-emerald-600 hover:bg-emerald-700 px-4 py-1.5 text-xs font-medium text-white"
          >
            {manualCallbackUrl.trim() ? "提交回调地址并验证" : "我已完成授权，继续验证"}
          </button>
        </div>
      </div>
    </div>,
    document.body
  );
}
