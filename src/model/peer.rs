use std::collections::VecDeque;

use super::*;
use crate::cli_peer::{ModerateAction, Operation, Reply, WatchEvents};

impl View {
    pub(super) fn peer_json(&self) -> Value {
        json!({"id":self.id,"stamp":self.stamp,"author":self.author,"sender_key":self.sender_key,"text":self.text,"mine":self.mine})
    }
}

impl Model {
    pub(crate) fn close_watches(&mut self) {
        self.watchers = None;
    }

    fn resolve(&self, target: &str) -> Result<&Room> {
        let name = target.strip_prefix('#').unwrap_or(target);
        if !target.starts_with('#')
            && let Some(listing) = self.listings.get(target)
        {
            return Ok(&listing.room);
        }
        let mut matches = self.listings.values().filter(|l| l.room.name == name);
        let listing = matches.next().context("room not known to this peer; discovery is asynchronous, check `rooms --json` and retry")?;
        ensure!(
            matches.next().is_none(),
            "ambiguous room name; use an exact room id from `rooms --json`"
        );
        Ok(&listing.room)
    }

    pub(crate) fn peer_command(
        &mut self,
        op: Operation,
        pending: &mut VecDeque<Cmd>,
    ) -> Result<Reply> {
        let time = now();
        let target = match &op {
            Operation::Rooms => {
                return Ok(Reply::one(
                    json!({"rooms":self.known_rooms(time),"complete":false}),
                ));
            }
            Operation::Read { room, limit } => {
                ensure!(
                    (1..=POSTS).contains(limit),
                    "limit must be between 1 and {POSTS}"
                );
                room
            }
            Operation::Send { room, .. }
            | Operation::Watch { room }
            | Operation::Moderate { room, .. } => room,
        };
        if self.watchers.is_some() {
            self.sync_policy()?;
        }
        let room = self.resolve(target)?;
        if self.joined.as_ref().is_none_or(|j| j.room.id != room.id) {
            ensure!(
                self.watchers
                    .as_ref()
                    .is_none_or(|watch| watch.messages.receiver_count() == 0),
                "another room is being watched; stop that watch or use a separate --data-dir"
            );
            // Join and any send enter the same FIFO during this single actor turn.
            // Even an invalid send must not leave the model ahead of its transport.
            pending.extend(self.join(room.clone(), time)?);
        }
        if let Operation::Send { text, .. } = op {
            pending.extend(self.action("send", json!({"text":text}))?);
            return Ok(Reply::one(
                json!({"room":self.joined.as_ref().unwrap().room,"status":"queued_locally"}),
            ));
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
                let id = self.joined.as_ref().unwrap().room.id.clone();
                self.moderate(&id, action, &value)?;
            }
            let j = self.joined.as_ref().unwrap();
            return Ok(Reply::one(
                json!({"room":j.room,"moderation":j.policy.rules}),
            ));
        }
        let joined = self.joined.as_ref().unwrap();
        let watch = matches!(op, Operation::Watch { .. });
        let limit = if let Operation::Read { limit, .. } = op {
            limit
        } else {
            POSTS
        };
        let age = if joined.room.history {
            self.history.age_ms()
        } else {
            WEEK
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
