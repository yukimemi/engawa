use super::*;
use crate::moderation::{LONG_MS, Rules, SHORT_MS, buckets, has_capacity};
use crate::reconcile::Listing;
use rusqlite::TransactionBehavior;
use serde::Deserialize;
use std::borrow::Cow;

// Bound the budget ledger independently of body retention. Filling it fails closed for
// new bodies; it never evicts another author's budget or prevents a withdrawal.
const ROOM_LEDGER_LIMIT: i64 = 16_384;
const LEDGER_LIMIT: i64 = 131_072;

// Read the key from previously verified wire bytes. Use the wire decoder's JSON
// semantics (escaped field names and escaped key digits are legal), without copying text.
pub(super) fn sender_key(packet: &[u8]) -> Result<Cow<'_, str>> {
    #[derive(Deserialize)]
    struct Item<'a> {
        #[serde(borrow)]
        author: Cow<'a, str>,
    }
    #[derive(Deserialize)]
    struct Envelope<'a> {
        #[serde(borrow)]
        item: Item<'a>,
    }
    Ok(serde_json::from_slice::<Envelope<'_>>(packet)?.item.author)
}

pub(super) fn setup(db: &mut Connection, durable: bool, time: i64) -> Result<()> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if durable {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS local_rules(
            room TEXT PRIMARY KEY, revision INTEGER NOT NULL, rules TEXT NOT NULL) WITHOUT ROWID;",
        )?;
    }
    if !tx.table_exists(None, "post_budget")? {
        tx.execute_batch("CREATE TABLE post_budget(
            room TEXT NOT NULL, id TEXT NOT NULL, author TEXT NOT NULL, stamp INTEGER NOT NULL,
            PRIMARY KEY(room,id)) WITHOUT ROWID;
            CREATE INDEX budget_window ON post_budget(room,author,stamp);
            CREATE INDEX budget_expiry ON post_budget(stamp);
            CREATE TABLE budget_size(n INTEGER NOT NULL);
            INSERT INTO budget_size VALUES(0);
            CREATE TABLE room_budget_size(room TEXT PRIMARY KEY, n INTEGER NOT NULL) WITHOUT ROWID;
            CREATE TRIGGER budget_insert AFTER INSERT ON post_budget BEGIN
                UPDATE budget_size SET n=n+1;
                INSERT INTO room_budget_size VALUES(NEW.room,1) ON CONFLICT(room) DO UPDATE SET n=n+1;
            END;
            CREATE TRIGGER budget_delete AFTER DELETE ON post_budget BEGIN
                UPDATE budget_size SET n=n-1;
                UPDATE room_budget_size SET n=n-1 WHERE room=OLD.room;
                DELETE FROM room_budget_size WHERE room=OLD.room AND n=0;
            END;")?;
        // These bodies passed verification before being stored by an older release. A
        // receipt alone is not evidence that we ever admitted the corresponding body.
        let mut source =
            tx.prepare("SELECT room,id,packet,stamp FROM records WHERE dead=0 AND stamp>=?1")?;
        let mut rows = source.query([(time - WINDOW).div_euclid(LONG_MS) * LONG_MS])?;
        let mut insert = tx.prepare("INSERT INTO post_budget VALUES(?1,?2,?3,?4)")?;
        while let Some(row) = rows.next()? {
            let key = sender_key(row.get_ref(2)?.as_blob()?)?;
            insert.execute(params![
                row.get_ref(0)?.as_str()?,
                row.get_ref(1)?.as_str()?,
                key.as_ref(),
                row.get::<_, i64>(3)?
            ])?;
        }
    }
    tx.commit()?;
    Ok(())
}

pub(super) fn expire(db: &Connection, time: i64) -> Result<()> {
    // Keep the whole last eligible bucket, not just the eligible suffix of that bucket.
    db.prepare_cached("DELETE FROM post_budget WHERE stamp < ?1")?
        .execute([(time - WINDOW).div_euclid(LONG_MS) * LONG_MS])?;
    Ok(())
}

#[derive(Default)]
pub(super) struct Policy {
    revision: i64,
    pub(super) rules: Rules,
}

