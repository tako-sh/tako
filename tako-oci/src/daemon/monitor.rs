//! No per-container wait or log processes. The task observer uses the launch
//! generation to prevent an old health result from restarting a stopped task.
use super::*;
use tokio::time::{Instant, sleep};

#[derive(Default)]
pub(super) struct State {
    pub health: &'static str,
    pub restarting: bool,
    pub restarts: u64,
    generation: u64,
    observer: Option<tokio::task::AbortHandle>,
}

struct Check {
    command: Vec<String>,
    interval: Duration,
    timeout: Duration,
    start: Duration,
    retries: u64,
}

fn duration(mut input: &str) -> Option<Duration> {
    if input == "0" {
        return Some(Duration::ZERO);
    }
    let mut total = 0f64;
    while !input.is_empty() {
        let end = input.find(|c: char| !c.is_ascii_digit() && c != '.')?;
        let n = input[..end].parse::<f64>().ok()?;
        let (unit, scale) = [
            ("ms", 0.001),
            ("us", 1e-6),
            ("µs", 1e-6),
            ("ns", 1e-9),
            ("s", 1.),
            ("m", 60.),
            ("h", 3600.),
        ]
        .into_iter()
        .find(|(u, _)| input[end..].starts_with(u))?;
        total += n * scale;
        input = &input[end + unit.len()..];
    }
    Duration::try_from_secs_f64(total).ok()
}

impl Check {
    fn from(item: &Instance) -> Option<Self> {
        let options = &item.record.spec.options;
        if options.contains_key("no-healthcheck") {
            return None;
        }
        let defaults = &item.image.config["Healthcheck"];
        let shell = |s: &str| vec!["/bin/sh".into(), "-c".into(), s.into()];
        let command = if let Some(cmd) = options.get("health-cmd") {
            serde_json::from_str::<Vec<String>>(cmd).unwrap_or_else(|_| shell(cmd))
        } else {
            let test = serde_json::from_value::<Vec<String>>(defaults["Test"].clone()).ok()?;
            match test.split_first()? {
                (kind, args) if kind == "CMD" => args.to_vec(),
                (kind, [cmd]) if kind == "CMD-SHELL" => shell(cmd),
                _ => return None,
            }
        };
        let time = |key: &str, field: &str, default: u64| {
            options
                .get(key)
                .and_then(|v| duration(v))
                .or_else(|| {
                    defaults[field]
                        .as_u64()
                        .filter(|n| *n > 0)
                        .map(Duration::from_nanos)
                })
                .unwrap_or(Duration::from_secs(default))
        };
        Some(Self {
            command,
            interval: time("health-interval", "Interval", 30).max(Duration::from_millis(10)),
            timeout: time("health-timeout", "Timeout", 30),
            start: time("health-start-period", "StartPeriod", 0),
            retries: options
                .get("health-retries")
                .and_then(|s| s.parse().ok())
                .or_else(|| defaults["Retries"].as_u64())
                .filter(|n| *n > 0)
                .unwrap_or(3),
        })
    }
}

fn should_restart(policy: &str, code: i32, attempt: u64) -> bool {
    match policy.split_once(':').unwrap_or((policy, "")) {
        ("always" | "unless-stopped", "") => true,
        ("on-failure", limit) if code != 0 => {
            limit.is_empty()
                || limit == "0"
                || limit.parse::<u64>().is_ok_and(|limit| attempt < limit)
        }
        _ => false,
    }
}

// Keep the operator's decision separate from the last observed process
// state. A dead process can mean either an explicit stop or a retry pending.
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
struct Intent {
    running: bool,
    attempts: u64,
    restarts: u64,
}

