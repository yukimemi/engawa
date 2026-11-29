use crate::tr;

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};
use ed25519_dalek::SigningKey;
use serde::{Serialize, Serializer};

use crate::history::History;
use crate::protocol::{Body, PAGE, POSTS, Packet, Record, Room, SKEW, WEEK, is_hex};

struct Entry {
    packet: Packet,
    label: Option<String>,
}

impl Entry {
    fn record(&self) -> &Record {
        let Packet::Item(record) = &self.packet else {
            unreachable!("only items enter the transcript")
        };
        record
    }
}

type Position = (i64, String);

pub enum Incoming {
    Verified(Record),
    Replies(Vec<Vec<u8>>),
}

pub struct Transcript {
    room: Room,
    key: SigningKey,
    author: String,
    since: i64,
    history: History,
    pub revision: u64,
    clock: i64,
    entries: BTreeMap<String, Entry>,
    posts: BTreeSet<Position>,
    receipts: BTreeSet<Position>,
    // If a receipt must be evicted, reject *all* older records rather than resurrecting a post.
    floor: Option<Position>,
    last_offer: Option<i64>,
}

impl Transcript {
    pub fn new(room: Room, since: i64, key: SigningKey) -> Self {
        Self {
            room,
            author: hex::encode(key.verifying_key().to_bytes()),
            key,
            since,
            history: History::default(),
            revision: 0,
            clock: since,
            entries: BTreeMap::new(),
            posts: BTreeSet::new(),
            receipts: BTreeSet::new(),
            floor: None,
            last_offer: None,
        }
    }

    pub fn restore(room: Room, now: i64, stored: crate::storage::Stored) -> Self {
        let mut transcript = Self::new(room, now, SigningKey::from_bytes(&stored.key));
        transcript.history = stored.history;
        transcript.revision = stored.revision;
        transcript.floor = stored.floor;
        // Signature and room binding were verified by storage. The tab may have
        // been suspended since the read started, so check the display window again.
        for record in stored.records {
            let age = if record.dead() {
                WEEK
            } else {
                transcript.history.age_ms()
            };
            if record.stamp > now - age && record.stamp <= now + SKEW {
                let id = record.id(&transcript.room.id);
                // The floor itself identifies a known evicted receipt. Older, unrelated
                // bodies already committed on this device can still be read.
                if !record.dead()
                    && transcript
                        .floor
                        .as_ref()
                        .is_some_and(|(stamp, key)| *stamp == record.stamp && *key == id)
                {
                    continue;
                }
                transcript.insert(id, record);
            }
        }
        transcript
    }

    pub fn room(&self) -> &Room {
        &self.room
    }

    pub fn history(&self) -> History {
        self.history
    }

    pub fn update_room(&mut self, room: &Room) {
        debug_assert_eq!(self.room.id, room.id);
        self.room.clone_from(room);
    }

    pub fn resume(&mut self, now: i64) {
        self.since = now;
        self.last_offer = None;
        self.expire(now);
    }

    pub fn retained(&self) -> bool {
        self.room.history
    }

    pub fn post(
        &self,
        text: &str,
        now: i64,
        handle: Option<&str>,
        trip: Option<&SigningKey>,
    ) -> Result<Packet> {
        let record = match handle {
            Some(name) => Record::named(&self.key, &self.room.id, now, text, name, trip)?,
            None => Record::new(&self.key, &self.room.id, now, text)?,
        };
        Ok(Packet::Item(record))
    }

    pub fn retract(&self, id: &str, now: i64) -> Result<Packet> {
        let record = self
            .entries
            .get(id)
            .with_context(|| tr("Post not found", "発言が見つかりません"))?
            .record();
        ensure!(
            record.stamp > now - WEEK && !record.dead(),
            tr("Post not found", "発言が見つかりません")
        );
        let mut withdrawal = record.clone();
        withdrawal.erase(&self.key, &self.room.id)?;
        Ok(Packet::Item(withdrawal))
    }

    fn above_floor_id(&self, record: &Record) -> Option<String> {
        let id = record.id(&self.room.id);
        self.floor
            .as_ref()
            .is_none_or(|(stamp, key)| (record.stamp, &id) > (*stamp, key))
            .then_some(id)
    }

