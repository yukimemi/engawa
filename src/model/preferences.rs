use super::*;
use rusqlite::TransactionBehavior;

pub(super) fn setup(db: &Connection) -> Result<()> {
    // Each public/private scope already has its own profile database. Retain only
    // directory metadata, including for live-only rooms which have no history row.
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS room_prefs(
            id TEXT PRIMARY KEY, name TEXT NOT NULL, history INTEGER NOT NULL,
            alias TEXT, visibility TEXT NOT NULL CHECK(visibility IN ('normal','muted','blocked'))
        ) WITHOUT ROWID;",
    )?;
    Ok(())
}

pub(super) fn blocked(db: &Connection, id: &str) -> Result<bool> {
    Ok(db
        .prepare_cached("SELECT 1 FROM room_prefs WHERE id=?1 AND visibility='blocked'")?
        .exists([id])?)
}

pub(super) fn available(db: &Connection, id: &str) -> Result<bool> {
    Ok(!db
        .prepare_cached(
            "SELECT 1 FROM room_prefs WHERE id=?1 AND visibility='blocked'
         UNION ALL SELECT 1 FROM managed_rooms WHERE id=?1 AND closed=1 LIMIT 1",
        )?
        .exists([id])?)
}

impl Model {
    pub(super) fn ensure_room_allowed(&self, id: &str) -> Result<()> {
        ensure!(
            !blocked(&self.durable, id)?,
            self.language.text(
                "Restore this blocked room first.",
                "先に部屋のブロックを解除してください。"
            )
        );
        Ok(())
    }