impl Intent {
    fn load(bundle: &Path, running: bool) -> Result<Self> {
        match fs::read(bundle.join("monitor.json")) {
            Ok(bytes) => {
                serde_json::from_slice(&bytes).map_err(|_| "Invalid runtime monitor state".into())
            }
            // Bundles created before this journal can be adopted safely. A
            // stopped task without a journal must never be started implicitly.
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self {
                running,
                ..Self::default()
            }),
            Err(e) => Err(error(e)),
        }
    }

    fn save(&self, bundle: &Path) -> Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(bundle).map_err(error)?;
        serde_json::to_writer(&mut file, self).map_err(|e| e.to_string())?;
        file.persist(bundle.join("monitor.json"))
            .map_err(|e| error(e.error))?;
        Ok(())
    }

    fn retry(self, job: bool, policy: &str, code: i32) -> bool {
        self.running && !job && should_restart(policy, code, self.attempts)
    }
}

impl Instance {
    fn reset_monitor(&self, intent: Intent) {
        let mut state = self.monitor.lock().unwrap();
        if let Some(handle) = state.observer.take() {
            handle.abort()
        }
        state.restarting = false;
        state.health = if intent.running && Check::from(self).is_some() {
            "starting"
        } else {
            ""
        };
        state.restarts = intent.restarts;
        state.generation += 1;
    }

    // Serialized by control. Publish the stop before signalling the task or
    // cancelling a pending restart, so recovery cannot revive a stopped app.
    pub(super) fn cancel_monitor(&self) -> Result<()> {
        let intent = Intent {
            restarts: self.monitor.lock().unwrap().restarts,
            ..Intent::default()
        };
        intent.save(&self.bundle)?;
        self.reset_monitor(intent);
        Ok(())
    }

    pub(super) async fn start_monitored(self: &Arc<Self>) -> Result<()> {
        let status = self.task.inspect();
        let intent = {
            let state = self.monitor.lock().unwrap();
            if status.running && state.observer.is_some() {
                return Ok(());
            }
            Intent {
                running: true,
                attempts: 0,
                restarts: state
                    .restarts
                    .saturating_add(u64::from(status.exit_code.is_some())),
            }
        };
        intent.save(&self.bundle)?;
        self.reset_monitor(intent);
        match self.task.start().await {
            Ok(status) => {
                self.observe(intent, &status);
                Ok(())
            }
            Err(e) => {
                self.cancel_monitor()?;
                Err(e)
            }
        }
    }

    pub(super) fn recover_monitor(self: &Arc<Self>, status: &crate::task::Status) -> Result<()> {
        let intent = Intent::load(&self.bundle, status.running)?;
        self.reset_monitor(intent);
        if intent.running {
            self.observe(intent, status);
        } else if status.running {
            // The previous runtime died after accepting Stop. Finish it in
            // the background, without delaying recovery of other tasks.
            let generation = self.monitor.lock().unwrap().generation;
            let item = self.clone();
            tokio::spawn(async move {
                let _guard = item.control.lock().await;
                if item.monitor.lock().unwrap().generation == generation {
                    item.bump_lifecycle();
                    let grace = item
                        .record
                        .spec
                        .options
                        .get("stop-timeout")
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(10);
                    if let Err(e) = item.task.stop(Duration::from_secs(grace)).await {
                        tracing::warn!(%e, id=%item.id, "Interrupted container stop failed");
                    }
                }
            });
        }
        Ok(())
    }

    fn policy(&self) -> &str {
        self.record
            .spec
            .options
            .get("restart")
            .map_or("no", String::as_str)
    }

