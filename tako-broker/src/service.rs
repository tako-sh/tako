//! A server agent keeps participating in the control plane even with no
//! broker. No cloud connection or JetStream operation is in the Raft loop.
use crate::{
    Bus, Result,
    control::{Controller, Phase, Placement},
    process::Executor,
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
pub type Members = Arc<dyn Fn() -> PeerMap + Send + Sync>;
const CONTROL: u16 = 9851;
const MAX_FRAME: usize = 512 * 1024;

pub fn node_id(device: &str) -> Result<u64> {
    let id = u64::from_str_radix(device.get(..16).ok_or("short server id")?, 16)?;
    if id == 0 {
        return Err("reserved Raft id".into());
    }
    Ok(id)
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Status {
    pub phase: Phase,
    pub generation: u64,
    pub hosts: Vec<u64>,
    pub voters: Vec<u64>,
    pub learners: Vec<u64>,
    pub leader: Option<u64>,
    pub online: bool,
    /// Only sampled for management calls. Every stream has its own quorum.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe_replicas: Option<usize>,
    pub error: Option<String>,
}
#[derive(Clone)]
pub struct Broker {
    status: Arc<RwLock<Status>>,
    pub bus: Bus,
    requested: Arc<AtomicBool>,
    stop: watch::Sender<bool>,
}
impl Default for Broker {
    fn default() -> Self {
        Self {
            status: Arc::new(RwLock::new(Status {
                phase: Phase::Absent,
                generation: 0,
                hosts: vec![],
                voters: vec![],
                learners: vec![],
                leader: None,
                online: false,
                probe_replicas: None,
                error: None,
            })),
            bus: Bus::default(),
            requested: Default::default(),
            stop: watch::channel(false).0,
        }
    }
}

#[derive(Serialize, Deserialize)]
enum Frame {
    Raft(Vec<u8>),
    Create,
    Activate(u64),
}
enum Event {
    Incoming(u64, Frame),
    Delivered(u64, bool, bool),
}
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Work {
    pub plan: Placement,
    pub peers: PeerMap,
}
#[derive(Default)]
pub(crate) struct Observed {
    pub generation: Option<u64>,
    pub error: Option<String>,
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
        let mut s = self.status.read().clone();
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
    pub fn request(&self) {
        self.requested.store(true, Ordering::Release);
    }
    pub async fn ensure(&self) -> Result<Status> {
        self.request();
        for _ in 0..150 {
            let status = self.status();
            if status.online {
                return Ok(status);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Err(self
            .status()
            .error
            .unwrap_or_else(|| "broker not ready; check tako broker status".into())
            .into())
    }
    pub fn stop(&self) {
        self.stop.send_replace(true);
        self.bus.pause();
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
        let startup = Startup {
            root,
            network,
            id,
            ip,
            seed,
            members,
        };
        self.stop.send_replace(false);
        match lease.try_lock() {
            Ok(()) => self.start_owned(startup, lease),
            Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
            Err(std::fs::TryLockError::WouldBlock) => {
                self.status.write().error = Some("waiting for previous broker owner".into());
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
                            broker.status.write().error = Some(error.to_string());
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
        let controller = Controller::open(&root.join("state.redb"), &network, id, seed)?;
        let (tx, rx) = mpsc::channel(512);
        let (work, latest) = watch::channel(None);
        let observed = Arc::new(RwLock::new(Observed::default()));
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
        let agent = Agent {
            controller,
            _lease: lease.clone(),
            members,
            tx,
            rx,
            work,
            observed: observed.clone(),
            id,
            ip,
        };
        let bus = self.bus.clone();
        let mut done = self.stop.subscribe();
        let mut latest = latest;
        // Linux's parent-death signal tracks the spawning *thread*. An idle
        // Tokio blocking worker can retire while its broker is still healthy.
        let runtime = tokio::runtime::Handle::current();
        std::thread::Builder::new()
            .name("tako-broker".to_owned())
            .spawn(move || {
                let _lease = lease;
                let mut executor = Executor::new(root, network, id, ip, bus);
                runtime.block_on(async move {
                    loop {
                        tokio::select! {
                            _=done.changed()=>break,
                            changed=latest.changed()=>if changed.is_err(){break},
                            _=tokio::time::sleep(Duration::from_secs(1))=>{}
                        }
                        let Some(work) = latest.borrow_and_update().clone() else {
                            continue;
                        };
                        let state = executor.reconcile(&work);
                        *observed.write() = match state {
                            Ok(generation) => Observed {
                                generation,
                                error: None,
                            },
                            Err(error) => Observed {
                                generation: None,
                                error: Some(error.to_string()),
                            },
                        };
                    }
                })
            })?;
        let mut stop = self.stop.subscribe();
        tokio::spawn(async move {
            tokio::select! {
                _=stop.changed()=>{},
                result=agent.run(&service)=>if let Err(error)=result{
                    tracing::error!(%error,"Broker control stopped");
                    service.stop();
                    service.status.write().error=Some(error.to_string());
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
    work: watch::Sender<Option<Work>>,
    observed: Arc<RwLock<Observed>>,
    id: u64,
    ip: IpAddr,
}
impl Agent {
    async fn run(mut self, service: &Broker) -> Result<()> {
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut rounds = 0;
        loop {
            let mut reconcile = false;
            let c = &mut self.controller;
            tokio::select! {
                _=tick.tick()=>{
                    c.tick();
                    rounds+=1;
                    reconcile=rounds%5==1;
                }
                event=self.rx.recv()=>match event{
                    Some(Event::Incoming(from,Frame::Raft(bytes)))=>{
                        let Ok(msg)=Message::parse_from_bytes(&bytes) else{continue};
                        if msg.from!=from||msg.to!=self.id||msg.term==0{continue}
                        if let Err(error)=c.receive(msg){tracing::debug!(%error,"Ignoring stale control message");}
                    }
                    Some(Event::Incoming(_,Frame::Create))=>service.request(),
                    Some(Event::Incoming(id,Frame::Activate(g)))=>{
                        if c.is_leader(){let _=c.activate(id,g);}
                    }
                    Some(Event::Delivered(id,snap,ok))=>{
                        if snap{c.report_snapshot(id,ok);}
                        if !ok{c.unreachable(id);}
                    }
                    None=>break
                }
            }
            let mut peers = (self.members)();
            let admitted = peers.get(&self.id) == Some(&self.ip);
            if !admitted {
                peers.clear();
            }
            let mut outbound = vec![];
            if reconcile && admitted {
                let confirmed = self.observed.read().generation;
                if c.is_leader() {
                    c.reconcile(&peers.keys().copied().collect::<Vec<_>>())?;
                    if service.requested.load(Ordering::Acquire) {
                        let _ = c.create();
                    }
                    if let Some(g) = confirmed {
                        let _ = c.activate(self.id, g);
                    }
                    let _ = c.expand();
                } else if c.leader() != 0 {
                    if service.requested.load(Ordering::Acquire) {
                        outbound.push((c.leader(), Frame::Create, false));
                    }
                    if let Some(g) = confirmed {
                        outbound.push((c.leader(), Frame::Activate(g), false));
                    }
                }
            }
            for msg in c.ready()? {
                outbound.push((
                    msg.to,
                    Frame::Raft(msg.write_to_bytes()?),
                    msg.has_snapshot(),
                ));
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
            let plan = c.placement().clone();
            if plan.phase == Phase::Serving {
                service.requested.store(false, Ordering::Release);
            }
            let members = c.members()?;
            *service.status.write() = Status {
                phase: plan.phase,
                generation: plan.generation,
                hosts: plan.hosts.clone(),
                voters: members.voters,
                learners: members.learners,
                leader: (c.leader() != 0).then(|| c.leader()),
                online: false,
                probe_replicas: None,
                error: self.observed.read().error.clone(),
            };
            let next = Some(Work { plan, peers });
            self.work.send_if_modified(|w| {
                if *w == next {
                    false
                } else {
                    *w = next;
                    true
                }
            });
        }
        Ok(())
    }
}

async fn send(src: IpAddr, dst: IpAddr, frame: &Frame) -> Result<()> {
    let bytes = serde_json::to_vec(frame)?;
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
    conn.write_all(&bytes).await?;
    if conn.read_u8().await? != 1 {
        return Err("peer did not accept control message".into());
    }
    Ok(())
}

async fn listen(ip: IpAddr, members: Members, tx: mpsc::Sender<Event>) -> Result<()> {
    let listener = TcpListener::bind(SocketAddr::new(ip, CONTROL)).await?;
    let permits = Arc::new(tokio::sync::Semaphore::new(64));
    loop {
        let (mut stream, peer) = listener.accept().await?;
        let Some((&from, _)) = (members)()
            .iter()
            .find(|(_, addr)| **addr == peer.ip() && peer.ip() != ip)
        else {
            continue;
        };
        let Ok(permit) = permits.clone().try_acquire_owned() else {
            continue;
        };
        let tx = tx.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let _ = timeout(Duration::from_secs(2), async {
                let len = stream.read_u32().await? as usize;
                if len > MAX_FRAME {
                    return Err("control message too large".into());
                }
                let mut data = vec![0; len];
                stream.read_exact(&mut data).await?;
                tx.send(Event::Incoming(from, serde_json::from_slice(&data)?))
                    .await?;
                stream.write_u8(1).await?;
                Ok::<_, crate::Error>(())
            })
            .await;
        });
    }
}
