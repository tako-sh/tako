//! A server agent keeps participating in the control plane even with no
//! broker. No cloud connection or JetStream operation is in the Raft loop.
use crate::{
    Bus, Result,
    control::{BrokerId, Controller, PRIMARY, Phase, Placement},
    process::{Action, Executor, PRIMARY_PORTS, Ports},
};
use parking_lot::RwLock;
use protobuf::Message as _;
use raft::eraftpb::Message;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpSocket},
    sync::{mpsc, watch},
    time::timeout,
};

pub type PeerMap = BTreeMap<u64, IpAddr>;
#[derive(Default, Clone)]
pub struct Membership {
    pub peers: PeerMap,
    /// Only explicit revocations in the verified registry permit removal.
    pub revoked: std::collections::BTreeSet<u64>,
}
impl From<PeerMap> for Membership {
    fn from(peers: PeerMap) -> Self {
        Self {
            peers,
            ..Default::default()
        }
    }
}
pub type Members = Arc<dyn Fn() -> Membership + Send + Sync>;
const CONTROL: u16 = 9851;
// Compacted control snapshots include base64 and placement credentials.
// A snapshot contains up to 8 MiB of sealed records plus placements,
// claims and Raft framing. The protobuf is base64 encoded on the wire.
const MAX_FRAME: usize = 16 * 1024 * 1024;
const MAX_ORDINARY: usize = 512 * 1024;

#[derive(Clone, Serialize, Deserialize)]
pub struct Status {
    pub hostname: String,
    pub phase: Phase,
    pub generation: u64,
    pub hosts: Vec<u64>,
    pub voters: Vec<u64>,
    pub changing_voters: bool,
    pub protected_source: Option<u64>,
    pub learners: Vec<u64>,
    pub leader: Option<u64>,
    pub online: bool,
    /// Only sampled for management calls. Every stream has its own quorum.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe_replicas: Option<usize>,
    pub error: Option<String>,
}

impl Status {
    fn provisioning(&self) -> bool {
        self.error.is_none() && matches!(self.phase, Phase::Starting | Phase::Expanding)
    }
}

#[derive(Clone)]
pub struct Broker {
    status: Arc<RwLock<Status>>,
    pub bus: Bus,
    requested: Arc<AtomicBool>,
    observed: Arc<RwLock<Observed>>,
    ports: Ports,
}
impl Broker {
    fn new(name: Option<&str>, ports: Ports) -> Self {
        let hostname = match name {
            None => "broker.tako".to_owned(),
            Some(name) => format!("broker-{name}.tako"),
        };
        Self {
            status: Arc::new(RwLock::new(Status {
                hostname,
                phase: Phase::Absent,
                generation: 0,
                hosts: vec![],
                voters: vec![],
                changing_voters: false,
                protected_source: None,
                learners: vec![],
                leader: None,
                online: false,
                probe_replicas: None,
                error: None,
            })),
            bus: Bus::default(),
            requested: Default::default(),
            observed: Default::default(),
            ports,
        }
    }
}

/// One network membership log supervises all admitted brokers. Allocate
/// handles before startup so KV and workflow bindings survive reconnects.
#[derive(Clone)]
pub struct Brokers {
    reports: crate::catalog::Reports,
    directory: crate::database::Directory,
    writer: crate::decisions::Writer,
    pub rollouts: crate::rollout::Rollouts,
    admitted: Arc<BTreeMap<BrokerId, Broker>>,
    stop: watch::Sender<bool>,
    progress: Arc<RwLock<Option<std::time::Instant>>>,
}

impl Default for Brokers {
    fn default() -> Self {
        // Workspace policy: one logical broker, independent of replica count.
        // Only these listeners are reserved by the native network helper.
        Self::with_slots([(PRIMARY, None, PRIMARY_PORTS)])
    }
}

