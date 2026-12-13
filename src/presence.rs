use std::collections::{BTreeMap, btree_map::Entry};

use iroh::EndpointId;

use crate::protocol::PRESENCE;

pub(crate) const TTL: u64 = (PRESENCE / 1000) as u64;

/// Remote observations only. Callers pass the signer and original time of a verified Live notice.
#[derive(Default)]
pub(crate) struct Presence(BTreeMap<EndpointId, u64>);

fn fresh(stamp: u64, now: u64) -> bool {
    stamp <= now && now - stamp < TTL
}

impl Presence {
    pub(crate) fn observe(&mut self, signer: EndpointId, stamp: u64, now: u64) -> bool {
        if !fresh(stamp, now) {
            return false;
        }
        match self.0.entry(signer) {
            Entry::Vacant(entry) => {
                entry.insert(stamp);
                true
            }
            Entry::Occupied(mut entry) => {
                let old = entry.get_mut();
                let changed = !fresh(*old, now);
                *old = if changed { stamp } else { (*old).max(stamp) };
                changed
            }
        }
    }

    pub(crate) fn count(&self, now: u64) -> usize {
        self.stamps().filter(|&stamp| fresh(stamp, now)).count()
    }

    pub(crate) fn expire(&mut self, now: u64) -> bool {
        let before = self.0.len();
        self.0.retain(|_, stamp| fresh(*stamp, now));
        self.0.len() != before
    }

    pub(crate) fn stamps(&self) -> impl Iterator<Item = u64> + '_ {
        self.0.values().copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::SecretKey;

    #[test]
    fn signed_stamps_control_observation_and_expiry() {
        let mut presence = Presence::default();
        let first = SecretKey::from_bytes(&[1; 32]).public();
        let second = SecretKey::from_bytes(&[2; 32]).public();

        assert!(!presence.observe(first, 910, 1000));
        assert!(!presence.observe(first, 1001, 1000));
        assert_eq!(presence.stamps().next(), None);

        assert!(presence.observe(first, 1000, 1000));
        assert!(!presence.observe(first, 1000, 1040));
        assert!(!presence.observe(first, 1060, 1040));
        assert_eq!(presence.stamps().next(), Some(1000));

        assert!(!presence.observe(first, 1020, 1040));
        assert!(!presence.observe(first, 1010, 1045));
        assert_eq!(presence.stamps().next(), Some(1020));
        assert!(presence.observe(second, 1050, 1050));

        assert_eq!(presence.count(1109), 2);
        assert!(!presence.expire(1109));
        assert_eq!(presence.count(1110), 1);
        assert!(presence.expire(1110));
        assert_eq!(presence.stamps().next(), Some(1050));
        assert_eq!(presence.count(1139), 1);
        assert_eq!(presence.count(1140), 0);
        assert!(presence.expire(1140));
        assert_eq!(presence.stamps().next(), None);
    }
}
