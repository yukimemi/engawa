use std::collections::BTreeMap;

use iroh::EndpointId;

use crate::protocol::PRESENCE;

pub(crate) const TTL: u64 = (PRESENCE / 1000) as u64;

/// Remote observations only. Callers pass the signer and original time of a verified Live notice.
#[derive(Default)]
pub(crate) struct Presence(BTreeMap<EndpointId, Observation>);

#[derive(Default)]
struct Observation {
    latest: Option<u64>,
    skewed: BTreeMap<u64, Skewed>,
}

struct Skewed {
    expires: u64,
    next_change: Option<u64>,
}

impl Observation {
    fn confirmed(&self, now: u64) -> bool {
        self.latest.is_some_and(|stamp| fresh(stamp, now))
            || self
                .skewed
                .range(..=now)
                .any(|(_, notice)| now < notice.expires)
    }
}

fn fresh(stamp: u64, now: u64) -> bool {
    stamp <= now && now - stamp < TTL
}

impl Presence {
    pub(crate) fn observe(&mut self, signer: EndpointId, stamp: u64, now: u64) -> bool {
        if stamp > now {
            // Wait for signed time, but never beyond the old clamped presence deadline.
            let expires = now + TTL;
            self.0
                .entry(signer)
                .or_default()
                .skewed
                .entry(stamp)
                .or_insert(Skewed {
                    expires,
                    next_change: (stamp < expires).then_some(stamp),
                });
            return false;
        }
        if !fresh(stamp, now) {
            return false;
        }
        let observation = self.0.entry(signer).or_default();
        if observation.skewed.contains_key(&stamp) {
            return false;
        }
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
            entry.skewed.retain(|&stamp, notice| {
                if notice.next_change.is_some_and(|deadline| deadline <= now) {
                    changed = true;
                    notice.next_change = (now < notice.expires).then_some(notice.expires);
                }
                // Remember expired skewed stamps until even a replay would be too old.
                now.saturating_sub(stamp) < TTL
            });
            entry.latest.is_some() || !entry.skewed.is_empty()
        });
        changed
    }

    #[allow(
        dead_code,
        reason = "The browser schedules updates; native snapshots are polled"
    )]
    pub(crate) fn next_change(&self) -> Option<u64> {
        self.0
            .values()
            .flat_map(|entry| {
                entry.latest.map(|stamp| stamp + TTL).into_iter().chain(
                    entry
                        .skewed
                        .values()
                        .filter_map(|notice| notice.next_change),
                )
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
        assert_eq!(presence.next_change(), None);
    }

    #[test]
    fn skewed_notices_activate_at_signed_time_but_replays_do_not_extend_the_window() {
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
        assert!(!presence.observe(signer, 1004, 1089));
        assert_eq!(presence.next_change(), Some(1090));
        assert!(presence.advance(1090));
        assert_eq!(presence.count(1090), 1);
        assert_eq!(presence.next_change(), Some(1091));
        assert_eq!(presence.count(1091), 0);
        assert!(presence.advance(1091));
        assert!(!presence.observe(signer, 1004, 1092));
        assert_eq!(presence.count(1092), 0);
        assert_eq!(presence.next_change(), None);
    }

    #[test]
    fn notices_at_or_beyond_the_receipt_deadline_never_activate() {
        let mut presence = Presence::default();
        let signer = SecretKey::from_bytes(&[1; 32]).public();

        for stamp in [1090, 1100] {
            assert!(!presence.observe(signer, stamp, 1000));
        }
        assert_eq!(presence.next_change(), None);
        assert!(!presence.advance(1090));
        assert_eq!(presence.count(1090), 0);
        assert!(!presence.observe(signer, 1100, 1099));
        assert!(!presence.advance(1100));
        assert!(!presence.observe(signer, 1100, 1100));
        assert_eq!(presence.count(1100), 0);
    }

    #[test]
    fn the_last_second_before_the_receipt_deadline_can_still_count() {
        let mut presence = Presence::default();
        let signer = SecretKey::from_bytes(&[1; 32]).public();

        assert!(!presence.observe(signer, 1089, 1000));
        assert_eq!(presence.next_change(), Some(1089));
        assert_eq!(presence.count(1088), 0);
        assert!(presence.advance(1089));
        assert_eq!(presence.count(1089), 1);
        assert_eq!(presence.next_change(), Some(1090));
        assert_eq!(presence.count(1090), 0);
        assert!(presence.advance(1090));
        assert_eq!(presence.next_change(), None);
    }
}