impl Brokers {
    fn with_slots(
        slots: impl IntoIterator<Item = (BrokerId, Option<&'static str>, Ports)>,
    ) -> Self {
        let admitted = slots
            .into_iter()
            .map(|(id, name, ports)| (id, Broker::new(name, ports)))
            .collect();
        Self {
            reports: Default::default(),
            directory: Default::default(),
            writer: Default::default(),
            rollouts: Default::default(),
            admitted: Arc::new(admitted),
            stop: watch::channel(false).0,
            progress: Default::default(),
        }
    }

    /// A complete local snapshot. Publication runs on the control channel
    /// independently of whether anyone has created a JetStream broker.
    pub fn publish_releases(&self, local: crate::Inventory) -> Result<()> {
        self.reports.set(local)
    }

    pub async fn confirm(&self, decision: crate::Decision) -> Result<()> {
        // The private caller has a six-second read deadline. A slow replica
        // probe must not start a removal after that caller has given up.
        timeout(Duration::from_secs(5), async {
            if let crate::Decision::Retire(target) = decision {
                for broker in self.admitted.values() {
                    let status = broker.status();
                    if status.phase == Phase::Serving
                        && status.hosts.contains(&target)
                        && !broker.replicas_ready(&status, Some(target)).await
                    {
                        return Err("surviving JetStream replicas are not current".into());
                    }
                }
            }
            self.writer.confirm(decision).await
        })
        .await
        .map_err(|_| "could not confirm the directory change with a quorum")?
    }

    /// Only the local, authenticated network writer reads this projection.
    pub fn records_since(
        &self,
        index: u64,
    ) -> Option<(u64, Arc<Vec<tako_network::shared::SharedRecord>>)> {
        self.writer.since(index)
    }

    pub fn take_reservation(
        &self,
        name: &str,
        generation: &str,
        engine: tako_core::DatabaseEngine,
    ) -> bool {
        self.directory.take_reservation(name, generation, engine)
    }

    pub async fn reserve_database(
        &self,
        name: String,
        vacant_revision: u64,
        generation: String,
        engine: tako_core::DatabaseEngine,
    ) -> Result<String> {
        tako_core::validate_database_name(&name)?;
        tako_core::validate_database_generation(&generation)?;
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).map_err(|e| e.to_string())?;
        self.directory
            .reserve(crate::database::Reservation {
                name,
                vacant_revision,
                generation,
                engine,
                nonce,
            })
            .await
    }

    pub fn release_replicas(&self, app: &str) -> Vec<tako_core::ReleaseReplica> {
        self.reports.deployment(app)
    }

    pub fn primary(&self) -> &Broker {
        &self.admitted[&PRIMARY]
    }

    /// The network agent resolves these Raft IDs against the current verified
    /// membership. Never publish an absent or partially migrated generation.
    pub fn dns_placements(&self) -> BTreeMap<String, Vec<u64>> {
        self.admitted
            .values()
            .map(Broker::status)
            .filter(|s| s.online)
            .map(|s| (s.hostname, s.hosts))
            .collect()
    }

    fn set_error(&self, message: String) {
        for broker in self.admitted.values() {
            broker.status.write().error = Some(message.clone());
        }
    }
}

