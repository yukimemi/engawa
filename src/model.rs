use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use ed25519_dalek::{Signer, SigningKey};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use crate::config::Identity;
use crate::network::{Cmd, Event};
use crate::protocol::{
    Body, DEFAULTS, FRAME, PAGE, POSTS, PRESENCE, Packet, ROOMS, Record, Room, SKEW, WEEK, digest,
    is_hex,
};
use crate::scope::Scope;

mod lifecycle;

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

struct Listing {
    room: Room,
    pinned: bool,
    favorite: bool,
    owned: bool,
    seen: Option<i64>,
}

fn field<'a>(data: &'a Value, key: &str) -> Result<&'a str> {
    data[key].as_str().context("入力が不正です")
}

fn setup(db: &Connection) -> Result<()> {
    db.busy_timeout(Duration::from_secs(3))?;
    db.execute_batch(
        "PRAGMA secure_delete=ON; PRAGMA temp_store=MEMORY;
        CREATE TABLE IF NOT EXISTS records(
            room TEXT NOT NULL, id TEXT NOT NULL, stamp INTEGER NOT NULL, dead INTEGER NOT NULL,
            packet BLOB NOT NULL, local_withdrawal TEXT, PRIMARY KEY(room,id)) WITHOUT ROWID;
        CREATE INDEX IF NOT EXISTS recent ON records(room,dead,stamp,id);
        CREATE INDEX IF NOT EXISTS expiry ON records(stamp);",
    )?;
    Ok(())
}

fn load_trip_key(db: &mut Connection) -> Result<SigningKey> {
    // Taking the write lock before reading guarantees simultaneous sessions use the same key.
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS trip_key(
            slot INTEGER PRIMARY KEY CHECK(slot=1), seed BLOB NOT NULL CHECK(length(seed)=32))",
    )?;
    let seed: Option<[u8; 32]> = tx
        .query_row("SELECT seed FROM trip_key WHERE slot=1", [], |r| r.get(0))
        .optional()?;
    let seed = match seed {
        Some(seed) => seed,
        None => {
            let mut seed = [0; 32];
            getrandom::fill(&mut seed)?;
            tx.execute("INSERT INTO trip_key VALUES(1,?1)", [&seed[..]])?;
            seed
        }
    };
    tx.commit()?;
    Ok(SigningKey::from_bytes(&seed))
}

struct View {
    id: String,
    stamp: i64,
    text: String,
    author: Option<String>,
    mine: bool,
}

impl View {
    fn from_record(id: String, mine: &str, record: Record) -> Option<Self> {
        let author = record.display_author();
        let Body::Message { text, .. } = record.body else {
            return None;
        };
        Some(Self {
            id,
            stamp: record.stamp,
            text,
            author,
            mine: mine == record.author,
        })
    }
}

struct Joined {
    room: Room,
    subscribed: bool,
    key: SigningKey,
    author: String,
    since: i64,
    visible: Vec<View>,
    // More than a window of ephemeral withdrawals advances a local replay cutoff.
    ephemeral_floor: Option<(i64, String)>,
    offer_after: Option<String>,
    last_offer: Option<i64>,
}

pub struct Model {
    scope: Scope,
    veranda_name: Option<String>,
    durable: Connection,
    // A separate memory-only database never opens the profile file, journal or temporary files.
    volatile: Connection,
    session: [u8; 32],
    identity: Option<(String, Option<SigningKey>)>,
    listings: BTreeMap<String, Listing>,
    favorites: Vec<String>,
    joined: Option<Joined>,
    invite_endpoint: Option<(String, String)>,
    status: String,
    version: i64,
    lifecycle_cursor: String,
    corrections_left: usize,
}

