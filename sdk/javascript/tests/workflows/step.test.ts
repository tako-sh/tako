import { expect, test } from "bun:test";
import { Logger } from "../../src/logger";
import type { WorkflowsClient } from "../../src/workflows/rpc-client";
import { createStepAPI, DeferSignal, FailSignal, WaitSignal } from "../../src/workflows/step";
import type { StepState } from "../../src/workflows/types";

function checkpointFixture(state: StepState = {}, failSave = 1) {
  let saves = 0;
  const persisted: StepState = {};
  const client = {
    async saveStep(_run: string, _worker: string, name: string, value: unknown) {
      if (++saves === failSave) throw new Error("checkpoint unavailable");
      // First write wins, as on the server: the stored value is returned.
      if (!Object.prototype.hasOwnProperty.call(persisted, name)) {
        persisted[name] = value;
      }
      return persisted[name];
    },
  } as WorkflowsClient;
  const logger = new Logger("checkpoint-test");
  // Each call models one execution of the handler over the same saved state.
  const execution = () =>
    createStepAPI(client, "run", "worker", state, logger, (stepName) => ({
      runId: "run",
      workflowName: "test",
      stepName,
      attempt: 1,
      logger,
      signal: new AbortController().signal,
    }));
  return { api: execution(), execution, state, persisted, saves: () => saves };
}

async function reuseError(call: Promise<unknown>): Promise<string> {
  const signal = await call.then(
    () => undefined,
    (error: unknown) => error,
  );
  expect(signal).toBeInstanceOf(FailSignal);
  return (signal as FailSignal).error.message;
}

test("an explicit zero wait timeout expires now; an omitted timeout waits indefinitely", async () => {
  const before = Date.now();
  const fixture = checkpointFixture({}, 0);
  const immediate = await fixture.api
    .waitFor("now", { timeout: 0 })
    .catch((error: unknown) => error);
  expect(immediate).toBeInstanceOf(WaitSignal);
  expect((immediate as WaitSignal).timeoutAt!.getTime()).toBeGreaterThanOrEqual(before);
  expect((immediate as WaitSignal).timeoutAt!.getTime()).toBeLessThanOrEqual(Date.now());
  expect(fixture.persisted["__wait:now"]).toEqual({
    timeoutAt: (immediate as WaitSignal).timeoutAt!.getTime(),
  });
  const indefinite = await checkpointFixture({}, 0)
    .api.waitFor("later")
    .catch((error: unknown) => error);
  expect((indefinite as WaitSignal).timeoutAt).toBeNull();
});

test("a wait deadline is saved once and reused by later executions", async () => {
  const fixture = checkpointFixture({}, 0);
  const first = await fixture.api
    .waitFor("approval", { timeout: 60_000 })
    .catch((error: unknown) => error);
  await new Promise((r) => setTimeout(r, 5));
  const again = await fixture
    .execution()
    .waitFor("approval", { timeout: 60_000 })
    .catch((error: unknown) => error);
  expect((again as WaitSignal).timeoutAt).toEqual((first as WaitSignal).timeoutAt);
  expect(fixture.saves()).toBe(1);
});

test("a wait whose deadline cannot be saved does not park", async () => {
  const fixture = checkpointFixture();
  await expect(fixture.api.waitFor("approval", { timeout: 60_000 })).rejects.toThrow(
    "checkpoint unavailable",
  );
  expect(fixture.state).not.toHaveProperty("__wait:approval");
});

test("retrying a failed checkpoint cannot return an unpersisted cached result", async () => {
  const fixture = checkpointFixture();
  let executions = 0;
  const body = () => ++executions;
  await expect(fixture.api.run("charge", body)).rejects.toThrow("checkpoint unavailable");
  expect(fixture.state).not.toHaveProperty("charge");
  expect(await fixture.api.run("charge", body)).toBe(2);
  expect(fixture.persisted["charge"]).toBe(2);
  expect(await fixture.execution().run("charge", body)).toBe(2);
  expect(fixture.saves()).toBe(2);
  expect(executions).toBe(2);
});

test("a retried save adopts the stored value instead of the new one", async () => {
  const fixture = checkpointFixture({}, 0);
  // The server already stored an earlier value (a first save whose reply
  // was lost); this execution produces a different one and must adopt the
  // stored value, or replay would diverge from this execution.
  fixture.persisted["charge"] = "receipt-1";
  const result = await fixture.api.run("charge", async () => "receipt-2");
  expect(result).toBe("receipt-1");
  expect(fixture.persisted["charge"]).toBe("receipt-1");
});

test("retried sleep and wait use the first saved deadlines", async () => {
  const fixture = checkpointFixture({}, 0);
  const deadline = Date.now() + 120_000;
  fixture.persisted["__sleep:pause"] = { wakeAt: deadline };
  fixture.persisted["__wait:approval"] = { timeoutAt: deadline };
  const sleep = await fixture.api.sleep("pause", 0).catch((err: unknown) => err);
  expect(sleep).toEqual(new DeferSignal(new Date(deadline)));
  expect(fixture.persisted["pause"]).toBeUndefined();
  const wait = await fixture.api.waitFor("approval", { timeout: 10 }).catch((err: unknown) => err);
  expect((wait as WaitSignal).timeoutAt).toEqual(new Date(deadline));
});