#[derive(Serialize, Deserialize)]
enum Frame {
    Raft(#[serde(with = "crate::binary")] Vec<u8>),
    Report(crate::catalog::Snapshot),
    Reserve(crate::database::Reservation),
    Decide(crate::Decision),
    Rollout(crate::rollout::Report),
    Broker(BrokerId, Difference),
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
enum Difference {
    Needed,
    Ready(u64),
}

impl Placement {
    fn difference(&self, node: u64, requested: bool, ready: Option<u64>) -> Option<Difference> {
        if self.phase == Phase::Absent {
            return requested.then_some(Difference::Needed);
        }
        (node == self.source
            && ready == Some(self.revision)
            && (self.phase != Phase::Serving || !self.retiring.is_empty()))
        .then_some(Difference::Ready(self.revision))
    }
}

enum Event {
    Incoming(u64, Frame, tokio::sync::OwnedSemaphorePermit),
    Delivered(u64, bool, bool),
}
#[derive(Clone)]
pub(crate) struct Work {
    pub plan: Placement,
    pub peers: PeerMap,
    pub route: Option<RouteTarget>,
    pub link_epoch: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RouteTarget {
    generation: u64,
    pub replicas: usize,
    pub addresses: Vec<IpAddr>,
}

impl RouteTarget {
    fn for_placement(plan: &Placement, peers: &PeerMap, admitted: bool) -> Option<Self> {
        (admitted && plan.phase == Phase::Serving).then(|| Self {
            generation: plan.generation,
            replicas: plan.hosts.len(),
            addresses: plan
                .hosts
                .iter()
                .filter_map(|id| peers.get(id).copied())
                .collect(),
        })
    }
}
#[derive(Default, PartialEq, Eq)]
struct Observed {
    target: Option<(u64, Action)>,
    ready_revision: Option<u64>,
    error: Option<String>,
}

impl Observed {
    fn record(
        &mut self,
        server: u64,
        broker: BrokerId,
        plan: &Placement,
        action: Action,
        result: Result<Option<u64>>,
    ) {
        let next = Self {
            target: Some((plan.raft_index, action)),
            ready_revision: result.as_ref().ok().copied().flatten(),
            error: result.err().map(|e| e.to_string()),
        };
        // Keep polling for drift. Only changed outcomes belong in the journal.
        if *self == next {
            return;
        }
        if self.target.is_some() || action != Action::Withdraw || next.error.is_some() {
            tracing::info!(target: "tako::audit", audit = "broker",
                server, broker = broker.0, raft_index = plan.raft_index,
                generation = plan.generation, ?action,
                outcome = if next.error.is_some() { "retry" } else { "applied" },
                "Reconciled broker placement");
        }
        *self = next;
    }
}

struct Startup {
    root: PathBuf,
    network: String,
    id: u64,
    ip: IpAddr,
    seed: bool,
    members: Members,
}

impl Broker {
    pub fn status(&self) -> Status {
        let status = self.status.read();
        let mut s = status.clone();
        s.online = s.phase == Phase::Serving && self.bus.online();
        s
    }
    /// A TCP connection can outlive a quorum. Report the health stream
    /// separately without writing data or creating resources on inspection.
    pub async fn report(&self) -> Status {
        let mut status = self.status();
        if !status.online {
            return status;
        }
        if status.hosts.len() == 1 {
            status.probe_replicas = Some(1);
            return status;
        }
        let bus = self.bus.clone();
        let result = tokio::task::spawn_blocking(move || {
            let probe = bus.workflows("@broker/health");
            bus.inspect(probe.name())
        })
        .await;
        match result {
            Ok(Ok(info)) if info["cluster"]["leader"].is_string() => {
                let followers = info["cluster"]["replicas"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|r| r["current"] == true && r["offline"] != true)
                    .count();
                status.probe_replicas = Some(1 + followers);
            }
            _ => {
                status.probe_replicas = Some(0);
                status.error = Some("JetStream health stream unavailable".into());
            }
        }
        status
    }
    /// Each stream elects its own leader. Verify the entire inventory before
    /// allowing a planned interruption, including the last replica's catch-up.
    pub async fn ready_for_rollout(&self) -> bool {
        let status = self.status();
        if status.error.is_some() {
            return false;
        }
        if status.phase == Phase::Absent {
            return true;
        }
        if !status.online || status.phase != Phase::Serving {
            return false;
        }
        self.replicas_ready(&status, None).await
    }

    async fn replicas_ready(&self, status: &Status, removing: Option<u64>) -> bool {
        let epoch = self.bus.epoch();
        let replicas = status.hosts.len();
        if removing.is_some() && replicas != 3 {
            return false;
        }
        let check = async {
            let bus = self.bus.clone();
            let names = tokio::task::spawn_blocking(move || bus.stream_names()).await??;
            if replicas == 3
                && !names
                    .iter()
                    .any(|n| n == self.bus.workflows("@broker/health").name())
            {
                return Err("missing health stream".into());
            }
            let inspect = |probes: &mut tokio::task::JoinSet<Result<()>>, name: String| {
                let bus = self.bus.clone();
                let hosts = status.hosts.clone();
                probes.spawn_blocking(move || {
                    let info = bus.inspect(&name)?;
                    if replicas == 3 {
                        crate::process::require_replicas(&info, &hosts, removing)?;
                    } else if replicas != 1 || info["config"]["num_replicas"] != 1 {
                        return Err("unexpected replication factor".into());
                    }
                    Ok(())
                });
            };
            let mut names = names.into_iter();
            let mut probes = tokio::task::JoinSet::new();
            for name in names.by_ref().take(8) {
                inspect(&mut probes, name);
            }
            while let Some(result) = probes.join_next().await {
                result??;
                if let Some(name) = names.next() {
                    inspect(&mut probes, name);
                }
            }
            Ok::<_, crate::Error>(())
        };
        check.await.is_ok() && self.bus.epoch() == epoch && self.status.read().hosts == status.hosts
    }

    pub fn request(&self) {
        self.requested.store(true, Ordering::Release);
    }
    pub async fn ensure(&self) -> Result<Status> {
        self.request();
        // Pulling a cold OCI image may take minutes. Keep the usual 15s
        // grace for elections, errors and reconnecting after activation,
        // with a hard cap below the CLI's ten-minute management timeout.
        let start = tokio::time::Instant::now();
        let mut progress = start;
        loop {
            let status = self.status();
            if status.online {
                return Ok(status);
            }
            let now = tokio::time::Instant::now();
            if status.provisioning() {
                progress = now;
            }
            if now - start >= Duration::from_secs(300) || now - progress >= Duration::from_secs(15)
            {
                return Err(status
                    .error
                    .unwrap_or_else(|| "broker not ready; check tako broker status".into())
                    .into());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

impl Brokers {
    /// Independent of quorum. A partition must not restart healthy agents.
    pub fn progressing(&self) -> bool {
        self.progress
            .read()
            .is_none_or(|last| !*self.stop.borrow() && last.elapsed() < Duration::from_secs(10))
    }

    pub fn stop(&self) {
        self.stop.send_replace(true);
        for broker in self.admitted.values() {
            let _status = broker.status.write();
            broker.bus.pause();
        }
        self.reports.clear();
        self.rollouts.publish(None);
    }

    pub fn start(
        &self,
        root: PathBuf,
        network: String,
        id: u64,
        ip: IpAddr,
        seed: bool,
        members: Members,
    ) -> Result<()> {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&root)?;
        // During an upgrade the old primary keeps serving until its
        // successor signals readiness. Waiting inline would deadlock that
        // handshake. Hold a separate lease across both Raft and child exit.
        use std::os::unix::fs::OpenOptionsExt;
        let lease = Arc::new(
            std::fs::OpenOptions::new()
                .mode(0o600)
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(root.join("owner.lock"))?,
        );
        for (slot, broker) in self.admitted.iter() {
            let projects = crate::projects::Projects::new(
                id,
                members.clone(),
                root.join(format!("projects-{}", slot.0)),
            )?;
            broker
                .bus
                .projects
                .set(projects)
                .map_err(|_| "broker already initialized")?;
        }
        let startup = Startup {
            root,
            network,
            id,
            ip,
            seed,
            members,
        };
        self.stop.send_replace(false);
        *self.progress.write() = Some(std::time::Instant::now());
        match lease.try_lock() {
            Ok(()) => self.start_owned(startup, lease),
            Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
            Err(std::fs::TryLockError::WouldBlock) => {
                self.set_error("waiting for previous broker owner".into());
                let broker = self.clone();
                let mut stop = self.stop.subscribe();
                tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            _=stop.changed()=>break,
                            _=tokio::time::sleep(Duration::from_millis(200))=>{}
                        }
                        let result = match lease.try_lock() {
                            Err(std::fs::TryLockError::WouldBlock) => continue,
                            Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
                            Ok(()) => broker.start_owned(startup, lease),
                        };
                        if let Err(error) = result {
                            tracing::error!(%error,"Failed to take over broker");
                            broker.set_error(error.to_string());
                        }
                        break;
                    }
                });
                Ok(())
            }
        }
    }

    fn start_owned(&self, startup: Startup, lease: Arc<std::fs::File>) -> Result<()> {
        let Startup {
            root,
            network,
            id,
            ip,
            seed,
            members,
        } = startup;
        if *self.stop.borrow() {
            return Ok(());
        }
        let controller = Controller::open(&root, &network, id, seed)?;
        let (tx, rx) = mpsc::channel(512);
        let service = self.clone();
        let mut stop = self.stop.subscribe();
        let listener_members = members.clone();
        let listener_tx = tx.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _=stop.changed()=>break,
                    result=listen(ip,listener_members.clone(),listener_tx.clone())=>{
                        if let Err(error)=result{tracing::debug!(%error,"Waiting for broker control interface");}
                    }
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
                if *stop.borrow() {
                    break;
                }
            }
        });
        let mut workers = BTreeMap::new();
        for (&broker_id, broker) in self.admitted.iter() {
            let (work, latest) = watch::channel::<Option<Work>>(None);
            workers.insert(broker_id, work);
            let observed = broker.observed.clone();
            *observed.write() = Observed::default();
            let lease = lease.clone();
            let mut executor = Executor::new(
                &root,
                &network,
                id,
                ip,
                broker_id,
                broker.ports,
                broker.bus.clone(),
            );
            let mut done = self.stop.subscribe();
            let mut latest = latest;
            // Linux's parent-death signal tracks the spawning *thread*. An idle
            // Tokio blocking worker can retire while its broker is still healthy.
            let runtime = tokio::runtime::Handle::current();
            std::thread::Builder::new()
                .name(format!("tako-broker-{}", broker_id.0))
                .spawn(move || {
                    let _lease = lease;

                    runtime.block_on(async move {
                        loop {
                            tokio::select! {
                                _=done.changed()=>break,
                                changed=latest.changed()=>if changed.is_err(){break},
                                _=tokio::time::sleep(Duration::from_secs(1))=>{}
                            }
                            if *done.borrow() {
                                break;
                            }
                            let Some(work) = latest.borrow_and_update().clone() else {
                                continue;
                            };
                            let action = work.action(id, ip);
                            let result = executor.reconcile(&work, action);
                            observed
                                .write()
                                .record(id, broker_id, &work.plan, action, result);
                        }
                    })
                })?;
        }
        let agent = Agent {
            controller,
            _lease: lease,
            members,
            tx,
            rx,
            workers,
            id,
            ip,
        };
        let mut stop = self.stop.subscribe();
        tokio::spawn(async move {
            tokio::select! {
                _=stop.changed()=>{},
                result=agent.run(&service)=>if let Err(error)=result{
                    tracing::error!(%error,"Broker control stopped");
                    service.stop();
                    service.set_error(error.to_string());
                }
            }
        });
        Ok(())
    }
}

