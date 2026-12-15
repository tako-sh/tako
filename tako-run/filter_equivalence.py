"""Compare actions for all 64 bytes of Linux seccomp_data, including non-native ABIs."""
import functools
import json
from pathlib import Path
import struct
import sys

import z3

# A sequence of native-endian 32-bit loads can read any of these words.
words = [z3.BitVec(f"data_{offset}", 32) for offset in range(0, 64, 4)]


def action(path):
    program = list(struct.iter_unpack("=HBBI", path.read_bytes()))

    @functools.cache
    def evaluate(pc, accumulator):
        opcode, yes, no, k = program[pc]
        if opcode == 0x20 and k % 4 == 0:  # LD W ABS
            return evaluate(pc + 1, words[k // 4])
        if opcode == 0x54:  # AND K
            return evaluate(pc + 1, accumulator & k)
        if opcode == 0x06:  # RET K
            return z3.BitVecVal(k, 32)
        if opcode == 0x15:  # JEQ K
            condition = accumulator == k
        elif opcode == 0x25:  # JGT K
            condition = z3.UGT(accumulator, k)
        elif opcode == 0x35:  # JGE K
            condition = z3.UGE(accumulator, k)
        else:
            raise ValueError(f"unsupported instruction {opcode} at {pc}")
        return z3.If(condition, evaluate(pc + 1 + yes, accumulator),
                     evaluate(pc + 1 + no, accumulator))

    return evaluate(0, z3.BitVecVal(0, 32))


def verify(directory):
    reference = action(directory / "original.bpf")
    optimized = action(directory / "filter.bpf")
    solver = z3.SolverFor("QF_BV")
    solver.set(timeout=30_000)
    solver.add(reference != optimized)
    result = solver.check()
    if result == z3.sat:
        raise ValueError(f"seccomp filters disagree on {solver.model()}")
    if result != z3.unsat:
        raise ValueError(f"inconclusive seccomp check: {solver.reason_unknown()}")
    print("Identical seccomp actions for all inputs under the modeled cBPF instructions")


if __name__ == "__main__":
    # Use this invocation's build-script output, even with stale Cargo
    # artifacts or a custom target directory. Require exactly one result.
    directory, = (Path(row["out_dir"]) for row in map(json.loads, sys.stdin)
                  if row["reason"] == "build-script-executed"
                  and (Path(row["out_dir"]) / "original.bpf").is_file())
    verify(directory)
