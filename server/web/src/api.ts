const TOKEN_KEY = "shiguang_server_token";
const EXPIRES_KEY = "shiguang_server_token_expires";

export function getToken(): string {
  return localStorage.getItem(TOKEN_KEY) || "";
}

export function getTokenExpiresAt(): string {
  return localStorage.getItem(EXPIRES_KEY) || "";
}

export function setToken(token: string, expiresAt?: string | null) {
  if (token) {
    localStorage.setItem(TOKEN_KEY, token);
    if (expiresAt) localStorage.setItem(EXPIRES_KEY, expiresAt);
    else localStorage.removeItem(EXPIRES_KEY);
  } else {
    localStorage.removeItem(TOKEN_KEY);
    localStorage.removeItem(EXPIRES_KEY);
  }
}

/** 从 URL hash（#token=...）或 query（?token=...）读取一次性免密登录 Token，并立即清理地址栏 */
export function extractUrlLoginToken(): string {
  const hash = window.location.hash.replace(/^#/, "");
  const hashParams = new URLSearchParams(hash);
  const queryParams = new URLSearchParams(window.location.search);
  const token = (hashParams.get("token") || queryParams.get("token") || "").trim();
  if (token) {
    const cleanUrl = `${window.location.pathname}`;
    window.history.replaceState(null, "", cleanUrl);
  }
  return token;
}

export async function api<T>(path: string, init: RequestInit = {}): Promise<T> {
  const token = getToken();
  const headers = new Headers(init.headers || {});
  if (token) headers.set("Authorization", `Bearer ${token}`);
  if (init.body && !headers.has("Content-Type")) {
    headers.set("Content-Type", "application/json");
  }
  const res = await fetch(`/api/v1${path}`, { ...init, headers });
  if (!res.ok) {
    let msg = `HTTP ${res.status}`;
    try {
      const data = await res.json();
      if (data?.error) msg = data.error;
    } catch { /* ignore */ }
    throw new Error(msg);
  }
  return res.json() as Promise<T>;
}

export async function streamDirectChat(
  sessionId: string,
  content: string,
  onEvent: (ev: { type: string; text?: string; name?: string; status?: string; preview?: string; message?: string }) => void
): Promise<void> {
  const res = await fetch(`/api/v1/chat/sessions/${encodeURIComponent(sessionId)}/send`, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
      Authorization: `Bearer ${getToken()}`,
    },
    body: JSON.stringify({ content }),
  });
  if (!res.ok || !res.body) {
    throw new Error(`发送失败 (HTTP ${res.status})`);
  }
  const reader = res.body.getReader();
  const decoder = new TextDecoder();
  let buf = "";
  while (true) {
    const { value, done } = await reader.read();
    if (done) break;
    buf += decoder.decode(value, { stream: true });
    let idx: number;
    while ((idx = buf.indexOf("\n")) !== -1) {
      const line = buf.slice(0, idx).trim();
      buf = buf.slice(idx + 1);
      if (!line.startsWith("data:")) continue;
      const raw = line.slice(5).trim();
      if (!raw) continue;
      try {
        onEvent(JSON.parse(raw));
      } catch { /* ignore */ }
    }
  }
}
