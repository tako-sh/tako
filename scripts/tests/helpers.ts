import { spawn, spawnSync } from "node:child_process";
import {
  chmodSync,
  copyFileSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { dirname, join } from "node:path";

export const ROOT = join(import.meta.dir, "../..");
export const SCRIPTS = join(ROOT, "scripts");

export interface RunResult {
  status: number | null;
  stdout: string;
  stderr: string;
}

export interface RunOptions {
  cwd?: string;
  env?: Record<string, string | undefined>;
  input?: string;
  timeout?: number;
}

export function run(command: string, args: string[] = [], options: RunOptions = {}): RunResult {
  const result = spawnSync(command, args, {
    cwd: options.cwd,
    env: { ...process.env, ...options.env },
    input: options.input,
    encoding: "utf8",
    timeout: options.timeout ?? 30_000,
  });
  return {
    status: result.status,
    stdout: result.stdout ?? "",
    stderr: result.stderr ?? "",
  };
}

export function runAsync(
  command: string,
  args: string[] = [],
  options: RunOptions = {},
): Promise<RunResult> {
  return new Promise((resolve, reject) => {
    const child = spawn(command, args, {
      cwd: options.cwd,
      env: { ...process.env, ...options.env },
    });
    let stdout = "";
    let stderr = "";
    let settled = false;
    const timer = setTimeout(() => {
      child.kill("SIGKILL");
    }, options.timeout ?? 30_000);
    child.stdout.setEncoding("utf8");
    child.stderr.setEncoding("utf8");
    child.stdout.on("data", (chunk: string) => {
      stdout += chunk;
    });
    child.stderr.on("data", (chunk: string) => {
      stderr += chunk;
    });
    child.on("error", (error) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      reject(error);
    });
    child.on("close", (status) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      resolve({ status, stdout, stderr });
    });
    child.stdin.end(options.input ?? "");
  });
}

export function sh(script: string, args: string[] = [], options: RunOptions = {}): RunResult {
  return run("sh", ["-eu", "-s", "--", ...args], { ...options, input: script });
}

export function bash(script: string, args: string[] = [], options: RunOptions = {}): RunResult {
  return run("bash", ["-eu", "-s", "--", ...args], { ...options, input: script });
}

export function tempDir(): string {
  // Installer fixtures substitute this path into shell source. Keep the
  // prefix independent of TMPDIR and let mkdtemp create a private directory.
  return mkdtempSync("/tmp/tako-test-");
}

export function removeTemp(path: string): void {
  rmSync(path, { recursive: true, force: true });
}

export function writeFile(path: string, contents: string): void {
  mkdirSync(dirname(path), { recursive: true });
  writeFileSync(path, contents);
}

export function writeExecutable(path: string, contents: string): void {
  writeFile(path, contents);
  chmodSync(path, 0o755);
}

export function readFile(path: string): string {
  return readFileSync(path, "utf8");
}

export function bytes(path: string): Uint8Array {
  return readFileSync(path);
}

export function copyFile(source: string, destination: string): void {
  mkdirSync(dirname(destination), { recursive: true });
  copyFileSync(source, destination);
}

export function writeBytes(path: string, contents: Uint8Array): void {
  mkdirSync(dirname(path), { recursive: true });
  writeFileSync(path, contents);
}

export function expectOk(result: RunResult, message = ""): void {
  if (result.status !== 0) {
    throw new Error(
      `${message ? `${message}\n` : ""}command failed (${result.status})\nstdout:\n${result.stdout}\nstderr:\n${result.stderr}`,
    );
  }
}

export function expectFail(result: RunResult, message = ""): void {
  if (result.status === 0) {
    throw new Error(
      `${message ? `${message}\n` : ""}command unexpectedly succeeded\nstdout:\n${result.stdout}\nstderr:\n${result.stderr}`,
    );
  }
}

export function shellFunctions(source: string, names: string[]): string {
  const lines = source.split("\n");
  const output: string[] = [];
  for (const name of names) {
    const start = lines.findIndex((line) => line.startsWith(`${name}() {`));
    if (start < 0) throw new Error(`missing shell function ${name}`);
    let end = start + 1;
    while (end < lines.length && !/^[a-zA-Z_][a-zA-Z0-9_]*\(\) \{/.test(lines[end])) {
      end++;
    }
    output.push(lines.slice(start, end).join("\n"));
  }
  return output.join("\n");
}
