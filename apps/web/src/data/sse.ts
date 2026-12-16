import { target, AccessDenied } from './target.ts'
// SSE 客户端：订阅 runtime 事件广播（纯转手，无 from_seq/重放逻辑）。
// 服务端帧为 data-only（无 event: 头）——统一用 onmessage 解析 type 字段。
// 断线必须由 controller 显式进入 desynced 并做权威 conversation 对账；
// 不依赖 EventSource 的静默自动重连。

import type { RawEvent } from "./types";

const INITIAL_RETRY_MS = 500;
const MAX_RETRY_MS = 30_000;

/** Why the live stream stopped; the view words its reconnect control from this. */
export type SseDisconnectReason = 'transport' | 'offline' | 'session_closed' | 'stream_gap'

export class SseClient {
  private es: EventSource | null = null;
  private sessionId: string;
  private onEvent: (raw: RawEvent) => void;
  private onDisconnect: (reason: SseDisconnectReason) => void;
  private onOpen: () => void;
  private closed = false;
  private project?: string;
  private retryDelayMs = 0;
  private retryTimer: ReturnType<typeof setTimeout> | null = null;
  private listening = false;
  private onOffline = () => {
    if (this.closed) return;
    // The browser going offline is a real transport signal even when the SSE
    // request is idle: close it and tell the controller. `online` reconnects.
    this.clearRetryTimer();
    this.es?.close();
    this.es = null;
    this.onDisconnect('offline');
  };
  private onOnline = () => {
    if (this.closed) return;
    this.retryDelayMs = 0;
    this.clearRetryTimer();
    this.es?.close();
    this.es = null;
    this.connect();
  };
  private onRouteUpgraded = () => {
    if (this.closed || !target.peer || !this.es) return;
    // Upgrade an idle/live SSE subscription from Relay to LAN Direct without
    // touching in-flight POST writes; reconnect uses snapshot=true to reconcile.
    this.retryDelayMs = 0;
    this.clearRetryTimer();
    this.es.close();
    this.es = null;
    this.connect();
  };

  constructor(
    sessionId: string,
    onEvent: (raw: RawEvent) => void,
    onDisconnect: (reason: SseDisconnectReason) => void,
    project?: string,
    onOpen: () => void = () => {},
    private snapshotMode = false,
  ) {
    this.sessionId = sessionId;
    this.onEvent = onEvent;
    this.onDisconnect = onDisconnect;
    this.project = project;
    this.onOpen = onOpen;
  }

  connect() {
    if (this.es || this.closed) return;
    this.clearRetryTimer();
    if (!this.listening) {
      window.addEventListener('offline', this.onOffline);
      window.addEventListener('online', this.onOnline);
      window.addEventListener('mink:peer-route-upgraded', this.onRouteUpgraded);
      this.listening = true;
    }
    const base = `/api/sessions/${encodeURIComponent(this.sessionId)}/stream`;
    const legacyUrl = this.project ? `${base}?project=${encodeURIComponent(this.project)}` : base;
    const url = this.snapshotMode ? `${legacyUrl}${this.project ? "&" : "?"}snapshot=true` : legacyUrl;
    const es = new EventSource(target.path(url));
    this.es = es;

    es.onopen = () => {
      this.retryDelayMs = 0;
      this.onOpen();
    };

    // data-only 帧：data 为完整 JSON（含 type 字段）
    es.onmessage = (ev: MessageEvent) => {
      if (this.closed || this.es !== es) return;
      const raw = safeParse(ev.data);
      if (!raw.type) return;
      // 服务端明确告知会话已关闭：停止自动重连，避免对已关闭/已删除会话
      // 形成紧密重连循环。
      if (raw.type === "session_closed") {
        this.close();
        this.onDisconnect('session_closed');
        return;
      }
      // A gap means the client missed events. Tear the stream down and let the
      // reconnect's snapshot reconcile, rather than trusting a partial view.
      if (raw.type === "stream_gap") {
        es.close();
        this.es = null;
        this.onDisconnect('stream_gap');
        this.reconnect();
        return;
      }
      this.onEvent({ ...raw, type: String(raw.type) });
    };

    es.onerror = () => {
      if (this.es !== es) return;
      es.close();
      this.es = null;
      if (this.closed) return;
      this.onDisconnect('transport');
      // A dropped connection is transient: reconnect with backoff. The stream
      // re-sends the authoritative `session_snapshot` on subscribe, which is
      // the reconciliation (the controller never trusts a local guess).
      this.reconnect();
    };
  }

  reconnect() {
    if (this.closed) return;
    this.clearRetryTimer();
    this.es?.close();
    this.es = null;
    const delay = this.retryDelayMs === 0
      ? INITIAL_RETRY_MS
      : Math.min(this.retryDelayMs * 2, MAX_RETRY_MS);
    this.retryDelayMs = delay;
    this.retryTimer = setTimeout(() => {
      this.retryTimer = null;
      if (!target.peer) { this.connect(); return }
      void target.probe().then(() => fetch(target.path('/api/sessions/' + encodeURIComponent(this.sessionId) + '?project=' + encodeURIComponent(this.project ?? ''))))
        .then(async res => {
          if (res.status === 403 || res.status === 404) throw new AccessDenied()
          if (!res.ok) throw new Error('session check unavailable')
          const open = (await res.json()).data?.open
          if (open === false) throw new AccessDenied()
          if (open !== true) throw new Error('incomplete session state')
          this.connect()
        }).catch((error: unknown) => {
          if (this.closed) return
          if (error instanceof AccessDenied) { this.close(); this.onDisconnect('session_closed') }
          else this.reconnect()
        })
    }, delay);
  }

  close() {
    this.closed = true;
    this.clearRetryTimer();
    if (this.listening) {
      window.removeEventListener('offline', this.onOffline);
      window.removeEventListener('online', this.onOnline);
      window.removeEventListener('mink:peer-route-upgraded', this.onRouteUpgraded);
      this.listening = false;
    }
    if (this.es) {
      this.es.close();
      this.es = null;
    }
  }

  private clearRetryTimer() {
    if (this.retryTimer !== null) {
      clearTimeout(this.retryTimer);
      this.retryTimer = null;
    }
  }
}

function safeParse(s: string): Record<string, unknown> {
  try {
    return JSON.parse(s) as Record<string, unknown>;
  } catch {
    return {};
  }
}
