use super::*;
use crate::{
    profile::{Entry, MAX_PROFILES, Profiles, Update},
    protocol::UploadImage,
};
use rusqlite::TransactionBehavior;

pub(super) const HELLO_INTERVAL: i64 = 60_000;

pub(super) fn setup(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS avatar_choice(
            slot INTEGER PRIMARY KEY CHECK(slot=1),
            revision BLOB NOT NULL CHECK(length(revision)=8), image TEXT);
         CREATE TABLE IF NOT EXISTS room_posting_keys(
            room TEXT PRIMARY KEY, seed BLOB NOT NULL CHECK(length(seed)=32)) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS room_profiles(
            room TEXT NOT NULL, author TEXT NOT NULL,
            revision BLOB NOT NULL CHECK(length(revision)=8), digest TEXT NOT NULL,
            packet BLOB NOT NULL, local INTEGER NOT NULL, PRIMARY KEY(room,author)) WITHOUT ROWID;",
    )?;
    Ok(())
}

pub(super) fn room_key(db: &Connection, room: &str) -> Result<SigningKey> {
    let seed: Option<[u8; 32]> = db
        .prepare_cached("SELECT seed FROM room_posting_keys WHERE room=?1")?
        .query_row([room], |r| r.get(0))
        .optional()?;
    let seed = match seed {
        Some(seed) => seed,
        None => {
            let mut seed = [0; 32];
            getrandom::fill(&mut seed)?;
            db.execute(
                "INSERT INTO room_posting_keys VALUES(?1,?2)",
                params![room, &seed[..]],
            )?;
            seed
        }
    };
    Ok(SigningKey::from_bytes(&seed))
}

struct Choice {
    revision: u64,
    image: Option<String>,
}

fn choice(db: &Connection) -> Result<Option<Choice>> {
    Ok(db
        .query_row(
            "SELECT revision,image FROM avatar_choice WHERE slot=1",
            [],
            |r| {
                Ok(Choice {
                    revision: u64::from_be_bytes(r.get(0)?),
                    image: r.get(1)?,
                })
            },
        )
        .optional()?)
}

fn next_revision(previous: u64) -> Result<u64> {
    previous.checked_add(1).context("avatar revision exhausted")
}

fn save_choice(db: &Connection, image: Option<String>) -> Result<Choice> {
    let previous: Option<[u8; 8]> = db
        .query_row("SELECT revision FROM avatar_choice WHERE slot=1", [], |r| {
            r.get(0)
        })
        .optional()?;
    let revision = next_revision(previous.map_or(0, u64::from_be_bytes))?;
    db.execute(
        "INSERT INTO avatar_choice VALUES(1,?1,?2)
         ON CONFLICT(slot) DO UPDATE SET revision=excluded.revision,image=excluded.image",
        params![&revision.to_be_bytes()[..], image],
    )?;
    Ok(Choice { revision, image })
}

fn decode(bytes: &[u8]) -> Result<Update> {
    let Packet::Profile(update) = serde_json::from_slice(bytes)? else {
        bail!("invalid stored avatar update");
    };
    Ok(update)
}

fn load(db: &Connection, room: &str, allowed: impl Fn(&str) -> bool) -> Result<Profiles> {
    let mut profiles = Profiles::default();
    let mut stmt = db.prepare_cached("SELECT author,packet FROM room_profiles WHERE room=?1")?;
    let mut rows = stmt.query([room])?;
    while let Some(row) = rows.next()? {
        if allowed(row.get_ref(0)?.as_str()?) {
            profiles.apply(room, decode(row.get_ref(1)?.as_blob()?)?);
        }
    }
    Ok(profiles)
}

