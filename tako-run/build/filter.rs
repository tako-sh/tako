//! Native, unconditional allows only. Merge contiguous syscall numbers
//! without crossing holes. All other inputs, including wrong architectures,
//! fall through to an intact libseccomp program with the conditional rules.
use std::{collections::BTreeSet, mem::offset_of};

#[cfg(target_arch = "aarch64")]
use linux_raw_sys::ptrace::AUDIT_ARCH_AARCH64 as ARCH;
#[cfg(target_arch = "x86_64")]
use linux_raw_sys::ptrace::AUDIT_ARCH_X86_64 as ARCH;

const LOAD: u32 = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
const EQ: u32 = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
const GE: u32 = libc::BPF_JMP | libc::BPF_JGE | libc::BPF_K;
const GT: u32 = libc::BPF_JMP | libc::BPF_JGT | libc::BPF_K;
const RET: u32 = libc::BPF_RET | libc::BPF_K;
const ARCH_FIELD: u32 = offset_of!(libc::seccomp_data, arch) as u32;
const NR_FIELD: u32 = offset_of!(libc::seccomp_data, nr) as u32;

fn emit(out: &mut Vec<u8>, code: u32, yes: u8, no: u8, k: u32) {
    out.extend_from_slice(&u16::try_from(code).unwrap().to_ne_bytes());
    out.extend_from_slice(&[yes, no]);
    out.extend_from_slice(&k.to_ne_bytes());
}

pub fn prefix(allowed: &BTreeSet<u32>) -> Vec<u8> {
    let mut ranges: Vec<(u32, u32)> = vec![];
    for &nr in allowed {
        assert!(nr < 1024);
        if let Some((_, last)) = ranges.last_mut()
            && *last + 1 == nr
        {
            *last = nr;
        } else {
            ranges.push((nr, nr));
        }
    }
    let mut out = vec![];
    let mut left = u8::try_from(ranges.len() * 2 + 2).unwrap();
    emit(&mut out, LOAD, 0, 0, ARCH_FIELD);
    emit(&mut out, EQ, 0, left, ARCH);
    emit(&mut out, LOAD, 0, 0, NR_FIELD);
    for (low, high) in ranges {
        left -= 2;
        // Below this range is a hole. Above it, try the next range or
        // continue into libseccomp. Only an inclusive hit jumps to ALLOW.
        emit(&mut out, GE, 0, left, low);
        emit(&mut out, GT, u8::from(left == 2), left - 2, high);
    }
    emit(&mut out, RET, 0, 0, libc::SECCOMP_RET_ALLOW);
    // Evaluate the serialized instructions on every possible comparison
    // partition. The only constants are ARCH and unsigned values <1024.
    // All larger numbers, including x32, follow the same path as 1024.
    for nr in 0..=1024 {
        assert_eq!(accepts(&out, ARCH, nr), allowed.contains(&nr));
        assert!(!accepts(&out, !ARCH, nr));
    }
    out
}

fn accepts(bytes: &[u8], arch: u32, nr: u32) -> bool {
    let mut pc = 0;
    let mut a = 0;
    while pc < bytes.len() {
        let insn = &bytes[pc..pc + 8];
        let code = u16::from_ne_bytes(insn[..2].try_into().unwrap()) as u32;
        let k = u32::from_ne_bytes(insn[4..].try_into().unwrap());
        pc += 8;
        let jump = match code {
            LOAD => {
                a = match k {
                    ARCH_FIELD => arch,
                    NR_FIELD => nr,
                    _ => panic!("unexpected load"),
                };
                continue;
            }
            EQ => a == k,
            GE => a >= k,
            GT => a > k,
            RET => {
                assert_eq!(k, libc::SECCOMP_RET_ALLOW);
                return true;
            }
            _ => panic!("unexpected filter opcode"),
        };
        pc += usize::from(if jump { insn[2] } else { insn[3] }) * 8;
    }
    assert_eq!(pc, bytes.len());
    false
}