struct Agent {
    controller: Controller,
    _lease: Arc<std::fs::File>,
    members: Members,
    tx: mpsc::Sender<Event>,
    rx: mpsc::Receiver<Event>,
    workers: BTreeMap<BrokerId, watch::Sender<Option<Work>>>,
    id: u64,
    ip: IpAddr,
}
impl Agent {
    async fn run(mut self, service: &Brokers) -> Result<()> {
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut rounds = 0;
        let mut votes = crate::rollout::Votes::default();
        let mut report_task: Option<tokio::task::JoinHandle<()>> = None;
        let mut sent_report: Option<(u64, PeerMap, std::time::Instant)> = None;
        loop {
            let mut reconcile = false;
            let mut incoming_report = None;
            let mut broker_report = None;
            let mut reservation = None;
            let mut decision = None;
            let mut rollout = None;
            let c = &mut self.controller;
            tokio::select! {
                _=tick.tick()=>{
                    c.tick();
                    *service.progress.write() = Some(std::time::Instant::now());
                    rounds+=1;
                    reconcile=rounds%5==1;
                }
                event=self.rx.recv()=>match event{
                    Some(Event::Incoming(from,Frame::Raft(bytes), _budget))=>{
                        let Ok(msg)=Message::parse_from_bytes(&bytes) else{continue};
                        if msg.from!=from||msg.to!=self.id||msg.term==0{continue}
                        if let Err(error)=c.receive(msg){tracing::debug!(%error,"Ignoring stale control message");}
                    }
                    Some(Event::Incoming(id, Frame::Broker(broker, difference), _budget)) => {
                        broker_report = Some((id, broker, difference));
                    }
                    Some(Event::Incoming(id, Frame::Rollout(report), _budget)) => {
                        rollout = Some((id, report));
                    }
                    Some(Event::Incoming(id, Frame::Decide(request), _budget)) => {
                        decision = Some((id, request));
                    }
                    Some(Event::Incoming(id, Frame::Reserve(request), _budget)) => {
                        reservation = Some((id, request));
                    }
                    Some(Event::Incoming(id, Frame::Report(update), _budget)) => {
                        incoming_report = Some((id, update));
                    }
                    Some(Event::Delivered(id,snap,ok))=>{
                        if snap{c.report_snapshot(id,ok);}
                        if !ok{c.unreachable(id);}
                    }
                    None=>break
                }
            }
            let Membership { mut peers, revoked } = (self.members)();
            let admitted = peers.get(&self.id) == Some(&self.ip);
            if !admitted {
                peers.clear();
            }
            let mut outbound = vec![];
            if reconcile
                && admitted
                && c.leader() != 0
                && let Some(request) = service.writer.pending()
            {
                if c.is_leader() {
                    decision = Some((self.id, request));
                } else {
                    outbound.push((c.leader(), Frame::Decide(request), false));
                }
            }
            if let Some((from, request)) = decision
                && peers.contains_key(&from)
                && let Err(error) = c.decide(from, request)
            {
                tracing::debug!(%error, "Rejected directory decision");
            }
            if reconcile && admitted {
                if c.is_leader() {
                    c.reconcile(&peers.keys().copied().collect::<Vec<_>>(), &revoked)?;
                }
                for (&id, broker) in service.admitted.iter() {
                    let difference = c.placement(id).difference(
                        self.id,
                        broker.requested.load(Ordering::Acquire),
                        broker.observed.read().ready_revision,
                    );
                    if let Some(difference) = difference {
                        if c.is_leader() {
                            broker_report = Some((self.id, id, difference));
                            break;
                        } else if c.leader() != 0 {
                            outbound.push((c.leader(), Frame::Broker(id, difference), false));
                        }
                    } else if c.is_leader() {
                        let _ = c.expand(id);
                    }
                }
            }
            if let Some((from, id, difference)) = broker_report
                && c.is_leader()
                && peers.contains_key(&from)
                && service.admitted.contains_key(&id)
            {
                // The leader compares the request with its own committed placement.
                // A pending proposal leaves the difference intact for the next tick.
                let _ = match difference {
                    Difference::Needed => c.create(id),
                    Difference::Ready(revision) => c.activate(id, from, revision),
                };
            }
            if reconcile
                && admitted
                && c.leader() != 0
                && let Some(request) = service.directory.pending()
            {
                if c.is_leader() {
                    reservation = Some((self.id, request));
                } else {
                    outbound.push((c.leader(), Frame::Reserve(request), false));
                }
            }
            if let Some((from, request)) = reservation
                && peers.contains_key(&from)
                && let Err(error) = c.reserve_database(from, request)
            {
                tracing::warn!(%error, "Rejected database reservation");
            }
            if reconcile || incoming_report.is_some() {
                service.reports.membership(self.id, &peers, &revoked);
            }
            if let Some((from, report)) = incoming_report {
                service.reports.observe(from, report);
            }
            if reconcile
                && admitted
                && let Some(report) = service.reports.local(c.report_epoch())?
                && report_task.as_ref().is_none_or(|task| task.is_finished())
                && sent_report
                    .as_ref()
                    .is_none_or(|(revision, targets, when)| {
                        *revision != report.revision
                            || *targets != peers
                            || when.elapsed() >= Duration::from_secs(15)
                    })
            {
                let targets = peers
                    .iter()
                    .filter(|(id, _)| **id != self.id)
                    .map(|(_, ip)| *ip)
                    .collect();
                sent_report = Some((report.revision, peers.clone(), std::time::Instant::now()));
                report_task = Some(tokio::spawn(broadcast_report(self.ip, targets, report)));
            }
            if reconcile
                && admitted
                && c.leader() != 0
                && let Some(report) = service.rollouts.take()
            {
                if c.is_leader() {
                    rollout = Some((self.id, report));
                } else {
                    outbound.push((c.leader(), Frame::Rollout(report), false));
                }
            }
            if let Some((from, report)) = rollout
                && admitted
                && c.is_leader()
            {
                c.rollout_report(&mut votes, &peers, from, report)?;
            }
            for msg in c.ready()? {
                outbound.push((
                    msg.to,
                    Frame::Raft(msg.write_to_bytes()?),
                    msg.has_snapshot(),
                ));
            }
            // ready() has durably persisted the committed state before
            // anything becomes visible to management clients.
            if admitted {
                service.directory.resolve(
                    c.databases(),
                    &c.decisions().deleted,
                    self.id,
                    c.applied(),
                );
                service.writer.resolve(c.decisions());
            }
            if reconcile {
                service.rollouts.publish(if admitted {
                    Some(c.rollout_view(&peers)?)
                } else {
                    None
                });
            }
            for (to, frame, snap) in outbound {
                let Some(&destination) = peers.get(&to) else {
                    c.unreachable(to);
                    if snap {
                        c.report_snapshot(to, false)
                    }
                    continue;
                };
                let tx = self.tx.clone();
                let ip = self.ip;
                tokio::spawn(async move {
                    let ok = matches!(
                        timeout(Duration::from_secs(2), send(ip, destination, &frame)).await,
                        Ok(Ok(()))
                    );
                    if snap || !ok {
                        let _ = tx.send(Event::Delivered(to, snap, ok)).await;
                    }
                });
            }
            let members = c.members()?;
            for (&id, broker) in service.admitted.iter() {
                let plan = c.placement(id);
                if plan.phase != Phase::Absent {
                    broker.requested.store(false, Ordering::Release);
                }
                let mut status = broker.status.write();
                if *service.stop.borrow() {
                    return Ok(());
                }
                let source = plan.serving_source();
                let active = source.as_ref().unwrap_or(&plan);
                status.phase = active.phase;
                status.generation = active.generation;
                status.hosts.clone_from(&active.hosts);
                status.voters.clone_from(&members.voters);
                status.changing_voters = !members.voters_outgoing.is_empty();
                status.protected_source = (plan.phase == Phase::Expanding).then_some(plan.source);
                status.learners.clone_from(&members.learners);
                status.leader = (c.leader() != 0).then(|| c.leader());
                status.error.clone_from(&broker.observed.read().error);
                self.workers[&id].send_if_modified(|current| {
                    if current
                        .as_ref()
                        .is_some_and(|work| work.plan == plan && work.peers == peers)
                    {
                        return false;
                    }
                    let active = source.as_ref().unwrap_or(&plan);
                    let route = RouteTarget::for_placement(active, &peers, admitted);
                    // Fence here, independently of how long the executor takes to see this work.
                    let link_epoch = match current {
                        Some(previous) if previous.route == route => previous.link_epoch,
                        _ => broker.bus.fence(),
                    };
                    *current = Some(Work {
                        plan,
                        peers: peers.clone(),
                        route,
                        link_epoch,
                    });
                    true
                });
            }
        }
        Ok(())
    }
}