fn load_for<'a>(
    db: &Connection,
    room: &str,
    authors: impl IntoIterator<Item = &'a str>,
) -> Result<Profiles> {
    let mut profiles = Profiles::default();
    let mut stmt =
        db.prepare_cached("SELECT packet FROM room_profiles WHERE room=?1 AND author=?2")?;
    for author in authors {
        if profiles.get(author).is_some() {
            continue;
        }
        let mut rows = stmt.query(params![room, author])?;
        if let Some(row) = rows.next()? {
            profiles.apply(room, decode(row.get_ref(0)?.as_blob()?)?);
        }
    }
    Ok(profiles)
}

fn store(db: &Connection, room: &str, update: &Update, bytes: &[u8], local: bool) -> Result<bool> {
    let (revision, digest) = update.rank(room);
    // Big-endian blobs preserve the full unsigned ordering in SQLite. Never evict
    // another author's signed state or tombstone to make room for a new author.
    Ok(db
        .prepare_cached(
            "INSERT INTO room_profiles(room,author,revision,digest,packet,local)
         SELECT ?1,?2,?3,?4,?5,?6 WHERE ?6 OR
            EXISTS(SELECT 1 FROM room_profiles WHERE room=?1 AND author=?2) OR
            (SELECT count(*) FROM room_profiles WHERE room=?1 AND local=0)<?7
         ON CONFLICT(room,author) DO UPDATE SET revision=excluded.revision,digest=excluded.digest,
            packet=excluded.packet,local=max(room_profiles.local,excluded.local)
         WHERE (excluded.revision,excluded.digest)>(room_profiles.revision,room_profiles.digest)",
        )?
        .execute(params![
            room,
            update.author,
            &revision.to_be_bytes()[..],
            digest,
            bytes,
            local,
            (MAX_PROFILES - 1) as i64
        ])?
        != 0)
}

fn publication(
    joined: &Joined,
    choice: Choice,
    previous: Option<&Update>,
) -> Result<Option<Packet>> {
    if joined.policy.rules.is_blocked(&joined.author) {
        return Ok(None);
    }
    let revision = if let Some(previous) = previous {
        if previous.revision >= choice.revision && previous.image == choice.image {
            return Ok(None);
        }
        choice.revision.max(next_revision(previous.revision)?)
    } else {
        choice.revision
    };
    Ok(Some(Packet::Profile(Update::new(
        &joined.key,
        &joined.room.id,
        revision,
        choice.image,
    ))))
}

fn publish_retained(db: &Connection, joined: &Joined, choice: Choice) -> Result<Option<Vec<u8>>> {
    let room = &joined.room.id;
    let previous = db
        .prepare_cached("SELECT packet FROM room_profiles WHERE room=?1 AND author=?2")?
        .query_row(params![room, joined.author], |r| {
            Ok(decode(r.get_ref(0)?.as_blob()?))
        })
        .optional()?
        .transpose()?;
    if previous.is_none() && choice.image.is_none() {
        return Ok(None);
    }
    let Some(packet) = publication(joined, choice, previous.as_ref())? else {
        return Ok(None);
    };
    let bytes = packet.encode()?;
    let Packet::Profile(update) = packet else {
        unreachable!()
    };
    ensure!(
        store(db, room, &update, &bytes, true)?,
        "avatar revision did not advance"
    );
    Ok(Some(bytes))
}

pub(super) fn enter_retained(db: &Connection, joined: &Joined) -> Result<Option<Vec<u8>>> {
    let Some(choice) = choice(db)? else {
        return Ok(None);
    };
    publish_retained(db, joined, choice)
}

impl LiveRoom {
    fn receive_avatar(&mut self, room: &str, update: Update, local_author: &str) {
        // Leave one slot for our avatar while admitting updates for any known author.
        if self.profiles.len() < MAX_PROFILES - 1
            || update.author == local_author
            || self.profiles.get(&update.author).is_some()
            || self.profiles.get(local_author).is_some()
        {
            self.profiles.apply(room, update);
        }
    }

