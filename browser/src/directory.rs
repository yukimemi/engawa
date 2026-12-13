use crate::tr;

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use iroh::EndpointId;
use iroh_gossip::TopicId;
use serde::{Serialize, Serializer};

use crate::{
    lobby_wire::{HINT_TTL, MAX_HINT_ROOMS, MAX_ROOM_PEERS, room_topic},
    preferences::{Preferences, Visibility},
    presence::{Presence, TTL},
    protocol::{ROOMS, Room},
    scope::Scope,
};

struct Listing {
    room: Room,
    pinned: bool,
    seen: Option<u64>,
    holding: Option<u64>,
    presence: Presence,
}

pub struct Directory {
    rooms: BTreeMap<TopicId, Listing>,
    hints: BTreeMap<TopicId, Vec<(EndpointId, u64)>>,
}

fn recent(stamp: u64, now: u64) -> bool {
    now.saturating_sub(stamp) < TTL
}

impl Directory {
    pub fn new(scope: &Scope) -> Self {
        let mut rooms = BTreeMap::new();
        for room in scope.default_rooms() {
            rooms.insert(
                room_topic(&room.id).expect("valid built-in topic"),
                Listing {
                    room,
                    pinned: true,
                    seen: None,
                    holding: None,
                    presence: Presence::default(),
                },
            );
        }
        Self {
            rooms,
            hints: BTreeMap::new(),
        }
    }

    pub fn room(&self, topic: TopicId) -> Result<&Room> {
        Ok(&self
            .rooms
            .get(&topic)
            .with_context(|| tr("Room not found", "部屋が見つかりません"))?
            .room)
    }

    pub fn metadata(&mut self, topic: TopicId, room: &Room, pinned: bool) -> bool {
        if room.closed() {
            self.hints.remove(&topic);
            return self.rooms.remove(&topic).is_some();
        }
        if let Some(listing) = self.rooms.get_mut(&topic) {
            listing.pinned |= pinned;
            if listing.room.name == room.name && listing.room.owner == room.owner {
                return false;
            }
            listing.room.clone_from(room);
            return true;
        }
        if !pinned || self.rooms.len() >= ROOMS {
            return false;
        }
        self.rooms.insert(
            topic,
            Listing {
                room: room.clone(),
                pinned: true,
                seen: None,
                holding: None,
                presence: Presence::default(),
            },
        );
        true
    }

    pub fn has_space(&self) -> bool {
        self.rooms.len() < ROOMS || self.rooms.values().any(|l| !l.pinned)
    }

    pub fn select(&mut self, topic: TopicId, room: &Room, now: u64) -> Result<()> {
        if !self.rooms.contains_key(&topic) && self.rooms.len() == ROOMS {
            let oldest = self
                .rooms
                .iter()
                .filter(|(_, l)| !l.pinned)
                .min_by_key(|(_, l)| l.seen)
                .map(|(id, _)| *id)
                .with_context(|| tr("The room directory is full", "部屋の登録上限に達しました"))?;
            self.rooms.remove(&oldest);
            self.hints.remove(&oldest);
        }
        let l = self.rooms.entry(topic).or_insert_with(|| Listing {
            room: room.clone(),
            pinned: false,
            seen: None,
            holding: None,
            presence: Presence::default(),
        });
        l.pinned |= room.history;
        l.seen = Some(now);
        // Reserve hint space for the selected room even when unsolicited notices have
        // filled the directory. Its first advertiser must be able to reach a waiting peer.
        if !self.hints.contains_key(&topic) {
            if self.hints.len() == MAX_HINT_ROOMS {
                let oldest = self
                    .hints
                    .iter()
                    .min_by_key(|(_, peers)| peers.iter().map(|p| p.1).max())
                    .map(|(id, _)| *id)
                    .expect("nonempty hints");
                self.hints.remove(&oldest);
            }
            self.hints.insert(topic, Vec::new());
        }
        Ok(())
    }