impl Policy {
    fn sync(&mut self, db: &Connection, room: &str) -> Result<bool> {
        let mut stmt = db.prepare_cached(
            "SELECT revision,rules FROM local_rules WHERE room=?1 AND revision<>?2",
        )?;
        let mut rows = stmt.query(params![room, self.revision])?;
        let Some(row) = rows.next()? else {
            return Ok(false);
        };
        self.rules = serde_json::from_str(row.get_ref(1)?.as_str()?)?;
        self.revision = row.get(0)?;
        Ok(true)
    }
}

pub(super) fn sync(
    db: &Connection,
    joined: &mut Joined,
    watches: &mut Option<Watchers>,
) -> Result<()> {
    if joined.policy.sync(db, &joined.room.id)? {
        *watches = None;
    }
    Ok(())
}

impl Model {
    pub(crate) fn sync_policy(&mut self) -> Result<()> {
        self.sync_room_block()?;
        if let Some(j) = &mut self.joined {
            sync(&self.durable, j, &mut self.watchers)?;
        }
        Ok(())
    }

    pub(super) fn moderate(&mut self, room: &str, action: &str, value: &str) -> Result<()> {
        let changed_room = self.language.text(
            "The selected room changed. Reopen its moderation settings.",
            "選択中の部屋が変わりました。対象の部屋で設定を開き直してください。",
        );
        let j = self
            .joined
            .as_mut()
            .filter(|j| j.room.id == room)
            .context(changed_room)?;
        let tx = self
            .durable
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure!(!preferences::blocked(&tx, room)?, changed_room);
        if j.room.owner.is_some() {
            ensure!(
                !tx.query_row(
                    "SELECT closed FROM managed_rooms WHERE id=?1",
                    [room],
                    |r| r.get::<_, bool>(0)
                )?,
                changed_room
            );
        }
        sync(&tx, j, &mut self.watchers)?;
        let mut updated = j.policy.rules.clone();
        if updated
            .apply(action, value)
            .map_err(|e| anyhow::anyhow!(e.text(self.language == Language::Ja)))?
        {
            let revision = j.policy.revision + 1;
            tx.execute(
                "INSERT INTO local_rules(room,revision,rules) VALUES(?1,?2,?3)
                ON CONFLICT(room) DO UPDATE SET revision=excluded.revision,rules=excluded.rules",
                params![room, revision, serde_json::to_string(&updated)?],
            )?;
            tx.commit()?;
            self.watchers = None;
            j.policy = Policy {
                revision,
                rules: updated,
            };
        }
        Ok(())
    }
}

pub(super) enum Admission {
    Accepted,
    Duplicate,
    BeyondCount,
    Blocked,
    RoomBlocked,
    Rate,
    RoomFull,
    ProfileFull,
}

impl Admission {
    pub(super) fn require_send(self, lang: Language) -> Result<()> {
        let error = match self {
            Self::Accepted | Self::Duplicate => return Ok(()),
            Self::BeyondCount => lang.text("This room already holds newer posts than this one could be. Check this device's clock.", "この部屋にはこの投稿より新しい発言が上限まであります。端末の時計を確認してください。"),
            Self::RoomBlocked => lang.text("Restore this blocked room first.", "先に部屋のブロックを解除してください。"),
            Self::Blocked => lang.text("Unblock your posting key in this room before sending.", "送信するには、この部屋で自分の投稿鍵のブロックを解除してください。"),
            Self::Rate => lang.text("Posting limit reached (5 per 10 seconds, 30 per 10 minutes). Wait for the next UTC window and retry.", "投稿上限に達しました（10秒に5件、10分に30件）。次のUTC時間枠まで待って再送してください。"),
            Self::RoomFull => lang.text("This room's local posting budget store is full. Wait for older entries to expire before retrying.", "この部屋のローカル投稿記録が上限に達しました。古い記録の期限が切れてから再送してください。"),
            Self::ProfileFull => lang.text("This profile's local posting budget store is full. Wait for older entries to expire before retrying.", "このプロファイルのローカル投稿記録が上限に達しました。古い記録の期限が切れてから再送してください。"),
        };
        bail!(error)
    }
}

