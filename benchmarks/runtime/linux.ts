/// Linux process, namespace and socket helpers shared by the runtime benchmarks.
import { dlopen, FFIType, read } from "bun:ffi";
import { closeSync, constants, openSync, readFileSync } from "node:fs";

let libcInstance: any = null;

function libc(): any {
  if (libcInstance === null) {
    libcInstance = dlopen("libc.so.6", {
      clock_gettime: { args: [FFIType.i32, FFIType.ptr], returns: FFIType.i32 },
      __errno_location: { args: [], returns: FFIType.ptr },
      syscall: {
        args: [
          FFIType.i64,
          FFIType.i64,
          FFIType.i64,
          FFIType.i64,
          FFIType.i64,
          FFIType.i64,
          FFIType.i64,
        ],
        returns: FFIType.i64,
      },
      poll: { args: [FFIType.ptr, FFIType.u64, FFIType.i32], returns: FFIType.i32 },
      waitpid: {
        args: [FFIType.i32, FFIType.ptr, FFIType.i32],
        returns: FFIType.i32,
      },
      getrusage: { args: [FFIType.i32, FFIType.ptr], returns: FFIType.i32 },
      setns: { args: [FFIType.i32, FFIType.i32], returns: FFIType.i32 },
      unshare: { args: [FFIType.i32], returns: FFIType.i32 },
      mount: {
        args: [FFIType.ptr, FFIType.ptr, FFIType.ptr, FFIType.u64, FFIType.ptr],
        returns: FFIType.i32,
      },
      umount: { args: [FFIType.ptr], returns: FFIType.i32 },
      prctl: {
        args: [FFIType.i32, FFIType.u64, FFIType.u64, FFIType.u64, FFIType.u64],
        returns: FFIType.i32,
      },
      socket: {
        args: [FFIType.i32, FFIType.i32, FFIType.i32],
        returns: FFIType.i32,
      },
      connect: {
        args: [FFIType.i32, FFIType.ptr, FFIType.u32],
        returns: FFIType.i32,
      },
      getsockopt: {
        args: [FFIType.i32, FFIType.i32, FFIType.i32, FFIType.ptr, FFIType.ptr],
        returns: FFIType.i32,
      },
      send: {
        args: [FFIType.i32, FFIType.ptr, FFIType.u64, FFIType.i32],
        returns: FFIType.i64,
      },
      recv: {
        args: [FFIType.i32, FFIType.ptr, FFIType.u64, FFIType.i32],
        returns: FFIType.i64,
      },
      close: { args: [FFIType.i32], returns: FFIType.i32 },
      ioctl: { args: [FFIType.i32, FFIType.u64, FFIType.ptr], returns: FFIType.i32 },
      getpid: { args: [], returns: FFIType.i32 },
    });
  }
  return libcInstance;
}

export const CLONE_NEWNET = 0x40000000;
export const MS_BIND = 4096;
export const MNT_DETACH = 2;
export const SOL_SOCKET = 1;
export const SO_PEERCRED = 17;

export class SystemError extends Error {
  errno: number;
  constructor(message: string, errno: number) {
    super(message);
    this.errno = errno;
  }
}

export function errno(): number {
  return read.i32(libc().symbols.__errno_location());
}

export function throwErrno(operation: string): never {
  const code = errno();
  throw new SystemError(`${operation} failed: errno ${code}`, code);
}

export function fdClose(fd: number): void {
  libc().symbols.close(fd);
}

export function monotonicNs(): bigint {
  const ts = Buffer.alloc(16);
  if (libc().symbols.clock_gettime(1, ts) !== 0) throwErrno("clock_gettime");
  return ts.readBigInt64LE(0) * 1_000_000_000n + ts.readBigInt64LE(8);
}

export function realtimeNs(): bigint {
  const ts = Buffer.alloc(16);
  if (libc().symbols.clock_gettime(0, ts) !== 0) throwErrno("clock_gettime");
  return ts.readBigInt64LE(0) * 1_000_000_000n + ts.readBigInt64LE(8);
}

export function childrenCpuMs(): number {
  const usage = Buffer.alloc(160);
  if (libc().symbols.getrusage(-1, usage) !== 0) throwErrno("getrusage");
  const utimeSec = usage.readBigInt64LE(0);
  const utimeUsec = usage.readBigInt64LE(8);
  const stimeSec = usage.readBigInt64LE(16);
  const stimeUsec = usage.readBigInt64LE(24);
  return Number(utimeSec + stimeSec) * 1000 + Number(utimeUsec + stimeUsec) / 1000;
}