    // `room`, `topic` and `stamp` come from one verified notice, never its forwarding hop.
    pub fn observe(
        &mut self,
        topic: TopicId,
        room: Room,
        peer: EndpointId,
        stamp: u64,
        now: u64,
    ) -> bool {
        self.observe_kind(topic, room, peer, stamp, now, true)
    }

    pub fn hold(
        &mut self,
        topic: TopicId,
        room: Room,
        peer: EndpointId,
        stamp: u64,
        now: u64,
    ) -> bool {
        self.observe_kind(topic, room, peer, stamp, now, false)
    }

    fn observe_kind(
        &mut self,
        topic: TopicId,
        room: Room,
        peer: EndpointId,
        stamp: u64,
        now: u64,
        live: bool,
    ) -> bool {
        if !live && (!room.history || room.closed()) {
            return false;
        }
        let signed_at = stamp;
        let stamp = stamp.min(now);
        if now - stamp >= HINT_TTL.as_secs() {
            return false;
        }
        if self.hints.len() < MAX_HINT_ROOMS || self.hints.contains_key(&topic) {
            let peers = self.hints.entry(topic).or_default();
            if let Some((_, old)) = peers.iter_mut().find(|(id, _)| *id == peer) {
                *old = (*old).max(stamp);
            } else if peers.len() < MAX_ROOM_PEERS {
                peers.push((peer, stamp));
            } else if let Some(oldest) = peers.iter_mut().min_by_key(|(_, seen)| *seen)
                && oldest.1 <= stamp
            {
                *oldest = (peer, stamp);
            }
        }
        if live && !recent(stamp, now) {
            return false;
        }
        if let Some(l) = self.rooms.get_mut(&topic) {
            if !live {
                l.holding = Some(l.holding.map_or(stamp, |old| old.max(stamp)));
                return false;
            }
            let changed = l.seen.is_none_or(|old| !recent(old, now));
            l.seen = Some(l.seen.map_or(stamp, |old| old.max(stamp)));
            l.presence.observe(peer, signed_at, now) || changed
        } else if self.rooms.len() < ROOMS {
            let mut presence = Presence::default();
            if live {
                presence.observe(peer, signed_at, now);
            }
            self.rooms.insert(
                topic,
                Listing {
                    room,
                    pinned: false,
                    seen: live.then_some(stamp),
                    holding: (!live).then_some(stamp),
                    presence,
                },
            );
            true
        } else {
            false
        }
    }

    pub fn peers(&self, topic: TopicId, now: u64) -> impl Iterator<Item = EndpointId> + '_ {
        self.hints
            .get(&topic)
            .into_iter()
            .flatten()
            .filter_map(move |&(peer, stamp)| {
                (now.saturating_sub(stamp) < HINT_TTL.as_secs()).then_some(peer)
            })
    }

    // The scheduler rotates only verified retained rooms, never blocked rooms.
    pub fn sync_candidates<'a>(
        &'a self,
        prefs: &'a Preferences,
    ) -> impl Iterator<Item = &'a Room> + 'a {
        self.rooms
            .iter()
            .filter(move |(id, listing)| listing.room.history && !prefs.blocked(**id))
            .map(|(_, listing)| &listing.room)
    }

    pub fn next_presence_change(&self) -> Option<u64> {
        self.rooms
            .values()
            .filter_map(|l| l.presence.next_change())
            .min()
    }

    pub fn advance_presence(&mut self, now: u64) -> bool {
        let mut changed = false;
        for listing in self.rooms.values_mut() {
            changed |= listing.presence.advance(now);
        }
        changed
    }

    pub fn confirmed_devices(&self, topic: TopicId, now: u64) -> usize {
        self.rooms.get(&topic).map_or(0, |l| l.presence.count(now))
    }

    pub fn expire(
        &mut self,
        now: u64,
        current: Option<TopicId>,
        cached: impl Fn(&Room) -> bool,
    ) -> bool {
        self.hints.retain(|id, peers| {
            peers.retain(|(_, stamp)| now.saturating_sub(*stamp) < HINT_TTL.as_secs());
            current == Some(*id) || !peers.is_empty()
        });
        let mut changed = false;
        self.rooms.retain(|id, l| {
            changed |= l.presence.advance(now);
            if l.seen.is_some_and(|t| !recent(t, now)) {
                l.seen = None;
                changed = true;
            }
            if l.holding
                .is_some_and(|t| now.saturating_sub(t) >= HINT_TTL.as_secs())
            {
                l.holding = None;
            }
            let keep = l.pinned
                || current == Some(*id)
                || l.seen.is_some()
                || l.holding.is_some()
                || cached(&l.room);
            changed |= !keep;
            keep
        });
        changed
    }
}