    pub(super) fn room_visibility(&self, id: &str) -> Result<&'static str> {
        let mut stmt = self
            .durable
            .prepare_cached("SELECT visibility FROM room_prefs WHERE id=?1")?;
        let mut rows = stmt.query([id])?;
        Ok(match rows.next()? {
            Some(row) => match row.get_ref(0)?.as_str()? {
                "muted" => "muted",
                "blocked" => "blocked",
                _ => "normal",
            },
            None => "normal",
        })
    }

    pub(super) fn room_alias(&self, id: &str) -> Result<Option<String>> {
        Ok(self
            .durable
            .prepare_cached("SELECT alias FROM room_prefs WHERE id=?1")?
            .query_row([id], |r| r.get(0))
            .optional()?
            .flatten())
    }

    pub(super) fn known_room(&self, id: &str) -> Result<Room> {
        let missing = self
            .language
            .text("Room not found.", "部屋が見つかりません");
        let listing = self.listings.get(id);
        if let Some(l) = listing
            && l.room.owner.is_none()
        {
            return Ok(l.room.clone());
        }
        let saved = if listing.is_none() {
            Some(
                self.durable
                    .prepare_cached("SELECT name,history FROM room_prefs WHERE id=?1")?
                    .query_row([id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)))
                    .optional()?
                    .context(missing)?,
            )
        } else {
            None
        };
        if let Some((room, _)) = lifecycle::lookup(&self.durable, id)? {
            ensure!(
                !room.closed(),
                self.language
                    .text("This room has been closed.", "この部屋は閉じられました")
            );
            return Ok(room);
        }
        let (name, history) = saved.context(missing)?;
        let room = self.scope.room(&name, history)?;
        ensure!(room.id == id, missing);
        Ok(room)
    }

    pub(super) fn known_rooms(&self, time: i64) -> Result<(Vec<Value>, Vec<Value>)> {
        struct Pref {
            name: String,
            history: bool,
            alias: Option<String>,
            visibility: String,
            managed: bool,
            owned: bool,
        }
        let tx = self.durable.unchecked_transaction()?;
        let profile_changed =
            tx.query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0))? != self.version;
        let mut revised = profile_changed
            .then(|| {
                tx.prepare_cached(
                    "SELECT cert FROM managed_rooms WHERE id=?1 AND (revision>?2 OR closed=1)",
                )
            })
            .transpose()?;
        let mut stmt = tx.prepare_cached(
            "SELECT p.id,p.name,p.history,p.alias,p.visibility,m.id IS NOT NULL,m.seed IS NOT NULL
             FROM room_prefs p LEFT JOIN managed_rooms m ON p.id=m.id",
        )?;
        let mut prefs = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    Pref {
                        name: r.get(1)?,
                        history: r.get(2)?,
                        alias: r.get(3)?,
                        visibility: r.get(4)?,
                        managed: r.get(5)?,
                        owned: r.get(6)?,
                    },
                ))
            })?
            .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
        let current = self.joined.as_ref().map(|j| &j.room.id);
        let mut rooms = Vec::with_capacity(self.listings.len());
        let mut hidden = Vec::new();
        let favorites = self.favorites.iter().filter_map(|id| self.listings.get(id));
        for l in favorites.chain(self.listings.values().filter(|l| !l.favorite)) {
            let pref = prefs.remove(&l.room.id);
            // Another process can close a room (removing its pref), or clear a pref
            // after a rename, before our periodic directory refresh. Do not briefly
            // resurrect the old listing just because it no longer has a preference.
            let latest = if pref.is_none()
                && let Some(owner) = &l.room.owner
                && let Some(stmt) = &mut revised
            {
                let mut rows = stmt.query(params![l.room.id, i64::try_from(owner.revision)?])?;
                rows.next()?
                    .map(|r| {
                        Ok::<_, anyhow::Error>(serde_json::from_slice::<Room>(
                            r.get_ref(0)?.as_blob()?,
                        )?)
                    })
                    .transpose()?
            } else {
                None
            };
            if latest.as_ref().is_some_and(Room::closed) {
                continue;
            }
            let name = pref
                .as_ref()
                .map(|p| &p.name)
                .or_else(|| latest.as_ref().map(|r| &r.name))
                .unwrap_or(&l.room.name);
            let visibility = pref.as_ref().map_or("normal", |p| p.visibility.as_str());
            let list = if visibility == "normal" {
                &mut rooms
            } else {
                &mut hidden
            };
            let confirmed_devices = if visibility == "normal" {
                l.presence.count((time / 1000) as u64) + usize::from(Some(&l.room.id) == current)
            } else {
                0
            };
            list.push(json!({"id":l.room.id, "name":name,
                "history":l.room.history, "managed":l.room.owner.is_some(), "owned":l.owned,
                "confirmed_devices":confirmed_devices,
                "alias":pref.as_ref().and_then(|p| p.alias.as_ref()), "visibility":visibility}));
        }
        for (id, p) in prefs {
            let list = if p.visibility == "normal" {
                &mut rooms
            } else {
                &mut hidden
            };
            list.push(
                json!({"id":id,"name":p.name,"alias":p.alias,"visibility":p.visibility,
                "history":p.history,"managed":p.managed,"owned":p.owned,"confirmed_devices":0}),
            );
        }
        Ok((rooms, hidden))
    }

    pub(super) fn room_pref(
        &mut self,
        id: &str,
        action: &str,
        value: Option<&str>,
    ) -> Result<Vec<Cmd>> {
        let mut room = self.known_room(id)?;
        let tx = self
            .durable
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Another local process may have revised the certificate since directory lookup.
        let mut owned = false;
        if room.owner.is_some() {
            (room, owned) = lifecycle::lookup(&tx, id)?.context("missing room certificate")?;
            ensure!(
                !room.closed(),
                self.language
                    .text("This room has been closed.", "この部屋は閉じられました")
            );
        }
        let existing: Option<(Option<String>, String)> = tx
            .prepare_cached("SELECT alias,visibility FROM room_prefs WHERE id=?1")?
            .query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let is_new = existing.is_none();
        let (alias, visibility) = existing.unwrap_or_default();
        let mut alias = alias.as_deref();
        let mut visibility = if visibility.is_empty() {
            "normal"
        } else {
            &visibility
        };
        let was_blocked = visibility == "blocked";
        match action {
            "alias" => {
                let value = value.context(self.language.text(
                    "Enter a local room name.",
                    "ローカル表示名を入力してください。",
                ))?;
                alias = if value.is_empty() {
                    None
                } else {
                    Room::validate_name(value)?;
                    Some(value)
                };
            }
            "mute" => {
                ensure!(
                    visibility != "blocked",
                    self.language.text(
                        "Restore the blocked room first.",
                        "先に部屋のブロックを解除してください。"
                    )
                );
                visibility = "muted";
            }
            "block" => visibility = "blocked",
            "show" => visibility = "normal",
            _ => bail!(self.language.text("Unknown action.", "不明な操作です")),
        }
        if visibility == "normal" && alias.is_none() {
            tx.execute("DELETE FROM room_prefs WHERE id=?1", [id])?;
        } else {
            if is_new {
                let count: i64 =
                    tx.query_row("SELECT count(*) FROM room_prefs", [], |r| r.get(0))?;
                ensure!(
                    count < ROOMS as i64,
                    self.language.text(
                        "Room preference limit reached. Remove another preference first.",
                        "部屋の設定数が上限です。先に他の部屋の設定を解除してください。"
                    )
                );
            }
            tx.execute("INSERT INTO room_prefs(id,name,history,alias,visibility) VALUES(?1,?2,?3,?4,?5)
                ON CONFLICT(id) DO UPDATE SET name=excluded.name,alias=excluded.alias,visibility=excluded.visibility",
                params![id,room.name,room.history,alias,visibility])?;
        }
        tx.commit()?;
        let mut cmds = Vec::new();
        if visibility == "blocked" && self.background.remove(id).is_some() {
            cmds.push(self.background_snapshot()?);
        }
        if (was_blocked || visibility == "blocked")
            && self.joined.as_ref().is_some_and(|j| j.room.id == id)
        {
            self.invalidate_current_room();
            self.pref_leave_pending = false;
            cmds.push(Cmd::Leave);
            return Ok(cmds);
        }
        if action == "block" {
            self.cancel_queued_room = Some(id.to_owned());
        }
        if action == "show" && !self.listings.contains_key(id) && self.listings.len() < ROOMS {
            self.listings.insert(
                room.id.clone(),
                Listing {
                    room,
                    pinned: true,
                    favorite: false,
                    owned,
                    seen: None,
                    presence: Presence::default(),
                },
            );
        }
        Ok(cmds)
    }

    pub(super) fn invalidate_current_room(&mut self) {
        if let Some(j) = self.joined.take() {
            self.cancel_queued_room = Some(j.room.id);
            self.close_watches();
            self.pref_leave_pending = true;
        }
    }

    pub(crate) fn sync_room_block(&mut self) -> Result<()> {
        if let Some(j) = &self.joined
            && blocked(&self.durable, &j.room.id)?
        {
            self.invalidate_current_room();
        }
        Ok(())
    }

    pub(crate) fn take_pref_leave(&mut self) -> bool {
        std::mem::take(&mut self.pref_leave_pending)
    }
}
