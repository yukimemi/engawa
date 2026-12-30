mod attachments;
mod avatars;
mod peer;
mod policy;
mod preferences;
pub(crate) use attachments::ImageRequest;
pub(crate) use policy::DispatchPolicy;
use policy::{Admission, Policy};

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use ed25519_dalek::{Signer, SigningKey};
use iroh::EndpointId;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use crate::config::{Identity, Language};
use crate::history::{History, LIVE_ROOMS};
use crate::network::{Cmd, Event};
use crate::presence::Presence;
use crate::protocol::{
    Body, FRAME, POSTS, PRESENCE, Packet, ROOMS, Record, RichInput, Room, SKEW, WINDOW, digest,
    is_hex, valid_page,
};
use crate::reconcile::{self, Archive, Listed, Position, Window};
use crate::scope::Scope;
use crate::sync_rooms::Rotation;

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
    presence: Presence,
}

fn field<'a>(language: Language, data: &'a Value, key: &str) -> Result<&'a str> {
    data[key]
        .as_str()
        .context(language.text("Invalid input.", "入力が不正です。"))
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
    attachments::setup(db)
}

fn expire(db: &Connection, time: i64, history: History) -> Result<()> {
    db.execute(
        "DELETE FROM records WHERE dead=0 AND stamp<=?1",
        [time - history.age_ms()],
    )?;
    // Withdrawals outlive a shorter archive. Without them, extending it again would let
    // peers that missed a withdrawal bring the post back.
    db.execute(
        "DELETE FROM records WHERE dead=1 AND stamp<=?1",
        [time - WINDOW],
    )?;
    Ok(())
}

