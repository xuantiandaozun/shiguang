import { useEffect, useRef, useState, type MouseEvent as ReactMouseEvent } from "react";
import {
  availableMonitors,
  currentMonitor,
  getCurrentWindow,
  PhysicalPosition,
  PhysicalSize,
  primaryMonitor,
  type Monitor,
} from "@tauri-apps/api/window";
import { ipc, type FloatballState } from "../lib/ipc";
import appIcon from "../assets/brand-mark.svg";

// Keep the native/WebView surface fixed: Windows can clamp small window widths.
// Only the visible child changes shape. All dimensions below are logical pixels.
const FRAME_W = 160;
const FRAME_H = 76;
const LOGO_SIZE = 64;
const CAPSULE_W = 28;
const DOCK_DIST = 64;
const UNDOCK_DIST = 48;
const SETTLE_MS = 200;
const POS_KEY = "floatball.position";
const DB_LOAD_MAX_ATTEMPTS = 40;
const DB_LOAD_RETRY_MS = 150;
type Mode = "ball" | "bar";
type Side = "left" | "right";

type SavedCandidate = {
  x: number;
  y: number;
  mode?: Mode;
  side?: Side;
  yRatio?: number | null;
  monitorName?: string | null;
  fromDb: boolean;
  /** 仅当数据库查询成功且返回空值时才允许将旧 localStorage 迁移写入 SQLite，防止启动竞态用旧缓存覆盖数据库 */
  canMigrateToDb: boolean;
};

function clamp(v: number, min: number, max: number): number {
  return Math.min(Math.max(v, min), Math.max(min, max));
}

function computeYRatio(y: number, monitor: Monitor, height: number): number {
  const span = Math.max(1, monitor.size.height - height);
  return clamp((y - monitor.position.y) / span, 0, 1);
}

// 兼容旧版 localStorage（仅存 { x, y } 或新版完整结构），并作为本地热备份
function loadLocalState(canMigrateToDb: boolean): SavedCandidate | null {
  try {
    const v = JSON.parse(localStorage.getItem(POS_KEY) ?? "null");
    if (!v || !Number.isFinite(v.x) || !Number.isFinite(v.y)) return null;
    const mode: Mode | undefined = v.mode === "ball" || v.mode === "bar" ? v.mode : undefined;
    const side: Side | undefined = v.side === "left" || v.side === "right" ? v.side : undefined;
    const yRatio = typeof v.yRatio === "number" && Number.isFinite(v.yRatio) ? v.yRatio : null;
    const monitorName = typeof v.monitorName === "string" ? v.monitorName : null;
    return {
      x: Math.round(v.x),
      y: Math.round(v.y),
      mode,
      side,
      yRatio,
      monitorName,
      fromDb: false,
      canMigrateToDb,
    };
  } catch {
    return null;
  }
}

function saveLocalState(state: FloatballState) {
  try {
    localStorage.setItem(POS_KEY, JSON.stringify(state));
  } catch {
    /* 存不了就算了 */
  }
}

// Tauri 2 会先创建配置文件中的窗口再执行 Rust setup()（期间可能正在打开大文件索引库）。
// 因此前端首次调用 get_floatball_state 时 AppState 可能尚未就绪，必须等待重试，
// 绝不能在报错时立刻回退到旧/损坏的 localStorage 并反写覆盖 SQLite。
async function loadSavedState(isCancelled: () => boolean): Promise<{
  candidate: SavedCandidate | null;
  dbReady: boolean;
}> {
  for (let attempt = 0; attempt < DB_LOAD_MAX_ATTEMPTS; attempt++) {
    if (isCancelled()) return { candidate: null, dbReady: false };
    try {
      const dbState = await ipc.getFloatballState();
      if (dbState && Number.isFinite(dbState.x) && Number.isFinite(dbState.y)) {
        return {
          dbReady: true,
          candidate: {
            x: Math.round(dbState.x),
            y: Math.round(dbState.y),
            mode: dbState.mode === "bar" ? "bar" : "ball",
            side: dbState.side === "left" ? "left" : "right",
            yRatio: typeof dbState.yRatio === "number" && Number.isFinite(dbState.yRatio) ? dbState.yRatio : null,
            monitorName: dbState.monitorName ?? null,
            fromDb: true,
            canMigrateToDb: false,
          },
        };
      }
      // 数据库已就绪且确无记录：允许从旧版 localStorage 一次性迁移
      return { dbReady: true, candidate: loadLocalState(true) };
    } catch (error) {
      if (attempt === DB_LOAD_MAX_ATTEMPTS - 1) {
        console.error("多次等待后仍无法读取悬浮球数据库状态，仅临时使用 localStorage（不覆盖数据库）", error);
      } else {
        await new Promise((r) => setTimeout(r, DB_LOAD_RETRY_MS));
      }
    }
  }
  return { dbReady: false, candidate: loadLocalState(false) };
}

