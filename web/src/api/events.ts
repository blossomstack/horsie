import type { ServerEvent } from "./types";

export type SseConnectionState = "idle" | "connecting" | "connected" | "reconnecting" | "offline";

export type SseStreamEvent =
  | { kind: "event"; event: ServerEvent }
  | { kind: "resync"; reason: "reconnect" | "online" }
  | { kind: "status"; status: SseConnectionState; attempt: number };

export type SseListener = (msg: SseStreamEvent) => void;

export interface SseClientOptions {
  url?: string;
  initialBackoffMs?: number;
  maxBackoffMs?: number;
}

/**
 * Resilient SSE subscriber backed by native browser `EventSource`.
 * Relies on the `HttpOnly` `horsie_session` cookie (zero tokens in URLs),
 * reconnects with exponential backoff + jitter, and emits `{ kind: "resync" }`
 * whenever a connection recovers after a drop so views reconcile missed events.
 */
export class HorsieEventStream {
  private readonly url: string;
  private readonly initialBackoffMs: number;
  private readonly maxBackoffMs: number;

  private listeners = new Set<SseListener>();
  private source: EventSource | null = null;
  private reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  private status: SseConnectionState = "idle";
  private attempt = 0;
  private hasConnectedOnce = false;
  private active = false;

  private readonly handleOnline = () => {
    if (!this.active) return;
    this.clearReconnectTimer();
    this.attempt = 0;
    this.openSocket();
  };

  private readonly handleOffline = () => {
    if (!this.active) return;
    this.closeSocket();
    this.clearReconnectTimer();
    this.setStatus("offline", this.attempt);
  };

  constructor(options: SseClientOptions = {}) {
    this.url = options.url ?? "/api/v1/events";
    this.initialBackoffMs = options.initialBackoffMs ?? 1000;
    this.maxBackoffMs = options.maxBackoffMs ?? 20_000;
  }

  getStatus(): SseConnectionState {
    return this.status;
  }

  subscribe(listener: SseListener): () => void {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  }

  start(): void {
    if (this.active) return;
    this.active = true;
    this.attempt = 0;
    if (typeof window !== "undefined") {
      window.addEventListener("online", this.handleOnline);
      window.addEventListener("offline", this.handleOffline);
    }
    if (typeof navigator !== "undefined" && navigator.onLine === false) {
      this.setStatus("offline", 0);
      return;
    }
    this.openSocket();
  }

  stop(): void {
    this.active = false;
    this.clearReconnectTimer();
    this.closeSocket();
    if (typeof window !== "undefined") {
      window.removeEventListener("online", this.handleOnline);
      window.removeEventListener("offline", this.handleOffline);
    }
    this.hasConnectedOnce = false;
    this.attempt = 0;
    this.setStatus("idle", 0);
  }

  private openSocket(): void {
    this.closeSocket();
    if (typeof EventSource === "undefined") {
      return;
    }

    const nextStatus: SseConnectionState = this.hasConnectedOnce ? "reconnecting" : "connecting";
    this.setStatus(nextStatus, this.attempt);

    const es = new EventSource(this.url, { withCredentials: true });
    this.source = es;

    es.onopen = () => {
      const wasReconnect = this.hasConnectedOnce;
      this.hasConnectedOnce = true;
      this.attempt = 0;
      this.setStatus("connected", 0);
      if (wasReconnect) {
        this.emit({ kind: "resync", reason: "reconnect" });
      }
    };

    es.onmessage = (ev: MessageEvent<string>) => {
      if (!ev.data) return;
      try {
        const parsed = JSON.parse(ev.data) as ServerEvent;
        this.emit({ kind: "event", event: parsed });
      } catch {
        // Ignore non-JSON keep-alive or malformed payloads
      }
    };

    es.onerror = () => {
      this.closeSocket();
      if (!this.active) return;
      if (typeof navigator !== "undefined" && navigator.onLine === false) {
        this.setStatus("offline", this.attempt);
        return;
      }
      this.scheduleReconnect();
    };
  }

  private scheduleReconnect(): void {
    this.clearReconnectTimer();
    this.attempt += 1;
    this.setStatus("reconnecting", this.attempt);

    const exp = Math.min(this.maxBackoffMs, this.initialBackoffMs * 2 ** (this.attempt - 1));
    const jitter = Math.floor(Math.random() * Math.min(500, exp * 0.25));
    const delay = exp + jitter;

    this.reconnectTimer = setTimeout(() => {
      if (!this.active) return;
      this.openSocket();
    }, delay);
  }

  private closeSocket(): void {
    if (this.source) {
      this.source.onopen = null;
      this.source.onmessage = null;
      this.source.onerror = null;
      this.source.close();
      this.source = null;
    }
  }

  private clearReconnectTimer(): void {
    if (this.reconnectTimer != null) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
  }

  private setStatus(status: SseConnectionState, attempt: number): void {
    if (this.status === status && attempt === 0) return;
    this.status = status;
    this.emit({ kind: "status", status, attempt });
  }

  private emit(msg: SseStreamEvent): void {
    for (const listener of this.listeners) {
      listener(msg);
    }
  }
}

export const eventStream = new HorsieEventStream();