fn trim_posts(db: &Connection, room: &str, count: usize) -> Result<()> {
    db.prepare_cached("DELETE FROM records WHERE room=?1 AND dead=0 AND (stamp,id)<=
        (SELECT stamp,id FROM records WHERE room=?1 AND dead=0 ORDER BY stamp DESC,id DESC LIMIT 1 OFFSET ?2)")?
        .execute(params![room, count as i64])?;
    Ok(())
}

fn beyond_count(db: &Connection, room: &str, stamp: i64, id: &str, count: usize) -> Result<bool> {
    Ok(db
        .prepare_cached(
            "SELECT (?3,?4)<(stamp,id) FROM records WHERE room=?1 AND dead=0
             ORDER BY stamp DESC,id DESC LIMIT 1 OFFSET ?2",
        )?
        .query_row(params![room, count as i64 - 1, stamp, id], |r| r.get(0))
        .optional()?
        .unwrap_or(false))
}

// Take the cutoff and read the replies in the same SQLite snapshot, including when another
// session is writing this profile. Receipts don't consume any of the post slots.
fn transfer_floor(
    db: &Connection,
    room: &str,
    time: i64,
    history: History,
) -> Result<Option<Position>> {
    Ok(db
        .prepare_cached(
            "SELECT stamp,id FROM records WHERE room=?1 AND dead=0 AND stamp>?2
        ORDER BY stamp DESC,id DESC LIMIT 1 OFFSET ?3",
        )?
        .query_row(
            params![
                room,
                time - history.sync_ms(),
                history.sync_posts() as i64 - 1
            ],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// A retained room as peers may see it, read from a single database snapshot.
struct Retained<'a> {
    db: &'a Connection,
    room: &'a str,
    rules: &'a crate::moderation::Rules,
    history: History,
    time: i64,
}

impl Archive for Retained<'_> {
    fn window(&self) -> Result<Window> {
        Ok(Window::new(
            self.time - self.history.sync_ms(),
            transfer_floor(self.db, self.room, self.time, self.history)?,
        ))
    }

    // Stream the primary key: a flood of withdrawals must not be collected in memory.
    fn scan(
        &self,
        window: &Window,
        prefix: &str,
        visit: &mut dyn FnMut(&str, bool, i64),
    ) -> Result<()> {
        // 'g' sorts right after the last hex digit.
        let mut stmt = self.db.prepare_cached(
            "SELECT id,stamp,dead,CASE WHEN ?4 AND dead=0 THEN packet END FROM records
             WHERE room=?1 AND id>=?2 AND id<?3 ORDER BY id",
        )?;
        let mut rows = stmt.query(params![
            self.room,
            prefix,
            format!("{prefix}g"),
            !self.rules.blocked_authors().is_empty()
        ])?;
        while let Some(row) = rows.next()? {
            let id = row.get_ref(0)?.as_str()?;
            let stamp = row.get(1)?;
            let dead = row.get(2)?;
            if !window.contains(stamp, id, dead) {
                continue;
            }
            let packet = row.get_ref(3)?;
            if packet != rusqlite::types::ValueRef::Null
                && self
                    .rules
                    .is_blocked(&policy::sender_key(packet.as_blob()?)?)
            {
                continue;
            }
            visit(id, dead, stamp);
        }
        Ok(())
    }

    fn lacks(&self, (id, dead, _): &Listed) -> Result<bool> {
        let withdrawn: Option<bool> = self
            .db
            .prepare_cached("SELECT dead FROM records WHERE room=?1 AND id=?2")?
            .query_row(params![self.room, id], |r| r.get(0))
            .optional()?;
        Ok(withdrawn.is_none_or(|withdrawn| *dead && !withdrawn))
    }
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
    sender_key: String,
    mine: bool,
    rich: Option<Value>,
    mentioned: bool,
}

impl View {
    fn from_record(id: String, mine: &str, record: Record) -> Option<Self> {
        let author = record.display_author();
        let Body::Message { text, rich, .. } = record.body else {
            return None;
        };
        Some(Self {
            id,
            stamp: record.stamp,
            text,
            author,
            mine: mine == record.author,
            sender_key: record.author,
            mentioned: rich
                .as_ref()
                .is_some_and(|r| r.mentions.iter().any(|key| key == mine)),
            rich: rich.as_ref().map(|r| r.view()),
        })
    }
}

struct LiveRoom {
    id: String,
    // At capacity retain a replay cutoff instead of unbounded withdrawal receipts.
    floor: Option<(i64, String)>,
    profiles: crate::profile::Profiles,
}

struct Joined {
    room: Room,
    subscribed: bool,
    key: SigningKey,
    author: String,
    since: i64,
    visible: Vec<View>,
    policy: Policy,
    last_digest: Option<i64>,
    last_profile_hello: Option<i64>,
    last_profile_offer: Option<i64>,
}

impl Joined {
    fn from_session(room: Room, time: i64, session: &[u8; 32]) -> Self {
        let key =
            SigningKey::from_bytes(blake3::keyed_hash(session, room.id.as_bytes()).as_bytes());
        Self::new(room, time, key)
    }

    fn new(room: Room, time: i64, key: SigningKey) -> Self {
        let author = hex::encode(key.verifying_key().to_bytes());
        Self {
            key,
            author,
            room,
            subscribed: false,
            since: time,
            visible: vec![],
            policy: Policy::default(),
            last_digest: None,
            last_profile_hello: None,
            last_profile_offer: None,
        }
    }

    fn digest_due(&self, time: i64) -> bool {
        self.last_digest.is_some_and(|last| last <= time - 60_000)
    }

    fn profile_hello_due(&mut self, time: i64) -> bool {
        if self
            .last_profile_hello
            .is_some_and(|last| last <= time - avatars::HELLO_INTERVAL)
        {
            self.last_profile_hello = Some(time);
            true
        } else {
            false
        }
    }
}

fn room_send(id: &str, foreground: bool, bytes: Vec<u8>) -> Cmd {
    if foreground {
        Cmd::Send(bytes)
    } else {
        Cmd::SendRoom(id.to_owned(), bytes)
    }
}

struct Watchers {
    messages: tokio::sync::broadcast::Sender<std::sync::Arc<Value>>,
    current: tokio::sync::watch::Sender<()>,
}

pub struct Model {
    pub(crate) language: Language,
    scope: Scope,
    veranda_name: Option<String>,
    durable: Connection,
    // A separate memory-only database never opens the profile file, journal or temporary files.
    volatile: Connection,
    history: History,
    live_rooms: VecDeque<LiveRoom>,
    forgotten_floor: Option<(i64, String)>,
    session: [u8; 32],
    identity: Option<(String, Option<SigningKey>)>,
    listings: BTreeMap<String, Listing>,
    favorites: Vec<String>,
    joined: Option<Joined>,
    background: BTreeMap<String, Joined>,
    holdings: BTreeMap<String, i64>,
    rotation: Rotation,
    invite_endpoint: Option<(String, String)>,
    watchers: Option<Watchers>,
    status: String,
    version: i64,
    lifecycle_cursor: String,
    corrections_left: usize,
    pref_leave_pending: bool,
    pub(crate) cancel_queued_room: Option<String>,
}

impl Model {
    pub fn open(
        dir: &Path,
        favorites: Vec<Room>,
        scope: Scope,
        veranda_name: Option<String>,
        identity: Option<Identity>,
        history: History,
        language: Language,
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
        db.execute_batch("PRAGMA max_page_count=131072;
            CREATE TABLE IF NOT EXISTS rooms(id TEXT PRIMARY KEY, name TEXT NOT NULL, touched INTEGER NOT NULL);")?;
        lifecycle::setup(&db)?;
        preferences::setup(&db)?;
        avatars::setup(&db)?;
        let time = now();
        policy::setup(&mut db, true, time)?;
        policy::expire(&db, time)?;
        expire(&db, time, history)?;
        {
            // A smaller configured cap applies to every room, even if it is never reopened.
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            {
                let mut rooms = tx.prepare(
                    "SELECT id FROM rooms UNION ALL SELECT id FROM managed_rooms WHERE visited=1",
                )?;
                let mut rows = rooms.query([])?;
                while let Some(row) = rows.next()? {
                    trim_posts(&tx, row.get_ref(0)?.as_str()?, history.posts)?;
                }
                for room in scope.legacy_default_rooms() {
                    if room.history {
                        trim_posts(&tx, &room.id, history.posts)?;
                    }
                }
            }
            tx.commit()?;
        }
        db.execute(
            "DELETE FROM rooms WHERE touched<=?1
             AND NOT EXISTS (SELECT 1 FROM records WHERE records.room=rooms.id)
             AND NOT EXISTS (SELECT 1 FROM room_profiles WHERE room_profiles.room=rooms.id)",
            [time - WINDOW],
        )?;
        let mut volatile = Connection::open_in_memory()?;
        setup(&volatile)?;
        policy::setup(&mut volatile, false, time)?;
        let mut session = [0; 32];
        getrandom::fill(&mut session)?;
        let mut listings = BTreeMap::new();
        for room in scope.default_rooms() {
            listings.insert(
                room.id.clone(),
                Listing {
                    room,
                    pinned: true,
                    favorite: false,
                    owned: false,
                    seen: None,
                    presence: Presence::default(),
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
                presence: Presence::default(),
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
        // Restore private legacy defaults when signed state remains on disk,
        // even if the legacy `rooms` row was removed.
        for room in scope.legacy_default_rooms() {
            if listings.len() >= ROOMS {
                break;
            }
            if room.history
                && !listings.contains_key(&room.id)
                && db
                    .prepare_cached(
                        "SELECT EXISTS(SELECT 1 FROM records WHERE room=?1)
                         OR EXISTS(SELECT 1 FROM room_profiles WHERE room=?1)",
                    )?
                    .query_row([&room.id], |r| r.get::<_, bool>(0))?
            {
                listings.insert(
                    room.id.clone(),
                    Listing {
                        room,
                        pinned: true,
                        owned: false,
                        favorite: false,
                        seen: None,
                        presence: Presence::default(),
                    },
                );
            }
        }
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
                if scope.accepts(&room)
                    && !scope.is_legacy_private_default(&room)
                    && !listings.contains_key(&room.id)
                {
                    listings.insert(
                        room.id.clone(),
                        Listing {
                            room,
                            pinned: true,
                            owned: false,
                            favorite: false,
                            seen: None,
                            presence: Presence::default(),
                        },
                    );
                }
            }
        }
        let identity = match identity {
            Some(identity) => {
                let key = if identity.profile_trip {
                    Some(load_trip_key(&mut db)?)
                } else {
                    identity.portable_key
                };
                Some((identity.name, key))
            }
            None => None,
        };
        let version = db.query_row("PRAGMA data_version", [], |r| r.get(0))?;
        Ok(Self {
            language,
            scope,
            veranda_name,
            durable: db,
            volatile,
            history,
            live_rooms: VecDeque::new(),
            forgotten_floor: None,
            session,
            identity,
            background: BTreeMap::new(),
            holdings: BTreeMap::new(),
            rotation: Rotation::default(),
            listings,
            favorites: favorite_ids,
            joined: None,
            invite_endpoint: None,
            watchers: None,
            status: language
                .text(
                    "Looking for peers on the veranda.",
                    "縁側で参加者を探しています。",
                )
                .into(),
            version,
            lifecycle_cursor: String::new(),
            corrections_left: lifecycle::BATCH,
            pref_leave_pending: false,
            cancel_queued_room: None,
        })
    }

    pub fn state(&mut self) -> Result<Value> {
        self.sync_policy()?;
        let time = now();
        let (rooms, hidden_rooms) = self.known_rooms(time)?;
        let current_room = self.joined.as_ref().and_then(|j| {
            rooms
                .iter()
                .chain(&hidden_rooms)
                .find(|r| r["id"] == j.room.id.as_str() && r["visibility"] != "blocked")
        });
        if current_room.is_none() && self.joined.is_some() {
            self.invalidate_current_room();
        }
        let current = self.joined.as_ref().map(|j| &j.room.id);
        let age = self
            .joined
            .as_ref()
            .filter(|j| j.room.history)
            .map_or(WINDOW, |_| self.history.age_ms());
        let mut authors = BTreeSet::new();
        let messages: Vec<_> = self
            .joined
            .iter()
            .flat_map(|j| j.visible.iter().filter(move |m| !j.policy.rules.hidden(&m.sender_key, &m.text)))
            .filter(|m| m.stamp > time - age)
            .map(|m| {
                authors.insert(m.sender_key.as_str());
                let mut value = json!({"id": m.id, "text": m.text, "mine": m.mine, "sender_key": m.sender_key,
                    "retractable": m.mine && m.stamp > time - WINDOW,
                    "author": m.author.as_deref().unwrap_or(self.language.text("Anonymous", "名無しさん"))});
                m.add_rich_json(&mut value);
                value
            })
            .collect();
        let (invite, lobby_invite) = self.invites();
        let identity = self
            .identity
            .as_ref()
            .map(|(name, key)| json!({"name": name, "trip": key.is_some()}));
        let (avatars, avatar) = self.avatar_view(&authors)?;
        let mut state = json!({"language": self.language, "rooms": rooms, "hidden_rooms": hidden_rooms, "room": current, "current_room":current_room, "moderation": self.joined.as_ref().map(|j| &j.policy.rules), "messages": messages, "status": self.status,
            "history": self.history, "rich_messages": true, "identity": identity,
            "veranda": self.veranda_name, "invite": invite, "lobby_invite": lobby_invite, "avatars": avatars});
        if let Some(avatar) = avatar {
            state["avatar"] = avatar.into();
        }
        Ok(state)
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

    fn refresh(db: &Connection, joined: &mut Joined, time: i64, history: History) -> Result<()> {
        let mut stmt = db.prepare_cached("SELECT id,packet,local_withdrawal IS NOT NULL FROM records WHERE room=?1 AND dead=0 AND stamp>?2 ORDER BY stamp DESC,id DESC LIMIT ?3")?;
        let mut rows = stmt.query(params![
            joined.room.id,
            time - history.age_ms(),
            history.posts as i64
        ])?;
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
        visible.reverse();
        joined.visible = visible;
        Ok(())
    }

    fn visit_live(&mut self, id: &str) -> Result<()> {
        if let Some(at) = self.live_rooms.iter().position(|r| r.id == id) {
            let room = self.live_rooms.remove(at).unwrap();
            self.live_rooms.push_back(room);
            return Ok(());
        }
        if self.live_rooms.len() == LIVE_ROOMS {
            let oldest = &self.live_rooms[0].id;
            let last_dead = self.volatile.query_row(
                "SELECT stamp,id FROM records WHERE room=?1 AND dead=1 ORDER BY stamp DESC,id DESC LIMIT 1",
                [oldest], |r| Ok((r.get(0)?, r.get(1)?)),
            ).optional()?;
            self.volatile
                .execute("DELETE FROM records WHERE room=?1", [oldest])?;
            let evicted = self.live_rooms.pop_front().unwrap();
            self.forgotten_floor = self
                .forgotten_floor
                .take()
                .max(last_dead)
                .max(evicted.floor);
        }
        self.live_rooms.push_back(LiveRoom {
            id: id.to_owned(),
            floor: self.forgotten_floor.clone(),
            profiles: crate::profile::Profiles::default(),
        });
        Ok(())
    }

    fn join(&mut self, room: Room, time: i64) -> Result<Vec<Cmd>> {
        self.ensure_room_allowed(&room.id)?;
        let (room, owned) = if room.owner.is_some() {
            let (latest, owned) =
                lifecycle::lookup(&self.durable, &room.id)?.context(self.language.text(
                    "Room certificate not found.",
                    "部屋の署名情報が見つかりません",
                ))?;
            ensure!(
                self.scope.accepts(&latest) && !latest.closed(),
                self.language
                    .text("This room has been closed.", "この部屋は閉じられました")
            );
            (latest, owned)
        } else {
            (room, false)
        };
        if self.joined.as_ref().is_some_and(|j| j.room.id == room.id) {
            return Ok(vec![]);
        }
        let mut evicted_background = false;
        if !self.listings.contains_key(&room.id) && self.listings.len() >= ROOMS {
            let evict = self
                .listings
                .iter()
                .filter(|(_, l)| !l.pinned)
                .min_by_key(|(_, l)| l.seen)
                .map(|(id, _)| id.clone());
            if let Some(id) = evict {
                self.listings.remove(&id);
                self.holdings.remove(&id);
                evicted_background = self.background.remove(&id).is_some();
            } else {
                bail!(self.language.text(
                    "The room limit has been reached.",
                    "部屋の登録上限に達しました"
                ));
            }
        }
        let (joined, avatar) = if room.history {
            let tx = self
                .durable
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            ensure!(
                preferences::available(&tx, &room.id)?,
                self.language
                    .text("This room is unavailable.", "この部屋は利用できません。")
            );
            let key = avatars::room_key(&tx, &room.id)?;
            let mut joined = Joined::new(room, time, key);
            policy::sync(&tx, &mut joined, &mut self.watchers)?;
            let room = &joined.room;
            if room.owner.is_some() {
                tx.execute("UPDATE managed_rooms SET visited=1 WHERE id=?1", [&room.id])?;
            } else {
                tx.execute("INSERT INTO rooms(id,name,touched) VALUES(?1,?2,?3) ON CONFLICT(id) DO UPDATE SET touched=excluded.touched", params![room.id, room.name, time])?;
            }
            Self::refresh(&tx, &mut joined, time, self.history)?;
            let avatar = avatars::enter_retained(&tx, &joined)?;
            tx.commit()?;
            (joined, avatar)
        } else {
            let mut joined = Joined::from_session(room, time, &self.session);
            policy::sync(&self.durable, &mut joined, &mut self.watchers)?;
            Self::refresh(&self.volatile, &mut joined, time, History::default())?;
            self.visit_live(&joined.room.id)?;
            let avatar = self
                .live_rooms
                .back_mut()
                .expect("visited live room")
                .enter_avatar(&self.durable, &joined)?;
            (joined, avatar)
        };
        let room = &joined.room;
        let mut cmds = vec![Cmd::Join(room.clone())];
        cmds.extend(avatar.map(Cmd::Send));
        self.background.remove(&room.id);
        if evicted_background {
            cmds.push(self.background_snapshot()?);
        }
        let listing = self
            .listings
            .entry(room.id.clone())
            .or_insert_with(|| Listing {
                room: room.clone(),
                pinned: false,
                favorite: false,
                owned,
                seen: None,
                presence: Presence::default(),
            });
        listing.room = room.clone();
        listing.pinned |= room.history || owned;
        listing.seen = Some(time);
        self.close_watches();
        self.pref_leave_pending = false; // Join replaces any previous transport subscription.
        self.joined = Some(joined);
        Ok(cmds)
    }

    pub fn action(&mut self, op: &str, mut data: Value) -> Result<Vec<Cmd>> {
        if matches!(op, "send" | "leave" | "avatar") && data.get("room").is_some() {
            let room = field(self.language, &data, "room")?;
            ensure!(
                self.joined.as_ref().is_some_and(|j| j.room.id == room),
                self.language.text(
                    "The active room changed. Try again from the current room.",
                    "開いている部屋が変わりました。現在の部屋からやり直してください。",
                )
            );
        }
        let time = now();
        match op {
            "room-pref" => self.room_pref(
                field(self.language, &data, "id")?,
                field(self.language, &data, "action")?,
                data["value"].as_str(),
            ),
            "rooms" => self.create_room(
                field(self.language, &data, "name")?
                    .trim()
                    .trim_start_matches('#')
                    .trim(),
                data["history"].as_bool().context(
                    self.language
                        .text("Choose a history policy.", "履歴設定を選んでください"),
                )?,
                time,
            ),
            "rename" | "close" => self.revise_room(
                field(self.language, &data, "id")?,
                if op == "rename" {
                    Some(
                        field(self.language, &data, "name")?
                            .trim()
                            .trim_start_matches('#')
                            .trim(),
                    )
                } else {
                    None
                },
            ),
            "join" => self.join(self.known_room(field(self.language, &data, "id")?)?, time),
            "moderate" => {
                self.moderate(
                    field(self.language, &data, "room")?,
                    field(self.language, &data, "action")?,
                    field(self.language, &data, "value")?,
                )?;
                Ok(vec![])
            }
            "leave" => {
                self.close_watches();
                self.joined = None;
                Ok(vec![Cmd::Leave])
            }
            "send" => {
                // Move the attachment's base64 string out of the inbound JSON.
                let rich: RichInput = match data.get_mut("rich") {
                    Some(value) if !value.is_null() => serde_json::from_value(value.take())?,
                    _ => RichInput::default(),
                };
                self.send_rich(field(self.language, &data, "text")?, rich, time)
            }
            "avatar" => {
                let image = data
                    .get_mut("image")
                    .context(self.language.text("Invalid input.", "入力が不正です。"))?;
                self.set_avatar(serde_json::from_value(image.take())?)
            }
            "retract" => {
                self.sync_room_block()?;
                let j = self.current_for_send()?;
                let id = field(self.language, &data, "id")?;
                ensure!(
                    is_hex(id, 64),
                    self.language
                        .text("Invalid message ID.", "不正な発言IDです")
                );
                let (bytes, receipt): (Vec<u8>, Option<String>) = self.db(j.room.history).query_row(
                        "SELECT packet,local_withdrawal FROM records WHERE room=?1 AND id=?2 AND dead=0 AND stamp>?3",
                        params![j.room.id,id,time-WINDOW], |r| Ok((r.get(0)?, r.get(1)?)))
                        .optional()?.context(self.language.text("Only messages from the last 30 days can be retracted.", "直近30日以内の発言だけ取り消せます"))?;
                let Packet::Item(mut item) = serde_json::from_slice(&bytes)? else {
                    bail!(
                        self.language
                            .text("Invalid history format.", "履歴形式が不正です")
                    );
                };
                if let Some(signature) = receipt {
                    item.body = Body::Withdrawal { signature };
                } else {
                    item.erase(&j.key, &j.room.id)?;
                }
                let packet = Packet::Item(item);
                let bytes = packet.encode()?;
                let Packet::Item(record) = packet else {
                    unreachable!()
                };
                self.apply(record, &bytes)?.require_send(self.language)?;
                Ok(vec![Cmd::Send(bytes)])
            }
            _ => bail!(self.language.text("Unknown action.", "不明な操作です")),
        }
    }

    fn current_for_send(&self) -> Result<&Joined> {
        let j = self.joined.as_ref().context(
            self.language
                .text("Join a room first.", "部屋に入ってください"),
        )?;
        if j.room.owner.is_some() {
            let closed: bool = self.durable.query_row(
                "SELECT closed FROM managed_rooms WHERE id=?1",
                [&j.room.id],
                |r| r.get(0),
            )?;
            ensure!(
                !closed,
                self.language
                    .text("This room has been closed.", "この部屋は閉じられました")
            );
        }
        Ok(j)
    }

    fn send_rich(&mut self, text: &str, input: RichInput, time: i64) -> Result<Vec<Cmd>> {
        self.sync_room_block()?;
        let j = self.current_for_send()?;
        let (rich, upload) = input.decode()?;
        let record = if rich.is_empty() {
            match &self.identity {
                Some((name, trip)) => {
                    Record::named(&j.key, &j.room.id, time, text, name, trip.as_ref())?
                }
                None => Record::new(&j.key, &j.room.id, time, text)?,
            }
        } else {
            Record::rich(
                &j.key,
                &j.room.id,
                time,
                text,
                self.identity
                    .as_ref()
                    .map(|(name, trip)| (name.as_str(), trip.as_ref())),
                rich,
            )?
        };
        let packet = Packet::Item(record);
        let bytes = packet.encode()?;
        let Packet::Item(record) = packet else {
            unreachable!()
        };
        let room = j.room.id.clone();
        // Generate before holding the profile's write lock. The signed preview is
        // inserted only if the original record and bytes are admitted together.
        let preview = upload.as_deref().and_then(|original| {
            let image = record.rich_data()?.image.as_ref()?;
            let key = crate::blob::BlobKey {
                room: room.clone(),
                post: record.id(&room),
                image: image.clone(),
            };
            crate::thumbnail::Preview::create(&j.key, &key, original)?
                .encode()
                .ok()
        });
        self.apply_room_with_upload(&room, record, &bytes, upload.as_deref(), preview.as_deref())?
            .require_send(self.language)?;
        Ok(vec![Cmd::Send(bytes)])
    }

    fn apply(&mut self, rec: Record, bytes: &[u8]) -> Result<Admission> {
        let Some(id) = self.joined.as_ref().map(|j| j.room.id.clone()) else {
            return Ok(Admission::Duplicate);
        };
        self.apply_room(&id, rec, bytes)
    }

    fn apply_room(&mut self, id: &str, rec: Record, bytes: &[u8]) -> Result<Admission> {
        self.apply_room_with_upload(id, rec, bytes, None, None)
    }

    fn apply_room_with_upload(
        &mut self,
        id: &str,
        rec: Record,
        bytes: &[u8],
        upload: Option<&[u8]>,
        preview: Option<&[u8]>,
    ) -> Result<Admission> {
        let foreground = self.joined.as_ref().is_some_and(|j| j.room.id == id);
        let mut no_watchers = None;
        let (j, watchers) = if foreground {
            (self.joined.as_mut().unwrap(), &mut self.watchers)
        } else if let Some(j) = self.background.get_mut(id) {
            (j, &mut no_watchers)
        } else {
            return Ok(Admission::Duplicate);
        };
        // In a retained room, read policy and reserve quota under the same writer lock
        // as the body. For a live room hold the durable policy snapshot until the RAM
        // transaction finishes; no live body or rate metadata reaches the profile file.
        let policy_tx = self.durable.transaction_with_behavior(if j.room.history {
            rusqlite::TransactionBehavior::Immediate
        } else {
            rusqlite::TransactionBehavior::Deferred
        })?;
        if !preferences::available(&policy_tx, &j.room.id)? {
            return Ok(Admission::RoomBlocked);
        }
        if !rec.dead() {
            policy::sync(&policy_tx, j, watchers)?;
        }
        if !rec.dead() && j.policy.rules.is_blocked(&rec.author) {
            return Ok(Admission::Blocked);
        }
        let room = &j.room.id;
        let id = rec.id(room);
        let limit = if j.room.history {
            self.history.posts
        } else {
            POSTS
        };
        let mut live_tx = (!j.room.history)
            .then(|| self.volatile.transaction())
            .transpose()?;
        let tx: &Connection = live_tx.as_deref().unwrap_or(&policy_tx);
        if !rec.dead() {
            // Other peers' sync can carry posts older than this archive keeps. Trimming would
            // drop them right away, so don't let them use up the sender's quota.
            if j.room.history && beyond_count(tx, room, rec.stamp, &id, limit)? {
                return Ok(Admission::BeyondCount);
            }
            let admission = policy::charge(tx, room, &id, &rec, j.room.history)?;
            if !matches!(admission, Admission::Accepted) {
                return Ok(admission);
            }
        }
        // Keep per-post receipts so older clients using this database can still withdraw.
        let receipt = (j.room.history && !rec.dead() && rec.author == j.author).then(|| {
            let proof = digest("engawa/v1/withdraw", &[id.as_bytes()]);
            hex::encode(j.key.sign(proof.as_bytes()).to_bytes())
        });
        let changed = tx.execute("INSERT INTO records(room,id,stamp,dead,packet,local_withdrawal) VALUES(?1,?2,?3,?4,?5,?6)
            ON CONFLICT(room,id) DO UPDATE SET dead=1,packet=excluded.packet,local_withdrawal=NULL WHERE excluded.dead=1 AND records.dead=0",
            params![room, id, rec.stamp, rec.dead(), bytes, receipt])?;
        if changed == 0 {
            return Ok(Admission::Duplicate);
        }
        let mut floor: Option<(i64, String)> = None;
        let mut retained = true;
        if !rec.dead() {
            trim_posts(tx, room, limit)?;
            retained = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM records WHERE room=?1 AND id=?2)",
                params![room, id],
                |r| r.get(0),
            )?;
            if let Some(upload) = upload {
                ensure!(retained, "image post did not fit in local history");
                let image = rec
                    .rich_data()
                    .and_then(|r| r.image.as_ref())
                    .context("missing image descriptor")?;
                attachments::store(tx, room, &id, image, upload, j.room.history)?;
            }
        } else if !j.room.history {
            floor = tx.query_row("SELECT stamp,id FROM records WHERE room=?1 AND dead=1 ORDER BY stamp DESC,id DESC LIMIT 1 OFFSET ?2", params![room, POSTS as i64], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
            if let Some((stamp, ref id)) = floor {
                tx.execute(
                    "DELETE FROM records WHERE room=?1 AND dead=1 AND (stamp,id)<=(?2,?3)",
                    params![room, stamp, id],
                )?;
            }
        }
        if j.room.history && retained {
            Self::retain_room_metadata(tx, &j.room, rec.stamp)?;
        }
        if let Some(tx) = live_tx.take() {
            tx.commit()?;
        }
        drop(live_tx);
        policy_tx.commit()?;
        if retained
            && upload.is_some()
            && let Some(wire) = preview
        {
            // A cache failure must not roll back the signed post or original.
            let db = if j.room.history {
                &mut self.durable
            } else {
                &mut self.volatile
            };
            let _ = (|| -> Result<()> {
                let cache_tx =
                    db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                let present: bool = cache_tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM records WHERE room=?1 AND id=?2 AND dead=0)",
                    params![room, id],
                    |r| r.get(0),
                )?;
                if present {
                    attachments::store_thumbnail(&cache_tx, room, &id, wire, j.room.history)?;
                }
                cache_tx.commit()?;
                Ok(())
            })();
        }
        if !retained {
            return Ok(Admission::Accepted);
        }
        if j.room.history
            && let Some(l) = self.listings.get_mut(room)
        {
            l.pinned = true;
        }
        if !foreground {
            return Ok(Admission::Accepted);
        }
        if floor.is_some() {
            let live = self.live_rooms.back_mut().expect("current live room");
            live.floor = live.floor.take().max(floor);
        }
        if rec.dead() {
            if let Some(watch) = watchers
                && watch.messages.receiver_count() > 0
                && j.visible
                    .iter()
                    .any(|v| v.id == id && !j.policy.rules.hidden(&v.sender_key, &v.text))
            {
                let _ = watch
                    .messages
                    .send(json!({"type":"removed","room":j.room,"id":id}).into());
            }
            j.visible.retain(|v| v.id != id);
        } else if let Some(v) = View::from_record(id, &j.author, rec) {
            if let Some(watch) = watchers
                && watch.messages.receiver_count() > 0
                && !j.policy.rules.hidden(&v.sender_key, &v.text)
            {
                let _ = watch
                    .messages
                    .send(json!({"type":"message","room":j.room,"message":v.peer_json()}).into());
            }
            match j
                .visible
                .binary_search_by(|o| (o.stamp, &o.id).cmp(&(v.stamp, &v.id)))
            {
                Ok(_) => {}
                Err(at) => j.visible.insert(at, v),
            }
            if j.visible.len() > limit {
                j.visible.remove(0);
            }
        }
        Ok(Admission::Accepted)
    }

    // Start a comparison with every peer in the room. Those that already agree stay silent.
    fn digest_room(&mut self, id: &str, time: i64) -> Result<Vec<Cmd>> {
        let foreground = self.joined.as_ref().is_some_and(|j| j.room.id == id);
        let joined = if foreground {
            self.joined.as_mut()
        } else {
            self.background.get_mut(id)
        };
        let Some(j) = joined.filter(|j| j.last_digest.is_none_or(|last| last <= time - 2000))
        else {
            return Ok(vec![]);
        };
        j.last_digest = Some(time);
        self.compare_history(id, time, |archive| reconcile::root(archive))
    }

    // Dispatch checks each reply against the latest local rules again.
    fn compare_history(
        &mut self,
        id: &str,
        time: i64,
        compare: impl FnOnce(&Retained) -> Result<Vec<Packet>>,
    ) -> Result<Vec<Cmd>> {
        let foreground = self.joined.as_ref().is_some_and(|j| j.room.id == id);
        let mut no_watchers = None;
        let (j, watchers) = if foreground {
            (self.joined.as_mut().unwrap(), &mut self.watchers)
        } else if let Some(j) = self.background.get_mut(id) {
            (j, &mut no_watchers)
        } else {
            return Ok(vec![]);
        };
        if !j.room.history {
            return Ok(vec![]);
        }
        let tx = self.durable.unchecked_transaction()?;
        if !preferences::available(&tx, id)? {
            return Ok(vec![]);
        }
        policy::sync(&tx, j, watchers)?;
        compare(&Retained {
            db: &tx,
            room: id,
            rules: &j.policy.rules,
            history: self.history,
            time,
        })?
        .iter()
        .map(|packet| Ok(room_send(id, foreground, packet.encode()?)))
        .collect()
    }

    fn room_context(&self, id: &str) -> Option<&Joined> {
        self.joined
            .as_ref()
            .filter(|j| j.room.id == id)
            .or_else(|| self.background.get(id))
    }

    // Keep the directory entry when a background subscription learns signed state.
    fn retain_room_metadata(db: &Connection, room: &Room, time: i64) -> Result<()> {
        if room.owner.is_some() {
            db.execute(
                "UPDATE managed_rooms SET visited=1 WHERE id=?1 AND visited=0",
                [&room.id],
            )?;
        } else {
            db.execute(
                "INSERT INTO rooms(id,name,touched) VALUES(?1,?2,?3)
                 ON CONFLICT(id) DO UPDATE SET touched=MAX(touched,excluded.touched)",
                params![room.id, room.name, time],
            )?;
        }
        Ok(())
    }

    fn background_snapshot(&self) -> Result<Cmd> {
        let time = now();
        let mut stmt = self.durable.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM records WHERE room=?1 AND stamp>?2 AND (dead=0 OR stamp>?3))
             OR EXISTS(SELECT 1 FROM room_profiles WHERE room=?1)",
        )?;
        let mut rooms = Vec::with_capacity(self.background.len());
        for j in self.background.values() {
            let holding = stmt.query_row(
                params![j.room.id, time - self.history.age_ms(), time - WINDOW],
                |r| r.get::<_, bool>(0),
            )?;
            rooms.push((j.room.clone(), holding));
        }
        Ok(Cmd::SyncRooms(rooms))
    }

    fn refresh_background(
        &mut self,
        time: i64,
        priority: Option<&str>,
        retry: bool,
    ) -> Result<Vec<Cmd>> {
        let mut candidates = Vec::with_capacity(self.listings.len());
        for (id, listing) in &self.listings {
            if listing.room.history
                && !listing.room.closed()
                && preferences::available(&self.durable, id)?
            {
                candidates.push(id.as_str());
            }
        }
        let current = self.joined.as_ref().map(|j| j.room.id.as_str());
        let ids = self.rotation.select(
            time,
            candidates,
            current,
            self.background.keys().map(String::as_str),
            priority,
        );
        let mut changed = false;
        self.background.retain(|id, _| {
            let retain = ids.binary_search(id).is_ok();
            changed |= !retain;
            retain
        });
        for id in ids {
            let room = &self.listings[&id].room;
            if let Some(j) = self.background.get_mut(&id) {
                if room.supersedes(&j.room) {
                    j.room = room.clone();
                    changed = true;
                }
            } else {
                let room = Joined::from_session(room.clone(), time, &self.session);
                self.background.insert(id, room);
                changed = true;
            }
        }
        if changed || retry {
            Ok(vec![self.background_snapshot()?])
        } else {
            Ok(vec![])
        }
    }

    // A room block or close in another local process takes effect even before the
    // next history rotation. Pending sends are independently checked at dispatch.
    pub(crate) fn sync_background_blocks(&mut self) -> Result<(Vec<String>, Vec<Cmd>)> {
        let mut removed = Vec::new();
        for id in self.background.keys() {
            if !preferences::available(&self.durable, id)? {
                removed.push(id.clone());
            }
        }
        for id in &removed {
            self.background.remove(id);
        }
        let cmds = if removed.is_empty() {
            vec![]
        } else {
            vec![self.background_snapshot()?]
        };
        Ok((removed, cmds))
    }

    fn receive_notice(
        &mut self,
        room: Room,
        stamp: u64,
        time: i64,
        signer: Option<EndpointId>,
    ) -> Result<Vec<Cmd>> {
        let live = signer.is_some();
        // Keep the existing discovery and history-sync timestamps separate from presence.
        let seen = (stamp.saturating_mul(1000).min(i64::MAX as u64) as i64).min(time);
        if seen <= time - PRESENCE || !self.scope.accepts(&room) || (!live && !room.history) {
            return Ok(vec![]);
        }
        let id = room.id.clone();
        let mut cmds = Vec::new();
        if room.owner.is_some() {
            cmds = self.receive_managed(room, live.then_some(seen))?;
            if !live
                && !self.listings.contains_key(&id)
                && self.listings.len() < ROOMS
                && let Some((room, owned)) = lifecycle::lookup(&self.durable, &id)?
                && !room.closed()
                && self.scope.accepts(&room)
            {
                self.listings.insert(
                    id.clone(),
                    Listing {
                        room,
                        pinned: owned,
                        favorite: false,
                        owned,
                        seen: None,
                        presence: Presence::default(),
                    },
                );
            }
        } else if let Some(l) = self.listings.get_mut(&id) {
            if live {
                l.seen = l.seen.max(Some(seen));
            }
        } else if self.listings.len() < ROOMS {
            self.listings.insert(
                id.clone(),
                Listing {
                    room,
                    pinned: false,
                    favorite: false,
                    owned: false,
                    seen: live.then_some(seen),
                    presence: Presence::default(),
                },
            );
        }
        let Some(listing) = self.listings.get_mut(&id) else {
            return Ok(cmds);
        };
        if !preferences::available(&self.durable, &id)? {
            return Ok(cmds);
        }
        if let Some(signer) = signer {
            listing
                .presence
                .observe(signer, stamp, (time / 1000) as u64);
        }
        if listing.room.history {
            if !live {
                let holding = self.holdings.entry(id.clone()).or_insert(seen);
                *holding = (*holding).max(seen);
            }
            if cmds.is_empty() && self.room_context(&id).is_none() {
                cmds.extend(self.refresh_background(time, Some(&id), false)?);
            }
        }
        Ok(cmds)
    }

    pub fn event(&mut self, event: Event) -> Result<Vec<Cmd>> {
        self.sync_room_block()?;
        let batch = self.receive_event(event)?;
        if self.take_pref_leave() {
            let mut cmds = vec![Cmd::Leave];
            cmds.extend(batch);
            return Ok(cmds);
        }
        Ok(batch)
    }

    fn receive_event(&mut self, event: Event) -> Result<Vec<Cmd>> {
        let time = now();
        match event {
            Event::Status(s) => self.status = s,
            Event::InviteEndpoint(addr) => self.invite_endpoint = addr,
            Event::Subscribed(id) => {
                if let Some(j) = self.joined.as_mut() {
                    j.subscribed = j.room.id == id;
                }
            }
            Event::Lobby(room, signer, stamp) => {
                return self.receive_notice(room, stamp, time, Some(signer));
            }
            Event::Holding(room, stamp) => return self.receive_notice(room, stamp, time, None),
            Event::Metadata(room) => {
                if room.owner.is_some() && self.scope.accepts(&room) {
                    return self.receive_managed(room, None);
                }
            }
            Event::Ready(id) => {
                let foreground = self.joined.as_ref().is_some_and(|j| j.room.id == id);
                let joined = if foreground {
                    self.joined.as_mut()
                } else {
                    self.background.get_mut(&id)
                };
                if let Some(j) = joined
                    && preferences::available(&self.durable, &id)?
                {
                    if !foreground {
                        j.subscribed = true;
                    }
                    j.last_profile_hello = Some(time);
                    let mut cmds = self.digest_room(&id, time)?;
                    cmds.extend(self.profile_offer(&id, time)?);
                    cmds.push(room_send(&id, foreground, Packet::Hello.encode()?));
                    return Ok(cmds);
                }
            }
            Event::Idle(id) => {
                if let Some(j) = self.joined.as_mut().filter(|j| j.room.id == id) {
                    j.last_profile_hello = None;
                    j.last_profile_offer = None;
                }
                if let Some(j) = self.background.get_mut(&id) {
                    j.subscribed = false;
                    j.last_digest = None;
                    j.last_profile_hello = None;
                    j.last_profile_offer = None;
                }
            }
            Event::Room(id, bytes) => {
                let foreground = self.joined.as_ref().is_some_and(|j| j.room.id == id);
                let Some(j) = self.room_context(&id) else {
                    return Ok(vec![]);
                };
                if bytes.len() > FRAME || !preferences::available(&self.durable, &id)? {
                    return Ok(vec![]);
                }
                let Ok(packet) = serde_json::from_slice::<Packet>(&bytes) else {
                    return Ok(vec![]);
                };
                match packet {
                    Packet::Item(r) => {
                        let oldest = if r.dead() {
                            time - WINDOW
                        } else if j.room.history {
                            time - self.history.sync_ms()
                        } else {
                            (j.since - SKEW).max(time - WINDOW)
                        };
                        if !j.room.history
                            && !r.dead()
                            && let Some((stamp, key)) =
                                self.live_rooms.back().and_then(|l| l.floor.as_ref())
                            && (r.stamp < *stamp || (r.stamp == *stamp && r.id(&id) <= *key))
                        {
                            return Ok(vec![]);
                        }
                        if r.verified(&id, oldest, time) {
                            self.apply_room(&id, r, &bytes)?;
                        }
                    }
                    Packet::Hello => return self.profile_offer(&id, time),
                    Packet::Profile(update) => self.receive_avatar(&id, update, &bytes)?,
                    Packet::ProfileOffer(items) if crate::profile::valid_page(&items) => {
                        return self.profile_packets(&id, avatars::Transfer::Need(items));
                    }
                    Packet::ProfileNeed(items) if crate::profile::valid_page(&items) => {
                        return self.profile_packets(&id, avatars::Transfer::Serve(items));
                    }
                    Packet::Digest(digest) => {
                        return self.compare_history(&id, time, |archive| digest.answer(archive));
                    }
                    Packet::Listing(listing) => {
                        return self.compare_history(&id, time, |archive| listing.answer(archive));
                    }
                    Packet::Offer(items) => {
                        return self.compare_history(&id, time, |archive| {
                            reconcile::request(archive, items)
                        });
                    }
                    Packet::Need(mut keys) if j.room.history && valid_page(&keys) => {
                        let tx = self.durable.unchecked_transaction()?;
                        let mut no_watchers = None;
                        let (j, watchers) = if foreground {
                            (self.joined.as_mut().unwrap(), &mut self.watchers)
                        } else {
                            (self.background.get_mut(&id).unwrap(), &mut no_watchers)
                        };
                        policy::sync(&tx, j, watchers)?;
                        if !preferences::available(&tx, &id)? {
                            return Ok(vec![]);
                        }
                        let oldest = time - self.history.sync_ms();
                        let (stamp, floor_id) = transfer_floor(&tx, &id, time, self.history)?
                            .unwrap_or_else(|| (oldest, String::new()));
                        let mut stmt = tx.prepare_cached(
                            "SELECT packet,dead FROM records WHERE room=?1 AND id=?2 AND stamp>?3
                            AND dead>=?4 AND (dead=1 OR (stamp,id)>=(?5,?6))",
                        )?;
                        keys.sort_unstable();
                        keys.dedup();
                        let mut cmds = Vec::new();
                        for (key, dead) in keys {
                            let mut rows =
                                stmt.query(params![id, key, oldest, dead, stamp, floor_id])?;
                            if let Some(row) = rows.next()?
                                && (row.get::<_, bool>(1)?
                                    || j.policy.rules.blocked_authors().is_empty()
                                    || !j.policy.rules.is_blocked(&policy::sender_key(
                                        row.get_ref(0)?.as_blob()?,
                                    )?))
                            {
                                let bytes = row.get(0)?;
                                cmds.push(room_send(&id, foreground, bytes));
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
        self.tick_at(now())
    }

    fn tick_at(&mut self, time: i64) -> Result<Vec<Cmd>> {
        expire(&self.durable, time, self.history)?;
        policy::expire(&self.durable, time)?;
        policy::expire(&self.volatile, time)?;
        self.sync_policy()?;
        self.corrections_left = lifecycle::BATCH;
        let mut updates = self.metadata_page()?;
        if self.take_pref_leave() {
            updates.insert(0, Cmd::Leave);
        }
        let version = self
            .durable
            .query_row("PRAGMA data_version", [], |r| r.get(0))?;
        let profile_changed = self.version != version;
        if profile_changed {
            self.refresh_managed(&mut updates)?;
        }
        self.version = version;
        let current = self.joined.as_ref().map(|j| &j.room.id);
        self.volatile
            .execute("DELETE FROM records WHERE stamp<=?1", [time - WINDOW])?;
        self.holdings.retain(|_, seen| *seen > time - PRESENCE);
        self.listings.retain(|id, l| {
            l.presence.advance((time / 1000) as u64);
            l.pinned
                || current == Some(id)
                || l.seen.is_some_and(|s| s > time - PRESENCE)
                || self.holdings.contains_key(id)
                || self.live_rooms.iter().any(|r| r.id == *id)
        });
        updates.extend(self.refresh_background(time, None, true)?);
        let mut profile_hellos = Vec::new();
        if let Some(j) = self.joined.as_mut() {
            if j.room.history && profile_changed {
                Self::refresh(&self.durable, j, time, self.history)?;
            }
            let age = if j.room.history {
                self.history.age_ms()
            } else {
                WINDOW
            };
            j.visible.retain(|v| v.stamp > time - age);
            if j.profile_hello_due(time) {
                profile_hellos.push((j.room.id.clone(), true));
            }
            // Reconcile again after dropped packets without continuously replaying chat bodies.
            if j.digest_due(time) {
                let id = j.room.id.clone();
                updates.extend(self.digest_room(&id, time)?);
            }
        }
        let backgrounds: Vec<_> = self
            .background
            .iter_mut()
            .filter(|(_, j)| j.subscribed)
            .filter_map(|(id, j)| {
                if j.profile_hello_due(time) {
                    profile_hellos.push((id.clone(), false));
                }
                j.digest_due(time).then(|| id.clone())
            })
            .collect();
        for id in backgrounds {
            // A failure for one room must not suppress the other rooms' reconciliation.
            match self.digest_room(&id, time) {
                Ok(batch) => updates.extend(batch),
                Err(e) => eprintln!("engawa: background history synchronization failed: {e:#}"),
            }
        }
        for (room, foreground) in profile_hellos {
            match self.profile_offer(&room, time) {
                Ok(batch) => updates.extend(batch),
                Err(e) => eprintln!("engawa: avatar synchronization failed: {e:#}"),
            }
            updates.push(room_send(&room, foreground, Packet::Hello.encode()?));
        }
        Ok(updates)
    }
}

#[cfg(test)]
mod tests;
