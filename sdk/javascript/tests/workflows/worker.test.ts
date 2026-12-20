import { mkdtemp, rm } from "node:fs/promises";
import { createServer } from "node:net";
import type { Server, Socket } from "node:net";
import { join } from "node:path";
import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { closeInternalSocketPoolsForTests, TakoError } from "../../src/tako/socket";
import { isStaleOwnerError, WorkflowsClient } from "../../src/workflows/rpc-client";
import type { Run } from "../../src/workflows/types";
import type { RegisteredWorkflow, WorkflowHandler } from "../../src/workflows/worker";
import { Worker } from "../../src/workflows/worker";
import { workflow, setNetworkCaller } from "../../src/network";
import { defineWorkflow, setWorkflowRuntime } from "../../src/workflows/define";

class MockServer {
  server!: Server;
  path = "";
  private tasks: Run[] = [];
  private idCounter = 0;
  readonly results = new Map<string, unknown>();
  readonly commands: string[] = [];
  /** Transient failures returned for the next calls of a command. */
  readonly failures = new Map<string, number>();
  /** A canned reply for the next call of a command. */
  readonly replies = new Map<string, unknown>();
  /** Runs parked until another run finishes, as `wait_for_run` leaves them. */
  private readonly runWaiters: { parent: string; step: string; child: string }[] = [];

  /** What the server saves for a run waiting on `id`: its `get_run_result` outcome. */
  private outcomeOf(id: string): unknown {
    const task = this.find(id);
    return task
      ? { status: task.status, result: this.results.get(task.id) ?? null, error: task.lastError }
      : { status: "missing", result: null, error: "Workflow run not found or no longer retained" };
  }

  /** The transaction that finishes a run wakes the runs waiting on it. */
  private wakeWaiters(id: string): void {
    for (const waiter of this.runWaiters.filter((w) => w.child === id)) {
      const parent = this.find(waiter.parent)!;
      parent.stepState = { ...parent.stepState, [waiter.step]: this.outcomeOf(id) };
      parent.runAt = Date.now();
    }
    this.runWaiters.splice(
      0,
      this.runWaiters.length,
      ...this.runWaiters.filter((w) => w.child !== id),
    );
  }

  async start(dir: string): Promise<void> {
    this.path = join(dir, "srv.sock");
    this.server = createServer((socket: Socket) => this.handleConnection(socket));
    await new Promise<void>((r) => this.server.listen(this.path, r));
  }

  async close(): Promise<void> {
    await new Promise<void>((r) => this.server.close(() => r()));
  }

  seed(task: Partial<Run> & { name: string }): string {
    const id = task.id ?? `t${++this.idCounter}`;
    this.tasks.push({
      id,
      name: task.name,
      payload: task.payload ?? {},
      status: "pending",
      attempts: 0,
      retries: task.retries ?? 2,
      runAt: task.runAt ?? Date.now(),
      leaseUntil: null,
      workerId: null,
      lastError: null,
      stepState: task.stepState ?? {},
      createdAt: Date.now(),
    });
    return id;
  }

  find(id: string): Run | undefined {
    return this.tasks.find((t) => t.id === id);
  }

  /** What `tako workflow cancel` does to a running run: end it and fence its owner. */
  operatorCancel(id: string): void {
    const task = this.find(id)!;
    task.status = "cancelled";
    task.lastError = "cancelled by operator";
    task.workerId = null;
  }

  private handleConnection(socket: Socket): void {
    // Teardown can close a client while a heartbeat reply is still in flight.
    socket.on("error", (error: NodeJS.ErrnoException) => {
      if (error.code !== "EPIPE" && error.code !== "ECONNRESET") throw error;
    });
    let buf = "";
    socket.on("data", (chunk: Buffer) => {
      buf += chunk.toString("utf8");
      let nl: number;
      while ((nl = buf.indexOf("\n")) !== -1) {
        const line = buf.slice(0, nl);
        buf = buf.slice(nl + 1);
        try {
          const cmd = JSON.parse(line) as Record<string, unknown>;
          const resp = this.dispatch(cmd);
          socket.write(`${JSON.stringify(resp)}\n`);
        } catch (err) {
          socket.write(`${JSON.stringify({ status: "error", message: String(err) })}\n`);
        }
      }
    });
  }

