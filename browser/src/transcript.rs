use crate::tr;

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, VecDeque},
    ops::Bound,
    rc::Rc,
};

use anyhow::{Context, Result, ensure};
use ed25519_dalek::SigningKey;
use serde::{Serialize, Serializer};

use crate::blob::BlobKey;
use crate::history::History;
use crate::moderation::{buckets, has_capacity};
use crate::protocol::{
    Body, Image, MAX_LIVE_BLOB_BYTES, Packet, Record, Rich, Room, SKEW, WINDOW, valid_page,
};
use crate::reconcile::{self, Archive, Listed, Position, Window};
use crate::storage::{Rejection, RoomRules};
use crate::thumbnail::{MAX_LIVE_THUMBNAIL_BYTES, Preview};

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

// One live ledger per session, independent of the smaller transcript cache.
// Leaving, withdrawing, and evicting a transcript do not reset its sender's quota.
type AuthorMarks = BTreeMap<String, Vec<(i64, String)>>;

pub type SharedBudget = Rc<RefCell<LiveBudget>>;

#[derive(Default)]
pub struct LiveBudget {
    windows: BTreeMap<i64, BTreeMap<String, AuthorMarks>>,
    rooms: BTreeMap<String, usize>,
    count: usize,
}

impl LiveBudget {
    fn check(&self, room: &str, author: &str, stamp: i64) -> Result<(), Rejection> {
        let (short, long) = buckets(stamp);
        if let Some(marks) = self
            .windows
            .get(&long)
            .and_then(|rooms| rooms.get(room))
            .and_then(|authors| authors.get(author))
            && !has_capacity(
                marks.iter().filter(|(s, _)| *s == short).count(),
                marks.len(),
            )
        {
            return Err(Rejection::Rate);
        }
        if self.rooms.get(room).copied().unwrap_or(0) >= crate::storage::ROOM_MARKS {
            return Err(Rejection::RoomFull);
        }
        if self.count >= crate::storage::PROFILE_MARKS {
            return Err(Rejection::ProfileFull);
        }
        Ok(())
    }

    fn admit(&mut self, room: &str, author: &str, stamp: i64, id: &str) -> bool {
        let (short, long) = buckets(stamp);
        if self
            .windows
            .get(&long)
            .and_then(|rooms| rooms.get(room))
            .and_then(|authors| authors.get(author))
            .is_some_and(|marks| marks.iter().any(|(_, old)| old == id))
        {
            return false;
        }
        if self.check(room, author, stamp).is_err() {
            return false;
        }
        let rooms = self.windows.entry(long).or_default();
        slot(slot(rooms, room), author).push((short, id.into()));
        *slot(&mut self.rooms, room) += 1;
        self.count += 1;
        true
    }

    fn expire(&mut self, now: i64) {
        let oldest = buckets(now - WINDOW).1;
        while self
            .windows
            .first_key_value()
            .is_some_and(|(window, _)| *window < oldest)
        {
            let (_, rooms) = self.windows.pop_first().expect("nonempty budget");
            for (room, authors) in rooms {
                let expired = authors.values().map(Vec::len).sum::<usize>();
                self.count -= expired;
                let n = self.rooms.get_mut(&room).expect("counted admissions");
                *n -= expired;
                if *n == 0 {
                    self.rooms.remove(&room);
                }
            }
        }
    }
}

fn slot<'a, V: Default>(map: &'a mut BTreeMap<String, V>, key: &str) -> &'a mut V {
    if !map.contains_key(key) {
        map.insert(key.into(), V::default());
    }
    map.get_mut(key).expect("inserted")
}

pub enum Incoming {
    Verified(Record),
    Replies(Vec<Vec<u8>>),
}

// Uploaded or fetched attachments have independent original and preview budgets,
// each shared across active and parked live rooms rather than per transcript.
pub struct LiveBlobs {
    cap: usize,
    bytes: usize,
    entries: VecDeque<(BlobKey, Vec<u8>)>,
}

impl Default for LiveBlobs {
    fn default() -> Self {
        Self {
            cap: MAX_LIVE_BLOB_BYTES,
            bytes: 0,
            entries: VecDeque::new(),
        }
    }
}