async fn send(src: IpAddr, dst: IpAddr, frame: &Frame) -> Result<()> {
    let bytes = serde_json::to_vec(frame)?;
    send_bytes(src, dst, &bytes).await
}

async fn broadcast_report(
    src: IpAddr,
    targets: Vec<IpAddr>,
    report: Arc<crate::catalog::Snapshot>,
) {
    if targets.is_empty() {
        return;
    }
    let Ok(bytes) = serde_json::to_vec(&Frame::Report((*report).clone())) else {
        return;
    };
    let bytes = Arc::new(bytes);
    let mut sends = tokio::task::JoinSet::new();
    for dst in targets {
        if sends.len() == 8 {
            let _ = sends.join_next().await;
        }
        let bytes = bytes.clone();
        sends.spawn(async move {
            let _ = timeout(Duration::from_secs(2), send_bytes(src, dst, &bytes)).await;
        });
    }
    while sends.join_next().await.is_some() {}
}

async fn send_bytes(src: IpAddr, dst: IpAddr, bytes: &[u8]) -> Result<()> {
    if bytes.len() > MAX_FRAME {
        return Err("control message too large".into());
    }
    let socket = if src.is_ipv6() {
        TcpSocket::new_v6()?
    } else {
        TcpSocket::new_v4()?
    };
    socket.bind(SocketAddr::new(src, 0))?;
    let mut conn = socket.connect(SocketAddr::new(dst, CONTROL)).await?;
    conn.write_u32(bytes.len() as u32).await?;
    conn.write_all(bytes).await?;
    if conn.read_u8().await? != 1 {
        return Err("peer did not accept control message".into());
    }
    Ok(())
}

