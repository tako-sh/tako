#!/usr/bin/env bun
// Delay/drop actual IP packets using NFQUEUE in an isolated benchmark namespace.
// Requires libnetfilter_queue, CAP_NET_ADMIN, and OUTPUT rules for queue 42.
// Only use with the loopback-only rules documented in README.md.
import { dlopen, FFIType, JSCallback, ptr, read } from "bun:ffi";
import { readSync } from "node:fs";

function parseArgs(argv: string[]) {
  const values: Record<string, number> = { delayMs: 50, loss: 0, seed: 1 };
  for (let index = 0; index < argv.length; index++) {
    const arg = argv[index];
    const next = () => {
      const value = argv[++index];
      if (value === undefined) throw new Error(`missing value for ${arg}`);
      return Number(value);
    };
    if (arg === "--delay-ms") values.delayMs = next();
    else if (arg === "--loss") values.loss = next();
    else if (arg === "--seed") values.seed = next();
    else if (arg === "-h" || arg === "--help") {
      console.log("usage: bun impair.ts [--delay-ms MS] [--loss FRACTION] [--seed SEED]");
      process.exit(0);
    } else {
      throw new Error(`unknown argument: ${arg}`);
    }
  }
  if (!(values.delayMs >= 0 && values.loss >= 0 && values.loss < 1)) {
    throw new Error("require delay_ms >= 0 and 0 <= loss < 1");
  }
  return values;
}

const args = parseArgs(process.argv.slice(2));

let seed = args.seed >>> 0;
function random(): number {
  // Deterministic xorshift32: enough independence for benchmark packet loss.
  seed ^= seed << 13;
  seed ^= seed >>> 17;
  seed ^= seed << 5;
  return (seed >>> 0) / 0x1_0000_0000;
}

let netfilter: ReturnType<typeof dlopen>;
try {
  netfilter = dlopen("libnetfilter_queue.so.1", {
    nfq_open: { args: [], returns: FFIType.ptr },
    nfq_bind_pf: { args: [FFIType.ptr, FFIType.u16], returns: FFIType.int },
    nfq_create_queue: {
      args: [FFIType.ptr, FFIType.u16, FFIType.function, FFIType.ptr],
      returns: FFIType.ptr,
    },
    nfq_set_mode: {
      args: [FFIType.ptr, FFIType.u8, FFIType.u32],
      returns: FFIType.int,
    },
    nfq_set_queue_maxlen: {
      args: [FFIType.ptr, FFIType.u32],
      returns: FFIType.int,
    },
    nfq_fd: { args: [FFIType.ptr], returns: FFIType.int },
    nfq_handle_packet: {
      args: [FFIType.ptr, FFIType.ptr, FFIType.int],
      returns: FFIType.int,
    },
    nfq_get_msg_packet_hdr: { args: [FFIType.ptr], returns: FFIType.ptr },
    nfq_set_verdict: {
      args: [FFIType.ptr, FFIType.u32, FFIType.u32, FFIType.u32, FFIType.ptr],
      returns: FFIType.int,
    },
    nfq_destroy_queue: { args: [FFIType.ptr], returns: FFIType.int },
    nfq_close: { args: [FFIType.ptr], returns: FFIType.int },
  });
} catch (error) {
  console.error(String(error));
  process.exit(1);
}

const libc = dlopen("libc.so.6", {
  poll: {
    args: [FFIType.ptr, FFIType.u64, FFIType.int],
    returns: FFIType.int,
  },
});
const nfq = netfilter.symbols;

const pending: Array<[number, number]> = [];
const stats = { packets: 0, dropped: 0 };
let running = true;
let queueHandle: number | null = null;

function ntohl(value: number): number {
  return (
    (((value & 0xff) << 24) |
      ((value & 0xff00) << 8) |
      ((value >>> 8) & 0xff00) |
      ((value >>> 24) & 0xff)) >>>
    0
  );
}