impl LiveBlobs {
    pub fn thumbnails() -> Self {
        Self {
            cap: MAX_LIVE_THUMBNAIL_BYTES,
            ..Self::default()
        }
    }

    pub fn get(&self, key: &BlobKey) -> Option<&[u8]> {
        self.entries
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, b)| b.as_slice())
    }

    pub fn insert(&mut self, key: BlobKey, bytes: Vec<u8>) {
        self.retain(|old| old != &key);
        while self.bytes + bytes.len() > self.cap {
            let (_, old) = self.entries.pop_front().expect("bounded image size");
            self.bytes -= old.len();
        }
        self.bytes += bytes.len();
        self.entries.push_back((key, bytes));
    }

    pub fn retain(&mut self, mut keep: impl FnMut(&BlobKey) -> bool) {
        self.entries.retain(|(key, bytes)| {
            if keep(key) {
                true
            } else {
                self.bytes -= bytes.len();
                false
            }
        });
    }
}

/// A retained transcript as peers may see it at one point in time.
struct Retained<'a> {
    transcript: &'a Transcript,
    now: i64,
}

impl Archive for Retained<'_> {
    fn window(&self) -> Result<Window> {
        let t = self.transcript;
        Ok(Window::new(
            self.now - t.history.sync_ms(),
            t.post_cutoff(self.now).cloned(),
        ))
    }

    fn scan(
        &self,
        window: &Window,
        prefix: &str,
        visit: &mut dyn FnMut(&str, bool, i64),
    ) -> Result<()> {
        let t = self.transcript;
        let range = t
            .entries
            .range::<str, _>((Bound::Included(prefix), Bound::Unbounded));
        for (id, entry) in range.take_while(|(id, _)| id.starts_with(prefix)) {
            let record = entry.record();
            let dead = record.dead();
            if window.contains(record.stamp, id, dead)
                && (dead || !t.moderation.rules.is_blocked(&record.author))
            {
                visit(id, dead, record.stamp);
            }
        }
        Ok(())
    }

    fn lacks(&self, (id, dead, stamp): &Listed) -> Result<bool> {
        let t = self.transcript;
        Ok(match t.entries.get(id) {
            Some(entry) => *dead && !entry.record().dead(),
            // Unknown records at or below the floor would be rejected again.
            None => t
                .floor
                .as_ref()
                .is_none_or(|(s, key)| (*stamp, id) > (*s, key)),
        })
    }
}

pub struct Transcript {
    room: Room,
    key: SigningKey,
    author: String,
    since: i64,
    history: History,
    pub revision: u64,
    pub moderation: RoomRules,
    pub profiles: crate::profile::Profiles,
    pub profile_revision: u64,
    pub budget: Option<SharedBudget>,
    clock: i64,
    entries: BTreeMap<String, Entry>,
    posts: BTreeSet<Position>,
    receipts: BTreeSet<Position>,
    // If a receipt must be evicted, reject *all* older records rather than resurrecting a post.
    floor: Option<Position>,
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
            moderation: RoomRules::default(),
            profiles: crate::profile::Profiles::default(),
            profile_revision: 0,
            budget: None,
            clock: since,
            entries: BTreeMap::new(),
            posts: BTreeSet::new(),
            receipts: BTreeSet::new(),
            floor: None,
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
                WINDOW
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

    pub fn author(&self) -> &str {
        &self.author
    }

    pub fn apply_profile(&mut self, update: crate::profile::Update) -> bool {
        self.profiles.apply(&self.room.id, update)
    }

    pub fn avatars(&self) -> BTreeMap<&str, &str> {
        let authors: BTreeSet<_> = self
            .posts
            .iter()
            .filter_map(|(_, id)| {
                self.visible_message(id)
                    .map(|(entry, _)| entry.record().author.as_str())
            })
            .collect();
        self.profiles.view(|author| authors.contains(author))
    }

    pub fn profile_update(&self, revision: u64, image: Option<String>) -> crate::profile::Update {
        crate::profile::Update::new(&self.key, &self.room.id, revision, image)
    }

