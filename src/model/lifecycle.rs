use super::*;
use rusqlite::TransactionBehavior;

pub(super) const BATCH: usize = 4;
const REMOTE_LIMIT: i64 = (ROOMS * 8) as i64;

pub(super) fn setup(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS managed_rooms(
            id TEXT PRIMARY KEY, cert BLOB NOT NULL, seed BLOB CHECK(length(seed)=32),
            visited INTEGER NOT NULL DEFAULT 0, revision INTEGER NOT NULL, closed INTEGER NOT NULL
         ) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS lifecycle_updates ON managed_rooms(id) WHERE revision>1;
         CREATE INDEX IF NOT EXISTS remote_rooms ON managed_rooms(id) WHERE seed IS NULL;",
    )?;
    Ok(())
}

pub(super) fn lookup(db: &Connection, id: &str) -> Result<Option<(Room, bool)>> {
    let row: Option<(Vec<u8>, bool)> = db
        .query_row(
            "SELECT cert,seed IS NOT NULL FROM managed_rooms WHERE id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    row.map(|(data, owned)| {
        let room: Room = serde_json::from_slice(&data)?;
        ensure!(
            room.id == id && room.owner.is_some(),
            "invalid stored room certificate"
        );
        Ok((room, owned))
    })
    .transpose()
}

pub(super) fn restore(
    scope: &Scope,
    db: &Connection,
    listings: &mut BTreeMap<String, Listing>,
) -> Result<()> {
    let mut stmt = db.prepare(
        "SELECT cert,seed IS NOT NULL FROM managed_rooms
        WHERE closed=0 AND (seed IS NOT NULL OR visited=1) ORDER BY seed IS NULL,id LIMIT ?1",
    )?;
    let mut rows = stmt.query([ROOMS as i64])?;
    while listings.len() < ROOMS
        && let Some(row) = rows.next()?
    {
        let room: Room = serde_json::from_slice(row.get_ref(0)?.as_blob()?)?;
        if room.owner.is_some() && !room.closed() && scope.accepts(&room) {
            listings.insert(
                room.id.clone(),
                Listing {
                    room,
                    pinned: true,
                    favorite: false,
                    owned: row.get(1)?,
                    seen: None,
                    presence: Presence::default(),
                },
            );
        }
    }
    Ok(())
}

fn store(db: &Connection, room: &Room, seed: Option<&[u8; 32]>) -> Result<()> {
    let owner = room.owner.as_ref().context("missing room certificate")?;
    db.execute("INSERT INTO managed_rooms(id,cert,seed,revision,closed) VALUES(?1,?2,?3,?4,?5)
        ON CONFLICT(id) DO UPDATE SET cert=excluded.cert,revision=excluded.revision,closed=excluded.closed",
        params![room.id, serde_json::to_vec(room)?, seed.map(|s| s.as_slice()), i64::try_from(owner.revision)?, owner.closed])?;
    // Keep the local recovery directory on the same certificate revision as discovery.
    if owner.closed {
        db.execute("DELETE FROM room_prefs WHERE id=?1", [&room.id])?;
    } else {
        db.execute(
            "UPDATE room_prefs SET name=?2 WHERE id=?1",
            params![room.id, room.name],
        )?;
    }
    Ok(())
}

impl Model {
    pub(super) fn create_room(&mut self, name: &str, history: bool, time: i64) -> Result<Vec<Cmd>> {
        ensure!(
            self.listings.len() < ROOMS || self.listings.values().any(|l| !l.pinned),
            self.language.text(
                "The room limit has been reached.",
                "部屋の登録上限に達しました"
            )
        );
        let (room, key) = self.scope.create_room(name, history)?;
        store(&self.durable, &room, Some(&key.to_bytes()))?;
        self.join(room, time)
    }

