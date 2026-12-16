#!/usr/bin/env bun
/// Compare actions for all 64 bytes of Linux seccomp_data, including non-native ABIs.
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";

type Node = {
  sort: "bv" | "bool";
  expr: string;
};

class SymbolicAction {
  private program: Array<{ opcode: number; yes: number; no: number; k: number }>;
  private prefix: string;
  private nodes: Node[] = [];
  private nodeIds = new Map<string, number>();
  private states = new Map<string, number>();

  constructor(prefix: string, bytes: Buffer) {
    this.prefix = prefix;
    if (bytes.length % 8 !== 0) throw new Error("invalid BPF program size");
    this.program = [];
    for (let offset = 0; offset < bytes.length; offset += 8) {
      this.program.push({
        opcode: bytes.readUInt16LE(offset),
        yes: bytes[offset + 2]!,
        no: bytes[offset + 3]!,
        k: bytes.readUInt32LE(offset + 4),
      });
    }
  }

  private addNode(sort: "bv" | "bool", expr: string, key: string): number {
    const existing = this.nodeIds.get(key);
    if (existing !== undefined) return existing;
    const id = this.nodes.length;
    this.nodes.push({ sort, expr });
    this.nodeIds.set(key, id);
    return id;
  }

  private constant(value: number): number {
    return this.addNode("bv", `(_ bv${value >>> 0} 32)`, `const:${value >>> 0}`);
  }

  private word(index: number): number {
    if (index < 0 || index >= 16) {
      throw new Error(`load outside seccomp_data: ${index}`);
    }
    return this.addNode("bv", `data_${index * 4}`, `word:${index}`);
  }

  private bvAnd(left: number, value: number): number {
    const k = value >>> 0;
    return this.addNode(
      "bv",
      `(bvand ${this.name(left)} (_ bv${k} 32))`,
      `and:${left}:${k}`,
    );
  }

  private compare(kind: "eq" | "ugt" | "uge", left: number, value: number): number {
    const k = value >>> 0;
    if (kind === "eq") {
      return this.addNode(
        "bool",
        `(= ${this.name(left)} (_ bv${k} 32))`,
        `eq:${left}:${k}`,
      );
    }
    return this.addNode(
      "bool",
      `(bv${kind} ${this.name(left)} (_ bv${k} 32))`,
      `${kind}:${left}:${k}`,
    );
  }

  private ite(condition: number, yes: number, no: number): number {
    return this.addNode(
      "bv",
      `(ite ${this.name(condition)} ${this.name(yes)} ${this.name(no)})`,
      `ite:${condition}:${yes}:${no}`,
    );
  }

  private name(id: number): string {
    return `${this.prefix}n${id}`;
  }

  private evaluate(pc: number, accumulator: number): number {
    const key = `${pc}:${accumulator}`;
    const cached = this.states.get(key);
    if (cached !== undefined) return cached;
    const instruction = this.program[pc];
    if (!instruction) throw new Error(`invalid instruction pointer ${pc}`);
    const { opcode, yes, no, k } = instruction;
    let result: number;
    if (opcode === 0x20 && k % 4 === 0) {
      result = this.evaluate(pc + 1, this.word(k / 4));
    } else if (opcode === 0x54) {
      result = this.evaluate(pc + 1, this.bvAnd(accumulator, k));
    } else if (opcode === 0x06) {
      result = this.constant(k);
    } else if (opcode === 0x15) {
      const condition = this.compare("eq", accumulator, k);
      result = this.ite(
        condition,
        this.evaluate(pc + 1 + yes, accumulator),
        this.evaluate(pc + 1 + no, accumulator),
      );
    } else if (opcode === 0x25) {
      const condition = this.compare("ugt", accumulator, k);
      result = this.ite(
        condition,
        this.evaluate(pc + 1 + yes, accumulator),
        this.evaluate(pc + 1 + no, accumulator),
      );
    } else if (opcode === 0x35) {
      const condition = this.compare("uge", accumulator, k);
      result = this.ite(
        condition,
        this.evaluate(pc + 1 + yes, accumulator),
        this.evaluate(pc + 1 + no, accumulator),
      );
    } else {
      throw new Error(`unsupported instruction ${opcode} at ${pc}`);
    }
    this.states.set(key, result);
    return result;
  }

  build(): { root: number; definitions: string[] } {
    const root = this.evaluate(0, this.constant(0));
    const definitions = this.nodes.map((node, index) => {
      const sort = node.sort === "bv" ? "(_ BitVec 32)" : "Bool";
      return `(declare-const ${this.name(index)} ${sort})\n(assert (= ${this.name(index)} ${node.expr}))`;
    });
    return { root, definitions };
  }

  reference(id: number): string {
    return this.name(id);
  }
}

function action(path: string): SymbolicAction {
  return new SymbolicAction("r", readFileSync(path));
}

function verify(directory: string): void {
  const reference = action(join(directory, "original.bpf"));
  const optimized = action(join(directory, "filter.bpf"));
  const builtReference = reference.build();
  const builtOptimized = optimized.build();
  const declarations = Array.from(
    { length: 16 },
    (_, index) =>
      `(declare-const data_${index * 4} (_ BitVec 32))`,
  ).join("\n");
  const script = [
    "(set-logic QF_BV)",
    "(set-option :timeout 30000)",
    declarations,
    ...builtReference.definitions,
    ...builtOptimized.definitions,
    `(assert (not (= ${reference.reference(builtReference.root)} ${optimized.reference(builtOptimized.root)})))`,
    "(check-sat)",
  ].join("\n");
  const z3 = Bun.which("z3") ?? "z3";
  const proc = Bun.spawnSync([z3, "-in"], {
    stdin: new TextEncoder().encode(script),
    stdout: "pipe",
    stderr: "pipe",
    timeout: 60_000,
    killSignal: "SIGKILL",
  });
  if (proc.exitCode !== 0) {
    throw new Error(`z3 failed: ${proc.stderr.toString()}`);
  }
  const stdout = proc.stdout.toString().trim();
  const lines = stdout.split(/\r?\n/);
  const result = (lines[0] ?? "").trim();
  if (result === "sat") {
    throw new Error(`seccomp filters disagree on ${lines.slice(1).join("\n")}`);
  }
  if (result !== "unsat") {
    throw new Error(`inconclusive seccomp check: ${lines.slice(1).join("\n") || result}`);
  }
  console.log(
    "Identical seccomp actions for all inputs under the modeled cBPF instructions",
  );
}

if (import.meta.main) {
  // Use this invocation's build-script output, even with stale Cargo
  // artifacts or a custom target directory. Require exactly one result.
  const input = readFileSync(0, "utf8");
  const directories: string[] = [];
  for (const line of input.split(/\r?\n/)) {
    if (!line.trim()) continue;
    const row = JSON.parse(line);
    if (
      row.reason === "build-script-executed" &&
      existsSync(join(row.out_dir, "original.bpf"))
    ) {
      directories.push(row.out_dir);
    }
  }
  if (directories.length !== 1) {
    throw new Error(`expected one build-script output directory, got ${directories.length}`);
  }
  verify(directories[0]!);
}
