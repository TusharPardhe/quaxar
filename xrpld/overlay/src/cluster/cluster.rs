//! Overlay cluster membership and state.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::SystemTime;

use protocol::{PublicKey, parse_base58_node_public};

use crate::cluster_node::ClusterNode;

#[derive(Debug, Default)]
pub struct Cluster {
    nodes: Mutex<BTreeMap<PublicKey, ClusterNode>>,
}

impl Cluster {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn member(&self, node: PublicKey) -> Option<String> {
        self.nodes
            .lock()
            .expect("cluster lock")
            .get(&node)
            .map(|node| node.name().to_owned())
    }

    pub fn size(&self) -> usize {
        self.nodes.lock().expect("cluster lock").len()
    }

    pub fn update(
        &self,
        identity: PublicKey,
        name: impl Into<String>,
        load_fee: u32,
        report_time: SystemTime,
    ) -> bool {
        let mut nodes = self.nodes.lock().expect("cluster lock");
        let mut name = name.into();
        if let Some(existing) = nodes.get(&identity) {
            if report_time <= existing.report_time() {
                return false;
            }
            if name.is_empty() {
                name = existing.name().to_owned();
            }
        }
        nodes.insert(
            identity,
            ClusterNode::new(identity, name, load_fee, report_time),
        );
        true
    }

    pub fn for_each(&self, mut visitor: impl FnMut(&ClusterNode)) {
        let snapshot = self
            .nodes
            .lock()
            .expect("cluster lock")
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for node in &snapshot {
            visitor(node);
        }
    }

    /// The cluster load fee rippled computes after each `TMCluster`
    /// (`PeerImp::onMessage`): the median `load_fee` of the members that
    /// reported at or after `threshold` (rippled uses now minus 90 s), or 0
    /// when none did. With an even count the upper middle value is used, as
    /// `nth_element(fees.size() / 2)` picks.
    pub fn load_fee_median(&self, threshold: SystemTime) -> u32 {
        let mut fees = Vec::new();
        self.for_each(|node| {
            if node.report_time() >= threshold {
                fees.push(node.load_fee());
            }
        });
        if fees.is_empty() {
            return 0;
        }
        let index = fees.len() / 2;
        *fees.select_nth_unstable(index).1
    }

    pub fn load(&self, entries: &[String]) -> bool {
        for entry in entries {
            let trimmed = entry.trim();
            if trimmed.is_empty() {
                return false;
            }
            let mut parts = trimmed.split_whitespace();
            let Some(identity) = parts.next() else {
                return false;
            };
            let Some(public_key_bytes) = parse_base58_node_public(identity) else {
                return false;
            };
            let Ok(public_key) = PublicKey::from_slice(&public_key_bytes) else {
                return false;
            };
            if self.member(public_key).is_some() {
                continue;
            }
            let name = parts.collect::<Vec<_>>().join(" ");
            self.update(public_key, name, 0, SystemTime::UNIX_EPOCH);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use protocol::{KeyType, SecretKey, derive_public_key};

    use super::Cluster;

    fn key(seed: u8) -> protocol::PublicKey {
        derive_public_key(KeyType::Secp256k1, &SecretKey::from_bytes([seed; 32]))
            .expect("public key")
    }

    #[test]
    fn load_fee_median_uses_fresh_reports_only() {
        let cluster = Cluster::new();
        let now = SystemTime::now();
        let threshold = now - Duration::from_secs(90);
        assert_eq!(cluster.load_fee_median(threshold), 0, "no members");

        cluster.update(key(1), "a", 256, now);
        cluster.update(key(2), "b", 1_024, now - Duration::from_secs(10));
        cluster.update(key(3), "c", 512, now - Duration::from_secs(30));
        cluster.update(key(4), "stale", 9_999, now - Duration::from_secs(91));
        assert_eq!(cluster.load_fee_median(threshold), 512);

        cluster.update(key(5), "d", 2_048, now);
        assert_eq!(
            cluster.load_fee_median(threshold),
            1_024,
            "even count: the upper middle value, as nth_element(size / 2)"
        );

        assert_eq!(
            cluster.load_fee_median(now + Duration::from_secs(1)),
            0,
            "all stale"
        );
    }

    #[test]
    fn cluster_update_ignores_stale_reports() {
        let secret = SecretKey::from_bytes([5u8; 32]);
        let public = derive_public_key(KeyType::Secp256k1, &secret).expect("public key");
        let cluster = Cluster::new();
        let now = SystemTime::now();

        assert!(cluster.update(public, "alpha", 10, now));
        assert!(!cluster.update(public, "beta", 20, now - Duration::from_secs(1)));
        assert_eq!(cluster.member(public), Some("alpha".to_owned()));
    }
}
