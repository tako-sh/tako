#!/usr/bin/env bun
/// Kill the job supervisor and recover a success or failure without replay.
import { randomBytes } from "node:crypto";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  renameSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { homedir } from "node:os";
import { join, resolve } from "node:path";
import * as launch from "./launch.ts";
import { wait_for } from "./lifecycle.ts";
import { withTimeout } from "./linux.ts";

function verify(ok: unknown, message: string): void {
  if (!ok) throw new Error(message);
}

function watching(waiter: Bun.Subprocess): boolean {
  // Confirm the replacement is subscribed before releasing the hook. Taking
  // the directory lock here could race its own nonblocking lock acquisition.
  verify(waiter.exitCode === null, "job observer exited before release");
  for (const entry of readdirSync(`/proc/${waiter.pid}/fdinfo`)) {
    if (readFileSync(`/proc/${waiter.pid}/fdinfo/${entry}`, "utf8").includes("inotify wd:")) {
      return true;
    }
  }
  return false;
}

async function rawCommand(
  command: string[],
  cwd: string,
  timeoutMs: number,
): Promise<{ exitCode: number; stdout: string; stderr: string }> {
  const proc = Bun.spawn(command, {
    cwd,
    stdin: "ignore",
    stdout: "pipe",
    stderr: "pipe",
    timeout: timeoutMs,
    killSignal: "SIGKILL",
  });
  const [stdout, stderr, exitCode] = await Promise.all([
    new Response(proc.stdout as ReadableStream).text(),
    new Response(proc.stderr as ReadableStream).text(),
    proc.exited,
  ]);
  return { exitCode, stdout, stderr };
}

