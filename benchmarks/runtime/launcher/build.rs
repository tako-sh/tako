// Compile the same native-architecture filter crun gets as JSON. This is a
// build input, never a filter or syscall list supplied by the workload.
#[path = "build/filter.rs"]
mod filter;
#[path = "../../../tako-oci/src/spec/seccomp.rs"]
mod seccomp;

use libseccomp::{ScmpAction, ScmpArgCompare, ScmpCompareOp, ScmpFilterContext, ScmpSyscall};
use std::{env, fs, path::PathBuf};

fn main() {
    assert_eq!(env::var("HOST"), env::var("TARGET"), "native builds only");
    println!("cargo:rerun-if-changed=../../../tako-oci/src/spec/seccomp.rs");
    println!("cargo:rerun-if-changed=build/filter.rs");
    let mut plain = std::collections::BTreeSet::new();
    let mut restricted = std::collections::BTreeSet::new();
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let profile = seccomp::profile();
    fs::write(out.join("seccomp.json"), profile.to_string()).unwrap();
    assert_eq!(profile["defaultAction"], "SCMP_ACT_ERRNO");
    assert_eq!(profile["defaultErrnoRet"], libc::EPERM);
    assert_eq!(profile.as_object().unwrap().len(), 3);
    let mut filter = ScmpFilterContext::new(ScmpAction::Errno(libc::EPERM)).unwrap();
    let mut original = ScmpFilterContext::new(ScmpAction::Errno(libc::EPERM)).unwrap();
    for rule in profile["syscalls"].as_array().unwrap() {
        let action = match rule["action"].as_str().unwrap() {
            "SCMP_ACT_ALLOW" => ScmpAction::Allow,
            "SCMP_ACT_ERRNO" => {
                ScmpAction::Errno(rule["errnoRet"].as_i64().unwrap().try_into().unwrap())
            }
            other => panic!("unsupported seccomp action {other}"),
        };
        let mut conditions = Vec::new();
        if let Some(args) = rule.get("args") {
            for arg in args.as_array().unwrap() {
                let index = arg["index"].as_u64().unwrap().try_into().unwrap();
                let value = arg["value"].as_u64().unwrap();
                let (op, data) = match arg["op"].as_str().unwrap() {
                    "SCMP_CMP_EQ" => (ScmpCompareOp::Equal, value),
                    "SCMP_CMP_MASKED_EQ" => (
                        ScmpCompareOp::MaskedEqual(value),
                        arg["valueTwo"].as_u64().unwrap(),
                    ),
                    other => panic!("unsupported seccomp condition {other}"),
                };
                conditions.push(ScmpArgCompare::new(index, op, data));
            }
        }
        for name in rule["names"].as_array().unwrap() {
            let syscall = ScmpSyscall::from_name(name.as_str().unwrap()).unwrap();
            original
                .add_rule_conditional(action, syscall, &conditions)
                .unwrap();
            let number = i32::from(syscall);
            if number >= 0 {
                if action == ScmpAction::Allow && conditions.is_empty() {
                    plain.insert(number as u32);
                    continue;
                }
                restricted.insert(number as u32);
            }
            filter
                .add_rule_conditional(action, syscall, &conditions)
                .unwrap();
        }
    }
    original
        .export_bpf(fs::File::create(out.join("original.bpf")).unwrap())
        .unwrap();
    assert!(plain.is_disjoint(&restricted));
    let mut bytes = filter::prefix(&plain);
    let tail = out.join("conditional.bpf");
    filter.export_bpf(fs::File::create(&tail).unwrap()).unwrap();
    bytes.extend_from_slice(&fs::read(tail).unwrap());
    fs::write(out.join("filter.bpf"), bytes).unwrap();
}