impl Model {
    pub fn open(
        dir: &Path,
        favorites: Vec<Room>,
        scope: Scope,
        veranda_name: Option<String>,
        identity: Option<Identity>,
    ) -> Result<Self> {
        // Leave the existing public profile in place. A private profile is keyed by the
        // opaque scope ID, never by the bearer secret or the changeable display name.
        let private_dir = scope.scope_id().map(|id| dir.join("verandas").join(id));
        ensure!(
            private_dir.is_some() == veranda_name.is_some(),
            "private verandas require both a name and a key"
        );
        let dir = private_dir.as_deref().unwrap_or(dir);
        std::fs::create_dir_all(dir)?;
        let path = dir.join("history.sqlite3");
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            // Protect both a new profile and an existing history file before storing a seed.
            std::fs::File::options()
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(&path)?
                .set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        let mut db = Connection::open(path)?;
        setup(&db)?;
        // Keep a flood of valid seven-day withdrawal receipts from filling the user's disk.
        db.execute_batch("PRAGMA max_page_count=65536;
            CREATE TABLE IF NOT EXISTS rooms(id TEXT PRIMARY KEY, name TEXT NOT NULL, touched INTEGER NOT NULL);")?;
        lifecycle::setup(&db)?;
        let time = now();
        db.execute("DELETE FROM records WHERE stamp<=?1", [time - WEEK])?;
        db.execute("DELETE FROM rooms WHERE touched<=?1 AND NOT EXISTS (SELECT 1 FROM records WHERE records.room=rooms.id)", [time - WEEK])?;
        let volatile = Connection::open_in_memory()?;
        setup(&volatile)?;
        volatile.execute_batch(
            "CREATE TABLE floors(room TEXT PRIMARY KEY, stamp INTEGER NOT NULL, id TEXT NOT NULL)",
        )?;
        let mut session = [0; 32];
        getrandom::fill(&mut session)?;
        let mut listings = BTreeMap::new();
        for (name, _, history) in DEFAULTS {
            let room = scope.room(name, history)?;
            listings.insert(
                room.id.clone(),
                Listing {
                    room,
                    pinned: true,
                    favorite: false,
                    owned: false,
                    seen: None,
                },
            );
        }
        let mut favorite_ids = Vec::with_capacity(favorites.len());
        for room in favorites {
            let room = scope.room(&room.name, room.history)?;
            let listing = listings.entry(room.id.clone()).or_insert_with(|| Listing {
                room,
                pinned: true,
                seen: None,
                favorite: false,
                owned: false,
            });
            if !listing.favorite {
                favorite_ids.push(listing.room.id.clone());
                listing.favorite = true;
            }
        }
        ensure!(
            listings.len() <= ROOMS,
            "too many configured favorite rooms"
        );
        lifecycle::restore(&scope, &db, &mut listings)?;
        {
            let mut rows =
                db.prepare("SELECT id,name FROM rooms ORDER BY touched DESC LIMIT ?1")?;
            for row in rows.query_map([ROOMS as i64], |r| {
                Ok(Room {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    history: true,
                    owner: None,
                })
            })? {
                let room = row?;
                if listings.len() >= ROOMS {
                    break;
                }
                if scope.accepts(&room) && !listings.contains_key(&room.id) {
                    listings.insert(
                        room.id.clone(),
                        Listing {
                            room,
                            pinned: true,
                            owned: false,
                            favorite: false,
                            seen: None,
                        },
                    );
                }
            }
        }
        let identity = match identity {
            Some(identity) => {
                let key = identity.trip.then(|| load_trip_key(&mut db)).transpose()?;
                Some((identity.name, key))
            }
            None => None,
        };
        let version = db.query_row("PRAGMA data_version", [], |r| r.get(0))?;
        Ok(Self {
            scope,
            veranda_name,
            durable: db,
            volatile,
            session,
            identity,
            listings,
            favorites: favorite_ids,
            joined: None,
            invite_endpoint: None,
            status: "ロビーで参加者を探しています".into(),
            version,
            lifecycle_cursor: String::new(),
            corrections_left: lifecycle::BATCH,
        })
    }

    pub fn state(&self) -> Value {
        let time = now();
        let current = self.joined.as_ref().map(|j| &j.room.id);
        let favorites = self.favorites.iter().map(|id| &self.listings[id]);
        let rooms: Vec<_> = favorites.chain(self.listings.values().filter(|r| !r.favorite)).map(|r| json!({
            "id": r.room.id, "name": r.room.name, "history": r.room.history,
            "managed": r.room.owner.is_some(), "owned": r.owned,
            "active": Some(&r.room.id) == current || r.seen.is_some_and(|s| s > time - PRESENCE)
        })).collect();
        let messages: Vec<_> = self
            .joined
            .iter()
            .flat_map(|j| &j.visible)
            .filter(|m| m.stamp > time - WEEK)
            .map(|m| {
                json!({"id": m.id, "text": m.text, "mine": m.mine,
                "author": m.author.as_deref().unwrap_or("名無しさん")})
            })
            .collect();
        let (invite, lobby_invite) = self.invites();
        json!({"rooms": rooms, "room": current, "messages": messages, "status": self.status,
            "veranda": self.veranda_name, "invite": invite, "lobby_invite": lobby_invite})
    }

    fn invites(&self) -> (Value, Value) {
        let Some((peer, relay)) = &self.invite_endpoint else {
            return (Value::Null, Value::Null);
        };
        let mut base = match self.scope.key_hex() {
            Some(key) => json!({
                "v": 2, "peer": peer, "relay": relay, "veranda": self.veranda_name, "key": key,
            }),
            None => json!({"v": 1, "peer": peer, "relay": relay}),
        };
        let room = if let Some(j) = self.joined.as_ref().filter(|j| j.subscribed) {
            let mut invite = base.clone();
            invite["room"] = j.room.id.as_str().into();
            invite["name"] = j.room.name.as_str().into();
            invite["history"] = j.room.history.into();
            if let Some(owner) = &j.room.owner {
                invite["v"] = (if self.veranda_name.is_some() { 4 } else { 3 }).into();
                invite["owner"] = json!(owner);
            }
            invite
        } else {
            Value::Null
        };
        base["kind"] = "lobby".into();
        (room, base)
    }

    fn db(&self, history: bool) -> &Connection {
        if history {
            &self.durable
        } else {
            &self.volatile
        }
    }

    fn refresh(db: &Connection, joined: &mut Joined, time: i64) -> Result<()> {
        let mut stmt = db.prepare_cached("SELECT id,packet,local_withdrawal IS NOT NULL FROM records WHERE room=?1 AND dead=0 AND stamp>?2 ORDER BY stamp,id")?;
        let mut rows = stmt.query(params![joined.room.id, time - WEEK])?;
        let mut visible = Vec::new();
        while let Some(r) = rows.next()? {
            let data = r.get_ref(1)?.as_blob()?;
            if let Packet::Item(record) = serde_json::from_slice(data)?
                && let Some(mut view) = View::from_record(r.get(0)?, &joined.author, record)
            {
                view.mine |= r.get::<_, bool>(2)?;
                visible.push(view);
            }
        }
        joined.visible = visible;
        Ok(())
    }

    fn leave_buffer(&self, time: i64) -> Result<()> {
        // Erase bodies immediately. Keep only receipts still replayable on a quick rejoin.
        self.volatile.execute(
            "DELETE FROM records WHERE dead=0 OR stamp<=?1",
            [time - SKEW],
        )?;
        self.volatile
            .execute("DELETE FROM floors WHERE stamp<=?1", [time - SKEW])?;
        Ok(())
    }

    fn join(&mut self, room: Room, time: i64) -> Result<Vec<Cmd>> {
        let (room, owned) = if room.owner.is_some() {
            let (latest, owned) = lifecycle::lookup(&self.durable, &room.id)?
                .context("部屋の署名情報が見つかりません")?;
            ensure!(
                self.scope.accepts(&latest) && !latest.closed(),
                "この部屋は閉じられました"
            );
            (latest, owned)
        } else {
            (room, false)
        };
        if self.joined.as_ref().is_some_and(|j| j.room.id == room.id) {
            return Ok(vec![]);
        }
        if !self.listings.contains_key(&room.id) && self.listings.len() >= ROOMS {
            let evict = self
                .listings
                .iter()
                .filter(|(_, l)| !l.pinned)
                .min_by_key(|(_, l)| l.seen)
                .map(|(id, _)| id.clone());
            if let Some(id) = evict {
                self.listings.remove(&id);
            } else {
                bail!("部屋の登録上限に達しました");
            }
        }
        let key = SigningKey::from_bytes(
            blake3::keyed_hash(&self.session, room.id.as_bytes()).as_bytes(),
        );
        let author = hex::encode(key.verifying_key().to_bytes());
        let mut joined = Joined {
            key,
            author,
            room,
            subscribed: false,
            since: time,
            visible: vec![],
            ephemeral_floor: None,
            offer_after: None,
            last_offer: None,
        };
        let room = &joined.room;
        if room.history {
            if room.owner.is_some() {
                self.durable
                    .execute("UPDATE managed_rooms SET visited=1 WHERE id=?1", [&room.id])?;
            } else {
                self.durable.execute("INSERT INTO rooms(id,name,touched) VALUES(?1,?2,?3) ON CONFLICT(id) DO UPDATE SET touched=excluded.touched", params![room.id, room.name, time])?;
            }
            Self::refresh(&self.durable, &mut joined, time)?;
        } else {
            joined.ephemeral_floor = self
                .volatile
                .query_row(
                    "SELECT stamp,id FROM floors WHERE room=?1 AND stamp>?2",
                    params![room.id, time - SKEW],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
        }
        self.leave_buffer(time)?;
        let room = &joined.room;
        let cmds = vec![Cmd::Join(room.clone())];
        let listing = self
            .listings
            .entry(room.id.clone())
            .or_insert_with(|| Listing {
                room: room.clone(),
                pinned: false,
                favorite: false,
                owned,
                seen: None,
            });
        listing.room = room.clone();
        listing.pinned |= room.history || owned;
        listing.seen = Some(time);
        self.joined = Some(joined);
        Ok(cmds)
    }

    pub fn action(&mut self, op: &str, data: Value) -> Result<Vec<Cmd>> {
        let time = now();
        match op {
            "rooms" => self.create_room(
                field(&data, "name")?.trim().trim_start_matches('#').trim(),
                data["history"]
                    .as_bool()
                    .context("履歴設定を選んでください")?,
                time,
            ),
            "rename" | "close" => self.revise_room(
                field(&data, "id")?,
                if op == "rename" {
                    Some(field(&data, "name")?.trim().trim_start_matches('#').trim())
                } else {
                    None
                },
                time,
            ),
            "join" => self.join(
                self.listings
                    .get(field(&data, "id")?)
                    .context("部屋が見つかりません")?
                    .room
                    .clone(),
                time,
            ),
            "leave" => {
                self.leave_buffer(time)?;
                self.joined = None;
                Ok(vec![Cmd::Leave])
            }
            "send" | "retract" => {
                let j = self.joined.as_ref().context("部屋に入ってください")?;
                if j.room.owner.is_some() {
                    let closed: bool = self.durable.query_row(
                        "SELECT closed FROM managed_rooms WHERE id=?1",
                        [&j.room.id],
                        |r| r.get(0),
                    )?;
                    ensure!(!closed, "この部屋は閉じられました");
                }
                let record = if op == "send" {
                    let text = field(&data, "text")?;
                    match &self.identity {
                        Some((name, trip)) => {
                            Record::named(&j.key, &j.room.id, time, text, name, trip.as_ref())?
                        }
                        None => Record::new(&j.key, &j.room.id, time, text)?,
                    }
                } else {
                    let id = field(&data, "id")?;
                    ensure!(is_hex(id, 64), "不正な発言IDです");
                    let (bytes, receipt): (Vec<u8>, Option<String>) = self.db(j.room.history).query_row(
                        "SELECT packet,local_withdrawal FROM records WHERE room=?1 AND id=?2 AND dead=0 AND stamp>?3",
                        params![j.room.id,id,time-WEEK], |r| Ok((r.get(0)?, r.get(1)?)))
                        .optional()?.context("発言が見つかりません")?;
                    let Packet::Item(mut item) = serde_json::from_slice(&bytes)? else {
                        bail!("履歴形式が不正です");
                    };
                    if let Some(signature) = receipt {
                        item.body = Body::Withdrawal { signature };
                    } else {
                        item.erase(&j.key, &j.room.id)?;
                    }
                    item
                };
                let packet = Packet::Item(record);
                let bytes = packet.encode()?;
                let Packet::Item(record) = packet else {
                    unreachable!()
                };
                self.apply(record, &bytes)?;
                Ok(vec![Cmd::Send(bytes)])
            }
            _ => bail!("不明な操作です"),
        }
    }

    fn apply(&mut self, rec: Record, bytes: &[u8]) -> Result<()> {
        let Some(j) = self.joined.as_mut() else {
            return Ok(());
        };
        let room = &j.room.id;
        let id = rec.id(room);
        if j.ephemeral_floor
            .as_ref()
            .is_some_and(|(s, i)| (rec.stamp, &id) <= (*s, i))
        {
            return Ok(());
        }
        let db = if j.room.history {
            &mut self.durable
        } else {
            &mut self.volatile
        };
        let tx = db.transaction()?;
        // Retain the per-post withdrawal receipt, not the session's message-signing key.
        let receipt = (j.room.history && !rec.dead() && rec.author == j.author).then(|| {
            let proof = digest("engawa/v1/withdraw", &[id.as_bytes()]);
            hex::encode(j.key.sign(proof.as_bytes()).to_bytes())
        });
        let changed = tx.execute("INSERT INTO records(room,id,stamp,dead,packet,local_withdrawal) VALUES(?1,?2,?3,?4,?5,?6)
            ON CONFLICT(room,id) DO UPDATE SET dead=1,packet=excluded.packet,local_withdrawal=NULL WHERE excluded.dead=1 AND records.dead=0",
            params![room, id, rec.stamp, rec.dead(), bytes, receipt])?;
        if changed == 0 {
            return Ok(());
        }
        let mut floor: Option<(i64, String)> = None;
        if !rec.dead() {
            tx.execute("DELETE FROM records WHERE room=?1 AND id IN
                (SELECT id FROM records WHERE room=?1 AND dead=0 ORDER BY stamp DESC,id DESC LIMIT -1 OFFSET ?2)", params![room, POSTS as i64])?;
        } else if !j.room.history {
            floor = tx.query_row("SELECT stamp,id FROM records WHERE room=?1 AND dead=1 ORDER BY stamp DESC,id DESC LIMIT 1 OFFSET ?2", params![room, POSTS as i64], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
            if let Some((stamp, ref id)) = floor {
                tx.execute(
                    "DELETE FROM records WHERE room=?1 AND (stamp,id)<=(?2,?3)",
                    params![room, stamp, id],
                )?;
                tx.execute(
                    "INSERT OR REPLACE INTO floors(room,stamp,id) VALUES(?1,?2,?3)",
                    params![room, stamp, id],
                )?;
            }
        }
        tx.commit()?;
        if let Some((stamp, id)) = floor {
            j.visible.retain(|v| (v.stamp, &v.id) > (stamp, &id));
            j.ephemeral_floor = Some((stamp, id));
        }
        if rec.dead() {
            j.visible.retain(|v| v.id != id);
        } else if let Some(v) = View::from_record(id, &j.author, rec) {
            match j
                .visible
                .binary_search_by(|o| (o.stamp, &o.id).cmp(&(v.stamp, &v.id)))
            {
                Ok(_) => {}
                Err(at) => j.visible.insert(at, v),
            }
            if j.visible.len() > POSTS {
                j.visible.remove(0);
            }
        }
        Ok(())
    }

    // Keyset paging bounds both the gossip fanout and memory, even with many unexpired withdrawals.
    fn offers(&mut self, time: i64, first: bool) -> Result<Vec<Cmd>> {
        let Some(j) = self.joined.as_mut().filter(|j| j.room.history) else {
            return Ok(vec![]);
        };
        if first {
            if j.last_offer.is_some_and(|last| last > time - 2000) {
                return Ok(vec![]);
            }
            j.offer_after.get_or_insert_with(String::new);
            j.last_offer = Some(time);
        }
        let Some(after) = j.offer_after.as_ref() else {
            return Ok(vec![]);
        };
        const CHUNK: usize = PAGE * 10;
        let mut stmt = self.durable.prepare_cached(
            "SELECT id,dead FROM records WHERE room=?1 AND id>?2 AND stamp>?3 ORDER BY id LIMIT ?4",
        )?;
        let mut batch = Vec::with_capacity(PAGE);
        let mut cmds = Vec::new();
        let mut rows = stmt.query(params![j.room.id, after, time - WEEK, CHUNK as i64])?;
        let mut next = None;
        let mut n = 0;
        while let Some(r) = rows.next()? {
            let id: String = r.get(0)?;
            n += 1;
            if n == CHUNK {
                next = Some(id.clone());
            }
            batch.push((id, r.get(1)?));
            if batch.len() == PAGE {
                cmds.push(Cmd::Send(
                    Packet::Offer(std::mem::take(&mut batch)).encode()?,
                ));
            }
        }
        if !batch.is_empty() {
            cmds.push(Cmd::Send(Packet::Offer(batch).encode()?));
        }
        j.offer_after = next;
        Ok(cmds)
    }

    pub fn event(&mut self, event: Event) -> Result<Vec<Cmd>> {
        let time = now();
        match event {
            Event::Status(s) => self.status = s,
            Event::InviteEndpoint(addr) => self.invite_endpoint = addr,
            Event::Subscribed(id) => {
                if let Some(j) = self.joined.as_mut() {
                    j.subscribed = j.room.id == id;
                }
            }
            Event::Lobby(room, stamp) => {
                // Presence ages from the origin's signed time, not when a relay forwarded it.
                let seen = ((stamp as i64) * 1000).min(time);
                if seen <= time - PRESENCE || !self.scope.accepts(&room) {
                    return Ok(vec![]);
                }
                if room.owner.is_some() {
                    return self.receive_managed(room, Some(seen), time);
                }
                if let Some(l) = self.listings.get_mut(&room.id) {
                    l.seen = l.seen.max(Some(seen));
                } else if self.listings.len() < ROOMS {
                    self.listings.insert(
                        room.id.clone(),
                        Listing {
                            room,
                            pinned: false,
                            favorite: false,
                            owned: false,
                            seen: Some(seen),
                        },
                    );
                }
            }
            Event::Metadata(room) => {
                if room.owner.is_some() && self.scope.accepts(&room) {
                    return self.receive_managed(room, None, time);
                }
            }
            Event::Ready(id) => {
                if self
                    .joined
                    .as_ref()
                    .is_some_and(|j| j.room.id == id && j.room.history)
                {
                    let mut cmds = self.offers(time, true)?;
                    cmds.push(Cmd::Send(Packet::Hello.encode()?));
                    return Ok(cmds);
                }
            }
            Event::Room(id, bytes) => {
                let Some(j) = self.joined.as_ref().filter(|j| j.room.id == id) else {
                    return Ok(vec![]);
                };
                if bytes.len() > FRAME {
                    return Ok(vec![]);
                }
                let Ok(packet) = serde_json::from_slice::<Packet>(&bytes) else {
                    return Ok(vec![]);
                };
                match packet {
                    Packet::Item(r) => {
                        let oldest = if j.room.history {
                            time - WEEK
                        } else {
                            (j.since - SKEW).max(time - WEEK)
                        };
                        if r.verified(&id, oldest, time) {
                            self.apply(r, &bytes)?;
                        }
                    }
                    Packet::Hello if j.room.history => return self.offers(time, true),
                    Packet::Offer(items) if j.room.history && items.len() <= PAGE => {
                        let mut stmt = self
                            .durable
                            .prepare_cached("SELECT dead FROM records WHERE room=?1 AND id=?2")?;
                        let mut need = Vec::new();
                        for (key, dead) in items {
                            if !is_hex(&key, 64) {
                                return Ok(vec![]);
                            }
                            let local: Option<bool> =
                                stmt.query_row(params![id, key], |r| r.get(0)).optional()?;
                            if local.is_none() || (local == Some(false) && dead) {
                                need.push((key, dead));
                            }
                        }
                        if !need.is_empty() {
                            return Ok(vec![Cmd::Send(Packet::Need(need).encode()?)]);
                        }
                    }
                    Packet::Need(mut keys) if j.room.history && keys.len() <= PAGE => {
                        let mut stmt = self.durable.prepare_cached("SELECT packet FROM records WHERE room=?1 AND id=?2 AND stamp>?3 AND dead>=?4")?;
                        keys.sort_unstable();
                        keys.dedup();
                        let mut cmds = Vec::new();
                        for (key, dead) in keys {
                            if !is_hex(&key, 64) {
                                return Ok(vec![]);
                            }
                            if let Some(bytes) = stmt
                                .query_row(params![id, key, time - WEEK, dead], |r| r.get(0))
                                .optional()?
                            {
                                cmds.push(Cmd::Send(bytes));
                            }
                        }
                        return Ok(cmds);
                    }
                    _ => {}
                }
            }
        }
        Ok(vec![])
    }

    pub fn tick(&mut self) -> Result<Vec<Cmd>> {
        let time = now();
        self.corrections_left = lifecycle::BATCH;
        let mut updates = self.metadata_page()?;
        let version = self
            .durable
            .query_row("PRAGMA data_version", [], |r| r.get(0))?;
        let profile_changed = self.version != version;
        if profile_changed {
            self.refresh_managed(time, &mut updates)?;
        }
        self.version = version;
        self.durable
            .execute("DELETE FROM records WHERE stamp<=?1", [time - WEEK])?;
        let current = self.joined.as_ref().map(|j| &j.room.id);
        self.volatile.execute(
            "DELETE FROM records WHERE stamp<=?1 OR (room IS NOT ?2 AND stamp<=?3)",
            params![time - WEEK, current, time - SKEW],
        )?;
        self.volatile.execute(
            "DELETE FROM floors WHERE room IS NOT ?1 AND stamp<=?2",
            params![current, time - SKEW],
        )?;
        self.listings.retain(|id, l| {
            l.pinned || current == Some(id) || l.seen.is_some_and(|s| s > time - PRESENCE)
        });
        let Some(j) = self.joined.as_mut() else {
            return Ok(updates);
        };
        if j.room.history && profile_changed {
            Self::refresh(&self.durable, j, time)?;
        }
        j.visible.retain(|v| v.stamp > time - WEEK);
        // Reconcile again after dropped packets without continuously replaying chat bodies.
        let restart = j.last_offer.is_some_and(|s| s <= time - 60_000) && j.offer_after.is_none();
        updates.extend(self.offers(time, restart)?);
        Ok(updates)
    }
}

#[cfg(test)]
mod tests;
