use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};
use ed25519_dalek::SigningKey;
use serde::{Serialize, Serializer};

use crate::protocol::{Body, PAGE, POSTS, Packet, Record, Room, SKEW, WEEK, digest, is_hex};

struct Entry {
    packet: Packet,
    label: String,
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
    pub fn new(room: Room, since: i64) -> Result<Self> {
        let mut secret = [0; 32];
        getrandom::fill(&mut secret)?;
        let key = SigningKey::from_bytes(&secret);
        Ok(Self {
            room,
            author: hex::encode(key.verifying_key().to_bytes()),
            key,
            since,
            entries: BTreeMap::new(),
            posts: BTreeSet::new(),
            receipts: BTreeSet::new(),
            floor: None,
            last_offer: None,
        })
    }

    pub fn retained(&self) -> bool {
        self.room.history
    }

    pub fn post(&self, text: &str, now: i64) -> Result<Packet> {
        Ok(Packet::Item(Record::new(
            &self.key,
            &self.room.id,
            now,
            text,
        )?))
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
        // Keep the displayed message until the withdrawal is accepted by gossip.
        let mut withdrawal = record.clone();
        withdrawal.erase(&self.key, &self.room.id)?;
        Ok(Packet::Item(withdrawal))
    }

    pub fn apply(&mut self, record: Record) -> bool {
        let id = record.id(&self.room.id);
        if self
            .floor
            .as_ref()
            .is_some_and(|(stamp, key)| (record.stamp, &id) <= (*stamp, key))
        {
            return false;
        }
        let dead = record.dead();
        let old = self.entries.get(&id);
        if old.is_some_and(|entry| entry.record().dead() || !dead) {
            return false;
        }
        let pos = (record.stamp, id.clone());
        let visible = !dead || old.is_some();
        let label = if dead {
            self.posts.remove(&pos);
            self.receipts.insert(pos);
            String::new()
        } else {
            self.posts.insert(pos);
            digest(
                "engawa/v1/author",
                &[self.room.id.as_bytes(), record.author.as_bytes()],
            )
            .to_hex()[..8]
                .to_owned()
        };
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
            let mut removed = false;
            while self.posts.first().is_some_and(|p| *p <= floor) {
                let (_, oldest) = self.posts.pop_first().unwrap();
                self.entries.remove(&oldest);
                removed = true;
            }
            self.floor = Some(floor);
            return visible || removed;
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

    pub fn receive(&mut self, packet: Packet, now: i64) -> Result<(bool, Vec<Vec<u8>>)> {
        let mut replies = Vec::new();
        let mut changed = self.expire(now);
        match packet {
            Packet::Item(record) => {
                let oldest = if self.retained() {
                    now - WEEK
                } else {
                    (self.since - SKEW).max(now - WEEK)
                };
                if record.verified(&self.room.id, oldest, now) {
                    changed |= self.apply(record);
                }
            }
            Packet::Hello if self.retained() => {
                if self.last_offer.is_none_or(|last| now - last >= 2000) {
                    self.last_offer = Some(now);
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
        Ok((changed, replies))
    }

    pub fn snapshot(&self, status: &str, connected: bool) -> Result<String> {
        #[derive(Serialize)]
        struct Message<'a> {
            id: &'a str,
            text: &'a str,
            mine: bool,
            author: &'a str,
        }
        struct Messages<'a>(&'a Transcript);
        impl Serialize for Messages<'_> {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_seq(self.0.posts.iter().map(|(_, id)| {
                    let entry = &self.0.entries[id];
                    let record = entry.record();
                    let Body::Message { text, .. } = &record.body else {
                        unreachable!()
                    };
                    Message {
                        id,
                        text,
                        mine: record.author == self.0.author,
                        author: &entry.label,
                    }
                }))
            }
        }
        #[derive(Serialize)]
        struct Snapshot<'a> {
            status: &'a str,
            connected: bool,
            messages: Messages<'a>,
        }
        Ok(serde_json::to_string(&Snapshot {
            status,
            connected,
            messages: Messages(self),
        })?)
    }
}

fn valid_page(keys: &[(String, bool)]) -> bool {
    keys.len() <= PAGE && keys.iter().all(|(id, _)| is_hex(id, 64))
}
