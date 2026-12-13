/**
 * Step API + workflow control signals.
 *
 * `ctx.run(name, fn, opts?)` memoizes fn's result in the run's steps
 * table. On retry, completed steps return their stored value instead of
 * re-executing. Per-step `retries`/`backoff`/`retry: false` options control
 * in-step retry behavior independent of the run-level retry budget.
 *
 * `ctx.sleep(name, durationMs)` waits durably. Short sleeps are
 * inline; long sleeps (≥INLINE_SLEEP_THRESHOLD_MS) defer the run via
 * `client.defer` so the worker can release.
 *
 * `ctx.waitFor(name, opts?)` parks the run until a matching
 * `workflowsEngine.signal(eventName, payload)` (from `tako.sh/internal`) arrives or the timeout fires.
 * Resumption hydrates the event payload as the step's result.
 *
 * **At-least-once contract**: if the worker dies between fn() returning and
 * saveStep persisting, fn re-runs on next claim. Make step bodies
 * idempotent (Stripe idempotency keys, upsert not insert, etc.).
 */

import type { Logger } from "../logger";
import { expBackoffMs } from "./backoff";
import { isStaleOwnerError, type WorkflowsClient } from "./rpc-client";
import type { RunId, StepState } from "./types";

const INLINE_SLEEP_THRESHOLD_MS = 30_000;

/** Options for `ctx.run(name, fn, options)`. */
export interface StepRunOptions {
  /**
   * In-step retry attempts before propagating.
   * @defaultValue 0
   */
  retries?: number;
  /** Backoff between in-step retries. */
  backoff?: {
    /**
     * Initial backoff delay in ms.
     * @defaultValue 1_000
     */
    base?: number;
    /**
     * Maximum backoff delay in ms.
     * @defaultValue 30_000
     */
    max?: number;
  };
  /** When set to `false`, any throw inside fn fails the run immediately (skips in-step retries). */
  retry?: false;
}

/** Options for `ctx.waitFor(name, options)`. */
export interface StepWaitOptions {
  /**
   * Timeout in ms. After this elapses without a matching signal, the step
   * resolves to `null`.
   * Explicit zero expires immediately; omit the option to wait indefinitely.
   * @defaultValue Infinity (parked indefinitely)
   */
  timeout?: number;
}

interface StepAPI {
  run<T>(
    name: string,
    fn: (step: WorkflowStepContext) => Promise<T> | T,
    opts?: StepRunOptions,
  ): Promise<T>;
  sleep(name: string, durationMs: number): Promise<void>;
  waitFor<T = unknown>(name: string, opts?: StepWaitOptions): Promise<T | null>;
}

/** Context passed to one durable workflow step. */
export interface WorkflowStepContext {
  /** Unique id for the current workflow run. */
  readonly runId: RunId;
  /** Name of the current workflow. */
  readonly workflowName: string;
  /** Name of the current durable step. */
  readonly stepName: string;
  /** Current run attempt, starting at 1. */
  readonly attempt: number;
  /** Logger scoped to this step. */
  readonly logger: Logger;
  /**
   * Aborted when this attempt no longer owns the run: an operator cancelled
   * it or its lease was reclaimed. Pass it to `fetch` and other cancellable
   * work so a step stops instead of finishing work nothing will record.
   */
  readonly signal: AbortSignal;
}

/** Sentinel: end the run cleanly as `cancelled`. */
export class BailSignal {
  constructor(public reason?: string) {}
}

/** Sentinel: end the run as `dead` immediately (skip retries). */
export class FailSignal {
  constructor(public error: Error) {}
}

/** Sentinel: defer the run to `wakeAt` (or indefinitely if null). */
export class DeferSignal {
  constructor(public wakeAt: Date | null) {}
}

/** Sentinel: park the run waiting for an event, or for another run to finish. */
export class WaitSignal {
  constructor(
    public stepName: string,
    public eventName: string,
    public timeoutAt: Date | null,
    /** Set when the run waits for this run of this workflow to finish. */
    public target: { name: string; id: string } | null = null,
  ) {}
}

/**
 * Sentinel: this attempt no longer owns the run. An operator cancelled it or
 * its lease was reclaimed. The worker stops without writing anything more.
 */
export class OwnershipLostSignal {}

/** Ownership of the claimed run, shared by its step API and heartbeat. */
export interface RunOwnership {
  lost: boolean;
  /** Aborted once ownership is lost; its signal is exposed to handler code. */
  controller?: AbortController;
}