async fn listen(ip: IpAddr, members: Members, tx: mpsc::Sender<Event>) -> Result<()> {
    let listener = TcpListener::bind(SocketAddr::new(ip, CONTROL)).await?;
    let permits = Arc::new(tokio::sync::Semaphore::new(64));
    let budget = Arc::new(tokio::sync::Semaphore::new(4 * MAX_FRAME));
    loop {
        let (mut stream, peer) = listener.accept().await?;
        let Some((&from, _)) = (members)()
            .peers
            .iter()
            .find(|(_, addr)| **addr == peer.ip() && peer.ip() != ip)
        else {
            continue;
        };
        let Ok(permit) = permits.clone().try_acquire_owned() else {
            continue;
        };
        let tx = tx.clone();
        let budget = budget.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let _ = timeout(Duration::from_secs(2), async {
                let len = stream.read_u32().await? as usize;
                if len > MAX_FRAME {
                    return Err("control message too large".into());
                }
                let reservation = budget.try_acquire_many_owned(len.max(1024) as u32)?;
                let mut data = vec![0; len];
                stream.read_exact(&mut data).await?;
                let frame = serde_json::from_slice(&data)?;
                match &frame {
                    Frame::Raft(_) | Frame::Decide(crate::Decision::Publish { .. }) => {}
                    Frame::Report(report)
                        if len <= crate::catalog::MAX_REPORT && report.valid() => {}
                    Frame::Report(_) => return Err("invalid deployment report".into()),
                    _ if len > MAX_ORDINARY => return Err("control request too large".into()),
                    _ => {}
                }
                tx.send(Event::Incoming(from, frame, reservation)).await?;
                stream.write_u8(1).await?;
                Ok::<_, crate::Error>(())
            })
            .await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allow_cold_image_pulls_without_hiding_placement_errors() {
        let mut status = Brokers::default().primary().status();
        assert!(!status.provisioning());
        status.phase = Phase::Starting;
        assert!(status.provisioning());
        status.error = Some("image rejected".into());
        assert!(!status.provisioning());
        status.error = None;
        status.phase = Phase::Serving;
        assert!(!status.provisioning());
    }

    #[test]
    fn local_plan_uses_the_current_snapshot_even_when_intermediate_phases_were_missed() {
        let ip = "127.0.0.1".parse().unwrap();
        let mut work = Work {
            plan: Placement::default(),
            peers: [(1, ip), (2, ip), (4, ip)].into(),
            route: None,
            link_epoch: 0,
        };
        assert_eq!(work.action(1, ip), Action::Withdraw);
        assert_eq!(work.action(3, ip), Action::Fence);
        let plan = &mut work.plan;
        plan.source = 1;
        plan.hosts = vec![1, 2, 3];
        plan.phase = Phase::Expanding;
        plan.source_token = Some("test".into());
        assert_eq!(work.action(1, ip), Action::Preflight);
        assert_eq!(work.action(2, ip), Action::Stage);
        work.plan.source_token = None;
        assert_eq!(work.action(1, ip), Action::Migrate);
        assert_eq!(work.action(2, ip), Action::Stage);
        work.plan.phase = Phase::Serving;
        assert_eq!(work.action(2, ip), Action::Serve);
        assert_eq!(work.action(4, ip), Action::Route);
        work.plan.retiring.push(5);
        assert_eq!(work.action(1, ip), Action::Repair);
        work.peers.clear();
        assert_eq!(work.action(1, ip), Action::Fence);
    }

    #[test]
    fn broker_routes_follow_the_serving_generation_and_current_admission() {
        let ip = "127.0.0.1".parse().unwrap();
        let peers = [(1, ip)].into();
        let mut plan = Placement {
            source: 1,
            hosts: vec![1],
            generation: 1,
            phase: Phase::Serving,
            ..Placement::default()
        };
        let original = RouteTarget::for_placement(&plan, &peers, true);
        plan.phase = Phase::Expanding;
        plan.generation += 1;
        plan.hosts = vec![1, 2, 3];
        plan.source_token = Some("old".into());
        let preflight = plan.serving_source().unwrap();
        assert_eq!(
            RouteTarget::for_placement(&preflight, &peers, true),
            original
        );
        assert_eq!(RouteTarget::for_placement(&preflight, &peers, false), None);
        plan.source_token = None;
        assert_eq!(RouteTarget::for_placement(&plan, &peers, true), None);
        plan.phase = Phase::Serving;
        let migrated = RouteTarget::for_placement(&plan, &peers, true).unwrap();
        assert_eq!(migrated.addresses, original.as_ref().unwrap().addresses);
        assert_ne!(Some(migrated), original);
    }

    #[test]
    fn broker_differences_disappear_when_the_committed_snapshot_catches_up() {
        let mut plan = Placement::default();
        assert_eq!(plan.difference(2, false, None), None);
        assert_eq!(plan.difference(2, true, None), Some(Difference::Needed));
        plan.source = 2;
        plan.revision = 7;
        plan.phase = Phase::Expanding;
        assert_eq!(plan.difference(2, true, None), None);
        assert_eq!(plan.difference(1, false, Some(7)), None);
        assert_eq!(plan.difference(2, false, Some(6)), None);
        assert_eq!(
            plan.difference(2, false, Some(7)),
            Some(Difference::Ready(7))
        );
        plan.phase = Phase::Serving;
        assert_eq!(plan.difference(2, true, Some(7)), None);
        plan.retiring.push(3);
        assert_eq!(
            plan.difference(2, false, Some(7)),
            Some(Difference::Ready(7))
        );
    }

    #[test]
    fn workspace_admits_only_the_primary_broker() {
        let brokers = Brokers::default();
        assert_eq!(brokers.primary().status().hostname, "broker.tako");
        assert!(brokers.dns_placements().is_empty());
        assert!(!brokers.admitted.contains_key(&BrokerId(1)));
        assert_eq!(brokers.admitted.len(), 1);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sql_reservations_commit_without_provisioning_jetstream() {
        let root = tempfile::tempdir().unwrap();
        let ip = "127.73.85.1".parse().unwrap();
        let brokers = Brokers::default();
        brokers
            .start(
                root.path().join("broker"),
                "sql".into(),
                1,
                ip,
                true,
                Arc::new(move || PeerMap::from([(1, ip)]).into()),
            )
            .unwrap();
        let engine = tako_core::DatabaseEngine::Sql;
        let reserve =
            |byte| brokers.reserve_database("main".into(), 0, hex::encode([byte; 16]), engine);
        let initial = reserve(1).await.unwrap();
        assert!(brokers.take_reservation("main", &initial, engine));
        assert!(!brokers.take_reservation("main", &initial, engine));
        assert_eq!(reserve(2).await.unwrap(), initial);
        assert!(brokers.take_reservation("main", &initial, engine));
        brokers
            .confirm(crate::decisions::database("main", 1))
            .await
            .unwrap();
        let delete = crate::decisions::database("main", 2);
        brokers.confirm(delete.clone()).await.unwrap();
        assert!(reserve(3).await.is_err());
        let next = brokers
            .reserve_database("main".into(), 2, hex::encode([4; 16]), engine)
            .await
            .unwrap();
        assert_ne!(next, initial);
        brokers.confirm(delete).await.unwrap();
        assert!(brokers.take_reservation("main", &next, engine));
        brokers.confirm(crate::decisions::storage(1)).await.unwrap();
        assert!(brokers.confirm(crate::decisions::storage(2)).await.is_err());
        assert!(!brokers.primary().requested.load(Ordering::Acquire));
        brokers.stop();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires nats-server in PATH"]
    async fn two_brokers_share_membership_but_isolate_data_across_restart() {
        let root = tempfile::tempdir().unwrap();
        let ip = "127.73.12.1".parse().unwrap();
        let extra = BrokerId(1);
        let start = || {
            // A second listener pair exists only in this loopback fixture.
            let brokers = Brokers::with_slots([
                (PRIMARY, None, PRIMARY_PORTS),
                (
                    extra,
                    Some("foo"),
                    Ports {
                        client: 19852,
                        route: 19853,
                    },
                ),
            ]);
            brokers
                .start(
                    root.path().join("broker"),
                    "multi".into(),
                    1,
                    ip,
                    true,
                    Arc::new(move || PeerMap::from([(1, ip)]).into()),
                )
                .unwrap();
            brokers
        };
        let brokers = start();
        let (first, duplicate, second) = tokio::join!(
            brokers.primary().ensure(),
            brokers.primary().ensure(),
            brokers.admitted[&extra].ensure()
        );
        for status in [first, duplicate, second] {
            let status = status.unwrap();
            assert_eq!(status.hosts, [1]);
            assert_eq!(status.generation, 1);
        }
        assert_eq!(
            brokers.dns_placements(),
            BTreeMap::from([
                ("broker.tako".into(), vec![1]),
                ("broker-foo.tako".into(), vec![1])
            ])
        );
        for (&id, broker) in brokers.admitted.iter() {
            let kv = broker.bus.namespace("sessions");
            let workflow = broker.bus.workflows("orders/prod");
            for stream in [kv, workflow] {
                stream.ensure().unwrap();
                assert_eq!(
                    stream
                        .append("record", vec![id.0 as u8], Some(0), None)
                        .unwrap(),
                    1
                );
            }
        }
        brokers.stop();
        let recovered = start();
        for (&id, broker) in recovered.admitted.iter() {
            // No second create. Both placements must come from the same log.
            tokio::time::timeout(Duration::from_secs(15), async {
                while !broker.status().online {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .unwrap();
            for stream in [
                broker.bus.namespace("sessions"),
                broker.bus.workflows("orders/prod"),
            ] {
                assert_eq!(stream.last("record").unwrap().unwrap().bytes, [id.0 as u8]);
            }
        }
        recovered.stop();
    }
}