  private dispatch(cmd: Record<string, unknown>): unknown {
    this.commands.push(String(cmd["command"]));
    const reply = this.replies.get(String(cmd["command"]));
    if (reply !== undefined) {
      this.replies.delete(String(cmd["command"]));
      return reply;
    }
    if (!["claim_run", "enqueue_run", "get_run_result"].includes(String(cmd["command"]))) {
      const task = this.find(cmd["id"] as string);
      if (!task || task.status !== "running" || task.workerId !== cmd["worker_id"]) {
        return {
          status: "error",
          message: "stale worker: run is no longer owned by this worker",
          code: "run_not_owned",
        };
      }
    }
    const failures = this.failures.get(String(cmd["command"])) ?? 0;
    if (failures > 0) {
      this.failures.set(String(cmd["command"]), failures - 1);
      return { status: "error", message: "storage timeout" };
    }
    switch (cmd["command"]) {
      case "enqueue_run": {
        const opts = cmd["opts"] as { id?: string };
        const existing = opts.id && this.find(opts.id);
        const id = existing
          ? existing.id
          : this.seed({ name: String(cmd["name"]), payload: cmd["payload"], id: opts.id });
        return { status: "ok", data: { id, deduplicated: Boolean(existing) } };
      }
      case "get_run_result": {
        const task = this.find(String(cmd["id"]));
        return {
          status: "ok",
          data:
            task && task.name === cmd["name"]
              ? {
                  status: task.status,
                  result: this.results.get(task.id) ?? null,
                  error: task.lastError,
                }
              : null,
        };
      }
      case "claim_run": {
        const names = cmd["names"] as string[];
        const task = this.tasks.find(
          (t) => t.status === "pending" && names.includes(t.name) && t.runAt <= Date.now(),
        );
        if (!task) return { status: "ok", data: null };
        task.status = "running";
        task.attempts += 1;
        task.workerId = `${String(cmd["worker_id"])}:${task.id}:${task.attempts}`;
        return {
          status: "ok",
          data: {
            id: task.id,
            worker_id: task.workerId,
            name: task.name,
            payload: task.payload,
            status: task.status,
            attempts: task.attempts,
            max_attempts: task.retries + 1,
            run_at_ms: task.runAt,
            step_state: task.stepState,
          },
        };
      }
      case "heartbeat_run":
        return { status: "ok", data: {} };
      case "save_step": {
        const task = this.find(cmd["id"] as string);
        const stepName = cmd["step_name"] as string;
        let stored = cmd["result"] ?? null;
        if (task) {
          // Steps table model: first write wins, stored value returned.
          if (!Object.prototype.hasOwnProperty.call(task.stepState, stepName)) {
            task.stepState = { ...task.stepState, [stepName]: cmd["result"] };
          }
          stored = task.stepState[stepName];
        }
        return { status: "ok", data: { result: stored } };
      }
      case "complete_run": {
        const task = this.find(cmd["id"] as string);
        if (task) {
          task.status = "succeeded";
          this.results.set(task.id, cmd["result"]);
          task.workerId = null;
          this.wakeWaiters(task.id);
        }
        return { status: "ok", data: {} };
      }
      case "cancel_run": {
        const task = this.find(cmd["id"] as string);
        if (task) {
          task.status = "cancelled";
          task.lastError = (cmd["reason"] as string) ?? null;
          task.workerId = null;
          this.wakeWaiters(task.id);
        }
        return { status: "ok", data: {} };
      }
      case "wait_for_run": {
        const task = this.find(cmd["id"] as string)!;
        const step = cmd["step_name"] as string;
        const child = this.find(cmd["target_id"] as string);
        task.status = "pending";
        task.workerId = null;
        if (!child || ["succeeded", "cancelled", "dead"].includes(child.status)) {
          task.stepState = {
            ...task.stepState,
            [step]: this.outcomeOf(cmd["target_id"] as string),
          };
          task.runAt = Date.now();
          return { status: "ok", data: { delivered: true } };
        }
        task.runAt = (cmd["timeout_at_ms"] as number) ?? Number.MAX_SAFE_INTEGER;
        this.runWaiters.push({ parent: task.id, step, child: child.id });
        return { status: "ok", data: { delivered: false } };
      }
      case "defer_run": {
        const task = this.find(cmd["id"] as string);
        if (task) {
          task.status = "pending";
          task.attempts -= 1;
          task.runAt = (cmd["wake_at_ms"] as number) ?? Number.MAX_SAFE_INTEGER;
          task.workerId = null;
        }
        return { status: "ok", data: {} };
      }
      case "wait_for_event": {
        const task = this.find(cmd["id"] as string);
        if (task) {
          task.status = "pending";
          task.runAt = (cmd["timeout_at_ms"] as number) ?? Number.MAX_SAFE_INTEGER;
          task.workerId = null;
        }
        return { status: "ok", data: {} };
      }
      case "fail_run": {
        const task = this.find(cmd["id"] as string);
        if (task) {
          if (cmd["finalize"]) {
            task.status = "dead";
            task.lastError = cmd["error"] as string;
            this.wakeWaiters(task.id);
          } else {
            task.status = "pending";
            task.runAt = (cmd["next_run_at_ms"] as number) ?? Date.now();
          }
          task.lastError = cmd["error"] as string;
          task.workerId = null;
        }
        return { status: "ok", data: {} };
      }
      default:
        return { status: "error", message: `unknown: ${String(cmd["command"])}` };
    }
  }
}