/** Record that this attempt no longer owns the run and abort its signal. */
export function loseOwnership(ownership: RunOwnership): void {
  if (ownership.lost) return;
  ownership.lost = true;
  ownership.controller?.abort(new OwnershipLostSignal());
}

/** Resolve after `ms`, or as soon as `signal` aborts. */
function pause(ms: number, signal: AbortSignal | undefined): Promise<void> {
  return new Promise((resolve) => {
    if (signal?.aborted) return resolve();
    const done = () => {
      clearTimeout(timer);
      signal?.removeEventListener("abort", done);
      resolve();
    };
    const timer = setTimeout(done, ms);
    signal?.addEventListener("abort", done, { once: true });
  });
}

/** True for any control-flow sentinel — these must propagate untouched. */
export function isControlSignal(err: unknown): boolean {
  return (
    err instanceof BailSignal ||
    err instanceof FailSignal ||
    err instanceof DeferSignal ||
    err instanceof WaitSignal ||
    err instanceof OwnershipLostSignal
  );
}

/**
 * Create the durable step API for one claimed workflow run.
 *
 * @internal
 */
export function createStepAPI(
  client: WorkflowsClient,
  runId: RunId,
  workerId: string,
  stepState: StepState,
  log: Logger,
  createContext: (stepName: string) => WorkflowStepContext,
  ownership: RunOwnership = { lost: false },
): StepAPI {
  // Every step is a checkpoint: once ownership is lost, no further step
  // body runs, even when handler code caught the earlier rejection.
  function ensureOwned(): void {
    if (ownership.lost) throw new OwnershipLostSignal();
  }

  async function save(name: string, value: unknown): Promise<unknown> {
    try {
      return await client.saveStep(runId, workerId, name, value);
    } catch (err) {
      if (isStaleOwnerError(err)) {
        loseOwnership(ownership);
        throw new OwnershipLostSignal();
      }
      throw err;
    }
  }

  // The timeout of a wait counts from the first time the run reached it, not
  // from each replay. Without a saved deadline, every resume of the run
  // before the wait completes (a sibling wait in Promise.all, a buffered
  // signal for another name) would restart the clock.
  async function waitDeadline(name: string, timeout: number | undefined): Promise<Date | null> {
    if (timeout == null) return null;
    const key = `__wait:${name}`;
    const stored = stepState[key] as { timeoutAt: number } | undefined;
    if (stored && Number.isFinite(stored.timeoutAt)) return new Date(stored.timeoutAt);
    const timeoutAt = Date.now() + timeout;
    // `timeout: Infinity` waits indefinitely, as an omitted timeout does.
    if (!Number.isFinite(timeoutAt)) return null;
    const saved = await save(key, { timeoutAt });
    const savedTimeoutAt = (saved as { timeoutAt?: unknown } | null)?.timeoutAt;
    const effectiveTimeoutAt = typeof savedTimeoutAt === "number" ? savedTimeoutAt : timeoutAt;
    stepState[key] = { timeoutAt: effectiveTimeoutAt };
    return new Date(effectiveTimeoutAt);
  }

  // Names used by run/sleep/waitFor in this execution of the handler. They
  // share one namespace in the steps table, so a second use would silently
  // return the first use's saved result instead of doing its own work.
  const used = new Set<string>();

  // A reused name is a programming error that no retry can fix, so it fails
  // the run immediately. A step that throws releases its name: nothing was
  // saved, and the handler may catch the error and try the same step again.
  async function once<T>(name: string, step: () => Promise<T>): Promise<T> {
    // Tako saves its own checkpoints (`__sleep:`, `__wait:`, `__workflow:`)
    // in the same namespace; a step of the same name would read one back.
    if (name.startsWith("__")) {
      throw new FailSignal(
        new Error(
          `Step name ${JSON.stringify(name)} starts with "__", which is reserved for Tako. ` +
            `Rename the step, for example ${JSON.stringify(name.replace(/^_+/, ""))}.`,
        ),
      );
    }
    if (used.has(name)) {
      throw new FailSignal(
        new Error(
          `Step name ${JSON.stringify(name)} was used more than once in this run. ` +
            `Step names must be unique within a run; add an index or id to the name, ` +
            `for example ${JSON.stringify(`${name}:1`)}.`,
        ),
      );
    }
    used.add(name);
    try {
      return await step();
    } catch (err) {
      used.delete(name);
      throw err;
    }
  }

  const steps: StepAPI = {
    async run<T>(
      name: string,
      fn: (step: WorkflowStepContext) => Promise<T> | T,
      opts?: StepRunOptions,
    ): Promise<T> {
      ensureOwned();
      if (Object.prototype.hasOwnProperty.call(stepState, name)) {
        log.debug("Step cached", { step: name });
        return stepState[name] as T;
      }

      const attempts = (opts?.retries ?? 0) + 1;
      const base = opts?.backoff?.base ?? 1_000;
      const max = opts?.backoff?.max ?? 30_000;

      let lastErr: unknown;
      const startedAt = Date.now();
      const context = createContext(name);
      for (let attempt = 1; attempt <= attempts; attempt++) {
        // A run lost between attempts (or during the backoff) stops here.
        ensureOwned();
        try {
          const result = await fn(context);
          // Adopt the stored value: first write wins, so a retried save
          // after a lost reply returns the earlier value, and this execution
          // continues with it rather than the value just produced.
          const saved = await save(name, result ?? null);
          stepState[name] = saved;
          log.info("Step completed", { step: name, ms: Date.now() - startedAt });
          return saved as T;
        } catch (err) {
          // Control signals (success/bail/fail/defer/wait) are how the
          // handler talks to the worker — never retry, never wrap, just
          // propagate.
          if (isControlSignal(err)) throw err;
          // The step failed because this attempt lost the run (often its
          // aborted signal): stop, never retry or fail the run over it.
          if (ownership.lost) throw new OwnershipLostSignal();
          lastErr = err;
          if (opts?.retry === false) {
            const e = err instanceof Error ? err : new Error(String(err));
            throw new FailSignal(e);
          }
          if (attempt < attempts) {
            await pause(expBackoffMs(attempt, base, max), ownership.controller?.signal);
          }
        }
      }
      throw lastErr;
    },

    async sleep(name: string, durationMs: number): Promise<void> {
      ensureOwned();
      const key = `__sleep:${name}`;
      const stored = stepState[key] as { wakeAt: number } | undefined;
      if (stored) {
        if (Date.now() >= stored.wakeAt) {
          if (!Object.prototype.hasOwnProperty.call(stepState, name)) {
            stepState[name] = await save(name, true);
            log.info("Sleep completed", { step: name, ms: durationMs });
          } else {
            log.debug("Sleep cached", { step: name });
          }
          return;
        }
        throw new DeferSignal(new Date(stored.wakeAt));
      }

      // A new sleep with NaN, Infinity, or a wake time past the Date range
      // would defer the run without a wake time, which parks it indefinitely.
      // A replayed sleep keeps its stored wake time. A negative duration has
      // always meant "wake now".
      if (
        !Number.isFinite(durationMs) ||
        Number.isNaN(new Date(Date.now() + durationMs).getTime())
      ) {
        throw new FailSignal(
          new Error(
            `Sleep ${JSON.stringify(name)} needs a finite duration in milliseconds ` +
              `that ends at a valid date, got ${durationMs}.`,
          ),
        );
      }
      const wakeAt = Date.now() + durationMs;
      const saved = await save(key, { wakeAt });
      const savedWakeAt = (saved as { wakeAt?: unknown } | null)?.wakeAt;
      const effectiveWakeAt = typeof savedWakeAt === "number" ? savedWakeAt : wakeAt;
      stepState[key] = { wakeAt: effectiveWakeAt };

      const remaining = effectiveWakeAt - Date.now();
      if (durationMs < INLINE_SLEEP_THRESHOLD_MS && remaining < INLINE_SLEEP_THRESHOLD_MS) {
        if (remaining > 0) await new Promise((r) => setTimeout(r, remaining));
        stepState[name] = await save(name, true);
        log.info("Sleep completed", { step: name, ms: durationMs });
        return;
      }
      throw new DeferSignal(new Date(effectiveWakeAt));
    },

    async waitFor<T = unknown>(name: string, opts?: StepWaitOptions): Promise<T | null> {
      ensureOwned();
      if (Object.prototype.hasOwnProperty.call(stepState, name)) {
        log.debug("Step cached", { step: name });
        return stepState[name] as T | null;
      }
      throw new WaitSignal(name, name, await waitDeadline(name, opts?.timeout));
    },
  };

  return {
    run: (name, fn, opts) => once(name, () => steps.run(name, fn, opts)),
    sleep: (name, durationMs) => once(name, () => steps.sleep(name, durationMs)),
    waitFor: <T = unknown>(name: string, opts?: StepWaitOptions) =>
      once(name, () => steps.waitFor<T>(name, opts)),
  };
}