    pub async fn refresh_profiles(&mut self, scope: &str) -> Result<bool> {
        if !self.retained() {
            return Ok(false);
        }
        let (revision, patch) =
            crate::storage::profiles(scope, &self.room.id, self.profile_revision).await?;
        let Some(patch) = patch else {
            return Ok(false);
        };
        for update in serde_json::from_str::<Vec<crate::profile::Update>>(&patch)? {
            if self
                .profiles
                .get(&update.author)
                .is_none_or(|old| old.signature != update.signature)
                && update.verified(&self.room.id)
            {
                self.profiles.apply(&self.room.id, update);
            }
        }
        self.profile_revision = revision;
        Ok(true)
    }

    pub async fn refresh_rules(&mut self, scope: &str) -> Result<bool> {
        Ok(self.moderation.sync(scope, &self.room.id, false).await?.1)
    }

    pub async fn sync_state(&mut self, scope: &str) -> Result<(u64, bool)> {
        self.moderation
            .sync(scope, &self.room.id, self.room.history)
            .await
    }

    pub async fn change_rules(&mut self, scope: &str, action: &str, value: &str) -> Result<()> {
        self.moderation
            .change(scope, &self.room.id, action, value)
            .await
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
        self.expire(now);
    }

    pub fn retained(&self) -> bool {
        self.room.history
    }

    pub fn has_holdings(&self) -> bool {
        self.retained()
            && (!self.entries.is_empty() || self.floor.is_some() || !self.profiles.is_empty())
    }

    #[cfg(test)]
    pub fn post(
        &self,
        text: &str,
        now: i64,
        handle: Option<&str>,
        trip: Option<&SigningKey>,
    ) -> Result<Packet> {
        self.post_rich(text, now, handle, trip, Rich::default())
    }

    pub fn post_rich(
        &self,
        text: &str,
        now: i64,
        handle: Option<&str>,
        trip: Option<&SigningKey>,
        rich: Rich,
    ) -> Result<Packet> {
        ensure!(
            !self.moderation.rules.is_blocked(&self.author),
            Rejection::Blocked.message()
        );
        if let Some(budget) = &self.budget {
            budget
                .borrow()
                .check(&self.room.id, &self.author, now)
                .map_err(|reason| anyhow::anyhow!(reason.message()))?;
        }
        let record = if rich.is_empty() {
            match handle {
                Some(name) => Record::named(&self.key, &self.room.id, now, text, name, trip)?,
                None => Record::new(&self.key, &self.room.id, now, text)?,
            }
        } else {
            Record::rich(
                &self.key,
                &self.room.id,
                now,
                text,
                handle.map(|name| (name, trip)),
                rich,
            )?
        };
        Ok(Packet::Item(record))
    }

    pub fn preview(&self, record: &Record, bytes: &[u8]) -> Option<Vec<u8>> {
        let key = BlobKey {
            room: self.room.id.clone(),
            post: record.id(&self.room.id),
            image: record.rich_data()?.image.clone()?,
        };
        Preview::create(&self.key, &key, bytes)?.encode().ok()
    }

