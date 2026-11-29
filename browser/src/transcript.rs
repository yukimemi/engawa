use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};
use ed25519_dalek::SigningKey;
use serde::{Serialize, Serializer};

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
            entries: BTreeMap::new(),
            posts: BTreeSet::new(),
            receipts: BTreeSet::new(),
            floor: None,
            last_offer: None,
        }
    }

    pub fn restore(room: Room, now: i64, stored: crate::storage::Stored) -> Self {
        let mut transcript = Self::new(room, now, SigningKey::from_bytes(&stored.key));
        transcript.floor = stored.floor;
        // Signature and room binding were verified by storage. The tab may have
        // been suspended since the read started, so check the display window again.
        for record in stored.records {
            if record.stamp > now - WEEK && record.stamp <= now + SKEW {
                transcript.apply(record);
            }
        }
        transcript
    }

    pub fn room(&self) -> &Room {
        &self.room
    }

    pub fn update_room(&mut self, room: &Room) {
        debug_assert_eq!(self.room.id, room.id);
        self.room.clone_from(room);
    }

    pub fn leave(&mut self) {
        if !self.retained() {
            for (_, id) in std::mem::take(&mut self.posts) {
                self.entries.remove(&id);
            }
        }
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
            .context("発言が見つかりません")?
            .record();
        ensure!(
            record.stamp > now - WEEK && !record.dead(),
            "発言が見つかりません"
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
        broadcast: bool,
    ) -> Result<(bool, Option<Vec<u8>>)> {
        let changed = self.advance_floor(merged.floor);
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
        let Some(id) = self.above_floor_id(&record) else {
            return Ok((changed, None));
        };
        let packet = Packet::Item(record);
        let wire = (broadcast && merged.kept)
            .then(|| packet.encode())
            .transpose()?;
        let Packet::Item(record) = packet else {
            unreachable!()
        };
        Ok((self.insert(id, record) || changed, wire))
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
        if self.posts.len() > POSTS {
            let (_, oldest) = self.posts.pop_first().unwrap();
            self.entries.remove(&oldest);
        }
        if self.receipts.len() > POSTS {
            let floor = self.receipts.pop_first().unwrap();
            self.entries.remove(&floor.1);
            return self.advance_floor(Some(floor)) || visible;
        }
        visible
    }

    pub fn expire(&mut self, now: i64) -> bool {
        let before = self.posts.len();
        for positions in [&mut self.posts, &mut self.receipts] {
            while positions.first().is_some_and(|p| p.0 <= now - WEEK) {
                let (_, expired) = positions.pop_first().unwrap();
                self.entries.remove(&expired);
            }
        }
        before != self.posts.len()
    }

    pub fn inventory(&mut self, now: i64) -> Result<Vec<Vec<u8>>> {
        self.expire(now);
        self.last_offer = Some(now);
        let mut replies = Vec::new();
        let mut page = Vec::with_capacity(PAGE);
        for (id, entry) in &self.entries {
            page.push((id.clone(), entry.record().dead()));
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
                let oldest = if self.retained() {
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
                for (id, dead) in keys {
                    if let Some(entry) = self.entries.get(&id)
                        && (!dead || entry.record().dead())
                    {
                        replies.push(entry.packet.encode()?);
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
            author: &'a str,
        }
        let Some(t) = self.0 else {
            return serializer.collect_seq(std::iter::empty::<Message>());
        };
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
                author: entry.label.as_deref().unwrap_or("名無しさん"),
            }
        }))
    }
}

fn valid_page(keys: &[(String, bool)]) -> bool {
    keys.len() <= PAGE && keys.iter().all(|(id, _)| is_hex(id, 64))
}