test("a failed durable sleep marker is retried before deferring", async () => {
  const fixture = checkpointFixture();
  await expect(fixture.api.sleep("later", 60_000)).rejects.toThrow("checkpoint unavailable");
  expect(fixture.state).not.toHaveProperty("__sleep:later");
  await expect(fixture.api.sleep("later", 60_000)).rejects.toBeInstanceOf(DeferSignal);
  expect(fixture.persisted["__sleep:later"]).toEqual(fixture.state["__sleep:later"]);
  expect(fixture.saves()).toBe(2);
});

for (const hydrated of [false, true]) {
  test(`a failed sleep completion is retried (${hydrated ? "resumed" : "inline"})`, async () => {
    const fixture = checkpointFixture(
      hydrated ? { "__sleep:pause": { wakeAt: 0 } } : {},
      hydrated ? 1 : 2,
    );
    await expect(fixture.api.sleep("pause", 0)).rejects.toThrow("checkpoint unavailable");
    expect(fixture.state).not.toHaveProperty("pause");
    await fixture.api.sleep("pause", 0);
    expect(fixture.persisted["pause"]).toBe(true);
    const saves = fixture.saves();
    await fixture.execution().sleep("pause", 0);
    expect(fixture.saves()).toBe(saves);
  });
}

test("a step name reused within one execution fails instead of returning the first result", async () => {
  const fixture = checkpointFixture({}, 0);
  const processed: string[] = [];
  const process = (item: string) => () => {
    processed.push(item);
    return item;
  };
  expect(await fixture.api.run("process", process("first"))).toBe("first");
  const message = await reuseError(fixture.api.run("process", process("second")));
  expect(message).toContain('"process"');
  expect(message).toContain("unique within a run");
  expect(message).toContain('"process:1"');
  expect(processed).toEqual(["first"]);
});

test("a step replayed from an earlier execution returns its result once", async () => {
  const fixture = checkpointFixture({ charge: "receipt-1" }, 0);
  let executions = 0;
  const body = () => `receipt-${++executions + 1}`;
  expect(await fixture.api.run("charge", body)).toBe("receipt-1");
  await reuseError(fixture.api.run("charge", body));
  // The next execution replays the saved step again.
  expect(await fixture.execution().run("charge", body)).toBe("receipt-1");
  expect(executions).toBe(0);
  expect(fixture.saves()).toBe(0);
});

test("run, sleep, and waitFor share one step namespace", async () => {
  const cases: Array<[string, (api: ReturnType<typeof createStepAPI>) => Promise<unknown>]> = [
    ["run", (api) => api.run("gate", () => "again")],
    ["sleep", (api) => api.sleep("gate", 0)],
    ["waitFor", (api) => api.waitFor("gate")],
  ];
  for (const [first, use] of cases) {
    for (const [second, reuse] of cases) {
      // State saved by an earlier execution lets every kind of first use return.
      const saved = first === "sleep" ? { "__sleep:gate": { wakeAt: 0 }, gate: true } : { gate: 1 };
      const fixture = checkpointFixture(saved, 0);
      await use(fixture.api);
      const message = await reuseError(reuse(fixture.api));
      expect(message, `${first} then ${second}`).toContain('"gate"');
      expect(fixture.saves(), `${first} then ${second}`).toBe(0);
    }
  }
});

test("concurrent uses of one step name run the body once", async () => {
  const fixture = checkpointFixture({}, 0);
  let executions = 0;
  let release!: () => void;
  const gate = new Promise<void>((resolve) => (release = resolve));
  const first = fixture.api.run("charge", async () => {
    executions++;
    await gate;
    return "receipt";
  });
  await reuseError(fixture.api.run("charge", () => ++executions));
  release();
  expect(await first).toBe("receipt");
  expect(executions).toBe(1);
});

test("a wait that parks the run does not consume its name for the next execution", async () => {
  const fixture = checkpointFixture({}, 0);
  const parked = await fixture.api.waitFor("approval").then(
    () => undefined,
    (signal: unknown) => signal,
  );
  expect(parked).toBeInstanceOf(WaitSignal);
  fixture.state["approval"] = { approved: true };
  expect(await fixture.execution().waitFor("approval")).toEqual({ approved: true });
});

test("step names starting with __ are reserved for Tako and fail the run", async () => {
  const fixture = checkpointFixture({ "__wait:approval": { timeoutAt: 1 } }, 0);
  let ran = false;
  const message = await reuseError(
    fixture.api.run("__wait:approval", () => {
      ran = true;
      return "side effect";
    }),
  );
  expect(message).toContain('starts with "__", which is reserved for Tako');
  expect(ran).toBe(false);
});

test("a sleep with an invalid duration fails the run instead of parking it", async () => {
  for (const durationMs of [NaN, Infinity, -Infinity, 1e300]) {
    const fixture = checkpointFixture({}, 0);
    const signal = await fixture.api.sleep("nap", durationMs).catch((error: unknown) => error);
    expect(signal).toBeInstanceOf(FailSignal);
    expect((signal as FailSignal).error.message).toBe(
      `Sleep "nap" needs a finite duration in milliseconds that ends at a valid date, got ${durationMs}.`,
    );
    expect(fixture.saves()).toBe(0);
  }
});

test("a replayed sleep keeps its stored wake time even if its duration is now invalid", async () => {
  const wakeAt = Date.now() - 1;
  const fixture = checkpointFixture({ "__sleep:nap": { wakeAt } }, 0);
  await fixture.api.sleep("nap", NaN);
  expect(fixture.persisted["nap"]).toBe(true);
});

test("a negative sleep still completes immediately", async () => {
  const fixture = checkpointFixture({}, 0);
  await fixture.api.sleep("nap", -1);
  expect(fixture.saves()).toBeGreaterThan(0);
});