    pub(super) fn revise_room(&mut self, id: &str, name: Option<&str>) -> Result<Vec<Cmd>> {
        // Read authority and advance from the latest revision under the same write lock.
        let tx = self
            .durable
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure!(
            !preferences::blocked(&tx, id)?,
            self.language.text(
                "Restore this blocked room first.",
                "先に部屋のブロックを解除してください。"
            )
        );
        let (cert, seed): (Vec<u8>, [u8; 32]) = tx
            .query_row(
                "SELECT cert,seed FROM managed_rooms WHERE id=?1 AND seed IS NOT NULL",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .context(self.language.text(
                "Only the creator can manage this room.",
                "部屋を管理できるのは作成者だけです",
            ))?;
        let current: Room = serde_json::from_slice(&cert)?;
        ensure!(
            id == current.id,
            self.language.text(
                "Stored room ID does not match.",
                "保存された部屋IDが一致しません"
            )
        );
        let room = self.scope.revise_room(
            &current,
            &SigningKey::from_bytes(&seed),
            name.unwrap_or(&current.name),
            name.is_none(),
        )?;
        store(&tx, &room, None)?;
        tx.commit()?;
        let mut cmds = self.show_metadata(&room, true, None)?;
        cmds.push(Cmd::Metadata(room));
        Ok(cmds)
    }

    // Callers authenticate the incoming certificate before consulting or changing local state.
    pub(super) fn receive_managed(
        &mut self,
        incoming: Room,
        seen: Option<i64>,
    ) -> Result<Vec<Cmd>> {
        let tx = self
            .durable
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let saved = lookup(&tx, &incoming.id)?;
        let (room, owned, correct) = if let Some((current, owned)) = saved {
            ensure!(
                self.scope.accepts(&current),
                "invalid stored room certificate"
            );
            if incoming.supersedes(&current) {
                store(&tx, &incoming, None)?;
                (incoming, owned, false)
            } else {
                let correct = current.supersedes(&incoming);
                (current, owned, correct)
            }
        } else {
            // Never evict accepted revisions or tombstones to make room for an unknown peer.
            let count: i64 = tx.query_row(
                "SELECT count(*) FROM managed_rooms WHERE seed IS NULL",
                [],
                |r| r.get(0),
            )?;
            if count >= REMOTE_LIMIT {
                return Ok(vec![]);
            }
            store(&tx, &incoming, None)?;
            (incoming, false, false)
        };
        tx.commit()?;
        let mut cmds = self.show_metadata(&room, owned, seen)?;
        if correct && self.corrections_left > 0 && !preferences::blocked(&self.durable, &room.id)? {
            self.corrections_left -= 1;
            cmds.push(Cmd::Metadata(room));
        }
        Ok(cmds)
    }

    fn show_metadata(&mut self, room: &Room, owned: bool, seen: Option<i64>) -> Result<Vec<Cmd>> {
        let joined = self.joined.as_mut().filter(|j| j.room.id == room.id);
        let mut cmds = Vec::new();
        if room.closed() {
            self.listings.remove(&room.id);
            self.holdings.remove(&room.id);
            let background_removed = self.background.remove(&room.id).is_some();
            if !room.history {
                self.volatile
                    .execute("DELETE FROM records WHERE room=?1", [&room.id])?;
                self.live_rooms.retain(|r| r.id != room.id);
            }
            if joined.is_some() {
                self.watchers = None;
                self.joined = None;
                cmds.push(Cmd::Leave);
            }
            if background_removed {
                cmds.push(self.background_snapshot()?);
            }
        } else {
            if let Some(l) = self.listings.get_mut(&room.id) {
                if room.supersedes(&l.room) {
                    l.room = room.clone();
                }
                l.seen = l.seen.max(seen);
            } else if (seen.is_some() || owned) && self.listings.len() < ROOMS {
                self.listings.insert(
                    room.id.clone(),
                    Listing {
                        room: room.clone(),
                        pinned: owned,
                        owned,
                        favorite: false,
                        seen,
                        presence: Presence::default(),
                    },
                );
            }
            if let Some(j) = joined
                && room.supersedes(&j.room)
            {
                j.room = room.clone();
                cmds.push(Cmd::Update(room.clone()));
            }
            if let Some(j) = self.background.get_mut(&room.id)
                && room.supersedes(&j.room)
            {
                j.room = room.clone();
                cmds.push(Cmd::Update(room.clone()));
            }
        }
        Ok(cmds)
    }

    pub(super) fn refresh_managed(&mut self, cmds: &mut Vec<Cmd>) -> Result<()> {
        // Other local sessions share this database, but are not necessarily gossip neighbors.
        let mut changed = Vec::new();
        {
            let mut stmt = self.durable.prepare_cached(
                "SELECT cert FROM managed_rooms
                WHERE id=?1 AND (revision>?2 OR closed=1)",
            )?;
            for l in self.listings.values() {
                let Some(owner) = &l.room.owner else { continue };
                let mut rows = stmt.query(params![l.room.id, i64::try_from(owner.revision)?])?;
                if let Some(row) = rows.next()? {
                    let room: Room = serde_json::from_slice(row.get_ref(0)?.as_blob()?)?;
                    if self.scope.accepts(&room) && room.supersedes(&l.room) {
                        changed.push((room, l.owned));
                    }
                }
            }
        }
        for (room, owned) in changed {
            cmds.extend(self.show_metadata(&room, owned, None)?);
        }
        Ok(())
    }

    pub(super) fn metadata_page(&mut self) -> Result<Vec<Cmd>> {
        let mut stmt = self.durable.prepare_cached(
            "SELECT id,cert FROM managed_rooms
            WHERE revision>1 AND id>?1 AND NOT EXISTS
            (SELECT 1 FROM room_prefs WHERE room_prefs.id=managed_rooms.id AND visibility='blocked')
            ORDER BY id LIMIT ?2",
        )?;
        let mut rows = stmt.query(params![self.lifecycle_cursor, BATCH as i64])?;
        let mut batch = Vec::new();
        while let Some(row) = rows.next()? {
            self.lifecycle_cursor = row.get(0)?;
            let room: Room = serde_json::from_slice(row.get_ref(1)?.as_blob()?)?;
            if room.id == self.lifecycle_cursor && room.owner.is_some() && self.scope.accepts(&room)
            {
                batch.push(Cmd::Metadata(room));
            }
        }
        if batch.len() < BATCH {
            self.lifecycle_cursor.clear();
        }
        Ok(batch)
    }
}