pub struct Rooms<'a> {
    pub directory: Option<&'a Directory>,
    pub prefs: &'a Preferences,
    pub current: Option<TopicId>,
    pub now: u64,
    pub hidden: bool,
}

impl Serialize for Rooms<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let listed = self
            .directory
            .into_iter()
            .flat_map(|d| &d.rooms)
            .map(|(id, listing)| {
                self.prefs.view(
                    *id,
                    &listing.room,
                    listing.presence.count(self.now) + usize::from(self.current == Some(*id)),
                )
            });
        // Preference metadata also represents live-only rooms after their hints expire.
        let remembered = self
            .prefs
            .rows
            .iter()
            .filter(|(id, _)| !self.directory.is_some_and(|d| d.rooms.contains_key(*id)))
            .map(|(id, p)| {
                self.prefs
                    .view(*id, &p.room, usize::from(self.current == Some(*id)))
            });
        serializer.collect_seq(
            listed
                .chain(remembered)
                .filter(|row| (row.visibility != Visibility::Normal) == self.hidden),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::DEFAULTS;
    use iroh::SecretKey;

    #[test]
    fn presence_and_hints_age_from_the_signature_not_the_forwarder() {
        let mut dir = Directory::new(&Scope::Public);
        let room = Room::new("遠くの部屋", true).unwrap();
        let topic = room_topic(&room.id).unwrap();
        let peer = SecretKey::generate().public();
        assert!(dir.observe(topic, room.clone(), peer, 10, 75));
        assert!(!dir.observe(topic, room.clone(), peer, 10, 99));
        assert_eq!(dir.room(topic).unwrap().name, room.name);
        assert_eq!(dir.peers(topic, 99).collect::<Vec<_>>(), [peer]);
        assert!(dir.expire(100, None, |_| false));
        assert!(dir.room(topic).is_err());
        assert_eq!(dir.peers(topic, 129).count(), 1);
        assert!(!dir.observe(topic, room, peer, 10, 130));
        assert_eq!(dir.peers(topic, 130).count(), 0);
        assert_eq!(dir.rooms.len(), DEFAULTS.len());
    }

    #[test]
    fn a_first_occupant_can_still_learn_peers_when_unsolicited_hints_are_full() {
        let mut dir = Directory::new(&Scope::Public);
        let origin = SecretKey::generate().public();
        for i in 0..ROOMS {
            let room = Room::new(&i.to_string(), false).unwrap();
            dir.observe(room_topic(&room.id).unwrap(), room, origin, 1, 1);
        }
        assert_eq!(dir.rooms.len(), ROOMS);
        assert_eq!(dir.hints.len(), MAX_HINT_ROOMS);

        let room = Room::new("新しい部屋", false).unwrap();
        let topic = room_topic(&room.id).unwrap();
        dir.select(topic, &room, 2).unwrap();
        assert!(dir.room(topic).is_ok());
        assert_eq!(dir.peers(topic, 2).count(), 0);
        let mut last = origin;
        for i in 0..=MAX_ROOM_PEERS {
            last = SecretKey::generate().public();
            let stamp = 2 + i as u64;
            dir.observe(topic, room.clone(), last, stamp, stamp);
        }
        let peers: Vec<_> = dir.peers(topic, 12).collect();
        assert_eq!(peers.len(), MAX_ROOM_PEERS);
        assert!(peers.contains(&last));
        assert!(dir.expire(500, Some(topic), |_| false));
        assert_eq!(dir.hints.len(), 1);
        assert_eq!(dir.peers(topic, 500).count(), 0);
        assert!(dir.room(topic).is_ok());
        assert!(dir.expire(500, None, |_| false));
        assert!(dir.room(topic).is_err());
    }

    #[test]
    fn private_directory_starts_empty_and_expires_advertised_legacy_defaults() {
        let scope = Scope::from_key_hex(&"ab".repeat(32)).unwrap();
        let mut dir = Directory::new(&scope);
        assert!(dir.rooms.is_empty());

        let legacy = scope.room("雑談", true).unwrap();
        let legacy_topic = room_topic(&legacy.id).unwrap();
        let peer = SecretKey::generate().public();
        assert!(dir.room(legacy_topic).is_err());

        // An older peer actively occupying legacy `雑談` makes it visible only while fresh.
        assert!(dir.observe(legacy_topic, legacy.clone(), peer, 100, 110));
        assert_eq!(dir.room(legacy_topic).unwrap().id, legacy.id);
        assert!(dir.expire(190, None, |_| false));
        assert!(dir.room(legacy_topic).is_err());
        assert!(dir.rooms.is_empty());

        // A newly created signed room with the same name is independent and pinned when managed.
        let (signed, _) = scope.create_room("雑談", true).unwrap();
        let signed_topic = room_topic(&signed.id).unwrap();
        assert_ne!(signed_topic, legacy_topic);
        assert!(dir.metadata(signed_topic, &signed, true));
        assert!(!dir.expire(500, None, |_| false));
        assert_eq!(dir.room(signed_topic).unwrap().id, signed.id);
    }

    #[test]
    fn private_legacy_live_room_remains_reopenable_until_cache_eviction() {
        let scope = Scope::from_key_hex(&"ab".repeat(32)).unwrap();
        let mut dir = Directory::new(&scope);
        let room = scope.room("もくもく", false).unwrap();
        let topic = room_topic(&room.id).unwrap();
        dir.select(topic, &room, 100).unwrap();

        let cached = |r: &Room| r.id == room.id;
        assert!(dir.expire(500, None, cached));
        assert_eq!(dir.room(topic).unwrap().id, room.id);
        assert!(!dir.expire(600, None, cached));
        assert!(dir.expire(601, None, |_| false));
        assert!(dir.room(topic).is_err());
    }

    #[test]
    fn room_counts_follow_signers_deadlines_and_local_selection() {
        let scope = Scope::Public;
        let mut dir = Directory::new(&scope);
        let prefs = Preferences::new(&scope);
        let (room, _) = scope.create_room("retained", true).unwrap();
        let (other, _) = scope.create_room("other", true).unwrap();
        let topic = room_topic(&room.id).unwrap();
        let other_topic = room_topic(&other.id).unwrap();
        let first = SecretKey::from_bytes(&[1; 32]).public();
        let second = SecretKey::from_bytes(&[2; 32]).public();
        let holder = SecretKey::from_bytes(&[3; 32]).public();
        let counts = |dir: &Directory, current, now| {
            let rows = serde_json::to_value(Rooms {
                directory: Some(dir),
                prefs: &prefs,
                current,
                now,
                hidden: false,
            })
            .unwrap();
            [&room, &other].map(|room| {
                rows.as_array()
                    .unwrap()
                    .iter()
                    .find(|r| r["id"] == room.id)
                    .unwrap()["confirmed_devices"]
                    .as_u64()
                    .unwrap()
            })
        };

        assert!(dir.metadata(topic, &room, true));
        assert!(dir.metadata(other_topic, &other, true));
        assert!(!dir.hold(topic, room.clone(), holder, 10, 10));
        assert_eq!(counts(&dir, None, 10), [0, 0]);
        assert!(dir.observe(topic, room.clone(), first, 10, 11));
        assert!(!dir.observe(topic, room.clone(), first, 10, 12));
        assert!(!dir.observe(topic, room.clone(), first, 9, 13));
        assert_eq!(dir.next_presence_change(), Some(100));
        assert!(!dir.observe(topic, room.clone(), first, 20, 20));
        assert_eq!(dir.next_presence_change(), Some(110));
        assert!(dir.observe(topic, room.clone(), second, 21, 21));
        for now in [28, 29] {
            assert!(!dir.observe(topic, room.clone(), holder, 30, now));
        }
        assert_eq!(counts(&dir, None, 29), [2, 0]);
        assert_eq!(dir.next_presence_change(), Some(30));
        assert_eq!(counts(&dir, None, 30), [3, 0]);
        assert!(dir.advance_presence(30));
        assert_eq!(dir.next_presence_change(), Some(110));
        assert_eq!(counts(&dir, Some(topic), 109), [4, 0]);
        assert_eq!(counts(&dir, Some(other_topic), 109), [3, 1]);
        assert_eq!(counts(&dir, None, 109), [3, 0]);

        // Snapshots reject expired notices even if the timer has not run yet.
        assert_eq!(counts(&dir, None, 110), [2, 0]);
        assert!(dir.advance_presence(110));
        assert_eq!(dir.next_presence_change(), Some(111));
        assert_eq!(counts(&dir, None, 111), [1, 0]);
        assert!(dir.advance_presence(111));
        assert_eq!(dir.next_presence_change(), Some(118));
        assert_eq!(counts(&dir, None, 117), [1, 0]);
        assert!(dir.advance_presence(118));
        assert_eq!(counts(&dir, None, 118), [0, 0]);
        assert_eq!(dir.next_presence_change(), None);
    }

    #[test]
    fn skewed_notice_does_not_keep_a_discovered_room_after_its_deadline() {
        let mut dir = Directory::new(&Scope::Public);
        let room = Room::new("temporary", false).unwrap();
        let topic = room_topic(&room.id).unwrap();
        let peer = SecretKey::from_bytes(&[17; 32]).public();

        assert!(dir.observe(topic, room, peer, 200, 100));
        assert!(dir.room(topic).is_ok());
        assert_eq!(dir.confirmed_devices(topic, 189), 0);
        assert!(dir.expire(190, None, |_| false));
        assert!(dir.room(topic).is_err());
    }

    #[test]
    fn holding_discovery_does_not_create_live_presence() {
        let scope = Scope::Public;
        let mut dir = Directory::new(&scope);
        let prefs = Preferences::new(&scope);
        let room = Room::new("holding", true).unwrap();
        let topic = room_topic(&room.id).unwrap();
        let peer = SecretKey::from_bytes(&[17; 32]).public();
        assert!(dir.hold(topic, room, peer, 10, 11));
        assert_eq!(dir.rooms[&topic].seen, None);
        assert_eq!(dir.peers(topic, 11).collect::<Vec<_>>(), [peer]);
        assert!(
            dir.sync_candidates(&prefs)
                .any(|r| room_topic(&r.id) == Some(topic))
        );
        assert!(dir.expire(130, None, |_| false));
        assert!(dir.room(topic).is_err());
    }

    #[test]
    fn background_candidates_include_muted_but_not_blocked_or_live_rooms() {
        let scope = Scope::Public;
        let mut dir = Directory::new(&scope);
        let mut prefs = Preferences::new(&scope);
        let mut included = Vec::new();
        let mut excluded = Vec::new();
        for (name, history, visibility) in [
            ("muted-history", true, "muted"),
            ("blocked-history", true, "blocked"),
            ("live-only", false, "muted"),
        ] {
            let room = Room::new(name, history).unwrap();
            let topic = room_topic(&room.id).unwrap();
            dir.metadata(topic, &room, true);
            prefs.rows.insert(
                topic,
                serde_json::from_value(serde_json::json!({
                    "room": &room, "visibility": visibility, "alias": null,
                }))
                .unwrap(),
            );
            if history && visibility == "muted" {
                included.push(room.id);
            } else {
                excluded.push(room.id);
            }
        }
        let ids: Vec<_> = dir.sync_candidates(&prefs).map(|room| &room.id).collect();
        assert!(included.iter().all(|id| ids.contains(&id)));
        assert!(excluded.iter().all(|id| !ids.contains(&id)));
    }
}