const packetCallback = new JSCallback(
  (queue: number, _message: number, data: number, _context: number): number => {
    const header = nfq.nfq_get_msg_packet_hdr(data);
    const packetId = ntohl(read.u32(header, 0));
    stats.packets++;
    if (random() < args.loss) {
      stats.dropped++;
      nfq.nfq_set_verdict(queue, packetId, 0, 0, 0); // NF_DROP; TCP retransmits.
    } else {
      pending.push([performance.now() + args.delayMs, packetId]);
    }
    return 0;
  },
  { args: [FFIType.ptr, FFIType.ptr, FFIType.ptr, FFIType.ptr], returns: FFIType.int },
);

process.on("SIGTERM", () => {
  running = false;
});
process.on("SIGINT", () => {
  running = false;
});

const handle = nfq.nfq_open();
if (!handle || nfq.nfq_bind_pf(handle, 2) !== 0) {
  console.error("NFQUEUE unavailable");
  process.exit(1);
}
const queue = nfq.nfq_create_queue(handle, 42, packetCallback, 0);
if (
  !queue ||
  nfq.nfq_set_mode(queue, 2, 65535) !== 0 ||
  nfq.nfq_set_queue_maxlen(queue, 16384) !== 0
) {
  console.error("NFQUEUE setup failed");
  nfq.nfq_close(handle);
  process.exit(1);
}
queueHandle = queue;
const fd = nfq.nfq_fd(handle);

const pollfd = new Uint8Array(8);
const pollView = new DataView(pollfd.buffer);
pollView.setInt32(0, fd, true);
pollView.setInt16(4, 1, true); // POLLIN
const pollfdPtr = ptr(pollfd);
const receiveBuffer = new Uint8Array(262144);

console.log(`READY ${process.pid}`);
process.stdout.flush?.();

function popDue(now: number): number[] {
  const due: number[] = [];
  while (pending.length > 0) {
    let earliest = 0;
    for (let index = 1; index < pending.length; index++) {
      if (pending[index][0] < pending[earliest][0]) earliest = index;
    }
    if (pending[earliest][0] > now) break;
    const [deadline, packetId] = pending[earliest];
    pending.splice(earliest, 1);
    if (deadline <= now) due.push(packetId);
  }
  return due;
}

try {
  while (running) {
    const now = performance.now();
    for (const packetId of popDue(now)) {
      if (nfq.nfq_set_verdict(queue, packetId, 1, 0, 0) < 0) {
        throw new Error("nfq_set_verdict failed");
      }
    }
    let timeout = 100;
    if (pending.length > 0) {
      let earliest = pending[0][0];
      for (const [deadline] of pending) {
        if (deadline < earliest) earliest = deadline;
      }
      timeout = Math.max(0, Math.min(100, Math.floor(earliest - performance.now())));
    }
    pollView.setInt16(6, 0, true); // revents
    const ready = libc.symbols.poll(pollfdPtr, 1, timeout);
    if (ready > 0 && (pollView.getInt16(6, true) & 1) !== 0) {
      const length = readSync(fd, receiveBuffer, 0, receiveBuffer.length, null);
      if (length < 0) throw new Error("failed to read NFQUEUE packets");
      if (length > 0 && nfq.nfq_handle_packet(handle, ptr(receiveBuffer), length) < 0) {
        throw new Error("nfq_handle_packet failed");
      }
    } else if (ready < 0) {
      // A signal interrupts poll with EINTR; the running flag is checked next.
    }
    await Bun.sleep(0);
  }
} finally {
  const now = performance.now();
  for (const packetId of popDue(now)) {
    nfq.nfq_set_verdict(queue, packetId, 1, 0, 0);
  }
  for (const [, packetId] of pending) {
    nfq.nfq_set_verdict(queue, packetId, 1, 0, 0);
  }
  pending.length = 0;
  if (queueHandle) nfq.nfq_destroy_queue(queueHandle);
  nfq.nfq_close(handle);
  packetCallback.close();
  console.log(JSON.stringify(stats));
}
