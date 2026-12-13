use std::collections::{BTreeMap, BTreeSet};

use iroh::EndpointId;

use crate::protocol::PRESENCE;

pub(crate) const TTL: u64 = (PRESENCE / 1000) as u64;

/// Remote observations only. Callers pass the signer and original time of a verified Live notice.
#[derive(Default)]
pub(crate) struct Presence(BTreeMap<EndpointId, Observation>);

#[derive(Default)]
struct Observation {
    latest: Option<u64>,
    pending: BTreeSet<u64>,
}

impl Observation {
    fn confirmed(&self, now: u64) -> bool {
        self.latest.is_some_and(|stamp| fresh(stamp, now))
            || self
                .pending
                .range(..=now)
                .next_back()
                .is_some_and(|&stamp| fresh(stamp, now))
    }
}

fn fresh(stamp: u64, now: u64) -> bool {
    stamp <= now && now - stamp < TTL
}

impl Presence {
    pub(crate) fn observe(&mut self, signer: EndpointId, stamp: u64, now: u64) -> bool {
        if stamp > now {
            // The wire verifier already bounds skew. Wait for the original signed time,
            // without replacing a currently valid observation from the same signer.
            self.0.entry(signer).or_default().pending.insert(stamp);
            return false;
        }
        if !fresh(stamp, now) {
            return false;
        }
        let observation = self.0.entry(signer).or_default();
        let changed = !observation.confirmed(now);
        observation.latest = observation
            .latest
            .filter(|&old| fresh(old, now))
            .max(Some(stamp));
        changed
    }

    pub(crate) fn count(&self, now: u64) -> usize {
        self.0.values().filter(|entry| entry.confirmed(now)).count()
    }

    pub(crate) fn advance(&mut self, now: u64) -> bool {
        let mut changed = false;
        self.0.retain(|_, entry| {
            if entry.latest.is_some_and(|stamp| !fresh(stamp, now)) {
                entry.latest = None;
                changed = true;
            }
            while let Some(&stamp) = entry.pending.first().filter(|&&stamp| stamp <= now) {
                entry.pending.pop_first();
                changed = true;
                if fresh(stamp, now) {
                    entry.latest = entry.latest.max(Some(stamp));
                }
            }
            entry.latest.is_some() || !entry.pending.is_empty()
        });
        changed
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[allow(
        dead_code,
        reason = "The browser schedules updates; native snapshots are polled"
    )]
    pub(crate) fn next_change(&self) -> Option<u64> {
        self.0
            .values()
            .flat_map(|entry| {
                entry
                    .latest
                    .map(|stamp| stamp + TTL)
                    .into_iter()
                    .chain(entry.pending.first().copied())
            })
            .min()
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
        assert_eq!(presence.count(1000), 0);
        assert!(presence.observe(first, 1000, 1000));
        assert!(!presence.observe(first, 1000, 1040));
        assert_eq!(presence.next_change(), Some(1090));

        assert!(!presence.observe(first, 1020, 1040));
        assert!(!presence.observe(first, 1010, 1045));
        assert_eq!(presence.next_change(), Some(1110));
        assert!(presence.observe(second, 1050, 1050));

        assert_eq!(presence.count(1109), 2);
        assert!(!presence.advance(1109));
        assert_eq!(presence.count(1110), 1);
        assert!(presence.advance(1110));
        assert_eq!(presence.next_change(), Some(1140));
        assert_eq!(presence.count(1139), 1);
        assert_eq!(presence.count(1140), 0);
        assert!(presence.advance(1140));
        assert!(presence.is_empty());
    }

    #[test]
    fn skewed_notices_activate_without_replay_and_expire_at_signed_deadlines() {
        let mut presence = Presence::default();
        let signer = SecretKey::from_bytes(&[1; 32]).public();

        assert!(!presence.observe(signer, 1002, 1000));
        assert!(!presence.observe(signer, 1002, 1001));
        assert!(!presence.observe(signer, 1004, 1001));
        assert_eq!(presence.next_change(), Some(1002));
        assert!(!presence.advance(1001));
        assert_eq!(presence.count(1001), 0);
        assert_eq!(presence.count(1002), 1);
        assert!(presence.advance(1002));
        assert_eq!(presence.next_change(), Some(1004));

        assert_eq!(presence.count(1004), 1);
        assert!(presence.advance(1004));
        assert_eq!(presence.count(1092), 1);
        assert_eq!(presence.next_change(), Some(1094));
        assert_eq!(presence.count(1093), 1);
        assert!(presence.advance(1094));
        assert_eq!(presence.count(1094), 0);
        assert!(presence.is_empty());
    }
}
