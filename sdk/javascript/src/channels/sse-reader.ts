import { createParser, type EventSourceMessage } from "eventsource-parser";
import type { SseRecoveryReason } from "../types";

export interface SseReaderMessage {
  id?: string;
  type?: string;
  data: string;
}

export type { SseRecoveryReason } from "../types";

export interface SseReaderOptions {
  fetch?: typeof fetch;
  headers?: Record<string, string>;
  onMessage: (message: SseReaderMessage) => void;
  onOpen?: () => void;
  onError?: (error: Error) => void;
  onRecovery?: (reason: SseRecoveryReason) => void;
  /**
   * Called once on the server's `tako.close` event, after every earlier
   * message. The reader then stops for good; it never reconnects.
   */
  onClose?: () => void;
  signal?: AbortSignal;
  backoffBaseMs?: number;
  backoffMaxMs?: number;
  jitter?: number;
  retryOnDisconnect?: boolean;
}

interface DrainOptions {
  connections?: number;
}

type Listener = EventListenerOrEventListenerObject;

class SseResponseError extends Error {
  constructor(readonly status: number) {
    super(`SSE request failed with status ${status}.`);
  }
}

export class SseReader {
  lastEventId: string | undefined;
  /** True once the server closed the stream with `tako.close`. */
  streamClosed = false;

  readonly #url: string;
  readonly #opts: SseReaderOptions;
  readonly #abort = new AbortController();
  readonly #listeners = new Map<string, Set<Listener>>();
  #pump: Promise<void> | null = null;
  #connections = 0;
  #connectionsWaiters: Array<() => void> = [];
  #startPromise: Promise<void> | null = null;
  #resolveStart: (() => void) | null = null;

  constructor(url: string, opts: SseReaderOptions) {
    this.#url = url;
    this.#opts = opts;
    if (opts.signal) {
      if (opts.signal.aborted) {
        this.#abort.abort();
      } else {
        opts.signal.addEventListener("abort", () => this.close(), { once: true });
      }
    }
  }