export function pidfdOpen(pid: number): number {
  const fd = Number(libc().symbols.syscall(434n, BigInt(pid), 0n, 0n, 0n, 0n, 0n));
  if (fd < 0) throwErrno("pidfd_open");
  return fd;
}

export function pidfdSendSignal(pidfd: number, signal: number): void {
  const result = Number(
    libc().symbols.syscall(424n, BigInt(pidfd), BigInt(signal), 0n, 0n, 0n, 0n),
  );
  if (result < 0) throwErrno("pidfd_send_signal");
}

export function pollReadable(fds: number[], timeoutMs: number): number[] {
  if (fds.length === 0) return [];
  const buffer = Buffer.alloc(fds.length * 8);
  fds.forEach((fd, index) => {
    buffer.writeInt32LE(fd, index * 8);
    buffer.writeInt16LE(1, index * 8 + 4);
  });
  const deadline = performance.now() + Math.max(0, timeoutMs);
  while (true) {
    const remaining = Math.max(0, Math.ceil(deadline - performance.now()));
    const result = libc().symbols.poll(buffer, fds.length, remaining);
    if (result < 0) {
      if (errno() === 4) continue;
      throwErrno("poll");
    }
    if (result === 0) return [];
    const ready: number[] = [];
    fds.forEach((fd, index) => {
      if (buffer.readInt16LE(index * 8 + 6) !== 0) ready.push(fd);
    });
    return ready;
  }
}

export function pollOne(fd: number, timeoutMs: number): boolean {
  return pollReadable([fd], timeoutMs).length > 0;
}

export function waitPid(pid: number, options = 0): { pid: number; status: number } | null {
  const status = Buffer.alloc(4);
  while (true) {
    const result = libc().symbols.waitpid(pid, status, options);
    if (result < 0) {
      const code = errno();
      if (code === 4) continue;
      if (code === 10) return null; // ECHILD
      throw new SystemError(`waitpid failed: errno ${code}`, code);
    }
    return { pid: result, status: status.readInt32LE(0) };
  }
}

export function waitStatusToExitcode(status: number): number {
  const low = status & 0x7f;
  if (low === 0) return (status >> 8) & 0xff;
  if (low !== 0x7f) return -low;
  throw new Error("process stopped");
}

export function setns(fd: number, nstype: number): void {
  if (libc().symbols.setns(fd, nstype) !== 0) throwErrno("setns");
}

export function unshare(flags: number): void {
  if (libc().symbols.unshare(flags) !== 0) throwErrno("unshare");
}

function cString(value: string | null): Buffer | null {
  return value === null ? null : Buffer.from(`${value}\0`);
}

export function mount(
  source: string | null,
  target: string,
  filesystem: string | null,
  flags: number,
  data: string | null,
): void {
  const result = libc().symbols.mount(
    cString(source),
    cString(target)!,
    cString(filesystem),
    flags,
    cString(data),
  );
  if (result !== 0) throwErrno("mount");
}

export function umount(target: string): void {
  if (libc().symbols.umount(cString(target)) !== 0) throwErrno("umount");
}

export function prctl(option: number, arg2 = 0): number {
  return libc().symbols.prctl(option, BigInt(arg2), 0n, 0n, 0n);
}

export function connectUnix(path: string): number {
  const fd = libc().symbols.socket(1, 1, 0);
  if (fd < 0) throwErrno("socket");
  const encoded = Buffer.from(path);
  if (encoded.length >= 108) {
    fdClose(fd);
    throw new Error("Unix socket path too long");
  }
  const address = Buffer.alloc(110);
  address.writeUInt16LE(1, 0);
  encoded.copy(address, 2);
  address[2 + encoded.length] = 0;
  const result = libc().symbols.connect(fd, address, 2 + encoded.length + 1);
  if (result !== 0) {
    const code = errno();
    fdClose(fd);
    throw new SystemError(`connect failed: errno ${code}`, code);
  }
  return fd;
}

export function peerCreds(fd: number): { pid: number; uid: number; gid: number } {
  const credentials = Buffer.alloc(12);
  const length = Buffer.alloc(4);
  length.writeUInt32LE(12, 0);
  if (libc().symbols.getsockopt(fd, SOL_SOCKET, SO_PEERCRED, credentials, length) !== 0) {
    throwErrno("getsockopt");
  }
  return {
    pid: credentials.readInt32LE(0),
    uid: credentials.readUInt32LE(4),
    gid: credentials.readUInt32LE(8),
  };
}

export function writeAll(fd: number, data: Uint8Array): void {
  let offset = 0;
  while (offset < data.length) {
    const written = Number(
      libc().symbols.send(fd, Buffer.from(data.subarray(offset)), data.length - offset, 0),
    );
    if (written < 0) {
      if (errno() === 4) continue;
      throwErrno("send");
    }
    offset += written;
  }
}