function registry(handlers: Record<string, WorkflowHandler>): Map<string, RegisteredWorkflow> {
  return new Map(Object.entries(handlers).map(([name, handler]) => [name, { handler }]));
}

describe("Worker", () => {
  let dir: string;
  let mock: MockServer;
  let client: WorkflowsClient;

  beforeEach(async () => {
    closeInternalSocketPoolsForTests();
    dir = await mkdtemp(join("/tmp", "tako-worker-"));
    mock = new MockServer();
    await mock.start(dir);
    client = new WorkflowsClient(mock.path, "test");
  });

  afterEach(async () => {
    setNetworkCaller(null);
    closeInternalSocketPoolsForTests();
    await mock.close();
    await rm(dir, { recursive: true, force: true });
  });

  test("processes one task and marks it succeeded", async () => {
    const seen: unknown[] = [];
    const worker = new Worker({
      client,
      workerId: "w1",
      registry: registry({
        echo: (p) => {
          seen.push(p);
          return "ok";
        },
      }),
    });

    const id = mock.seed({ name: "echo", payload: { hello: 1 } });
    expect(await worker.processOnce()).toBe(true);
    expect(seen).toEqual([{ hello: 1 }]);
    expect(mock.find(id)?.status).toBe("succeeded");
  });

  test("processOnce returns false when nothing is eligible", async () => {
    const worker = new Worker({ client, workerId: "w1", registry: registry({}) });
    expect(await worker.processOnce()).toBe(false);
  });

  test("a parent releases its only worker slot and reuses a child result on retry", async () => {
    let childCalls = 0;
    let parentCalls = 0;
    let childId = "";
    setNetworkCaller(async (address, request) => {
      if (request.operation === "enqueue") {
        const result = await client.enqueue(address, request.payload, { id: request.opts.id });
        childId = result.id;
        return result;
      }
      if (request.operation === "result") return client.result(address, request.id);
      throw new Error("unexpected operation");
    });
    const worker = new Worker({
      client,
      workerId: "single",
      concurrency: 1,
      baseBackoffMs: 1,
      registry: registry({
        parent: async (_payload, ctx) => {
          const result = await ctx.run("child", () => workflow("child").run({ amount: 7 }));
          if (++parentCalls === 1) throw new Error("retry after receiving child result");
          return result;
        },
        child: async (payload) => {
          childCalls++;
          return payload;
        },
      }),
    });
    const parent = mock.seed({ name: "parent" });
    await worker.processOnce();
    expect(mock.find(parent)?.status).toBe("pending");
    expect(mock.find(parent)?.attempts).toBe(0);
    await worker.processOnce();
    expect(mock.find(childId)?.status).toBe("succeeded");
    mock.find(parent)!.runAt = 0;
    await worker.processOnce();
    mock.find(parent)!.runAt = 0;
    await worker.processOnce();
    expect(mock.find(parent)?.status).toBe("succeeded");
    expect(mock.results.get(parent)).toEqual({ amount: 7 });
    expect(childCalls).toBe(1);
  });

  test("a parent waiting on a local child parks until the child finishes, without polling", async () => {
    setWorkflowRuntime({
      enqueue: async (name, payload, options) =>
        (await client.enqueue(name, payload, { id: options?.id })).id,
      result: (name, id) => client.result(name, id),
      signal: async () => 0,
      signalRun: async () => "missing",
    });
    const child = defineWorkflow<{ amount: number }, { amount: number }>("child", {
      handler: (payload) => payload,
    });
    let parentExecutions = 0;
    const worker = new Worker({
      client,
      workerId: "w1",
      registry: registry({
        parent: async () => {
          parentExecutions++;
          return child.run({ amount: 7 });
        },
        child: child.definition.handler as WorkflowHandler,
      }),
    });
    try {
      const parent = mock.seed({ name: "parent" });
      await worker.processOnce();
      expect(mock.find(parent)?.status).toBe("pending");
      expect(mock.find(parent)?.runAt).toBe(Number.MAX_SAFE_INTEGER);
      expect(mock.commands).toContain("wait_for_run");
      expect(mock.commands).not.toContain("defer_run");

      // The child runs next; finishing it wakes the parent with its outcome.
      await worker.processOnce();
      await worker.processOnce();
      expect(mock.find(parent)?.status).toBe("succeeded");
      expect(mock.results.get(parent)).toEqual({ amount: 7 });
      expect(parentExecutions).toBe(2);
    } finally {
      setWorkflowRuntime(null);
    }
  });

  test("losing the run aborts the running step's signal, and the abort is not retried", async () => {
    let bodies = 0;
    let handlerSignal: AbortSignal | undefined;
    const worker = new Worker({
      client,
      workerId: "w1",
      heartbeatIntervalMs: 10,
      registry: registry({
        job: async (_payload, ctx) => {
          handlerSignal = ctx.signal;
          await ctx.run(
            "call-provider",
            (step) => {
              bodies++;
              // Long work that honors cancellation, like fetch(url, { signal }).
              return new Promise((_resolve, reject) => {
                step.signal.addEventListener("abort", () => reject(new Error("aborted")));
              });
            },
            { retries: 3, backoff: { base: 1, max: 1 } },
          );
        },
      }),
    });

    const id = mock.seed({ name: "job" });
    const processing = worker.processOnce();
    await new Promise((r) => setTimeout(r, 30));
    mock.operatorCancel(id);
    await processing;
    expect(bodies).toBe(1);
    expect(handlerSignal?.aborted).toBe(true);
    expect(mock.find(id)?.status).toBe("cancelled");
    expect(mock.commands).not.toContain("fail_run");
  });

  test("a run cancelled by an operator mid-step stops without retrying or failing", async () => {
    const calls: string[] = [];
    const worker = new Worker({
      client,
      workerId: "w1",
      heartbeatIntervalMs: 0,
      registry: registry({
        job: async (_payload, ctx) => {
          try {
            await ctx.run(
              "charge",
              () => {
                calls.push("charge");
                mock.operatorCancel(ctx.runId);
                return "receipt";
              },
              { retries: 3, backoff: { base: 1, max: 1 } },
            );
          } catch (err) {
            // Handler code that swallows step errors still cannot continue.
            calls.push("caught");
            void err;
          }
          await ctx.run("ship", () => {
            calls.push("ship");
          });
          return "done";
        },
      }),
    });

    const id = mock.seed({ name: "job" });
    await worker.processOnce();
    expect(calls).toEqual(["charge", "caught"]);
    expect(mock.find(id)?.status).toBe("cancelled");
    expect(mock.find(id)?.lastError).toBe("cancelled by operator");
    const afterClaim = mock.commands.slice(mock.commands.indexOf("claim_run") + 1);
    expect(afterClaim).toEqual(["save_step"]);
  });

  test("a lost lease stops the handler at its next checkpoint", async () => {
    const calls: string[] = [];
    // Resolves once a heartbeat was rejected as stale. This reaction is
    // registered before the worker's, so the worker has seen it by then.
    let staleSeen!: () => void;
    const stale = new Promise<void>((resolve) => (staleSeen = resolve));
    const heartbeat = client.heartbeat.bind(client);
    client.heartbeat = (...args) => {
      const call = heartbeat(...args);
      call.catch((err) => {
        if (isStaleOwnerError(err)) staleSeen();
      });
      return call;
    };
    const worker = new Worker({
      client,
      workerId: "w1",
      heartbeatIntervalMs: 5,
      registry: registry({
        job: async (_payload, ctx) => {
          await ctx.run("first", () => {
            calls.push("first");
          });
          mock.operatorCancel(ctx.runId);
          // A heartbeat reports the lost ownership before the next step.
          await stale;
          await ctx.run("second", () => {
            calls.push("second");
          });
        },
      }),
    });

    const id = mock.seed({ name: "job" });
    await worker.processOnce();
    expect(calls).toEqual(["first"]);
    expect(mock.find(id)?.status).toBe("cancelled");
    expect(mock.commands).not.toContain("fail_run");
    expect(mock.commands).not.toContain("complete_run");
  });

  test("an unrelated error mentioning stale worker does not abandon the run", async () => {
    // The server's id-conflict message echoes the caller's run ID, so its
    // text can contain anything. Only the run_not_owned code on a worker
    // write means ownership was lost.
    mock.replies.set("enqueue_run", {
      status: "error",
      message: "workflow run ID 'stale worker' already belongs to a different workflow or payload",
      code: "run_id_conflict",
    });
    const worker = new Worker({
      client,
      workerId: "w1",
      heartbeatIntervalMs: 0,
      registry: registry({
        parent: async () => {
          await client.enqueue("child", { n: 2 }, { id: "stale worker" });
          return "done";
        },
      }),
    });

    const id = mock.seed({ name: "parent", retries: 0 });
    await worker.processOnce();
    expect(mock.find(id)?.status).toBe("dead");
    expect(mock.commands).toContain("fail_run");
  });

  test("a worker write rejected without the run_not_owned code is not lost ownership", async () => {
    const id = mock.seed({ name: "job" });
    mock.replies.set("heartbeat_run", { status: "error", message: "stale worker" });
    const textOnly = await client.heartbeat(id, "w1", 1000).catch((err: unknown) => err);
    expect(textOnly).toBeInstanceOf(TakoError);
    expect((textOnly as TakoError).reason).toBeUndefined();
    expect(isStaleOwnerError(textOnly)).toBe(false);

    mock.replies.set("enqueue_run", {
      status: "error",
      message: "stale worker",
      code: "run_not_owned",
    });
    // The code counts only on worker writes, not on any reply.
    const enqueue = await client.enqueue("job", {}).catch((err: unknown) => err);
    expect((enqueue as TakoError).reason).toBe("run_not_owned");
    expect(isStaleOwnerError(enqueue)).toBe(false);

    const stale = await client.heartbeat(id, "w1", 1000).catch((err: unknown) => err);
    expect((stale as TakoError).reason).toBe("run_not_owned");
    expect(isStaleOwnerError(stale)).toBe(true);
  });

  test("a transient failure of the final write is retried while the heartbeat runs", async () => {
    mock.failures.set("complete_run", 2);
    mock.failures.set("fail_run", 2);
    const worker = new Worker({
      client,
      workerId: "w1",
      heartbeatIntervalMs: 20,
      registry: registry({
        ok: () => "done",
        boom: () => {
          throw new Error("boom");
        },
      }),
    });

    const ok = mock.seed({ name: "ok", retries: 0 });
    await worker.processOnce();
    const boom = mock.seed({ name: "boom", retries: 0 });
    await worker.processOnce();
    expect(mock.find(ok)?.status).toBe("succeeded");
    expect(mock.results.get(ok)).toBe("done");
    expect(mock.find(boom)?.status).toBe("dead");
    expect(mock.find(boom)?.lastError).toBe("boom");
    const first = mock.commands.indexOf("complete_run");
    const last = mock.commands.lastIndexOf("complete_run");
    expect(mock.commands.filter((c) => c === "complete_run")).toHaveLength(3);
    expect(mock.commands.slice(first, last)).toContain("heartbeat_run");
  });

  test("an unclassified server rejection retains its diagnostic in the run", async () => {
    const rejection = JSON.parse(
      await Bun.file(
        new URL("../../../../test-support/wire/replies/error.json", import.meta.url),
      ).text(),
    ) as { message: string };
    mock.replies.set("enqueue_run", rejection);
    const id = mock.seed({ name: "job", retries: 0 });
    const worker = new Worker({
      client,
      workerId: "w1",
      registry: registry({ job: () => client.enqueue("other", null) }),
    });
    await worker.processOnce();
    expect(mock.find(id)?.status).toBe("dead");
    expect(mock.find(id)?.lastError).toBe(rejection.message);
  });

  test("failing handler exhausts retries and dies", async () => {
    const worker = new Worker({
      client,
      workerId: "w1",
      baseBackoffMs: 1,
      maxBackoffMs: 2,
      registry: registry({
        flaky: () => {
          throw new Error("boom");
        },
      }),
    });

    const id = mock.seed({ name: "flaky", retries: 1 });
    await worker.processOnce();
    expect(mock.find(id)?.status).toBe("pending");
    expect(mock.find(id)?.attempts).toBe(1);

    await new Promise((r) => setTimeout(r, 10));
    await worker.processOnce();
    expect(mock.find(id)?.status).toBe("dead");
  });

  test("emits run/step lifecycle log lines", async () => {
    const writes: string[] = [];
    const originalWrite = process.stdout.write.bind(process.stdout);
    process.stdout.write = ((chunk: unknown): boolean => {
      writes.push(typeof chunk === "string" ? chunk : String(chunk));
      return true;
    }) as typeof process.stdout.write;

    try {
      const worker = new Worker({
        client,
        workerId: "w1",
        registry: registry({
          greet: async (_p, ctx) => {
            await ctx.run("fetch", () => "ok");
          },
        }),
      });
      mock.seed({ name: "greet" });
      await worker.processOnce();
    } finally {
      process.stdout.write = originalWrite;
    }

    const lines = writes
      .flatMap((c) => c.split("\n"))
      .filter((l) => l.length > 0)
      .map((l) => JSON.parse(l) as Record<string, unknown>);

    const find = (msg: string): Record<string, unknown> | undefined =>
      lines.find((l) => l["msg"] === msg);
    expect(find("Workflow started")).toMatchObject({ level: "info", scope: "worker:greet" });
    expect(find("Step completed")).toMatchObject({ level: "info", scope: "worker:greet" });
    expect(find("Step completed")!["fields"]).toMatchObject({ step: "fetch" });
    expect(find("Workflow completed")).toMatchObject({ level: "info", scope: "worker:greet" });
  });

  test("passes scoped loggers to workflow and step contexts", async () => {
    const writes: string[] = [];
    const originalWrite = process.stdout.write.bind(process.stdout);
    process.stdout.write = ((chunk: unknown): boolean => {
      writes.push(typeof chunk === "string" ? chunk : String(chunk));
      return true;
    }) as typeof process.stdout.write;

    let id = "";
    try {
      const worker = new Worker({
        client,
        workerId: "w1",
        registry: registry({
          cleanup: async (_p, ctx) => {
            expect(ctx.runId).toBe(id);
            expect(ctx.workflowName).toBe("cleanup");
            expect(ctx.attempt).toBe(1);
            ctx.logger.info("workflow cleanup");
            await ctx.run("delete-temp", (step) => {
              expect(step.runId).toBe(id);
              expect(step.workflowName).toBe("cleanup");
              expect(step.stepName).toBe("delete-temp");
              expect(step.attempt).toBe(1);
              step.logger.info("step cleanup");
              return "ok";
            });
          },
        }),
      });
      id = mock.seed({ name: "cleanup" });
      await worker.processOnce();
    } finally {
      process.stdout.write = originalWrite;
    }

    const lines = writes
      .flatMap((c) => c.split("\n"))
      .filter((l) => l.length > 0)
      .map((l) => JSON.parse(l) as Record<string, unknown>);

    const workflowLog = lines.find((l) => l["msg"] === "workflow cleanup");
    expect(workflowLog).toMatchObject({
      level: "info",
      scope: "cleanup",
      fields: { runId: id, workflow: "cleanup" },
    });

    const stepLog = lines.find((l) => l["msg"] === "step cleanup");
    expect(stepLog).toMatchObject({
      level: "info",
      scope: "cleanup:delete-temp",
      fields: { runId: id, workflow: "cleanup", step: "delete-temp" },
    });
  });

  test("emits Step cached on replay and Workflow cancelled on bail", async () => {
    const writes: string[] = [];
    const originalWrite = process.stdout.write.bind(process.stdout);
    process.stdout.write = ((chunk: unknown): boolean => {
      writes.push(typeof chunk === "string" ? chunk : String(chunk));
      return true;
    }) as typeof process.stdout.write;

    try {
      let pass = 0;
      const worker = new Worker({
        client,
        workerId: "w1",
        baseBackoffMs: 1,
        maxBackoffMs: 2,
        registry: registry({
          quit: async (_p, ctx) => {
            await ctx.run("prep", () => "v");
            pass += 1;
            if (pass === 1) throw new Error("retry");
            ctx.bail("done");
          },
        }),
      });
      mock.seed({ name: "quit", retries: 2 });
      await worker.processOnce();
      await new Promise((r) => setTimeout(r, 10));
      await worker.processOnce();
    } finally {
      process.stdout.write = originalWrite;
    }

    const lines = writes
      .flatMap((c) => c.split("\n"))
      .filter((l) => l.length > 0)
      .map((l) => JSON.parse(l) as Record<string, unknown>);
    const msgs = lines.map((l) => l["msg"]);
    expect(msgs).toContain("Step cached");
    expect(msgs).toContain("Workflow cancelled");
    const cancelled = lines.find((l) => l["msg"] === "Workflow cancelled");
    expect(cancelled).toMatchObject({ level: "info" });
    expect(cancelled!["fields"]).toMatchObject({ reason: "done" });
  });

  test("ctx.run memoizes across retries", async () => {
    const runs: Record<string, number> = { a: 0, b: 0 };
    let forceFail = true;
    const handler: WorkflowHandler = async (_payload, ctx) => {
      const v = await ctx.run("a", () => {
        runs.a += 1;
        return "user-1";
      });
      await ctx.run("b", () => {
        runs.b += 1;
        if (forceFail) throw new Error("fail-b");
        return v;
      });
    };

    const worker = new Worker({
      client,
      workerId: "w1",
      baseBackoffMs: 1,
      maxBackoffMs: 2,
      registry: registry({ multi: handler }),
    });

    const id = mock.seed({ name: "multi", retries: 4 });
    await worker.processOnce();
    expect(mock.find(id)?.status).toBe("pending");
    expect(mock.find(id)?.stepState).toEqual({ a: "user-1" });

    forceFail = false;
    await new Promise((r) => setTimeout(r, 10));
    await worker.processOnce();
    expect(mock.find(id)?.status).toBe("succeeded");
    expect(runs.a).toBe(1);
    expect(runs.b).toBe(2);
  });

  test("a step still running when a sibling wait suspends the run saves before it parks", async () => {
    let bodies = 0;
    const handler: WorkflowHandler = async (_payload, ctx) => {
      await Promise.all([
        ctx.run("slow", async () => {
          bodies += 1;
          await new Promise((r) => setTimeout(r, 50));
          return "done";
        }),
        ctx.waitFor("approval"),
      ]);
    };
    const worker = new Worker({ client, workerId: "w1", registry: registry({ par: handler }) });
    const id = mock.seed({ name: "par" });
    await worker.processOnce();

    const task = mock.find(id)!;
    expect(task.status).toBe("pending");
    expect(task.stepState).toEqual({ slow: "done" });
    const commands = mock.commands.filter((c) => c === "save_step" || c === "wait_for_event");
    expect(commands).toEqual(["save_step", "wait_for_event"]);

    // Resuming after the signal reuses the saved step.
    task.stepState = { ...task.stepState, approval: { ok: true } };
    task.runAt = Date.now();
    await worker.processOnce();
    expect(mock.find(id)?.status).toBe("succeeded");
    expect(bodies).toBe(1);
  });

  test("a wait timeout counts from the first time the run reached the wait", async () => {
    const handler: WorkflowHandler = async (_payload, ctx) => {
      await ctx.waitFor("approval", { timeout: 60_000 });
    };
    const worker = new Worker({ client, workerId: "w1", registry: registry({ wait: handler }) });
    const id = mock.seed({ name: "wait" });
    const before = Date.now();
    await worker.processOnce();
    const task = mock.find(id)!;
    const deadline = task.runAt;
    expect(deadline).toBeGreaterThanOrEqual(before + 60_000);
    expect(task.stepState).toEqual({ "__wait:approval": { timeoutAt: deadline } });

    // The run resumes before the signal (another wait completed, an
    // operator retried it): the deadline must not move.
    await new Promise((r) => setTimeout(r, 20));
    task.runAt = Date.now();
    await worker.processOnce();
    expect(mock.find(id)?.runAt).toBe(deadline);
  });

  test("an infinite wait timeout parks without a deadline", async () => {
    const handler: WorkflowHandler = async (_payload, ctx) => {
      await ctx.waitFor("approval", { timeout: Infinity });
    };
    const worker = new Worker({ client, workerId: "w1", registry: registry({ wait: handler }) });
    const id = mock.seed({ name: "wait" });
    await worker.processOnce();
    expect(mock.find(id)?.runAt).toBe(Number.MAX_SAFE_INTEGER);
    expect(mock.find(id)?.stepState).toEqual({});
  });

  test("a reused step name kills the run without spending its retries", async () => {
    const processed: string[] = [];
    const worker = new Worker({
      client,
      workerId: "w1",
      registry: registry({
        batch: async (payload, ctx) => {
          for (const item of (payload as { items: string[] }).items) {
            await ctx.run("process", () => {
              processed.push(item);
              return item;
            });
          }
        },
      }),
    });

    const id = mock.seed({ name: "batch", payload: { items: ["a", "b", "c"] }, retries: 4 });
    await worker.processOnce();
    expect(processed).toEqual(["a"]);
    expect(mock.find(id)).toMatchObject({ status: "dead", attempts: 1 });
    expect(mock.find(id)?.lastError).toContain('Step name "process" was used more than once');
    expect(await worker.processOnce()).toBe(false);
  });

  test("rejects zero concurrency when started directly", () => {
    expect(
      () => new Worker({ client, workerId: "w1", registry: registry({}), concurrency: 0 }),
    ).toThrow(RangeError);
  });

  test.each([undefined, 2])(
    "runLoop limits simultaneous handlers with concurrency %s",
    async (concurrency) => {
      const limit = concurrency ?? 10;
      let release!: () => void;
      let filled!: () => void;
      const blocked = new Promise<void>((resolve) => (release = resolve));
      const full = new Promise<void>((resolve) => (filled = resolve));
      let started = 0;
      const worker = new Worker({
        client,
        workerId: "w1",
        ...(concurrency !== undefined && { concurrency }),
        pollIntervalMs: 5,
        registry: registry({
          slow: async () => {
            if (++started === limit) filled();
            await blocked;
            return "ok";
          },
        }),
      });

      const ids = Array.from({ length: limit + 1 }, () => mock.seed({ name: "slow" }));
      worker.start();
      try {
        await full;
        await Bun.sleep(50);
        expect(started).toBe(limit);
      } finally {
        const drained = worker.drain();
        release();
        await drained;
      }

      const statuses = ids.map((id) => mock.find(id)?.status);
      expect(statuses.filter((s) => s === "succeeded")).toHaveLength(limit);
      expect(statuses.filter((s) => s === "pending")).toHaveLength(1);
    },
  );
});
