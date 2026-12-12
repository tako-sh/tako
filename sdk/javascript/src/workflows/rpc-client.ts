/**
 * WorkflowsClient — single client for all workflow RPCs.
 *
 * Runs in the HTTP app process (for workflow `.enqueue()` and
 * `workflowsEngine.signal()`) and in the worker process (for claim, heartbeat,
 * saveStep, complete, cancel, fail, defer, waitForEvent). The SDK never
 * touches SQLite — tako-server owns the queue file; everything reaches it
 * via the shared internal unix socket at `TAKO_INTERNAL_SOCKET`.
 *
 * Every command carries the app name (from `TAKO_APP_NAME`), so one
 * tako-server socket can route for every deployed app.
 */

import {
  APP_NAME_ENV,
  BUILD_ENV,
  INTERNAL_SOCKET_ENV,
  TakoError,
  callInternal,
} from "../tako/socket";
import type { EnqueueOptions } from "./engine";
import type { Run, RunId, RunStatus, SignalRunStatus, StepState } from "./types";

const SIGNAL_RUN_STATUSES: ReadonlySet<string> = new Set<SignalRunStatus>([
  "delivered",
  "buffered",
  "duplicate",
  "finished",
  "missing",
]);
import type { WorkflowResultState } from "./result";

/** Result returned after enqueueing a workflow run. */
/** One cron schedule as `register_schedules` sends it. */
export interface ScheduleSpec {
  name: string;
  cron: string;
  /** Attempt budget of the runs this schedule creates. Omit for the server default. */
  max_attempts?: number;
}

export interface EnqueueResult {
  /** Workflow run id. */
  id: RunId;
  /** True when the supplied ID matched a retained run. */
  deduplicated: boolean;
}

/**
 * RPC client for workflow operations against the Tako internal socket.
 *
 * Intended for Tako runtime internals; app code should use workflow handles
 * returned by {@link import("./define").defineWorkflow}.
 */
export class WorkflowsClient {
  private readonly socketPath: string;
  private readonly app: string;

  constructor(socketPath: string, app: string) {
    this.socketPath = socketPath;
    this.app = app;
  }

  /**
   * Build a client from env vars set by tako-server when spawning the
   * app/worker process. Returns null when the env vars are absent (outside
   * of a Tako-managed process) — callers should fall back or error.
   */
  static fromEnv(): WorkflowsClient | null {
    const path = process.env[INTERNAL_SOCKET_ENV];
    const app = process.env[APP_NAME_ENV];
    if (!path || !app) return null;
    return new WorkflowsClient(path, app);
  }

  /** The app name this client sends on every RPC. */
  get appName(): string {
    return this.app;
  }

  // --- Enqueue / signal: usable from any process ---

  /**
   * Enqueue a workflow run.
   *
   * @param name - Workflow name.
   * @param payload - JSON-serializable workflow payload.
   * @param opts - Enqueue options.
   * @defaultValue opts = {}
   */
  async enqueue(name: string, payload: unknown, opts: EnqueueOptions = {}): Promise<EnqueueResult> {
    const wire: Record<string, unknown> = {};
    if (opts.runAt !== undefined) wire["run_at_ms"] = opts.runAt.getTime();
    if (opts.retries !== undefined) wire["max_attempts"] = opts.retries + 1;
    if (opts.id !== undefined) wire["id"] = opts.id;
    const data = await this.call({
      command: "enqueue_run",
      app: this.app,
      name,
      payload: payload ?? null,
      opts: wire,
    });
    const d = data as { id: string; deduplicated: boolean } | null;
    if (!d || typeof d.id !== "string") {
      throw new TakoError("TAKO_PROTOCOL", "Internal Server Error");
    }
    return { id: d.id, deduplicated: Boolean(d.deduplicated) };
  }

  /** Wake workflow runs parked on `ctx.waitFor(eventName)`. */
  async signal(eventName: string, payload: unknown): Promise<number> {
    const data = await this.call({
      command: "signal",
      app: this.app,
      event_name: eventName,
      payload: payload ?? null,
    });
    const d = data as { woken?: number } | null;
    return d?.woken ?? 0;
  }

  /** Deliver an event payload to one run, kept until its `ctx.waitFor` consumes it. */
  async signalRun(runId: RunId, eventName: string, payload: unknown): Promise<SignalRunStatus> {
    const data = await this.call({
      command: "signal",
      app: this.app,
      event_name: eventName,
      payload: payload ?? null,
      run_id: runId,
    });
    const status = (data as { status?: unknown } | null)?.status;
    if (typeof status !== "string" || !SIGNAL_RUN_STATUSES.has(status)) {
      throw new TakoError("TAKO_PROTOCOL", "Invalid signal response.");
    }
    return status as SignalRunStatus;
  }

  // --- Worker-only: registration + run lifecycle ---

  /** Register cron schedules for discovered workflows. */
  async registerSchedules(schedules: ScheduleSpec[]): Promise<void> {
    const build = process.env[BUILD_ENV] || undefined;
    await this.call({ command: "register_schedules", app: this.app, build, schedules });
  }

  /** Claim one pending workflow run for a worker. */
  async claim(workerId: string, names: string[], leaseMs: number): Promise<Run | null> {
    const data = await this.call({
      command: "claim_run",
      app: this.app,
      worker_id: workerId,
      names,
      lease_ms: leaseMs,
    });
    if (data === null || data === undefined) return null;
    return rawToRun(data as RawRun);
  }

