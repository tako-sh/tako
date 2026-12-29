use super::{Component, Result};
use std::{
    process::Command,
    thread,
    time::{Duration, Instant},
};

fn ctl(args: &[&str]) -> Result<String> {
    let output = Command::new("/usr/bin/systemctl")
        .arg("--no-ask-password")
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "systemctl {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().into())
}

fn main_pid(unit: &str) -> Result<u32> {
    Ok(ctl(&["show", "--property=MainPID", "--value", unit])?.parse()?)
}

pub(super) fn single_node() -> Result<bool> {
    let status = ctl(&[
        "show",
        "--property=StatusText",
        "--value",
        "tako-agent.service",
    ])?;
    let Some(timestamp) = status.strip_prefix("servers=1 observed=") else {
        return Ok(false);
    };
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    Ok((0..=6).contains(&now.saturating_sub(timestamp.parse::<i64>()?)))
}

pub(super) fn activate(component: Component) -> Result<()> {
    let (unit, verb) = match component {
        Component::Agent => ("tako-agent.service", "restart"),
        Component::Proxy => ("tako-proxy.service", "reload"),
        Component::Runtime => {
            // The system unit crosses into the service user's manager. It
            // checks the runtime API before reporting a successful start.
            ctl(&["start", "tako-runtime-restart.service"])?;
            return Ok(());
        }
    };
    let old = main_pid(unit)?;
    let action = if old == 0 && component == Component::Proxy {
        "restart"
    } else {
        verb
    };
    ctl(&[action, unit])?;
    let deadline = Instant::now() + Duration::from_secs(40);
    while Instant::now() < deadline {
        let next = main_pid(unit)?;
        if next != 0 && next != old && ctl(&["is-active", unit]).is_ok() {
            thread::sleep(Duration::from_secs(2));
            if main_pid(unit)? == next && ctl(&["is-active", unit]).is_ok() {
                return Ok(());
            }
            return Err(format!("{unit} failed its readiness check").into());
        }
        thread::sleep(Duration::from_millis(250));
    }
    Err(format!("{unit} failed to take over").into())
}
