use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use tako_network::{ServiceTarget, services::MAX_SERVICES};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalServices {
    pub observed_at: u64,
    pub apps: BTreeSet<ServiceTarget>,
    /// Local Raft view for native DNS only. IPs are always derived from
    /// enforced membership. Broker hosts never enter application leases.
    pub brokers: BTreeMap<String, Vec<u64>>,
}

impl LocalServices {
    pub fn validate(&self, now: u64) -> Result<(), &'static str> {
        if self.observed_at > now || now - self.observed_at >= 15 || self.apps.len() > MAX_SERVICES
        {
            return Err("stale or oversized local service export");
        }
        for (host, ids) in &self.brokers {
            if !tako_network::services::broker_hostname(host)
                || !matches!(ids.len(), 1 | 3)
                || ids.contains(&0)
                || ids.windows(2).any(|pair| pair[0] >= pair[1])
            {
                return Err("invalid broker placement");
            }
        }
        Ok(())
    }
}
