use std::collections::VecDeque;

use super::*;
use crate::cli_peer::{ModerateAction, Operation, Reply, RoomPrefAction, WatchEvents};

impl View {
    pub(super) fn peer_json(&self) -> Value {
        let mut value = json!({"id":self.id,"stamp":self.stamp,"author":self.author,"sender_key":self.sender_key,"text":self.text,"mine":self.mine});
        self.add_rich_json(&mut value);
        value
    }

    pub(super) fn add_rich_json(&self, value: &mut Value) {
        value["mentioned"] = self.mentioned.into();
        if let Some(rich) = &self.rich {
            value["rich"] = rich.clone();
        }
    }
}

impl Model {
    pub(crate) fn close_watches(&mut self) {
        self.watchers = None;
    }

    fn resolve(&self, target: &str) -> Result<Room> {
        if is_hex(target, 64)
            && (self.listings.contains_key(target)
                || self
                    .durable
                    .prepare_cached("SELECT 1 FROM room_prefs WHERE id=?1")?
                    .exists([target])?)
        {
            return self.known_room(target);
        }
        let name = target.strip_prefix('#').unwrap_or(target);
        let ambiguous = "ambiguous room name or alias; use an exact id from `rooms --json` or `rooms --hidden --json`";
        let mut listed = None;
        for l in self.listings.values().filter(|l| l.room.name == name) {
            let room = self.known_room(&l.room.id)?;
            // Another session may already have received a signed rename.
            if room.name == name {
                ensure!(listed.is_none(), ambiguous);
                listed = Some(room);
            }
        }
        // The same id can match its official name and its alias. Count it once,
        // including when a preference is the only local record left for a room.
        let mut stmt = self.durable.prepare_cached(
            "SELECT id FROM room_prefs WHERE (name=?1 OR alias=?1) AND id IS NOT ?2 LIMIT 2",
        )?;
        let mut rows = stmt.query(params![name, listed.as_ref().map(|r| &r.id)])?;
        if let Some(row) = rows.next()? {
            ensure!(listed.is_none(), ambiguous);
            let room = self.known_room(row.get_ref(0)?.as_str()?)?;
            ensure!(rows.next()?.is_none(), ambiguous);
            return Ok(room);
        }
        listed.context("room not known to this peer; check `rooms --json` or `rooms --hidden --json` and retry")
    }

    fn select_peer_room(
        &mut self,
        room: Room,
        pending: &mut VecDeque<Cmd>,
        time: i64,
    ) -> Result<()> {
        self.ensure_room_allowed(&room.id)?;
        if self.joined.as_ref().is_none_or(|j| j.room.id != room.id) {
            ensure!(
                self.watchers
                    .as_ref()
                    .is_none_or(|watch| watch.messages.receiver_count() == 0),
                "another room is being watched; stop that watch or use a separate --data-dir"
            );
            pending.extend(self.join(room, time)?);
        }
        Ok(())
    }

    pub(crate) fn peer_image_request(
        &mut self,
        room: &str,
        post: &str,
        pending: &mut VecDeque<Cmd>,
    ) -> Result<ImageRequest> {
        if self.watchers.is_some() {
            self.sync_policy()?;
        }
        self.select_peer_room(self.resolve(room)?, pending, now())?;
        self.image(post)
    }