function escapeRegExp(value: string): string {
  return value.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

function lines(text: string): string[] {
  const result = text.split(/\r?\n/);
  if (result.length > 0 && result[result.length - 1] === "") result.pop();
  return result;
}

async function exercise(
  layout: string,
  runtime: string,
  code: number,
): Promise<void> {
  const work = mkdtempSync(join(homedir(), "tako-job-"));
  const name = "tb" + randomBytes(5).toString("hex");
  const owner = `${name}-supervisor`;
  const ctl = ["systemctl", "--user"];
  const units = [owner];
  const endpoint = join(work, "endpoint");
  const command = [resolve(runtime), "job"];
  let waiter: Bun.Subprocess | null = null;

  const gone = async (unit: string): Promise<boolean> =>
    (await launch.run([...ctl, "show", unit, "--property=LoadState", "--value"])) ===
    "not-found";

  try {
    for (const folder of ["states", "rootfs", "endpoint"]) {
      mkdirSync(join(work, folder));
    }
    writeFileSync(join(work, "name"), name);
    launch.prepare(layout, join(work, "rootfs"), "release-job");
    const config = launch.bundle(
      join(work, "rootfs"),
      endpoint,
      "release-job",
      name,
    );
    config.process.args.push(String(code));
    writeFileSync(join(work, "config.json"), JSON.stringify(config));
    await launch.run([
      "systemd-run",
      "--user",
      "--quiet",
      "--collect",
      "--service-type=exec",
      "--working-directory",
      work,
      "--unit",
      owner,
      `--setenv=PATH=${process.env.PATH ?? ""}`,
      ...command,
    ]);
    await wait_for(() => existsSync(join(work, "job.claim")));
    const attempt = readFileSync(join(work, "job.claim"), "utf8");
    units.push(attempt);
    const starts = join(endpoint, "attempts");
    await wait_for(() => readFileSync(starts, "utf8").trim());
    await launch.run([
      ...ctl,
      "kill",
      "--signal=KILL",
      "--kill-whom=main",
      owner,
    ]);
    await wait_for(async () => await gone(owner));
    verify(!(await gone(attempt)), "supervisor loss killed the release hook");
    const result = join(work, "job.result");
    if (code === 0) {
      // Recover while the hook is still running.
      waiter = Bun.spawn(command, {
        cwd: work,
        stdin: "ignore",
        stdout: "pipe",
        stderr: "inherit",
      });
      await wait_for(() => watching(waiter!));
      verify(!existsSync(result), "job completed before release");
    }
    writeFileSync(join(endpoint, "release"), "");
    await wait_for(() => existsSync(result));
    await wait_for(async () => await gone(attempt));
    if (waiter === null) {
      // Recover after the user manager has already collected the unit.
      waiter = Bun.spawn(command, {
        cwd: work,
        stdin: "ignore",
        stdout: "pipe",
        stderr: "inherit",
      });
    }
    const stdoutPromise = new Response(
      waiter.stdout as ReadableStream,
    ).text();
    const exitCode = await withTimeout(waiter.exited, 30_000, () => {
      waiter!.kill("SIGKILL");
      throw new Error("job supervisor wait timed out");
    });
    const stdout = await stdoutPromise;
    const receipt = JSON.parse(readFileSync(result, "utf8"));
    verify(
      exitCode === code &&
        receipt.exit_code === code &&
        receipt.attempt === attempt &&
        Bun.deepEquals(JSON.parse(stdout), receipt),
      `incorrect recorded outcome ${JSON.stringify(receipt)}`,
    );
    const repeated = await rawCommand(command, work, 10_000);
    verify(
      repeated.exitCode === code &&
        Bun.deepEquals(JSON.parse(repeated.stdout), receipt),
      "recovery did not return the same result",
    );
    // Simulate loss of the outcome after dispatch. Missing information
    // must never turn into a success or a fresh execution.
    renameSync(result, join(work, "saved.result"));
    const unknown = await rawCommand(command, work, 10_000);
    verify(
      unknown.exitCode !== 0 && unknown.stderr.includes("refusing to replay"),
      `unknown outcome was not rejected: ${JSON.stringify(unknown)}`,
    );
    verify(
      JSON.stringify(lines(readFileSync(starts, "utf8"))) ===
        JSON.stringify([String(code)]),
      "hook replayed",
    );
    verify(
      !existsSync(join(work, "states", name)),
      "runtime state leaked",
    );
    console.log(
      JSON.stringify({
        exit_code: code,
        attempts: 1,
        recovered: code === 0 ? "while-running" : "after-collection",
        missing_receipt_rejected: true,
      }),
    );
  } catch (error) {
    process.stderr.write(`job benchmark failed in ${work}\n`);
    const journal = Bun.spawnSync([
      "journalctl",
      "--user",
      "--no-pager",
      "-n",
      "30",
      ...units.map((unit) => `--unit=${unit}`),
    ]);
    process.stderr.write(journal.stdout.toString());
    throw error;
  } finally {
    if (waiter !== null && waiter.exitCode === null) {
      waiter.kill("SIGKILL");
      await waiter.exited;
    }
    const errors: unknown[] = [];
    const stop = async (unit: string) => {
      try {
        if (!(await gone(unit))) {
          await launch.run([...ctl, "stop", unit]);
        }
      } catch (error) {
        errors.push(error);
      }
    };
    // The observer can be canceled between dispatch and the first read
    // of the claim. Quiesce it, then look up the exact hook unit again.
    await stop(owner);
    try {
      const claim = join(work, "job.claim");
      if (existsSync(claim)) {
        const attempt = readFileSync(claim, "utf8");
        if (!new RegExp(`^${escapeRegExp(name)}-[0-9a-f]{32}$`).test(attempt)) {
          throw new Error("invalid job claim");
        }
        await stop(attempt);
      }
    } catch (error) {
      errors.push(error);
    }
    if (existsSync(join(work, "states", name))) {
      try {
        await launch.run([
          "crun",
          "--root",
          join(work, "states"),
          "--systemd-cgroup",
          "delete",
          "--force",
          name,
        ]);
      } catch (error) {
        errors.push(error);
      }
    }
    if (errors.length > 0) {
      throw new Error(`cleanup incomplete, inspect ${work}`);
    }
    rmSync(work, { recursive: true, force: true });
  }
}

if (import.meta.main) {
  const argv = process.argv.slice(2);
  if (argv.length !== 2) {
    throw new Error("usage: jobs.ts LAYOUT RUNTIME");
  }
  if (process.geteuid() === 0) {
    throw new Error("run as a rootless user");
  }
  process.on("SIGTERM", () => process.exit(143));
  for (const expected of [0, 42]) {
    await exercise(argv[0]!, argv[1]!, expected);
  }
}