    fn observe(self: &Arc<Self>, mut intent: Intent, status: &crate::task::Status) {
        let check = Check::from(self);
        let mut state = self.monitor.lock().unwrap();
        if !status.running {
            if !intent.retry(
                self.record.job,
                self.policy(),
                status.exit_code.unwrap_or(-1),
            ) {
                state.health = "";
                return;
            }
            state.restarting = true;
        }
        let generation = state.generation;
        let item = self.clone();
        state.observer = Some(tokio::spawn(async move {
            loop {
                let started = Instant::now();
                let mut exit = tokio::select! {
                    result=item.task.wait()=>result.unwrap_or(-1),
                    _=item.health_loop(check.as_ref(),generation)=>return,
                };
                if started.elapsed() > Duration::from_secs(60) {
                    intent.attempts = 0;
                }
                loop {
                    {
                        let mut state = item.monitor.lock().unwrap();
                        if state.generation != generation {
                            return;
                        }
                        state.restarting = intent.retry(item.record.job, item.policy(), exit);
                        state.health = if state.restarting && check.is_some() {"starting"} else {""};
                        if !state.restarting {
                            return;
                        }
                    }
                    sleep(Duration::from_millis(100 << intent.attempts.min(8))).await;
                    let _guard = item.control.lock().await;
                    if item.monitor.lock().unwrap().generation != generation {
                        return;
                    }
                    // Reserve the attempt before dispatch. Losing the daemon
                    // during launch must not grant another bounded retry.
                    item.bump_lifecycle();
                    intent.restarts = intent.restarts.saturating_add(1);
                    intent.attempts = intent.attempts.saturating_add(1);
                    if let Err(e) = intent.save(&item.bundle) {
                        tracing::warn!(%e, id=%item.id, "Cannot reserve container restart");
                        item.monitor.lock().unwrap().restarting = false;
                        return;
                    }
                    item.monitor.lock().unwrap().restarts = intent.restarts;
                    match item.task.start().await {
                        Ok(_) => {
                            item.monitor.lock().unwrap().restarting = false;
                            break;
                        }
                        Err(e) => {
                            tracing::warn!(%e, id=%item.id, "Automatic container restart failed");
                            exit = -1;
                        }
                    }
                }
            }
        }).abort_handle());
    }

    async fn health_loop(&self, check: Option<&Check>, generation: u64) {
        let Some(check) = check else {
            return std::future::pending().await;
        };
        let started = Instant::now();
        let mut failures = 0;
        loop {
            sleep(check.interval).await;
            let healthy = self
                .task
                .probe(&check.command, check.timeout)
                .await
                .is_ok_and(|out| out.status.success());
            let mut state = self.monitor.lock().unwrap();
            if state.generation != generation {
                return;
            }
            if healthy {
                state.health = "healthy";
                failures = 0
            } else if started.elapsed() >= check.start || state.health != "starting" {
                failures += 1;
                if failures >= check.retries {
                    state.health = "unhealthy"
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn crash_in_backoff_preserves_operator_stop_and_retry_budget() {
        let dir = tempfile::tempdir().unwrap();
        let load = |running| Intent::load(dir.path(), running).unwrap();
        assert!(!load(false).retry(false, "always", -1));
        assert!(load(true).retry(false, "unless-stopped", -1));
        let retrying = Intent {
            running: true,
            attempts: 2,
            restarts: 4,
        };
        retrying.save(dir.path()).unwrap();
        let recovered = load(false);
        assert_eq!(recovered, retrying);
        assert!(recovered.retry(false, "always", 0));
        assert!(recovered.retry(false, "on-failure:3", 1));
        assert!(!recovered.retry(false, "on-failure:2", 1));
        assert!(!recovered.retry(true, "always", 1));
        Intent::default().save(dir.path()).unwrap();
        assert!(!load(true).retry(false, "always", -1));
        fs::write(dir.path().join("monitor.json"), b"bad").unwrap();
        assert!(Intent::load(dir.path(), true).is_err());
    }

    #[test]
    fn successful_jobs_and_bounded_retries() {
        assert!(!should_restart("on-failure", 0, 0));
        assert!(should_restart("on-failure:2", 1, 1));
        assert!(!should_restart("on-failure:2", 1, 2));
        assert!(should_restart("unless-stopped", 0, 10));
        assert_eq!(duration("2m1.5s"), Some(Duration::from_millis(121500)));
    }
}