    pub(crate) fn peer_command(
        &mut self,
        op: Operation,
        pending: &mut VecDeque<Cmd>,
    ) -> Result<Reply> {
        let time = now();
        let target = match &op {
            Operation::Rooms { hidden } => {
                let (rooms, hidden_rooms) = self.known_rooms(time)?;
                return Ok(Reply::one(json!({
                    "rooms": if *hidden { hidden_rooms } else { rooms },
                    "complete": false
                })));
            }
            Operation::Read { room, limit } => {
                ensure!(
                    (1..=POSTS).contains(limit),
                    "limit must be between 1 and {POSTS}"
                );
                room
            }
            Operation::Send { room, .. }
            | Operation::Image { room, .. }
            | Operation::Watch { room }
            | Operation::Moderate { room, .. }
            | Operation::RoomPref { room, .. } => room,
        };
        if self.watchers.is_some() {
            self.sync_policy()?;
        }
        let room = self.resolve(target)?;
        if let Operation::RoomPref { action, .. } = op {
            let (action, value) = match &action {
                RoomPrefAction::Alias { text } => ("alias", Some(text.as_str())),
                RoomPrefAction::Mute => ("mute", None),
                RoomPrefAction::Block => ("block", None),
                RoomPrefAction::Show => ("show", None),
            };
            pending.extend(self.room_pref(&room.id, action, value)?);
            return Ok(Reply::one(json!({"room":{
                "id":room.id, "name":room.name, "alias":self.room_alias(&room.id)?,
                "visibility":self.room_visibility(&room.id)?
            }})));
        }
        let blocked = self.language.text(
            "This room is blocked locally. Use `room-pref ROOM show` to restore access.",
            "この部屋はローカルでブロックされています。`room-pref ROOM show` で解除してください。",
        );
        self.select_peer_room(room, pending, time)?;
        if let Operation::Send { text, rich, .. } = op {
            pending.extend(self.send_rich(&text, rich, time)?);
            return Ok(Reply::one(
                json!({"room":self.joined.as_ref().context(blocked)?.room,"status":"queued_locally"}),
            ));
        }
        if let Operation::Image { id, .. } = op {
            let ImageRequest::Ready(image) = self.image(&id)? else {
                bail!("image not cached");
            };
            return Ok(Reply::one(serde_json::to_value(image)?));
        }
        self.sync_policy()?;
        if let Operation::Moderate { action, .. } = op {
            let edit = match action {
                ModerateAction::List => None,
                ModerateAction::Mute { key } => Some(("mute", key)),
                ModerateAction::Block { key } => Some(("block", key)),
                ModerateAction::Allow { key } => Some(("allow", key)),
                ModerateAction::AddWord { word } => Some(("add_word", word)),
                ModerateAction::RemoveWord { word } => Some(("remove_word", word)),
            };
            if let Some((action, value)) = edit {
                let id = self.joined.as_ref().context(blocked)?.room.id.clone();
                self.moderate(&id, action, &value)?;
            }
            let j = self.joined.as_ref().context(blocked)?;
            return Ok(Reply::one(
                json!({"room":j.room,"moderation":j.policy.rules}),
            ));
        }
        let joined = self.joined.as_ref().context(blocked)?;
        let watch = matches!(op, Operation::Watch { .. });
        let limit = if let Operation::Read { limit, .. } = op {
            limit
        } else {
            POSTS
        };
        let age = if joined.room.history {
            self.history.age_ms()
        } else {
            WINDOW
        };
        let mut messages: Vec<_> = joined
            .visible
            .iter()
            .rev()
            .filter(|v| v.stamp > time - age && !joined.policy.rules.hidden(&v.sender_key, &v.text))
            .take(limit)
            .map(View::peer_json)
            .collect();
        messages.reverse();
        let mut value = json!({"room":joined.room,"messages":messages,"complete":false});
        let events = watch.then(|| {
            value["type"] = json!("snapshot");
            let watch = self.watchers.get_or_insert_with(|| Watchers {
                messages: tokio::sync::broadcast::channel(256).0,
                current: tokio::sync::watch::channel(()).0,
            });
            WatchEvents {
                messages: watch.messages.subscribe(),
                current: watch.current.subscribe(),
            }
        });
        Ok(Reply { value, events })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preference_selection_never_joins_and_ids_take_precedence() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut model = Model::open(
            dir.path(),
            vec![],
            Scope::Public,
            None,
            None,
            History::default(),
            Language::En,
        )?;
        let room = model.resolve("#質問")?;
        let other = model.resolve("#もくもく")?;
        let mut pending = VecDeque::new();
        for alias in [&room.name, &other.id] {
            model.peer_command(
                Operation::RoomPref {
                    room: room.id.clone(),
                    action: RoomPrefAction::Alias {
                        text: alias.clone(),
                    },
                },
                &mut pending,
            )?;
            assert_eq!(model.resolve(&format!("#{alias}"))?.id, room.id);
        }
        assert_eq!(model.resolve(&other.id)?.id, other.id);
        assert!(model.joined.is_none() && pending.is_empty());
        Ok(())
    }

    #[test]
    fn exact_selection_and_atomic_room_transitions() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut m = Model::open(
            dir.path(),
            vec![Room::new("雑談", false)?],
            Scope::Public,
            None,
            None,
            History::default(),
            Language::En,
        )?;
        assert!(m.resolve("#雑談").is_err());
        assert!(m.resolve("質問 ").is_err());
        let mut q = VecDeque::new();
        let room = Room::new("雑談", true)?.id;
        let other = Room::new("もくもく", false)?.id;
        for (i, id) in [&room, &other, &room].into_iter().enumerate() {
            let r = m.peer_command(
                Operation::Send {
                    room: id.clone(),
                    text: i.to_string(),
                    rich: RichInput::default(),
                },
                &mut q,
            )?;
            assert_eq!(r.value["status"], "queued_locally");
            assert!(matches!(q.pop_front(),Some(Cmd::Join(r)) if r.id == *id));
            assert!(matches!(q.pop_front(), Some(Cmd::Send(_))));
        }
        let r = m.peer_command(Operation::Read { room, limit: 1 }, &mut q)?;
        assert_eq!(r.value["messages"].as_array().unwrap().len(), 1);
        assert_eq!(r.value["complete"], false);
        Ok(())
    }

    #[test]
    fn closing_a_watched_room_disconnects_its_stream() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut model = Model::open(
            dir.path(),
            vec![],
            Scope::Public,
            None,
            None,
            History::default(),
            Language::En,
        )?;
        model.action("rooms", json!({"name":"watched", "history":false}))?;
        let room = model.joined.as_ref().unwrap().room.id.clone();
        let mut pending = VecDeque::new();
        let mut stream = model
            .peer_command(Operation::Watch { room: room.clone() }, &mut pending)?
            .events
            .unwrap();
        model.action("close", json!({"id":room}))?;
        model.peer_command(
            Operation::Send {
                room: "質問".into(),
                text: "another room".into(),
                rich: RichInput::default(),
            },
            &mut pending,
        )?;
        assert!(matches!(
            stream.messages.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Closed)
        ));
        Ok(())
    }

    #[test]
    fn watch_snapshot_and_stream_pin_only_while_connected() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut m = Model::open(
            dir.path(),
            vec![],
            Scope::Public,
            None,
            None,
            History::default(),
            Language::En,
        )?;
        let mut q = VecDeque::new();
        let mut watch = m.peer_command(
            Operation::Watch {
                room: "#質問".into(),
            },
            &mut q,
        )?;
        assert_eq!(watch.value["messages"], json!([]));
        let read_other = || Operation::Read {
            room: "もくもく".into(),
            limit: 5,
        };
        assert!(m.peer_command(read_other(), &mut q).is_err());
        m.peer_command(
            Operation::Send {
                room: "質問".into(),
                text: "local".into(),
                rich: RichInput::default(),
            },
            &mut q,
        )?;
        let msg = watch.events.as_mut().unwrap().messages.try_recv()?;
        assert_eq!(msg["message"]["text"], "local");
        drop(watch);
        assert!(m.peer_command(read_other(), &mut q).is_ok());
        Ok(())
    }
}