export function recvSome(fd: number, timeoutMs: number, maxBytes = 4096): Buffer {
  if (!pollOne(fd, timeoutMs)) return Buffer.alloc(0);
  const buffer = Buffer.alloc(maxBytes);
  while (true) {
    const count = Number(libc().symbols.recv(fd, buffer, buffer.length, 0));
    if (count < 0) {
      const code = errno();
      if (code === 4) continue;
      if (code === 11) return Buffer.alloc(0); // EAGAIN
      throw new SystemError(`recv failed: errno ${code}`, code);
    }
    return buffer.subarray(0, count);
  }
}

export function readLineFd(fd: number, timeoutMs: number, maxBytes = 4096): string {
  let data = "";
  const deadline = performance.now() + timeoutMs;
  while (!data.includes("\n")) {
    const remaining = Math.max(0, Math.ceil(deadline - performance.now()));
    const chunk = recvSome(fd, remaining, maxBytes);
    if (chunk.length === 0) break;
    data += chunk.toString("utf8");
    if (data.length > maxBytes) break;
  }
  return data;
}

export function readAll(fd: number, timeoutMs: number): Buffer {
  const chunks: Buffer[] = [];
  const deadline = performance.now() + timeoutMs;
  while (true) {
    const remaining = Math.max(0, Math.ceil(deadline - performance.now()));
    if (!pollOne(fd, remaining)) {
      throw new Error("socket timeout");
    }
    const buffer = Buffer.alloc(65536);
    const count = Number(libc().symbols.recv(fd, buffer, buffer.length, 0));
    if (count < 0) {
      const code = errno();
      if (code === 4) continue;
      if (code === 11) continue; // EAGAIN
      throw new SystemError(`recv failed: errno ${code}`, code);
    }
    if (count === 0) break;
    chunks.push(buffer.subarray(0, count));
  }
  return Buffer.concat(chunks);
}

export function bringUpLoopback(): void {
  const fd = libc().symbols.socket(2, 2, 0); // AF_INET, SOCK_DGRAM
  if (fd < 0) throwErrno("socket");
  try {
    const request = Buffer.alloc(40);
    request.write("lo\0", 0, "ascii");
    request.writeUInt16LE(1, 16); // IFF_UP
    if (libc().symbols.ioctl(fd, 0x8914, request) !== 0) throwErrno("ioctl");
  } finally {
    fdClose(fd);
  }
}

export async function withTimeout<T>(
  promise: Promise<T>,
  timeoutMs: number,
  onTimeout: () => T | Promise<T>,
): Promise<T> {
  return await new Promise<T>((resolvePromise, reject) => {
    let settled = false;
    const timer = setTimeout(() => {
      if (settled) return;
      settled = true;
      Promise.resolve().then(onTimeout).then(resolvePromise, reject);
    }, timeoutMs);
    promise.then(
      (value) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        resolvePromise(value);
      },
      (error) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        reject(error);
      },
    );
  });
}

export async function runChecked(
  args: string[],
  options: {
    input?: string | Uint8Array;
    timeout?: number;
    cwd?: string;
    env?: Record<string, string>;
  } = {},
): Promise<string> {
  const proc = Bun.spawn(args, {
    cwd: options.cwd,
    env: options.env,
    stdin:
      options.input !== undefined
        ? typeof options.input === "string"
          ? new TextEncoder().encode(options.input)
          : options.input
        : "ignore",
    stdout: "pipe",
    stderr: "pipe",
    timeout: options.timeout ?? 60_000,
    killSignal: "SIGKILL",
  });
  const [stdout, stderr, code] = await Promise.all([
    new Response(proc.stdout as ReadableStream).text(),
    new Response(proc.stderr as ReadableStream).text(),
    proc.exited,
  ]);
  if (code !== 0) {
    throw new Error(`${args.join(" ")} exited ${code}: ${stderr.trim()}`);
  }
  return stdout.trim();
}

export function readProcStat(pid: number): string {
  return readFileSync(`/proc/${pid}/stat`, "utf8");
}

export function processAlive(pid: number): boolean {
  try {
    // Path existence matches the fixture's prior /proc/<pid> check.
    readFileSync(`/proc/${pid}/stat`, "utf8");
    return true;
  } catch {
    return false;
  }
}

export function openNonblocking(path: string, flags: number): number {
  return openSync(path, flags | constants.O_NONBLOCK | constants.O_NOFOLLOW);
}

export function closeFd(fd: number): void {
  closeSync(fd);
}
