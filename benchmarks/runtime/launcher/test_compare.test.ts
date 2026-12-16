/// Check descriptor ownership without requiring user namespaces or cgroups.
import {
  afterEach,
  beforeEach,
  expect,
  test,
} from "bun:test";
import {
  closeSync,
  constants,
  existsSync,
  fstatSync,
  mkdirSync,
  mkdtempSync,
  openSync,
  readSync,
  readdirSync,
  rmSync,
  unlinkSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { invoke, withReaders, withWriters } from "./compare.ts";

let task = "";
let output = "";
let errors = "";

beforeEach(() => {
  task = mkdtempSync(join(tmpdir(), "tako-compare-"));
  output = join(task, "stdout.pipe");
  errors = join(task, "stderr.pipe");
  for (const path of [output, errors]) {
    const fifo = Bun.spawnSync(["mkfifo", "-m", "600", path]);
    if (fifo.exitCode !== 0) throw new Error(fifo.stderr.toString());
  }
});

afterEach(() => {
  rmSync(task, { recursive: true, force: true });
});

test("launch results", async () => {
  const args = [process.execPath, "-e", "console.log(42)"];
  expect(await invoke(args, task, "pipe")).toBe(42);
  let readerFd = -1;
  let outFd = -1;
  let errFd = -1;
  await withReaders(task, async (fd) => {
    readerFd = fd;
    await withWriters(task, async (out, err) => {
      outFd = out;
      errFd = err;
      expect(await invoke(args, task, out, err)).toBeNull();
      const deadline = performance.now() + 1000;
      let text = "";
      while (text.length < 3 && performance.now() < deadline) {
        const buffer = Buffer.alloc(3);
        try {
          const count = readSync(fd, buffer, 0, 3, null);
          text += buffer.subarray(0, count).toString();
        } catch (error) {
          if ((error as NodeJS.ErrnoException).code !== "EAGAIN") throw error;
          await Bun.sleep(1);
        }
      }
      expect(text).toBe("42\n");
    });
  });
  expect(() => fstatSync(outFd)).toThrow();
  expect(() => fstatSync(errFd)).toThrow();
  expect(() => fstatSync(readerFd)).toThrow();
});

test("failure diagnostics", async () => {
  for (const detail of ["", "setup failed"]) {
    const originalWrite = process.stderr.write.bind(process.stderr);
    let captured = "";
    process.stderr.write = ((chunk: string | Uint8Array) => {
      captured += chunk.toString();
      return true;
    }) as typeof process.stderr.write;
    try {
      let readerFd = -1;
      let outFd = -1;
      let errFd = -1;
      let failure: unknown = null;
      try {
        await withReaders(task, async (fd) => {
          readerFd = fd;
          await withWriters(task, async (out, err) => {
            outFd = out;
            errFd = err;
            const args = [
              process.execPath,
              "-e",
              detail
                ? `process.stderr.write(${JSON.stringify(detail)}); process.exit(1)`
                : "process.exit(1)",
            ];
            await invoke(args, task, out, err);
          });
        });
      } catch (error) {
        failure = error;
      }
      expect(failure).toBeInstanceOf(Error);
      expect((failure as Error).message).toMatch(/launch/);
      expect(captured).toBe(detail ? `task stderr: ${detail}\n` : "");
      expect(() => fstatSync(outFd)).toThrow();
      expect(() => fstatSync(errFd)).toThrow();
      expect(() => fstatSync(readerFd)).toThrow();
    } finally {
      process.stderr.write = originalWrite;
    }
  }
});

test("partial open", async () => {
  unlinkSync(errors);
  mkdirSync(errors);
  const parentFd = openSync(output, constants.O_RDWR);
  const fdDirectory = existsSync("/proc/self/fd") ? "/proc/self/fd" : "/dev/fd";
  try {
    const count = readdirSync(fdDirectory).length;
    for (const opener of [withReaders, withWriters]) {
      let failure: unknown = null;
      try {
        await opener(task, async () => {
          throw new Error("opened invalid second stream");
        });
      } catch (error) {
        failure = error;
      }
      expect(failure).toBeInstanceOf(Error);
      expect((failure as Error).message).not.toBe("opened invalid second stream");
      expect((failure as NodeJS.ErrnoException).code).toBe("EISDIR");
      expect(readdirSync(fdDirectory).length).toBe(count);
    }
  } finally {
    closeSync(parentFd);
  }
});