pub(super) fn charge(
    db: &Connection,
    room: &str,
    id: &str,
    rec: &Record,
    retained: bool,
) -> Result<Admission> {
    let (held, charged): (bool, bool) = db
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM records WHERE room=?1 AND id=?2),
             EXISTS(SELECT 1 FROM post_budget WHERE room=?1 AND id=?2)",
        )?
        .query_row(params![room, id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    if held {
        return Ok(Admission::Duplicate);
    }
    if charged {
        // A trimmed post may return to a slot that a withdrawal freed, without a new charge.
        return Ok(if retained {
            Admission::Accepted
        } else {
            Admission::Duplicate
        });
    }
    let (short, long) = buckets(rec.stamp);
    let (s, l): (i64, i64) = db
        .prepare_cached(
            "SELECT count(CASE WHEN stamp>=?5 AND stamp<?6 THEN 1 END),count(*)
        FROM post_budget WHERE room=?1 AND author=?2 AND stamp>=?3 AND stamp<?4",
        )?
        .query_row(
            params![
                room,
                rec.author,
                long * LONG_MS,
                (long + 1) * LONG_MS,
                short * SHORT_MS,
                (short + 1) * SHORT_MS
            ],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
    if !has_capacity(usize::try_from(s)?, usize::try_from(l)?) {
        return Ok(Admission::Rate);
    }
    let (total, in_room): (i64, i64) = db
        .prepare_cached(
            "SELECT n,coalesce((SELECT n FROM room_budget_size WHERE room=?1),0) FROM budget_size",
        )?
        .query_row([room], |r| Ok((r.get(0)?, r.get(1)?)))?;
    if in_room >= ROOM_LEDGER_LIMIT {
        return Ok(Admission::RoomFull);
    }
    if total >= LEDGER_LIMIT {
        return Ok(Admission::ProfileFull);
    }
    db.prepare_cached("INSERT INTO post_budget(room,id,author,stamp) VALUES(?1,?2,?3,?4)")?
        .execute(params![room, id, rec.author, rec.stamp])?;
    Ok(Admission::Accepted)
}

// A queued sync reply may outlive a local policy edit, including one from a different
// process. Track the actual FIFO subscription rather than the actor's latest selection.
#[derive(Default)]
pub(crate) struct DispatchPolicy {
    current: Option<(String, Policy)>,
    background: BTreeMap<String, Policy>,
}

impl DispatchPolicy {
    // A rapid restore must not release chat/requests queued before the block.
    // Preserve other rooms' FIFO transitions; untagged Send belongs to the last Join.
    pub(crate) fn cancel_room(&mut self, id: &str, pending: &mut VecDeque<Cmd>) {
        let subscribed = self.current.as_ref().is_some_and(|(room, _)| room == id);
        let mut blocked = subscribed;
        pending.retain_mut(|cmd| match cmd {
            Cmd::Join(room) => {
                blocked = room.id == id;
                if blocked {
                    *cmd = Cmd::Leave;
                }
                true
            }
            Cmd::Leave => {
                blocked = false;
                true
            }
            Cmd::Send(_) => !blocked,
            Cmd::SendRoom(room, _) => room != id,
            Cmd::SyncRooms(rooms) => {
                rooms.retain(|(room, _)| room.id != id);
                true
            }
            Cmd::Update(room) | Cmd::Metadata(room) => room.id != id,
        });
        self.background.remove(id);
        if subscribed {
            self.current = None;
            pending.push_front(Cmd::Leave);
        }
    }

    pub(crate) fn permits(&mut self, model: &Model, cmd: &mut Cmd) -> Result<bool> {
        match cmd {
            Cmd::Join(room) => {
                let tx = model.durable.unchecked_transaction()?;
                if !validate_room(&tx, &model.scope, room, false)? {
                    self.current = None;
                    *cmd = Cmd::Leave;
                } else {
                    self.background.remove(&room.id);
                    self.current = Some((room.id.clone(), Policy::default()));
                }
            }
            Cmd::Leave => self.current = None,
            Cmd::SyncRooms(rooms) => {
                let mut desired = BTreeMap::new();
                let mut allowed = Vec::with_capacity(rooms.len());
                let tx = model.durable.unchecked_transaction()?;
                for (mut room, has_history) in std::mem::take(rooms) {
                    if validate_room(&tx, &model.scope, &mut room, false)? {
                        let policy = self.background.remove(&room.id).unwrap_or_default();
                        desired.insert(room.id.clone(), policy);
                        allowed.push((room, has_history));
                    }
                }
                *rooms = allowed;
                self.background = desired;
            }
            Cmd::Send(bytes) => {
                let Some((room, policy)) = &mut self.current else {
                    return Ok(false);
                };
                return permits_packet(model, room, policy, bytes);
            }
            Cmd::SendRoom(room, bytes) => {
                let policy = self
                    .current
                    .as_mut()
                    .filter(|(id, _)| id == room)
                    .map(|(_, p)| p)
                    .or_else(|| self.background.get_mut(room));
                let Some(policy) = policy else {
                    return Ok(false);
                };
                return permits_packet(model, room, policy, bytes);
            }
            Cmd::Update(room) => {
                let tx = model.durable.unchecked_transaction()?;
                return validate_room(&tx, &model.scope, room, false);
            }
            Cmd::Metadata(room) => {
                let tx = model.durable.unchecked_transaction()?;
                return validate_room(&tx, &model.scope, room, true);
            }
        }
        Ok(true)
    }
}

// A queued subscription/announcement can outlive a certificate revision, too.
fn validate_room(
    db: &Connection,
    scope: &Scope,
    room: &mut Room,
    allow_closed: bool,
) -> Result<bool> {
    if preferences::blocked(db, &room.id)? {
        return Ok(false);
    }
    if room.owner.is_some() {
        let Some((latest, _)) = lifecycle::lookup(db, &room.id)? else {
            return Ok(false);
        };
        *room = latest;
    }
    Ok((allow_closed || !room.closed()) && scope.accepts(room))
}

fn permits_packet(
    model: &Model,
    room: &str,
    policy: &mut Policy,
    bytes: &mut Vec<u8>,
) -> Result<bool> {
    let tx = model.durable.unchecked_transaction()?;
    if !preferences::available(&tx, room)? {
        return Ok(false);
    }
    let mut packet: Packet = serde_json::from_slice(bytes)?;
    if matches!(&packet, Packet::Item(rec) if rec.dead()) {
        return Ok(true);
    }
    policy.sync(&tx, room)?;
    if let Packet::Profile(update) = &packet {
        return Ok(!policy.rules.is_blocked(&update.author)
            && model.refresh_avatar_wire(&tx, room, update, bytes)?);
    }
    if !policy.rules.blocked_authors().is_empty() {
        match &mut packet {
            Packet::Item(rec) => {
                return Ok(!policy.rules.is_blocked(&rec.author));
            }
            Packet::ProfileOffer(items) | Packet::ProfileNeed(items) => {
                let n = items.len();
                items.retain(|entry| !policy.rules.is_blocked(&entry.0));
                if items.is_empty() {
                    return Ok(false);
                }
                if items.len() != n {
                    *bytes = packet.encode()?;
                }
            }
            Packet::Offer(items) | Packet::Listing(Listing { items, .. }) => {
                let n = items.len();
                let mut stmt = tx.prepare_cached(
                    "SELECT packet FROM records WHERE room=?1 AND id=?2 AND dead=0",
                )?;
                let mut keep = 0;
                for i in 0..n {
                    let (id, dead, _) = &items[i];
                    let allowed = if *dead {
                        true
                    } else {
                        let mut rows = stmt.query(params![room, id])?;
                        match rows.next()? {
                            Some(row) => !policy
                                .rules
                                .is_blocked(&sender_key(row.get_ref(0)?.as_blob()?)?),
                            None => false,
                        }
                    };
                    if allowed {
                        items.swap(keep, i);
                        keep += 1;
                    }
                }
                // An empty listing still asks for everything under its prefix.
                if keep == 0 && n != 0 {
                    return Ok(false);
                }
                if keep != n {
                    items.truncate(keep);
                    *bytes = packet.encode()?;
                }
            }
            _ => {}
        }
    }
    Ok(true)
}