  /** Extend the lease for a running workflow run. */
  async heartbeat(id: RunId, workerId: string, leaseMs: number): Promise<void> {
    await this.workerWrite({
      command: "heartbeat_run",
      app: this.app,
      id,
      worker_id: workerId,
      lease_ms: leaseMs,
    });
  }

  /**
   * Persist the memoized result for one durable step and return the stored
   * result. First write wins server-side, so a duplicate save after a lost
   * reply returns the earlier value, which the caller must adopt.
   */
  async saveStep(id: RunId, workerId: string, stepName: string, result: unknown): Promise<unknown> {
    const data = await this.workerWrite({
      command: "save_step",
      app: this.app,
      id,
      worker_id: workerId,
      step_name: stepName,
      result: result ?? null,
    });
    const d = data as { result?: unknown } | null;
    if (!d || !("result" in d)) {
      throw new TakoError("TAKO_PROTOCOL", "Invalid save_step response.");
    }
    return d.result;
  }

  /** Mark a workflow run as succeeded. */
  async complete(id: RunId, workerId: string, result: unknown = null): Promise<void> {
    await this.workerWrite({
      command: "complete_run",
      app: this.app,
      id,
      worker_id: workerId,
      result: result ?? null,
    });
  }

  async result(name: string, id: RunId): Promise<WorkflowResultState | null> {
    return (await this.call({
      command: "get_run_result",
      app: this.app,
      name,
      id,
    })) as WorkflowResultState | null;
  }

  /** Mark a workflow run as cancelled. */
  async cancel(id: RunId, workerId: string, reason?: string | null): Promise<void> {
    await this.workerWrite({
      command: "cancel_run",
      app: this.app,
      id,
      worker_id: workerId,
      reason: reason ?? null,
    });
  }

  /** Mark a workflow run attempt as failed or dead. */
  async fail(
    id: RunId,
    workerId: string,
    error: string,
    nextRunAt: Date | null,
    finalize: boolean,
  ): Promise<void> {
    await this.workerWrite({
      command: "fail_run",
      app: this.app,
      id,
      worker_id: workerId,
      error,
      next_run_at_ms: nextRunAt ? nextRunAt.getTime() : null,
      finalize,
    });
  }

  /** Defer a workflow run until a time, or indefinitely when `wakeAt` is null. */
  async defer(id: RunId, workerId: string, wakeAt: Date | null): Promise<void> {
    await this.workerWrite({
      command: "defer_run",
      app: this.app,
      id,
      worker_id: workerId,
      wake_at_ms: wakeAt ? wakeAt.getTime() : null,
    });
  }

  /** Park a workflow run until an event or optional timeout. */
  async waitForEvent(
    id: RunId,
    workerId: string,
    stepName: string,
    eventName: string,
    timeoutAt: Date | null,
  ): Promise<{ delivered: boolean }> {
    const data = await this.workerWrite({
      command: "wait_for_event",
      app: this.app,
      id,
      worker_id: workerId,
      step_name: stepName,
      event_name: eventName,
      timeout_at_ms: timeoutAt ? timeoutAt.getTime() : null,
    });
    // A buffered signal satisfied the wait; the run is due again at once.
    return { delivered: (data as { delivered?: unknown } | null)?.delivered === true };
  }

  /**
   * Park the run until run `targetId` of workflow `targetName` finishes; the
   * server saves its outcome as step `stepName`, or `null` at the timeout.
   */
  async waitForRun(
    id: RunId,
    workerId: string,
    stepName: string,
    targetName: string,
    targetId: RunId,
    timeoutAt: Date | null,
  ): Promise<{ delivered: boolean }> {
    const data = await this.workerWrite({
      command: "wait_for_run",
      app: this.app,
      id,
      worker_id: workerId,
      step_name: stepName,
      target_name: targetName,
      target_id: targetId,
      timeout_at_ms: timeoutAt ? timeoutAt.getTime() : null,
    });
    // The awaited run had already finished; the run is due again at once.
    return { delivered: (data as { delivered?: unknown } | null)?.delivered === true };
  }

  // --- Internal ---

  private call(cmd: unknown): Promise<unknown> {
    return callInternal(this.socketPath, cmd);
  }

  /**
   * A write that only the run's current claim may make. Only its
   * `run_not_owned` rejection means ownership was lost: the same code on any
   * other reply, or that text in any message, does not.
   */
  private async workerWrite(cmd: unknown): Promise<unknown> {
    try {
      return await this.call(cmd);
    } catch (err) {
      if (err instanceof TakoError && err.reason === "run_not_owned") ownershipLost.add(err);
      throw err;
    }
  }
}

const ownershipLost = new WeakSet<TakoError>();

/**
 * True when the server rejected a worker write because this claim no longer
 * owns the run: an operator cancelled it, or its lease expired and the run
 * was reclaimed. Retrying cannot succeed; the attempt must stop.
 *
 * @internal
 */
export function isStaleOwnerError(err: unknown): boolean {
  return err instanceof TakoError && ownershipLost.has(err);
}

interface RawRun {
  id: string;
  worker_id: string;
  name: string;
  payload: unknown;
  status: string;
  attempts: number;
  max_attempts: number;
  run_at_ms: number;
  step_state: StepState;
}

function rawToRun(raw: RawRun): Run {
  return {
    id: raw.id,
    name: raw.name,
    payload: raw.payload,
    status: raw.status as RunStatus,
    attempts: raw.attempts,
    retries: raw.max_attempts - 1,
    runAt: raw.run_at_ms,
    leaseUntil: null,
    workerId: raw.worker_id,
    lastError: null,
    stepState: raw.step_state ?? {},
    createdAt: 0,
  };
}