  start(): Promise<void> {
    if (!this.#startPromise) {
      this.#startPromise = new Promise((resolve) => {
        this.#resolveStart = resolve;
      });
      this.#pump = this.#run();
    }
    return this.#startPromise;
  }

  close(): void {
    this.#abort.abort();
    this.#resolveConnectionWaiters();
  }

  addEventListener(type: string, listener: Listener | null): void {
    if (!listener) {
      return;
    }
    let listeners = this.#listeners.get(type);
    if (!listeners) {
      listeners = new Set();
      this.#listeners.set(type, listeners);
    }
    listeners.add(listener);
  }

  removeEventListener(type: string, listener: Listener | null): void {
    if (!listener) {
      return;
    }
    this.#listeners.get(type)?.delete(listener);
  }

  dispatchEvent(event: Event): boolean {
    const listeners = this.#listeners.get(event.type);
    if (!listeners) {
      return true;
    }
    for (const listener of listeners) {
      if (typeof listener === "function") {
        listener.call(this, event);
      } else {
        listener.handleEvent(event);
      }
    }
    return true;
  }

  async drain(options: DrainOptions = {}): Promise<void> {
    const targetConnections = options.connections;
    if (targetConnections !== undefined) {
      while (!this.#abort.signal.aborted && this.#connections < targetConnections) {
        await new Promise<void>((resolve) => this.#connectionsWaiters.push(resolve));
      }
      this.close();
    }
    await this.#pump;
  }

  async #run(): Promise<void> {
    const { signal } = this.#abort;
    const fetchImpl = this.#opts.fetch ?? globalThis.fetch;
    let attempt = 0;
    try {
      const headers = new Headers(this.#opts.headers);
      if (!headers.has("accept")) headers.set("accept", "text/event-stream");
      if (this.lastEventId !== undefined) headers.set("last-event-id", this.lastEventId);

      while (!signal.aborted) {
        let reason: SseRecoveryReason = "reconnecting";
        try {
          const response = await fetchImpl(this.#url, { headers: new Headers(headers), signal });
          if (!response.ok) {
            void response.body?.cancel().catch(() => {});
            throw new SseResponseError(response.status);
          }
          if (!response.body) throw new Error("SSE response body is not readable.");
          if (signal.aborted) {
            void response.body.cancel().catch(() => {});
            return;
          }
          attempt = 0;
          await this.#read(response.body, headers, signal);
          if (!this.#opts.retryOnDisconnect) return;
        } catch (error) {
          if (signal.aborted) return;
          const err = asError(error);
          const status = err instanceof SseResponseError ? err.status : 0;
          if (status === 410) {
            this.lastEventId = undefined;
            headers.delete("last-event-id");
          }
          if (!this.#opts.retryOnDisconnect || [401, 403, 404].includes(status)) {
            throw err;
          }
          if (status === 410) reason = "history-expired";
        }
        if (signal.aborted) return;
        this.#recover(reason);
        await waitForRetry(backoff(++attempt, this.#opts), signal);
      }
    } catch (error) {
      const err = asError(error);
      const detail = { error: err, message: err.message };
      try {
        this.#opts.onError?.(err);
        this.dispatchEvent(
          typeof ErrorEvent === "undefined"
            ? Object.assign(new Event("error"), detail)
            : new ErrorEvent("error", detail),
        );
      } catch (observerError) {
        console.error("SseReader error handler threw:", observerError);
      }
    } finally {
      this.close();
      this.#resolveStart?.();
    }
  }

  async #read(
    body: ReadableStream<Uint8Array>,
    headers: Headers,
    signal: AbortSignal,
  ): Promise<void> {
    const reader = body.getReader();
    const decoder = new TextDecoder();
    const cancel = () => {
      void reader.cancel().catch(() => {});
    };
    signal.addEventListener("abort", cancel, { once: true });
    try {
      this.#connections++;
      this.#resolveConnectionWaiters();
      this.#resolveStart?.();
      this.#opts.onOpen?.();
      this.dispatchEvent(new Event("open"));

      const parser = createParser({
        onEvent: (message) => {
          if (signal.aborted) return;
          if (message.event === "tako.reset") throw new SseResponseError(410);
          if (message.id !== undefined) {
            this.lastEventId = message.id || undefined;
            if (message.id) headers.set("last-event-id", message.id);
            else headers.delete("last-event-id");
          }
          if (message.event === "tako.close") this.#handleClose();
          else this.#handleMessage(message);
        },
      });
      while (!signal.aborted) {
        const { value, done } = await reader.read();
        if (done) break;
        parser.feed(decoder.decode(value, { stream: true }));
      }
    } finally {
      signal.removeEventListener("abort", cancel);
      cancel();
      reader.releaseLock();
    }
  }

  #recover(reason: SseRecoveryReason): void {
    try {
      void Promise.resolve(this.#opts.onRecovery?.(reason)).catch((error) => {
        console.error("SseReader onRecovery handler threw:", error);
      });
    } catch (error) {
      console.error("SseReader onRecovery handler threw:", error);
    }
  }

  #handleMessage(message: EventSourceMessage): void {
    const parsed: SseReaderMessage = { data: message.data };
    if (message.id) parsed.id = message.id;
    if (message.event) parsed.type = message.event;
    this.#opts.onMessage(parsed);
    this.dispatchEvent(new MessageEvent("message", { data: message.data }));
  }

  #handleClose(): void {
    // The terminal marker is final: stop before the response ends so the
    // reader never reconnects, then report the end once.
    this.streamClosed = true;
    this.close();
    try {
      this.#opts.onClose?.();
    } catch (error) {
      console.error("SseReader onClose handler threw:", error);
    }
    this.dispatchEvent(new Event("tako.close"));
  }

  #resolveConnectionWaiters(): void {
    const waiters = this.#connectionsWaiters.splice(0);
    for (const resolve of waiters) {
      resolve();
    }
  }
}

function backoff(attempt: number, opts: SseReaderOptions): number {
  const base = opts.backoffBaseMs ?? 1000;
  const max = opts.backoffMaxMs ?? 30_000;
  const jitter = opts.jitter ?? 0.3;
  const capped = Math.min(max, base * 2 ** Math.max(0, attempt - 1));
  if (jitter <= 0) {
    return capped;
  }
  return capped + Math.floor(capped * jitter * Math.random());
}

function asError(error: unknown): Error {
  return error instanceof Error ? error : new Error(String(error));
}

function waitForRetry(ms: number, signal: AbortSignal): Promise<void> {
  return new Promise((resolve) => {
    if (signal.aborted) return resolve();
    const timer = setTimeout(finish, ms);
    signal.addEventListener("abort", finish, { once: true });
    function finish() {
      clearTimeout(timer);
      signal.removeEventListener("abort", finish);
      resolve();
    }
  });
}