    fn stage_avatar(&self, joined: &Joined, choice: Choice) -> Result<Option<(Update, Vec<u8>)>> {
        let Some(packet) = publication(joined, choice, self.profiles.get(&joined.author))? else {
            return Ok(None);
        };
        let bytes = packet.encode()?;
        let Packet::Profile(update) = packet else {
            unreachable!()
        };
        Ok(Some((update, bytes)))
    }

    pub(super) fn enter_avatar(
        &mut self,
        db: &Connection,
        joined: &Joined,
    ) -> Result<Option<Vec<u8>>> {
        let Some(choice) = choice(db)? else {
            return Ok(None);
        };
        let Some((update, bytes)) = self.stage_avatar(joined, choice)? else {
            return Ok(None);
        };
        self.profiles.apply(&joined.room.id, update);
        Ok(Some(bytes))
    }
}

pub(super) enum Transfer {
    Offer,
    Need(Vec<Entry>),
    Serve(Vec<Entry>),
}

impl Model {
    pub(super) fn avatar_view(&self, authors: &BTreeSet<&str>) -> Result<(Value, Option<String>)> {
        let Some(joined) = &self.joined else {
            return Ok((json!({}), None));
        };
        let room = &joined.room.id;
        let avatars = if authors.is_empty() {
            json!({})
        } else if joined.room.history {
            json!(load_for(&self.durable, room, authors.iter().copied())?.view(|_| true))
        } else {
            let live = self
                .live_rooms
                .iter()
                .find(|live| live.id == *room)
                .expect("current live room");
            json!(live.profiles.view(|author| authors.contains(author)))
        };
        Ok((
            avatars,
            choice(&self.durable)?.and_then(|choice| choice.image),
        ))
    }

    pub(super) fn set_avatar(&mut self, upload: Option<UploadImage>) -> Result<Vec<Cmd>> {
        self.sync_room_block()?;
        self.current_for_send()?;
        let image = upload.as_ref().map(crate::profile::normalize).transpose()?;
        let joined = self.joined.as_mut().expect("current room checked");
        let tx = self
            .durable
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure!(
            preferences::available(&tx, &joined.room.id)?,
            self.language.text(
                "The active room changed. Try again from the current room.",
                "開いている部屋が変わりました。現在の部屋からやり直してください。",
            )
        );
        policy::sync(&tx, joined, &mut self.watchers)?;
        if joined.policy.rules.is_blocked(&joined.author) {
            Admission::Blocked.require_send(self.language)?;
        }
        let choice = save_choice(&tx, image)?;
        if joined.room.history {
            let bytes = publish_retained(&tx, joined, choice)?;
            tx.commit()?;
            Ok(bytes.into_iter().map(Cmd::Send).collect())
        } else {
            let room = &joined.room.id;
            let live = self
                .live_rooms
                .iter_mut()
                .find(|live| live.id == *room)
                .expect("current live room");
            let pending = live.stage_avatar(joined, choice)?;
            tx.commit()?;
            let Some((update, bytes)) = pending else {
                return Ok(vec![]);
            };
            live.profiles.apply(room, update);
            Ok(vec![Cmd::Send(bytes)])
        }
    }

    pub(super) fn receive_avatar(
        &mut self,
        room: &str,
        update: Update,
        bytes: &[u8],
    ) -> Result<()> {
        if !update.verified(room) {
            return Ok(());
        }
        let foreground = self.joined.as_ref().is_some_and(|j| j.room.id == room);
        let mut no_watchers = None;
        let (j, watchers) = if foreground {
            (self.joined.as_mut().unwrap(), &mut self.watchers)
        } else if let Some(j) = self.background.get_mut(room) {
            (j, &mut no_watchers)
        } else {
            return Ok(());
        };
        let tx = self.durable.transaction_with_behavior(if j.room.history {
            TransactionBehavior::Immediate
        } else {
            TransactionBehavior::Deferred
        })?;
        if !preferences::available(&tx, room)? {
            return Ok(());
        }
        policy::sync(&tx, j, watchers)?;
        if j.policy.rules.is_blocked(&update.author) {
            return Ok(());
        }
        let retained = j.room.history;
        let stored = retained && store(&tx, room, &update, bytes, false)?;
        if stored {
            Self::retain_room_metadata(&tx, &j.room, now())?;
        }
        tx.commit()?;
        if stored && let Some(listing) = self.listings.get_mut(room) {
            listing.pinned = true;
        }
        if !retained {
            self.live_rooms
                .iter_mut()
                .find(|live| live.id == room)
                .expect("current live room")
                .receive_avatar(room, update, &j.author);
        }
        Ok(())
    }

