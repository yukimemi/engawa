//! Differential history sync. Record IDs are hashes, so their hex prefixes form a balanced
//! tree: peers compare branch hashes and descend only where they differ.
//!
//! A `Digest` whose hashes all match ends the exchange. A differing branch is answered with a
//! `Listing` of everything the sender holds there or, if that is too long, with its own digest.
//! The listing's recipient asks for what it lacks and offers what the sender lacks.

use std::collections::BTreeMap;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::protocol::{PAGE, Packet, is_hex};

const FANOUT: usize = 16;
const HASH: usize = 32;
const HOUR: i64 = 60 * 60 * 1000;
/// Extra IDs one listing may trigger before the reply descends another level instead.
const EXTRAS: usize = 10 * PAGE;

pub(crate) type Position = (i64, String);

/// An advertised record: its ID, whether it is withdrawn, and its claimed timestamp.
pub(crate) type Listed = (String, bool, i64);

/// The part of a peer's history that a comparison covers. Both sides must use the same one, or
/// peers that keep different amounts would never agree.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Window {
    /// Exclusive age limit for posts and withdrawals.
    since: i64,
    /// Oldest post within the count limit. Withdrawals don't consume post slots.
    floor: Option<Position>,
}

impl Window {
    /// Round the age limit up to the hour: clocks that differ by milliseconds must agree on it.
    pub(crate) fn new(oldest: i64, floor: Option<Position>) -> Self {
        Self::normalized((oldest + HOUR - 1).div_euclid(HOUR) * HOUR, floor)
    }

    /// A floor beyond the age limit excludes nothing and must not make equal windows differ.
    fn normalized(since: i64, floor: Option<Position>) -> Self {
        Self {
            since,
            floor: floor.filter(|(stamp, _)| *stamp > since),
        }
    }

    pub(crate) fn contains(&self, stamp: i64, id: &str, dead: bool) -> bool {
        stamp > self.since
            && (dead
                || self
                    .floor
                    .as_ref()
                    .is_none_or(|(s, key)| (stamp, id) >= (*s, key.as_str())))
    }

    fn join(self, other: &Self) -> Self {
        Self::normalized(
            self.since.max(other.since),
            self.floor.max(other.floor.clone()),
        )
    }

    fn valid(&self) -> bool {
        self.floor.as_ref().is_none_or(|(_, id)| is_hex(id, 64))
    }
}

/// One room's records on this device.
pub(crate) trait Archive {
    /// The part this device both keeps and shares.
    fn window(&self) -> Result<Window>;

    /// Visit the shareable records in a window under an ID prefix, in ascending ID order.
    fn scan(
        &self,
        window: &Window,
        prefix: &str,
        visit: &mut dyn FnMut(&str, bool, i64),
    ) -> Result<()>;

