use super::Spec;
use serde_json::{Value, json};

pub(crate) fn bytes(input: &str) -> Result<i64, String> {
    let digits = input.bytes().take_while(u8::is_ascii_digit).count();
    let shift = match input[digits..].to_ascii_lowercase().as_str() {
        "" | "b" => 0,
        "k" | "kb" | "ki" | "kib" => 10,
        "m" | "mb" | "mi" | "mib" => 20,
        "g" | "gb" | "gi" | "gib" => 30,
        "t" | "tb" | "ti" | "tib" => 40,
        _ => return Err("Invalid memory unit".into()),
    };
    input[..digits]
        .parse::<i64>()
        .ok()
        .and_then(|n| n.checked_mul(1 << shift))
        .filter(|&n| n > 0)
        .ok_or_else(|| "Invalid memory size".into())
}

fn number(spec: &Spec, key: &str, min: i64, max: i64) -> Result<Option<i64>, String> {
    spec.option(key)
        .map(|s| {
            s.parse()
                .ok()
                .filter(|v| (min..=max).contains(v))
                .ok_or_else(|| format!("Invalid --{key}"))
        })
        .transpose()
}

pub(super) fn resources(spec: &Spec) -> Result<Value, String> {
    let mut resources = json!({});
    let mut memory = json!({});
    let mut cpu = json!({});
    if let Some(limit) = spec.option("memory") {
        memory["limit"] = bytes(limit)?.into()
    }
    if let Some(reservation) = spec.option("memory-reservation") {
        memory["reservation"] = bytes(reservation)?.into()
    }
    if let Some(swap) = spec.option("memory-swap") {
        let limit = memory["limit"]
            .as_i64()
            .ok_or("Swap requires a memory limit")?;
        let size = if swap == "-1" { -1 } else { bytes(swap)? };
        if size != -1 && size < limit {
            return Err("Memory plus swap must cover memory limit".into());
        }
        memory["swap"] = size.into()
    }
    if let Some(limit) = number(spec, "pids-limit", -1, i64::MAX)? {
        if limit == 0 {
            return Err("Invalid process limit".into());
        }
        resources["pids"] = json!({"limit":limit})
    }
    if let Some(count) = spec.option("cpus") {
        if spec.option("cpu-period").is_some() || spec.option("cpu-quota").is_some() {
            return Err("cpus conflicts with explicit period or quota".into());
        }
        let quota = count.parse::<f64>().map_err(|_| "Invalid CPU count")? * 100_000.;
        if !(1000.0..i64::MAX as f64).contains(&quota) {
            return Err("Invalid CPU count".into());
        }
        cpu["quota"] = (quota.round() as i64).into();
        cpu["period"] = 100_000.into();
    }
    for (key, field, min, max) in [
        ("cpu-period", "period", 1000, 1_000_000),
        ("cpu-quota", "quota", -1, i64::MAX),
        ("cpu-shares", "shares", 2, 262144),
    ] {
        if let Some(n) = number(spec, key, min, max)? {
            if key == "cpu-quota" && n != -1 && n < 1000 {
                return Err("Invalid CPU quota".into());
            }
            cpu[field] = n.into()
        }
    }
    if let Some(cpus) = spec.option("cpuset-cpus") {
        if cpus.is_empty()
            || !cpus
                .bytes()
                .all(|c| c.is_ascii_digit() || c == b',' || c == b'-')
        {
            return Err("Invalid CPU set".into());
        }
        cpu["cpus"] = cpus.into()
    }
    if cpu != json!({}) {
        resources["cpu"] = cpu
    }
    if memory != json!({}) {
        resources["memory"] = memory
    }
    Ok(resources)
}

pub(super) fn oom_score(spec: &Spec) -> Result<Option<i64>, String> {
    number(spec, "oom-score-adj", -1000, 1000)
}

pub(super) fn apply(process: &mut Value, spec: &Spec) -> Result<(), String> {
    if let Some(score) = oom_score(spec)? {
        process["oomScoreAdj"] = score.into()
    }
    if let Some(nofile) = spec.option("ulimit") {
        let (soft, hard) = nofile
            .strip_prefix("nofile=")
            .and_then(|s| s.split_once(':'))
            .ok_or("Invalid nofile limit")?;
        let soft = soft.parse::<u64>().map_err(|_| "Invalid nofile limit")?;
        let hard = hard.parse::<u64>().map_err(|_| "Invalid nofile limit")?;
        if soft > hard {
            return Err("Invalid nofile limits".into());
        }
        process["rlimits"] = json!([{"type":"RLIMIT_NOFILE","soft":soft,"hard":hard}])
    }
    Ok(())
}