    pub fn floor(&self) -> Option<&Position> {
        self.floor.as_ref()
    }

    fn advance_floor(&mut self, floor: Option<Position>) -> bool {
        let Some(floor) = floor.filter(|f| self.floor.as_ref().is_none_or(|old| f > old)) else {
            return false;
        };
        let before = self.posts.len();
        for positions in [&mut self.posts, &mut self.receipts] {
            while positions.first().is_some_and(|p| p <= &floor) {
                let (_, id) = positions.pop_first().unwrap();
                self.entries.remove(&id);
            }
        }
        self.floor = Some(floor);
        before != self.posts.len()
    }

    pub fn apply(&mut self, record: Record) -> bool {
        self.above_floor_id(&record)
            .is_some_and(|id| self.insert(id, record))
    }

    pub fn committed(
        &mut self,
        record: Record,
        merged: crate::storage::Merge,
        now: i64,
        broadcast: bool,
    ) -> Result<(bool, Option<Vec<u8>>)> {
        self.history = merged.history;
        self.revision = merged.revision;
        let changed = self.expire(now) | self.advance_floor(merged.floor);
        let record = match merged.withdrawal {
            Some(receipt) => receipt,
            None if merged.kept => record,
            None => {
                // Another tab may already hold a full window of newer posts.
                let pos = (record.stamp, record.id(&self.room.id));
                let removed = self.posts.remove(&pos);
                if removed {
                    self.entries.remove(&pos.1);
                }
                return Ok((changed || removed, None));
            }
        };
        let id = record.id(&self.room.id);
        let allowed = broadcast && merged.kept && record.stamp > now - WEEK;
        if !allowed {
            return Ok((self.insert(id, record) || changed, None));
        }
        let visible = self.insert(id.clone(), record);
        let wire = self.current_wire(&id, now)?;
        Ok((visible || changed, wire))
    }

    fn insert(&mut self, id: String, record: Record) -> bool {
        let dead = record.dead();
        let old = self.entries.get(&id);
        if old.is_some_and(|entry| entry.record().dead() || !dead) {
            return false;
        }
        let pos = (record.stamp, id.clone());
        let visible = !dead || old.is_some();
        if dead {
            self.posts.remove(&pos);
            self.receipts.insert(pos);
        } else {
            self.posts.insert(pos);
        }
        let label = record.display_author();
        self.entries.insert(
            id,
            Entry {
                packet: Packet::Item(record),
                label,
            },
        );
        if self.posts.len() > self.history.posts {
            let (_, oldest) = self.posts.pop_first().unwrap();
            self.entries.remove(&oldest);
        }
        if self.receipts.len() > self.history.posts {
            let floor = self.receipts.pop_first().unwrap();
            self.entries.remove(&floor.1);
            return self.advance_floor(Some(floor)) || visible;
        }
        visible
    }

    pub fn expire(&mut self, now: i64) -> bool {
        let before = self.posts.len();
        let old_clock = std::mem::replace(&mut self.clock, now);
        for (positions, age) in [
            (&mut self.posts, self.history.age_ms()),
            (&mut self.receipts, WEEK),
        ] {
            while positions.first().is_some_and(|p| p.0 <= now - age)
                || positions.len() > self.history.posts
            {
                let (_, expired) = positions.pop_first().unwrap();
                self.entries.remove(&expired);
            }
        }
        before != self.posts.len()
            || (self.history.age_ms() > WEEK
                && now > old_clock
                && self
                    .posts
                    .range((old_clock - WEEK + 1, String::new())..(now - WEEK + 1, String::new()))
                    .any(|(_, id)| self.entries[id].record().author == self.author))
    }

    fn in_sync(positions: &BTreeSet<Position>, now: i64) -> impl Iterator<Item = &Position> {
        positions
            .range((now - WEEK + 1, String::new())..(now + SKEW + 1, String::new()))
            .rev()
    }

    fn post_cutoff(&self, now: i64) -> Option<&Position> {
        if self.posts.len() > POSTS {
            Self::in_sync(&self.posts, now).nth(POSTS - 1)
        } else {
            None
        }
    }

