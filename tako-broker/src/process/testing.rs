//! Real JetStream processes with production configuration and private test
//! directories. Only tests can remove the synchronous write policy.
use super::*;
use crate::stream::Stream;

pub struct Cluster {
    root: PathBuf,
    hosts: Vec<(IpAddr, String, Option<Server>)>,
    token: String,
}

impl Cluster {
    pub fn new(root: &Path, subnet: u8, replicas: u8) -> Self {
        assert!(matches!(replicas, 1 | 3));
        let ips: Vec<_> = (1..=replicas)
            .map(|i| IpAddr::from([127, 73, subnet, i]))
            .collect();
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).unwrap();
        let token = hex::encode(bytes);
        let hosts = ips
            .iter()
            .map(|&ip| {
                let mut conf = config(
                    &format!("test-{}", ip),
                    SocketAddr::new(ip, PRIMARY_PORTS.client),
                    &token,
                    replicas.into(),
                );
                assert!(conf.contains("    sync_interval: always\n"));
                if replicas > 1 {
                    conf.push_str(
                        &cluster_config(
                            "test",
                            ip,
                            PRIMARY_PORTS.route,
                            &token,
                            ips.iter().copied().filter(|&other| other != ip),
                        )
                        .unwrap(),
                    );
                }
                (ip, conf, None)
            })
            .collect();
        Self {
            root: root.to_owned(),
            hosts,
            token,
        }
    }

    /// Leave room for exactly one initial workflow stream, with no growth.
    pub fn with_full_workflow_account(mut self) -> Self {
        assert_eq!(self.hosts.len(), 1);
        let config = &mut self.hosts[0].1;
        assert!(config.contains("max_file: 8GB"));
        *config = config.replace("max_file: 8GB", "max_file: 8MB");
        self
    }

    pub fn with_default_sync(mut self) -> Self {
        for (_, conf, _) in &mut self.hosts {
            *conf = conf.replace("    sync_interval: always\n", "");
        }
        self
    }

    pub fn start(&mut self) {
        for (id, (_, conf, server)) in self.hosts.iter_mut().enumerate() {
            if server.is_none() {
                *server = Some(start(&self.root.join(id.to_string()), conf).unwrap());
            }
        }
    }

    /// Simulate a crash, bypassing the normal SIGTERM shutdown.
    pub fn kill(&mut self, id: usize) {
        let mut server = self.hosts[id].2.take().expect("running broker");
        server.0.kill().unwrap();
        server.0.wait().unwrap();
    }

    pub fn connect(&self, id: usize) -> Bus {
        let bus = Bus::default();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match bus.connect(
                vec![url(self.hosts[id].0, PRIMARY_PORTS.client)],
                self.token.clone(),
                self.hosts.len(),
            ) {
                Ok(_) => return bus,
                Err(e) if Instant::now() >= deadline => panic!("broker failed to start: {e}"),
                _ => thread::sleep(Duration::from_millis(100)),
            }
        }
    }

    /// Wait for an election, never retry a user transition after an uncertain ack.
    pub fn leader(&self, bus: &Bus, stream: &Stream, count: usize) -> usize {
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            if let Ok(info) = bus.inspect(stream.name()) {
                if self.hosts.len() == 1 {
                    return 0;
                }
                let current = info["cluster"]["replicas"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|v| v["current"] == true && v["offline"] != true)
                    .count();
                if current + 1 >= count
                    && let Some(name) = info["cluster"]["leader"].as_str()
                {
                    return self
                        .hosts
                        .iter()
                        .position(|(ip, _, _)| name == format!("test-{ip}"))
                        .unwrap();
                }
            }
            assert!(Instant::now() < deadline, "no quorum for {}", stream.name());
            thread::sleep(Duration::from_millis(150));
        }
    }
}

#[test]
#[ignore = "requires nats-server in PATH"]
fn kv_exhaustion_retains_acknowledged_keys() {
    let root = tempfile::tempdir().unwrap();
    let mut cluster = Cluster::new(root.path(), 5, 1);
    // Limit just the KV account. Other accounts must
    // remain writable when KV cannot reserve a second block.
    let conf = &mut cluster.hosts[0].1;
    *conf = conf.replace("max_file: 6GB", "max_file: 9MB");
    cluster.start();
    let bus = cluster.connect(0);
    let workflow = bus.workflows("orders/production");
    workflow.ensure().unwrap();
    let kv = bus.namespace("full");
    kv.ensure().unwrap();
    let mut written = 0;
    for n in 0..160u8 {
        match kv.append(&format!("key{n}"), vec![n; 64 * 1024], None, None) {
            Ok(_) => written += 1,
            Err(e) => {
                assert!(e.is::<crate::stream::Rejected>(), "unexpected error {e}");
                break;
            }
        }
    }
    assert!((120..=128).contains(&written), "wrote {written} records");
    // Replacing an existing key must fail without evicting its old value.
    let error = kv
        .append("key0", vec![255; 256 * 1024], None, None)
        .unwrap_err();
    assert!(
        error.is::<crate::stream::Rejected>(),
        "unexpected error {error}"
    );
    assert_eq!(kv.last("key0").unwrap().unwrap().bytes, vec![0; 64 * 1024]);
    assert_eq!(
        bus.inspect(kv.name()).unwrap()["state"]["messages"],
        written
    );
    let checkpoint = vec![42; 64 * 1024];
    workflow
        .append("commit", checkpoint.clone(), Some(0), None)
        .unwrap();
    cluster.kill(0);
    cluster.start();
    let recovered = cluster.connect(0);
    assert_eq!(
        recovered
            .workflows("orders/production")
            .last("commit")
            .unwrap()
            .unwrap()
            .bytes,
        checkpoint
    );
    let kv = recovered.namespace("full");
    for n in 0..written {
        assert_eq!(
            kv.last(&format!("key{n}")).unwrap().unwrap().bytes,
            vec![n; 64 * 1024]
        );
    }
    assert!(kv.last(&format!("key{written}")).unwrap().is_none());
}