    // A queued reply may have been superseded before the transport was ready.
    pub(super) fn refresh_avatar_wire(
        &self,
        db: &Connection,
        room: &str,
        queued: &Update,
        bytes: &mut Vec<u8>,
    ) -> Result<bool> {
        if let Some(live) = self.live_rooms.iter().find(|live| live.id == room) {
            let Some(current) = live.profiles.get(&queued.author) else {
                return Ok(false);
            };
            if current.signature != queued.signature {
                *bytes = Packet::Profile(current.clone()).encode()?;
            }
            return Ok(true);
        }
        let mut stmt =
            db.prepare_cached("SELECT packet FROM room_profiles WHERE room=?1 AND author=?2")?;
        let mut rows = stmt.query(params![room, queued.author])?;
        let Some(row) = rows.next()? else {
            return Ok(false);
        };
        let saved = row.get_ref(0)?.as_blob()?;
        if saved != bytes.as_slice() {
            bytes.clear();
            bytes.extend_from_slice(saved);
        }
        Ok(true)
    }

    pub(super) fn profile_packets(&mut self, room: &str, packets: Transfer) -> Result<Vec<Cmd>> {
        let foreground = self.joined.as_ref().is_some_and(|j| j.room.id == room);
        let mut no_watchers = None;
        let (j, watchers) = if foreground {
            (self.joined.as_mut().unwrap(), &mut self.watchers)
        } else if let Some(j) = self.background.get_mut(room) {
            (j, &mut no_watchers)
        } else {
            return Ok(vec![]);
        };
        let tx = self.durable.unchecked_transaction()?;
        if !preferences::available(&tx, room)? {
            return Ok(vec![]);
        }
        policy::sync(&tx, j, watchers)?;
        let allowed = |author: &str| !j.policy.rules.is_blocked(author);
        let loaded;
        let profiles = if j.room.history {
            loaded = match &packets {
                Transfer::Offer => load(&tx, room, allowed)?,
                Transfer::Need(items) | Transfer::Serve(items) => load_for(
                    &tx,
                    room,
                    items
                        .iter()
                        .map(|entry| entry.0.as_str())
                        .filter(|author| allowed(author)),
                )?,
            };
            &loaded
        } else {
            &self
                .live_rooms
                .iter()
                .find(|live| live.id == room)
                .expect("current live room")
                .profiles
        };
        let bytes = match packets {
            Transfer::Offer => profiles.offer(room, allowed)?,
            Transfer::Need(items) => profiles.need(room, items, allowed)?,
            Transfer::Serve(items) => profiles.serve(room, items, allowed)?,
        };
        Ok(bytes
            .into_iter()
            .map(|wire| room_send(room, foreground, wire))
            .collect())
    }

    pub(super) fn profile_offer(&mut self, room: &str, time: i64) -> Result<Vec<Cmd>> {
        let joined = self
            .joined
            .as_mut()
            .filter(|j| j.room.id == room)
            .or_else(|| self.background.get_mut(room));
        let Some(j) = joined else { return Ok(vec![]) };
        // Hello is unsolicited gossip; cap whole-inventory responses per room.
        if j.last_profile_offer.is_some_and(|last| last > time - 2_000) {
            return Ok(vec![]);
        }
        j.last_profile_offer = Some(time);
        self.profile_packets(room, Transfer::Offer)
    }
}