    fn reply(
        &self,
        id: &str,
        dead: bool,
        cutoff: Option<&Position>,
        now: i64,
    ) -> Result<Option<Vec<u8>>> {
        let Some(entry) = self.entries.get(id) else {
            return Ok(None);
        };
        let record = entry.record();
        let eligible = record.stamp > now - WEEK
            && record.stamp <= now + SKEW
            && (record.dead()
                || (!dead
                    && cutoff
                        .is_none_or(|(stamp, key)| (record.stamp, id) >= (*stamp, key.as_str()))));
        eligible.then(|| entry.packet.encode()).transpose()
    }

    pub fn current_wire(&self, id: &str, now: i64) -> Result<Option<Vec<u8>>> {
        self.reply(id, false, self.post_cutoff(now), now)
    }

    pub fn inventory(&mut self, now: i64) -> Result<Vec<Vec<u8>>> {
        if !self.retained() {
            return Ok(Vec::new());
        }
        self.expire(now);
        self.last_offer = Some(now);
        let mut replies = Vec::new();
        let mut page = Vec::with_capacity(PAGE);
        for (_, id) in Self::in_sync(&self.posts, now)
            .take(POSTS)
            .chain(Self::in_sync(&self.receipts, now))
        {
            page.push((id.clone(), self.entries[id].record().dead()));
            if page.len() == PAGE {
                replies.push(Packet::Offer(std::mem::take(&mut page)).encode()?);
            }
        }
        if !page.is_empty() {
            replies.push(Packet::Offer(page).encode()?);
        }
        Ok(replies)
    }

    pub fn receive(&mut self, packet: Packet, now: i64) -> Result<Incoming> {
        let mut replies = Vec::new();
        match packet {
            Packet::Item(record) => {
                let oldest = if self.retained() || record.dead() {
                    now - WEEK
                } else {
                    (self.since - SKEW).max(now - WEEK)
                };
                if record.verified(&self.room.id, oldest, now) {
                    return Ok(Incoming::Verified(record));
                }
            }
            Packet::Hello if self.retained() => {
                if self.last_offer.is_none_or(|last| now - last >= 2000) {
                    replies = self.inventory(now)?;
                }
            }
            Packet::Offer(mut keys) if self.retained() && valid_page(&keys) => {
                keys.retain(|(id, dead)| {
                    self.entries
                        .get(id)
                        .is_none_or(|e| *dead && !e.record().dead())
                });
                if !keys.is_empty() {
                    replies.push(Packet::Need(keys).encode()?);
                }
            }
            Packet::Need(mut keys) if self.retained() && valid_page(&keys) => {
                keys.sort_unstable();
                keys.dedup_by(|a, b| a.0 == b.0);
                let cutoff = self.post_cutoff(now);
                for (id, dead) in keys {
                    if let Some(wire) = self.reply(&id, dead, cutoff, now)? {
                        replies.push(wire);
                    }
                }
            }
            _ => {}
        }
        Ok(Incoming::Replies(replies))
    }
}

pub struct Messages<'a>(pub Option<&'a Transcript>);

impl Serialize for Messages<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Message<'a> {
            id: &'a str,
            text: &'a str,
            mine: bool,
            retractable: bool,
            author: &'a str,
            anonymous: bool,
        }
        let Some(t) = self.0 else {
            return serializer.collect_seq(std::iter::empty::<Message>());
        };
        let anonymous = tr("Anonymous", "名無しさん");
        serializer.collect_seq(t.posts.iter().map(|(_, id)| {
            let entry = &t.entries[id];
            let record = entry.record();
            let Body::Message { text, .. } = &record.body else {
                unreachable!()
            };
            Message {
                id,
                text,
                mine: record.author == t.author,
                retractable: record.author == t.author && record.stamp > t.clock - WEEK,
                anonymous: entry.label.is_none(),
                author: entry.label.as_deref().unwrap_or(anonymous),
            }
        }))
    }
}

fn valid_page(keys: &[(String, bool)]) -> bool {
    keys.len() <= PAGE && keys.iter().all(|(id, _)| is_hex(id, 64))
}