    pub fn retract(&self, id: &str, now: i64) -> Result<Packet> {
        let record = self
            .entries
            .get(id)
            .with_context(|| tr("Post not found", "発言が見つかりません"))?
            .record();
        ensure!(
            record.stamp > now - WINDOW && !record.dead(),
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
        let Some(id) = self.above_floor_id(&record) else {
            return false;
        };
        if !record.dead()
            && (self.moderation.rules.is_blocked(&record.author)
                || self.entries.contains_key(&id)
                || (self.posts.len() >= self.history.posts
                    && self
                        .posts
                        .first()
                        .is_some_and(|(s, key)| (record.stamp, &id) <= (*s, key)))
                || !self
                    .budget
                    .get_or_insert_with(Default::default)
                    .borrow_mut()
                    .admit(&self.room.id, &record.author, record.stamp, &id))
        {
            return false;
        }
        self.insert(id, record)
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
        let allowed = broadcast && merged.kept && record.stamp > now - WINDOW;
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
        if let Some(budget) = &self.budget {
            budget.borrow_mut().expire(now);
        }
        let before = self.posts.len();
        let old_clock = std::mem::replace(&mut self.clock, now);
        for (positions, age) in [
            (&mut self.posts, self.history.age_ms()),
            (&mut self.receipts, WINDOW),
        ] {
            while positions.first().is_some_and(|p| p.0 <= now - age)
                || positions.len() > self.history.posts
            {
                let (_, expired) = positions.pop_first().unwrap();
                self.entries.remove(&expired);
            }
        }
        before != self.posts.len()
            || (self.history.age_ms() > WINDOW
                && now > old_clock
                && self
                    .posts
                    .range(
                        (old_clock - WINDOW + 1, String::new())..(now - WINDOW + 1, String::new()),
                    )
                    .any(|(_, id)| self.entries[id].record().author == self.author))
    }

    fn post_cutoff(&self, now: i64) -> Option<&Position> {
        self.posts
            .range(
                (now - self.history.sync_ms() + 1, String::new())..(now + SKEW + 1, String::new()),
            )
            .nth_back(self.history.sync_posts() - 1)
    }

    fn compare(
        &self,
        now: i64,
        compare: impl FnOnce(&Retained) -> Result<Vec<Packet>>,
    ) -> Result<Vec<Vec<u8>>> {
        compare(&Retained {
            transcript: self,
            now,
        })?
        .iter()
        .map(Packet::encode)
        .collect()
    }

    fn shareable(
        &self,
        id: &str,
        dead: bool,
        cutoff: Option<&Position>,
        now: i64,
    ) -> Option<&Entry> {
        let entry = self.entries.get(id)?;
        let record = entry.record();
        let eligible = record.stamp > now - self.history.sync_ms()
            && record.stamp <= now + SKEW
            && (record.dead()
                || (!dead
                    && !self.moderation.rules.is_blocked(&record.author)
                    && cutoff
                        .is_none_or(|(stamp, key)| (record.stamp, id) >= (*stamp, key.as_str()))));
        eligible.then_some(entry)
    }

    fn reply(
        &self,
        id: &str,
        dead: bool,
        cutoff: Option<&Position>,
        now: i64,
    ) -> Result<Option<Vec<u8>>> {
        self.shareable(id, dead, cutoff, now)
            .map(|entry| entry.packet.encode())
            .transpose()
    }

    // A previously assembled response can outlive the rule or history snapshot
    // used to assemble it. Recheck it without dropping unrelated withdrawals.
    pub fn refresh_wire(&self, wire: Vec<u8>, now: i64) -> Result<Option<Vec<u8>>> {
        let cutoff = self.post_cutoff(now);
        let refresh = |page: &mut Vec<Listed>| {
            page.retain_mut(|(id, dead, _)| {
                if let Some(entry) = self.shareable(id, *dead, cutoff, now) {
                    *dead = entry.record().dead();
                    true
                } else {
                    false
                }
            });
        };
        match serde_json::from_slice(&wire)? {
            Packet::Item(r) => self.reply(&r.id(&self.room.id), r.dead(), cutoff, now),
            Packet::Offer(mut page) => {
                refresh(&mut page);
                (!page.is_empty())
                    .then(|| Packet::Offer(page).encode())
                    .transpose()
            }
            // An empty listing still asks for everything under its prefix.
            Packet::Listing(mut listing) => {
                refresh(&mut listing.items);
                Packet::Listing(listing).encode().map(Some)
            }
            Packet::Profile(update) => {
                if self.moderation.rules.is_blocked(&update.author) {
                    return Ok(None);
                }
                self.profiles
                    .get(&update.author)
                    .map(|current| Packet::Profile(current.clone()).encode())
                    .transpose()
            }
            Packet::ProfileOffer(items) => self.refresh_profile_page(items, Packet::ProfileOffer),
            Packet::ProfileNeed(items) => self.refresh_profile_page(items, Packet::ProfileNeed),
            _ => Ok(Some(wire)),
        }
    }

    fn refresh_profile_page(
        &self,
        mut page: Vec<crate::profile::Entry>,
        wrap: impl FnOnce(Vec<crate::profile::Entry>) -> Packet,
    ) -> Result<Option<Vec<u8>>> {
        page.retain(|(author, _, _)| !self.moderation.rules.is_blocked(author));
        (!page.is_empty()).then(|| wrap(page).encode()).transpose()
    }

    pub fn current_wire(&self, id: &str, now: i64) -> Result<Option<Vec<u8>>> {
        self.reply(id, false, self.post_cutoff(now), now)
    }

    /// Start a comparison with every peer in the room. Those that already agree stay silent.
    pub fn digest(&mut self, now: i64) -> Result<Vec<Vec<u8>>> {
        if !self.retained() {
            return Ok(Vec::new());
        }
        self.expire(now);
        self.compare(now, |archive| reconcile::root(archive))
    }

    pub(super) fn profile_offer(&self) -> Result<Vec<Vec<u8>>> {
        self.profiles.offer(&self.room.id, |author| {
            !self.moderation.rules.is_blocked(author)
        })
    }

    pub fn receive(&mut self, packet: Packet, now: i64) -> Result<Incoming> {
        let mut replies = Vec::new();
        match packet {
            Packet::Item(record) => {
                let oldest = if record.dead() {
                    now - WINDOW
                } else if self.retained() {
                    now - self.history.sync_ms()
                } else {
                    (self.since - SKEW).max(now - WINDOW)
                };
                if record.verified(&self.room.id, oldest, now) {
                    return Ok(Incoming::Verified(record));
                }
            }
            Packet::Digest(digest) if self.retained() => {
                replies = self.compare(now, |archive| digest.answer(archive))?;
            }
            Packet::Listing(listing) if self.retained() => {
                replies = self.compare(now, |archive| listing.answer(archive))?;
            }
            Packet::ProfileOffer(items) => {
                replies = self.profiles.need(&self.room.id, items, |author| {
                    !self.moderation.rules.is_blocked(author)
                })?;
            }
            Packet::ProfileNeed(items) => {
                replies = self.profiles.serve(&self.room.id, items, |author| {
                    !self.moderation.rules.is_blocked(author)
                })?;
            }
            Packet::Offer(items) if self.retained() => {
                replies = self.compare(now, |archive| reconcile::request(archive, items))?;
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

    fn visible_message(&self, id: &str) -> Option<(&Entry, &str)> {
        let entry = self.entries.get(id)?;
        let record = entry.record();
        let Body::Message { text, .. } = &record.body else {
            return None;
        };
        (!self.moderation.rules.hidden(&record.author, text)).then_some((entry, text))
    }

    pub fn image(&self, id: &str) -> Option<&Image> {
        self.visible_message(id)?
            .0
            .record()
            .rich_data()?
            .image
            .as_ref()
    }

    pub fn attachment(&self, id: &str) -> Option<&Image> {
        self.entries.get(id)?.record().rich_data()?.image.as_ref()
    }

    pub fn shared_image(&self, id: &str, now: i64) -> Option<&Image> {
        self.shareable(id, false, self.post_cutoff(now), now)?
            .record()
            .rich_data()?
            .image
            .as_ref()
    }

    pub fn visible_record(&self, id: &str) -> Option<&Record> {
        Some(self.visible_message(id)?.0.record())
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
            sender_key: &'a str,
            anonymous: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            rich: Option<serde_json::Value>,
            mentioned: bool,
        }
        let Some(t) = self.0 else {
            return serializer.collect_seq(std::iter::empty::<Message>());
        };
        let anonymous = tr("Anonymous", "名無しさん");
        serializer.collect_seq(t.posts.iter().filter_map(|(_, id)| {
            let (entry, text) = t.visible_message(id)?;
            let record = entry.record();
            let rich = record.rich_data();
            Some(Message {
                id,
                text,
                mine: record.author == t.author,
                retractable: record.author == t.author && record.stamp > t.clock - WINDOW,
                anonymous: entry.label.is_none(),
                author: entry.label.as_deref().unwrap_or(anonymous),
                sender_key: &record.author,
                rich: rich.map(Rich::view),
                mentioned: rich.is_some_and(|rich| rich.mentions.contains(&t.author)),
            })
        }))
    }
}