    /// Whether an advertised record would add anything. Unlike `scan`, this must recognize
    /// records that a local block keeps from being shared.
    fn lacks(&self, record: &Listed) -> Result<bool>;
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Digest {
    window: Window,
    prefix: String,
    /// One hash per next hex digit; empty for a branch without records.
    hashes: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Listing {
    window: Window,
    prefix: String,
    /// Every record the sender shares under the prefix.
    pub(crate) items: Vec<Listed>,
}

fn valid_prefix(prefix: &str) -> bool {
    prefix.len() < 64 && is_hex(prefix, prefix.len())
}

fn valid_items(items: &[Listed]) -> bool {
    items.len() <= PAGE && items.iter().all(|(id, ..)| is_hex(id, 64))
}

#[derive(Default)]
struct Branch {
    hasher: blake3::Hasher,
    count: usize,
    // Complete only while `count` fits in a page.
    items: Vec<Listed>,
}

impl Branch {
    fn hash(&self) -> String {
        if self.count == 0 {
            return String::new();
        }
        let mut hash = self.hasher.finalize().to_hex().to_string();
        hash.truncate(HASH);
        hash
    }
}

fn branches(archive: &impl Archive, window: &Window, prefix: &str) -> Result<Vec<Branch>> {
    let mut branches: Vec<_> = std::iter::repeat_with(Branch::default)
        .take(FANOUT)
        .collect();
    archive.scan(window, prefix, &mut |id, dead, stamp| {
        let digit = (id.as_bytes()[prefix.len()] as char)
            .to_digit(16)
            .expect("record IDs are hex");
        let branch = &mut branches[digit as usize];
        branch.hasher.update(id.as_bytes());
        branch.hasher.update(&[dead.into()]);
        if branch.count < PAGE {
            branch.items.push((id.into(), dead, stamp));
        }
        branch.count += 1;
    })?;
    Ok(branches)
}

fn digest(archive: &impl Archive, window: &Window, prefix: String) -> Result<Packet> {
    let hashes = branches(archive, window, &prefix)?
        .iter()
        .map(Branch::hash)
        .collect();
    Ok(Packet::Digest(Digest {
        window: window.clone(),
        prefix,
        hashes,
    }))
}

/// Summarize everything this device shares. Peers that already agree stay silent.
pub(crate) fn root(archive: &impl Archive) -> Result<Vec<Packet>> {
    Ok(vec![digest(archive, &archive.window()?, String::new())?])
}

/// Request advertised records that this device lacks and can keep. Everyone in the room sees an
/// advertisement, including peers that keep less than the two it was meant for.
pub(crate) fn request(archive: &impl Archive, items: Vec<Listed>) -> Result<Vec<Packet>> {
    if !valid_items(&items) {
        return Ok(vec![]);
    }
    let window = archive.window()?;
    let mut need = Vec::new();
    for item in items {
        if window.contains(item.2, &item.0, item.1) && archive.lacks(&item)? {
            need.push((item.0, item.1));
        }
    }
    Ok(if need.is_empty() {
        vec![]
    } else {
        vec![Packet::Need(need)]
    })
}

impl Digest {
    fn valid(&self) -> bool {
        self.window.valid()
            && valid_prefix(&self.prefix)
            && self.hashes.len() == FANOUT
            && self.hashes.iter().all(|h| h.is_empty() || is_hex(h, HASH))
    }

    pub(crate) fn answer(self, archive: &impl Archive) -> Result<Vec<Packet>> {
        if !self.valid() {
            return Ok(vec![]);
        }
        let window = archive.window()?.join(&self.window);
        if window != self.window {
            // These hashes cover records outside our window. Restart within the overlap; it only
            // ever narrows, so this ends. Deeper digests already follow from such a restart.
            return if self.prefix.is_empty() {
                Ok(vec![digest(archive, &window, self.prefix)?])
            } else {
                Ok(vec![])
            };
        }
        let mut replies = Vec::new();
        for (i, branch) in branches(archive, &window, &self.prefix)?
            .into_iter()
            .enumerate()
        {
            if branch.hash() == self.hashes[i] {
                continue;
            }
            let prefix = format!("{}{i:x}", self.prefix);
            replies.push(if branch.count <= PAGE {
                Packet::Listing(Listing {
                    window: window.clone(),
                    prefix,
                    items: branch.items,
                })
            } else {
                digest(archive, &window, prefix)?
            });
        }
        Ok(replies)
    }
}

impl Listing {
    fn valid(&self) -> bool {
        self.window.valid()
            && valid_prefix(&self.prefix)
            && valid_items(&self.items)
            && self
                .items
                .iter()
                .all(|(id, ..)| id.starts_with(&self.prefix))
    }

    pub(crate) fn answer(self, archive: &impl Archive) -> Result<Vec<Packet>> {
        if !self.valid() {
            return Ok(vec![]);
        }
        let mut replies = self.extras(archive)?;
        replies.extend(request(archive, self.items)?);
        Ok(replies)
    }

    /// Offer the records that the sender lacks.
    fn extras(&self, archive: &impl Archive) -> Result<Vec<Packet>> {
        if archive.window()?.join(&self.window) != self.window {
            return Ok(vec![]);
        }
        let listed: BTreeMap<_, _> = self
            .items
            .iter()
            .map(|(id, dead, _)| (id.as_str(), *dead))
            .collect();
        let mut extras = Vec::new();
        archive.scan(&self.window, &self.prefix, &mut |id, dead, stamp| {
            // Withdrawals take precedence over the post they replace.
            if extras.len() <= EXTRAS && listed.get(id).is_none_or(|theirs| dead && !theirs) {
                extras.push((id.to_owned(), dead, stamp));
            }
        })?;
        if extras.len() > EXTRAS {
            return Ok(vec![digest(archive, &self.window, self.prefix.clone())?]);
        }
        Ok(extras
            .chunks(PAGE)
            .map(|page| Packet::Offer(page.to_vec()))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::FRAME;
    use std::collections::VecDeque;

    /// One peer's records: ID to timestamp and withdrawn flag.
    #[derive(Clone)]
    struct Peer {
        records: BTreeMap<String, (i64, bool)>,
        limit: usize,
        oldest: i64,
    }

    impl Archive for Peer {
        fn window(&self) -> Result<Window> {
            let mut posts: Vec<_> = self
                .records
                .iter()
                .filter(|(_, (stamp, dead))| !dead && *stamp > self.oldest)
                .map(|(id, (stamp, _))| (*stamp, id.clone()))
                .collect();
            posts.sort_unstable_by(|a, b| b.cmp(a));
            Ok(Window::new(
                self.oldest,
                posts.into_iter().nth(self.limit - 1),
            ))
        }

        fn scan(
            &self,
            window: &Window,
            prefix: &str,
            visit: &mut dyn FnMut(&str, bool, i64),
        ) -> Result<()> {
            for (id, (stamp, dead)) in &self.records {
                if id.starts_with(prefix) && window.contains(*stamp, id, *dead) {
                    visit(id, *dead, *stamp);
                }
            }
            Ok(())
        }

        fn lacks(&self, (id, dead, _): &Listed) -> Result<bool> {
            Ok(self
                .records
                .get(id)
                .is_none_or(|(_, withdrawn)| *dead && !withdrawn))
        }
    }

    fn id(n: i64) -> String {
        blake3::hash(&n.to_be_bytes()).to_hex().to_string()
    }

    impl Peer {
        fn new(limit: usize, oldest: i64) -> Self {
            Self {
                records: BTreeMap::new(),
                limit,
                oldest,
            }
        }

        fn with(mut self, stamps: impl IntoIterator<Item = i64>) -> Self {
            self.records
                .extend(stamps.into_iter().map(|n| (id(n), (n, false))));
            self
        }

        fn withdraw(&mut self, n: i64) {
            self.records.insert(id(n), (n, true));
        }

        fn trim(&mut self) {
            let window = self.window().unwrap();
            self.records
                .retain(|id, (stamp, dead)| window.contains(*stamp, id, *dead));
        }
    }

    struct Traffic {
        frames: usize,
        bytes: usize,
        /// Records requested by each peer.
        requested: Vec<usize>,
    }

    /// Run one peer's periodic digest to completion. As in a room, everyone hears every packet.
    fn exchange(peers: &mut [Peer], first: usize) -> Result<Traffic> {
        let mut traffic = Traffic {
            frames: 0,
            bytes: 0,
            requested: vec![0; peers.len()],
        };
        let mut queue: VecDeque<_> = root(&peers[first])?
            .into_iter()
            .map(|p| (first, p))
            .collect();
        while let Some((from, packet)) = queue.pop_front() {
            let wire = packet.encode()?;
            assert!(wire.len() <= FRAME);
            traffic.frames += 1;
            traffic.bytes += wire.len();
            assert!(traffic.frames < 2000, "the exchange must terminate");
            if let Packet::Need(keys) = packet {
                traffic.requested[from] += keys.len();
                for (id, _) in keys {
                    let record = peers
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| *i != from)
                        .find_map(|(_, p)| p.records.get(&id).copied())
                        .expect("only advertised records are requested");
                    peers[from].records.insert(id, record);
                }
                continue;
            }
            for to in (0..peers.len()).filter(|to| *to != from) {
                let replies = match serde_json::from_slice(&wire)? {
                    Packet::Digest(digest) => digest.answer(&peers[to])?,
                    Packet::Listing(listing) => listing.answer(&peers[to])?,
                    Packet::Offer(items) => request(&peers[to], items)?,
                    _ => unreachable!(),
                };
                queue.extend(replies.into_iter().map(|p| (to, p)));
            }
        }
        Ok(traffic)
    }

    #[test]
    fn agreement_costs_one_frame_and_one_new_post_transfers_one_record() -> Result<()> {
        let peer = Peer::new(1000, 0).with(1..=999);
        let mut peers = [peer.clone(), peer];
        let idle = exchange(&mut peers, 0)?;
        assert_eq!((idle.frames, &idle.requested[..]), (1, &[0, 0][..]));
        assert!(idle.bytes < 1024);

        for (n, owner, first) in [(2000, 0, 0), (2001, 0, 1), (2002, 1, 0)] {
            peers[owner].records.insert(id(n), (n, false));
            let changed = exchange(&mut peers, first)?;
            assert_eq!(changed.requested[1 - owner], 1);
            assert_eq!(changed.requested[owner], 0);
            assert!(changed.frames < 10, "{} frames", changed.frames);
            peers.iter_mut().for_each(Peer::trim);
            assert_eq!(peers[0].records, peers[1].records);
        }
        Ok(())
    }

    #[test]
    fn an_empty_peer_fetches_everything_once_whoever_speaks_first() -> Result<()> {
        for first in [0, 1] {
            let mut peers = [Peer::new(1000, 0).with(1..=1000), Peer::new(1000, 0)];
            assert_eq!(exchange(&mut peers, first)?.requested, [0, 1000]);
            assert_eq!(peers[0].records, peers[1].records);
        }
        Ok(())
    }

    #[test]
    fn disjoint_histories_and_withdrawals_converge_in_both_directions() -> Result<()> {
        // Both hold 301 to 303, but each has withdrawn one that the other still shows.
        let mut peers = [
            Peer::new(1000, 0).with((1..=150).chain(301..=303)),
            Peer::new(1000, 0).with(151..=303),
        ];
        peers[0].withdraw(302);
        peers[1].withdraw(303);
        assert_eq!(exchange(&mut peers, 0)?.requested, [151, 151]);
        assert_eq!(peers[0].records, peers[1].records);
        let withdrawn = peers[0].records.values().filter(|(_, dead)| *dead);
        assert_eq!(withdrawn.count(), 2);
        Ok(())
    }

    #[test]
    fn a_shorter_archive_agrees_and_ignores_what_it_cannot_keep() -> Result<()> {
        // Limited by count, then by age.
        for (limit, oldest, kept) in [(200, 0, 200), (1000, 900 * HOUR, 100)] {
            let hours = |range: std::ops::RangeInclusive<i64>| range.map(|n| n * HOUR);
            let full = Peer::new(1000, 0).with(hours(1..=1000));
            let mut short = Peer::new(limit, oldest).with(hours(1..=1000));
            short.trim();
            assert_eq!(short.records.len(), kept);
            let mut peers = [full, short, Peer::new(1000, 0).with(hours(101..=1000))];
            // Peers 0 and 2 exchange old posts within earshot of the short archive.
            assert_eq!(exchange(&mut peers, 0)?.requested, [0, 0, 100]);
            for first in 0..3 {
                let idle = exchange(&mut peers, first)?;
                assert_eq!(idle.requested, [0, 0, 0]);
                assert!(idle.frames <= 2);
            }
            let new = id(1001 * HOUR);
            peers[0].records.insert(new.clone(), (1001 * HOUR, false));
            exchange(&mut peers, 0)?;
            assert!(peers.iter().all(|p| p.records.contains_key(&new)));
        }
        Ok(())
    }

    #[test]
    fn a_withdrawal_flood_does_not_widen_a_reply() -> Result<()> {
        let mut flooded = Peer::new(1000, 0);
        for n in 1..=20_000 {
            flooded.withdraw(n);
        }
        let window = Window::new(0, None);
        let digest = Digest {
            window: window.clone(),
            prefix: String::new(),
            hashes: vec![String::new(); FANOUT],
        };
        assert_eq!(digest.answer(&flooded)?.len(), FANOUT);
        let listing = Listing {
            window,
            prefix: String::new(),
            items: vec![],
        };
        let replies = listing.answer(&flooded)?;
        assert!(matches!(&replies[..], [Packet::Digest(_)]));
        Ok(())
    }

    #[test]
    fn malformed_packets_are_ignored() -> Result<()> {
        assert_eq!(Window::new(1, None), Window::new(HOUR, None));
        let peer = Peer::new(1000, 0);
        let hashes = || vec!["ab".repeat(16); FANOUT];
        for (floor, prefix, hashes) in [
            (Some((1, "x".into())), String::new(), hashes()),
            (None, "G".into(), hashes()),
            (None, "0".repeat(64), hashes()),
            (None, String::new(), vec![]),
            (None, String::new(), vec!["あ".into(); FANOUT]),
        ] {
            let digest = Digest {
                window: Window { since: 0, floor },
                prefix,
                hashes,
            };
            assert!(digest.answer(&peer)?.is_empty());
        }
        for (prefix, id) in [("a", "b".repeat(64)), ("", "B".repeat(64))] {
            let listing = Listing {
                window: Window::new(0, None),
                prefix: prefix.into(),
                items: vec![(id, false, 1)],
            };
            assert!(listing.answer(&peer)?.is_empty());
        }
        Ok(())
    }
}