function sameState(a: FloatballState | null, b: FloatballState): boolean {
  return !!a && a.x === b.x && a.y === b.y && a.mode === b.mode && a.side === b.side && a.monitorName === b.monitorName;
}

export default function FloatBall() {
  const [mode, setMode] = useState<Mode>("ball");
  const [side, setSide] = useState<Side>("right");
  const modeRef = useRef<Mode>("ball");
  const sideRef = useRef<Side>("right");
  const downPos = useRef<{ x: number; y: number } | null>(null);
  const shapeRef = useRef<HTMLDivElement>(null);

  // 原生窗口比可见形状大，把可点击区域裁到可见形状上
  useEffect(() => {
    const sync = () => {
      const el = shapeRef.current;
      if (!el) return;
      const r = el.getBoundingClientRect();
      void ipc
        .setFloatballRegion(r.left, r.top, r.width, r.height, mode === "ball" ? "circle" : side)
        .catch(console.error);
    };
    sync();
    const raf = requestAnimationFrame(sync);
    let unlisten: (() => void) | undefined;
    let cancelled = false;
    // 拖到不同缩放的显示器时物理尺寸会变，重新裁
    void getCurrentWindow()
      .onScaleChanged(sync)
      .then((stop) => {
        if (cancelled) stop();
        else unlisten = stop;
      });
    window.addEventListener("resize", sync);
    return () => {
      cancelled = true;
      cancelAnimationFrame(raf);
      unlisten?.();
      window.removeEventListener("resize", sync);
    };
  }, [mode, side]);

  const onDown = (e: ReactMouseEvent) => {
    downPos.current = { x: e.screenX, y: e.screenY };
  };
  const onUp = (e: ReactMouseEvent) => {
    const down = downPos.current;
    downPos.current = null;
    if (down && Math.hypot(e.screenX - down.x, e.screenY - down.y) < 6) {
      void ipc.toggleChat().catch(console.error);
    }
  };

  useEffect(() => {
    const win = getCurrentWindow();
    let cancelled = false;
    let ready = false;
    let moving = false;
    let pending: boolean | null = null;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let unlistenMoved: (() => void) | undefined;
    let unlistenScale: (() => void) | undefined;
    let polling = false;
    let observed: { x: number; y: number; changedAt: number } | undefined;
    let settledObserved = false;
    let lastSaved: FloatballState | null = null;
    let saveSeq = 0;

    const changeMode = (next: Mode) => {
      modeRef.current = next;
      setMode(next);
    };
    const changeSide = (next: Side) => {
      sideRef.current = next;
      setSide(next);
    };

    const persistState = (x: number, y: number, nextMode: Mode, nextSide: Side, monitor: Monitor, height: number) => {
      const payload: FloatballState = {
        x: Math.round(x),
        y: Math.round(y),
        mode: nextMode,
        side: nextSide,
        yRatio: computeYRatio(y, monitor, height),
        monitorName: monitor.name ?? null,
      };
      if (sameState(lastSaved, payload)) return;
      const seq = ++saveSeq;
      lastSaved = payload;
      saveLocalState(payload);
      void (async () => {
        for (let attempt = 0; attempt < 6; attempt++) {
          if (cancelled || seq !== saveSeq) return;
          try {
            await ipc.saveFloatballState(payload);
            return;
          } catch (error) {
            if (attempt === 5) {
              console.error("保存悬浮球位置失败", error);
              if (seq === saveSeq) lastSaved = null;
            } else {
              await new Promise((r) => setTimeout(r, 200));
            }
          }
        }
      })();
    };

    const evaluate = async (settled: boolean): Promise<boolean> => {
      if (settled) {
        // 用户按住鼠标左键拖动中途停顿时，不触发贴边回弹，也不写入中间坐标
        const pointerDown = await ipc.isFloatballPointerDown().catch(() => false);
        if (cancelled || pointerDown) return false;
      }
      const [pos, size, scale, monitor] = await Promise.all([
        win.outerPosition(),
        win.outerSize(),
        win.scaleFactor(),
        currentMonitor(),
      ]);
      if (cancelled || !monitor) return false;
      const left = monitor.position.x;
      const right = left + monitor.size.width - size.width;
      const minY = monitor.position.y;
      const maxY = Math.max(minY, monitor.position.y + monitor.size.height - size.height);
      const dl = pos.x - left;
      const dr = right - pos.x;

      if (modeRef.current === "ball") {
        // The full ball is centered inside a wider transparent native surface.
        // Measure its visible edges, allowing native windows partly off-screen.
        const inset = (size.width - LOGO_SIZE * scale) / 2;
        const visibleLeft = dl + inset;
        const visibleRight = dr + inset;
        if (!settled) return false;
        if (Math.min(visibleLeft, visibleRight) <= DOCK_DIST * scale) {
          const dockSide: Side = visibleLeft <= visibleRight ? "left" : "right";
          const x = Math.round(dockSide === "left" ? left : right);
          const y = Math.round(clamp(pos.y, minY, maxY));
          if (pos.x !== x || pos.y !== y) {
            await win.setPosition(new PhysicalPosition(x, y));
            if (cancelled) return false;
          }
          observed = { x, y, changedAt: performance.now() };
          changeSide(dockSide);
          changeMode("bar");
          persistState(x, y, "bar", dockSide, monitor, size.height);
          return true;
        }
        persistState(pos.x, pos.y, "ball", sideRef.current, monitor, size.height);
        return true;
      }

      if (dl > UNDOCK_DIST * scale && dr > UNDOCK_DIST * scale) {
        changeMode("ball");
        if (settled) {
          persistState(pos.x, pos.y, "ball", sideRef.current, monitor, size.height);
          return true;
        }
        return false;
      }

      // Do not snap a moving capsule back on every event: that fights native dragging.
      // Vertical-only dragging keeps the side; a settled capsule snaps flush again.
      if (settled) {
        const dockSide: Side = dl <= dr ? "left" : "right";
        changeSide(dockSide);
        const y = Math.round(clamp(pos.y, minY, maxY));
        const x = Math.round(dockSide === "left" ? left : right);
        if (pos.x !== x || pos.y !== y) {
          await win.setPosition(new PhysicalPosition(x, y));
          if (cancelled) return false;
        }
        observed = { x, y, changedAt: performance.now() };
        persistState(x, y, "bar", dockSide, monitor, size.height);
        return true;
      }
      return false;
    };

    const schedule = async (settled: boolean) => {
      if (!ready || cancelled) return;
      if (moving) {
        pending = pending || settled;
        return;
      }
      moving = true;
      try {
        let next: boolean | null = settled;
        while (next !== null && !cancelled) {
          const runSettled = next;
          pending = null;
          const done = await evaluate(runSettled);
          if (runSettled && done) settledObserved = true;
          next = pending;
        }
      } catch (error) {
        console.error("悬浮球定位失败", error);
      } finally {
        moving = false;
      }
    };

    // Some Windows/WebView combinations coalesce native drag move events.
    // Check real coordinates as a fallback, only docking & persisting once motion has stopped.
    const poll = setInterval(() => {
      if (!ready || cancelled || polling) return;
      polling = true;
      void win
        .outerPosition()
        .then((pos) => {
          if (cancelled) return;
          const now = performance.now();
          if (!observed || observed.x !== pos.x || observed.y !== pos.y) {
            observed = { x: pos.x, y: pos.y, changedAt: now };
            settledObserved = false;
            if (modeRef.current === "bar") void schedule(false);
          } else if (!settledObserved && now - observed.changedAt >= SETTLE_MS) {
            void schedule(true);
          }
        })
        .catch(console.error)
        .finally(() => {
          polling = false;
        });
    }, 150);

    void (async () => {
      const [stopMoved, stopScale, loaded] = await Promise.all([
        win.onMoved(() => {
          if (!ready || cancelled) return;
          settledObserved = false;
          clearTimeout(timer);
          if (modeRef.current === "bar") void schedule(false);
          timer = setTimeout(() => void schedule(true), SETTLE_MS);
        }),
        win.onScaleChanged(() => {
          if (!ready || cancelled) return;
          settledObserved = false;
          clearTimeout(timer);
          timer = setTimeout(async () => {
            if (cancelled) return;
            const newScale = await win.scaleFactor().catch(() => null);
            if (cancelled || !newScale) return;
            const pointerDown = await ipc.isFloatballPointerDown().catch(() => false);
            if (cancelled || pointerDown) return;
            await win
              .setSize(new PhysicalSize(Math.round(FRAME_W * newScale), Math.round(FRAME_H * newScale)))
              .catch(console.error);
            if (!cancelled) void schedule(true);
          }, SETTLE_MS);
        }),
        loadSavedState(() => cancelled),
      ]);
      const { candidate: saved, dbReady } = loaded;
      if (cancelled) {
        stopMoved();
        stopScale();
        return;
      }
      unlistenMoved = stopMoved;
      unlistenScale = stopScale;

      const scale = await win.scaleFactor();
      await win.setSize(new PhysicalSize(Math.round(FRAME_W * scale), Math.round(FRAME_H * scale)));

      // 开机自启时显示器枚举可能短暂为空，做几次轻量重试避免误重置用户位置
      let [actual, primary, monitors] = await Promise.all([win.outerSize(), primaryMonitor(), availableMonitors()]);
      for (let attempt = 0; attempt < 5 && !cancelled && monitors.length === 0 && !primary; attempt++) {
        await new Promise((r) => setTimeout(r, 300));
        [actual, primary, monitors] = await Promise.all([win.outerSize(), primaryMonitor(), availableMonitors()]);
      }
      if (cancelled) return;

      const fallbackMonitor = primary ?? monitors[0] ?? null;
      let restoredX: number | null = null;
      let restoredY: number | null = null;
      let restoredMode: Mode = "ball";
      let restoredSide: Side = "right";
      let targetMonitor: Monitor | null = fallbackMonitor;

      if (saved) {
        const cx = saved.x + actual.width / 2;
        const cy = saved.y + actual.height / 2;
        const exactHome =
          monitors.find(
            (m) =>
              cx >= m.position.x &&
              cx < m.position.x + m.size.width &&
              cy >= m.position.y &&
              cy < m.position.y + m.size.height,
          ) ?? null;
        const namedHome =
          !exactHome && saved.monitorName ? monitors.find((m) => m.name === saved.monitorName) ?? null : null;
        targetMonitor = exactHome ?? namedHome ?? fallbackMonitor;

        if (targetMonitor) {
          const left = targetMonitor.position.x;
          const right = left + targetMonitor.size.width - actual.width;
          const minY = targetMonitor.position.y;
          const maxY = Math.max(minY, targetMonitor.position.y + targetMonitor.size.height - actual.height);

          if (saved.mode === "bar" && saved.side) {
            restoredMode = "bar";
            restoredSide = saved.side;
          } else if (saved.mode === "ball") {
            restoredMode = "ball";
            restoredSide = saved.side ?? "right";
          } else {
            // 兼容旧版仅保存 { x, y }：根据距离边缘自动识别是否为贴边胶囊
            const inset = (actual.width - LOGO_SIZE * scale) / 2;
            const visibleLeft = saved.x - left + inset;
            const visibleRight = right - saved.x + inset;
            if (exactHome && Math.min(visibleLeft, visibleRight) <= DOCK_DIST * scale) {
              restoredMode = "bar";
              restoredSide = visibleLeft <= visibleRight ? "left" : "right";
            } else {
              restoredMode = "ball";
              restoredSide = "right";
            }
          }

          if (restoredMode === "bar") {
            restoredX = Math.round(restoredSide === "left" ? left : right);
            if (exactHome) {
              restoredY = Math.round(clamp(saved.y, minY, maxY));
            } else if (typeof saved.yRatio === "number" && Number.isFinite(saved.yRatio)) {
              restoredY = Math.round(minY + clamp(saved.yRatio, 0, 1) * (maxY - minY));
            } else {
              restoredY = Math.round(clamp(saved.y, minY, maxY));
            }
          } else if (exactHome) {
            restoredX = Math.round(clamp(saved.x, left, right));
            restoredY = Math.round(clamp(saved.y, minY, maxY));
          } else {
            const margin = Math.round(64 * scale);
            const minX = left + margin;
            const maxX = Math.max(minX, right - margin);
            const safeMinY = minY + margin;
            const safeMaxY = Math.max(safeMinY, maxY - margin);
            restoredX = Math.round(clamp(left + targetMonitor.size.width * 0.7 - actual.width / 2, minX, maxX));
            restoredY =
              typeof saved.yRatio === "number" && Number.isFinite(saved.yRatio)
                ? Math.round(minY + clamp(saved.yRatio, 0, 1) * (maxY - minY))
                : Math.round(clamp(minY + targetMonitor.size.height * 0.4, safeMinY, safeMaxY));
          }
        }
      } else if (fallbackMonitor) {
        const margin = Math.round(64 * scale);
        const minX = fallbackMonitor.position.x + margin;
        const minY = fallbackMonitor.position.y + margin;
        const maxX = Math.max(minX, fallbackMonitor.position.x + fallbackMonitor.size.width - actual.width - margin);
        const maxY = Math.max(minY, fallbackMonitor.position.y + fallbackMonitor.size.height - actual.height - margin);
        restoredX = Math.round(clamp(fallbackMonitor.position.x + fallbackMonitor.size.width * 0.7 - actual.width / 2, minX, maxX));
        restoredY = Math.round(clamp(fallbackMonitor.position.y + fallbackMonitor.size.height * 0.4, minY, maxY));
      }

      if (restoredX !== null && restoredY !== null) {
        await win.setPosition(new PhysicalPosition(restoredX, restoredY));
        if (cancelled) return;
        observed = { x: restoredX, y: restoredY, changedAt: performance.now() };
        settledObserved = true;
      }

      changeSide(restoredSide);
      changeMode(restoredMode);

      if (targetMonitor && restoredX !== null && restoredY !== null) {
        const restoredState: FloatballState = {
          x: restoredX,
          y: restoredY,
          mode: restoredMode,
          side: restoredSide,
          yRatio: computeYRatio(restoredY, targetMonitor, actual.height),
          monitorName: targetMonitor.name ?? null,
        };
        if (saved?.fromDb) {
          lastSaved = restoredState;
          saveLocalState(restoredState);
        } else if (dbReady && (!saved || saved.canMigrateToDb)) {
          // 仅在数据库已就绪且确无记录（首次从 localStorage 迁移或全新安装）时落库 SQLite
          persistState(restoredX, restoredY, restoredMode, restoredSide, targetMonitor, actual.height);
        } else {
          lastSaved = restoredState;
        }
      }

      await win.unminimize();
      await win.show();
      ready = true;
    })().catch(console.error);

    return () => {
      cancelled = true;
      ready = false;
      clearTimeout(timer);
      clearInterval(poll);
      unlistenMoved?.();
      unlistenScale?.();
    };
  }, []);

  return (
    <div className="relative w-full h-full">
      {mode === "bar" ? (
        <div
          ref={shapeRef}
          onMouseDown={onDown}
          onMouseUp={onUp}
          data-tauri-drag-region
          className="absolute overflow-hidden cursor-pointer select-none"
          style={{
            top: 6,
            width: CAPSULE_W,
            height: LOGO_SIZE,
            [side]: 0,
            borderRadius: side === "left" ? "0 32px 32px 0" : "32px 0 0 32px",
            background: "#e8a23a",
          }}
        >
          <img
            src={appIcon}
            alt="打开拾光"
            draggable={false}
            style={{
              position: "absolute",
              top: 0,
              width: LOGO_SIZE,
              height: LOGO_SIZE,
              maxWidth: "none",
              pointerEvents: "none",
              [side]: CAPSULE_W - LOGO_SIZE,
            }}
          />
        </div>
      ) : (
        <div
          ref={shapeRef}
          onMouseDown={onDown}
          onMouseUp={onUp}
          data-tauri-drag-region
          className="absolute cursor-pointer select-none"
          style={{ top: 6, left: "50%", transform: "translateX(-50%)", width: LOGO_SIZE, height: LOGO_SIZE }}
        >
          <img
            src={appIcon}
            alt="拾光"
            draggable={false}
            className="rounded-full shadow-lg"
            style={{ width: LOGO_SIZE, height: LOGO_SIZE, pointerEvents: "none" }}
          />
        </div>
      )}
    </div>
  );
}
