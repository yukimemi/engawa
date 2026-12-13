use crate::tr;

use std::collections::BTreeMap;

use anyhow::{Context, Result, ensure};
use ed25519_dalek::SigningKey;
use iroh_gossip::TopicId;
use js_sys::Array;
use serde::Deserialize;
use wasm_bindgen::prelude::*;

use crate::{
    lobby_wire::room_topic,
    protocol::{ROOMS, Room},
    scope::Scope,
    storage::storage_error,
};

#[wasm_bindgen(module = "/src/storage.js")]
extern "C" {
    #[wasm_bindgen(catch, js_name = listManaged)]
    async fn list_managed(scope: &str, since: f64) -> Result<Array, JsValue>;
    #[wasm_bindgen(catch, js_name = getManaged)]
    async fn get_managed(
        scope: &str,
        id: &str,
        signature: &str,
        visit: bool,
    ) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch, js_name = saveManaged)]
    async fn save_managed(
        scope: &str,
        id: &str,
        expected: Option<String>,
        room: &str,
        seed: Option<String>,
        capacity: u32,
    ) -> Result<JsValue, JsValue>;
}

pub struct Entry {
    pub room: Room,
    pub key: Option<SigningKey>,
    pub visited: bool,
    clock: u64,
}

impl Entry {
    fn decode(scope: &Scope, value: JsValue) -> Result<Self> {
        let json = value.as_string().with_context(|| {
            tr(
                "The saved room management information is invalid",
                "保存した部屋の管理情報が不正です",
            )
        })?;
        Self::decode_json(scope, &json)
    }

    fn decode_json(scope: &Scope, json: &str) -> Result<Self> {
        #[derive(Deserialize)]
        struct Row {
            room: Room,
            seed: Option<String>,
            visited: bool,
            clock: u64,
        }
        let row: Row = serde_json::from_str(json)?;
        ensure!(
            row.room.owner.is_some() && scope.accepts(&row.room),
            tr(
                "Could not verify the saved room management information",
                "保存した部屋の管理情報を検証できません"
            )
        );
        let key = row
            .seed
            .map(|seed| -> Result<_> {
                let mut bytes = [0; 32];
                hex::decode_to_slice(seed, &mut bytes)?;
                let key = SigningKey::from_bytes(&bytes);
                ensure!(
                    row.room.owned_by(&key),
                    tr(
                        "The saved management key does not match the room",
                        "保存した部屋の管理鍵が一致しません"
                    )
                );
                Ok(key)
            })
            .transpose()?;
        Ok(Self {
            room: row.room,
            key,
            visited: row.visited,
            clock: row.clock,
        })
    }
}

pub struct Registry {
    scope: Scope,
    namespace: String,
    since: u64,
    pub unavailable: bool,
    pub entries: BTreeMap<TopicId, Entry>,
}

impl Registry {
    pub fn empty(scope: &Scope) -> Self {
        Self {
            scope: scope.clone(),
            namespace: scope.scope_id().unwrap_or_else(|| "public".into()),
            since: 0,
            entries: BTreeMap::new(),
            unavailable: false,
        }
    }

    pub async fn load(scope: &Scope) -> Result<Self> {
        let mut registry = Self::empty(scope);
        match list_managed(&registry.namespace, 0.0).await {
            Ok(rows) => registry.adopt(rows, |_| {})?,
            // Storage-disabled browsers may still enter unmanaged live-only rooms.
            Err(_) => registry.unavailable = true,
        }
        Ok(registry)
    }

    fn capacity(local: bool) -> usize {
        if local { 2 * ROOMS } else { ROOMS }
    }

    fn counts_toward_capacity(entry: &Entry, local: bool) -> bool {
        if local {
            entry.key.is_some() && !entry.room.closed()
        } else {
            entry.key.is_none()
        }
    }

    fn has_capacity_for(&self, topic: TopicId, local: bool) -> bool {
        self.entries.contains_key(&topic)
            || self
                .entries
                .values()
                .filter(|entry| Self::counts_toward_capacity(entry, local))
                .count()
                < Self::capacity(local)
    }

    fn adopt_rows(
        &mut self,
        rows: impl IntoIterator<Item = Result<String>>,
        mut changed: impl FnMut(TopicId),
    ) -> Result<()> {
        // Decode every row before mutating entries or advancing `since` so a
        // partial/corrupt read can be retried cleanly on the next refresh.
        let mut decoded = Vec::new();
        for row in rows {
            let entry = Entry::decode_json(&self.scope, &row?)?;
            let topic = room_topic(&entry.room.id)
                .with_context(|| tr("The saved room ID is invalid", "保存した部屋IDが不正です"))?;
            decoded.push((topic, entry));
        }
        for (topic, entry) in decoded {
            self.since = self.since.max(entry.clock);
            if self
                .entries
                .get(&topic)
                .is_none_or(|current| current.clock < entry.clock)
            {
                self.entries.insert(topic, entry);
                changed(topic);
            }
        }
        Ok(())
    }

    fn adopt(&mut self, rows: Array, changed: impl FnMut(TopicId)) -> Result<()> {
        let invalid = || {
            tr(
                "The saved room management information is invalid",
                "保存した部屋の管理情報が不正です",
            )
        };
        self.adopt_rows(
            rows.iter()
                .map(|value| value.as_string().with_context(invalid)),
            changed,
        )
    }

    pub async fn refresh(&mut self) -> Result<Vec<TopicId>> {
        let mut changed = Vec::new();
        if !self.unavailable {
            let rows = list_managed(&self.namespace, self.since as f64)
                .await
                .map_err(storage_error)?;
            self.adopt(rows, |topic| changed.push(topic))?;
        }
        Ok(changed)
    }

    // Apply a durable winner before entering or modifying a room (another tab may have closed it).
    pub async fn reload(&mut self, room: &Room, visit: bool) -> Result<()> {
        let topic =
            room_topic(&room.id).with_context(|| tr("Invalid room ID", "部屋IDが不正です"))?;
        let signature = self
            .entries
            .get(&topic)
            .and_then(|e| e.room.owner.as_ref())
            .with_context(|| {
                tr(
                    "Room management information is missing",
                    "部屋の管理情報がありません",
                )
            })?
            .signature
            .as_str();
        let value = get_managed(&self.namespace, &room.id, signature, visit)
            .await
            .map_err(storage_error)?;
        if !value.is_null() {
            let entry = Entry::decode(&self.scope, value)?;
            ensure!(
                entry.room.id == room.id,
                tr(
                    "The saved room ID does not match",
                    "保存した部屋IDが一致しません"
                )
            );
            self.entries.insert(topic, entry);
        }
        Ok(())
    }

    // Input is verified by Scope::create_room / revise_room / accepts before this call.
    // No eviction: forgetting an older close to admit an unsolicited new room enables replay.
    pub async fn merge(
        &mut self,
        topic: TopicId,
        room: &Room,
        key: Option<&SigningKey>,
    ) -> Result<Option<&Entry>> {
        ensure!(
            !self.unavailable,
            tr(
                "Cannot access room management information. Check site data permissions.",
                "部屋の管理情報を読み書きできません。サイトデータ設定を確認してください"
            )
        );
        let cert = room.owner.as_ref().with_context(|| {
            tr(
                "Room management information is missing",
                "部屋の管理情報がありません",
            )
        })?;
        loop {
            let old = self.entries.get(&topic);
            if old.is_some_and(|e| !room.supersedes(&e.room)) {
                self.reload(room, false).await?;
                break;
            }
            // Keep separate quotas: local creation counts open local rooms,
            // while remote discovery counts all remote rows (including closed).
            let local = key.is_some();
            let capacity = Self::capacity(local);
            if !self.has_capacity_for(topic, local) {
                return Ok(None);
            }
            let expected = old
                .and_then(|e| e.room.owner.as_ref())
                .map(|o| o.signature.clone());
            let result = save_managed(
                &self.namespace,
                &room.id,
                expected,
                &serde_json::to_string(room)?,
                key.map(|k| hex::encode(k.to_bytes())),
                capacity as u32,
            )
            .await
            .map_err(storage_error)?;
            if result.is_null() {
                return Ok(None);
            }
            let entry = Entry::decode(&self.scope, result)?;
            ensure!(
                entry.room.id == room.id,
                tr(
                    "The saved room ID does not match",
                    "保存した部屋IDが一致しません"
                )
            );
            let accepted = entry
                .room
                .owner
                .as_ref()
                .is_some_and(|o| o.signature == cert.signature);
            self.entries.insert(topic, entry);
            if accepted {
                break;
            }
        }
        Ok(self.entries.get(&topic))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_room(scope: &Scope, name: &str) -> (TopicId, Room, SigningKey) {
        let (room, key) = scope.create_room(name, false).unwrap();
        let topic = room_topic(&room.id).unwrap();
        (topic, room, key)
    }

    fn row_json(room: &Room, key: Option<&SigningKey>, visited: bool, clock: u64) -> String {
        serde_json::json!({
            "room": room,
            "seed": key.map(|k| hex::encode(k.to_bytes())),
            "visited": visited,
            "clock": clock,
        })
        .to_string()
    }

    #[test]
    fn local_creation_capacity_excludes_closed_local_tombstones_and_remote_rows() {
        let scope = Scope::Public;
        let mut registry = Registry::empty(&scope);

        // Add remote entries (both open and closed) first; they must not eat local quota.
        for i in 0..ROOMS {
            let (topic, room, key) = make_room(&scope, &format!("remote-{i}"));
            let room = if i % 2 == 0 {
                scope.revise_room(&room, &key, &room.name, true).unwrap()
            } else {
                room
            };
            registry.entries.insert(
                topic,
                Entry {
                    room,
                    key: None,
                    visited: false,
                    clock: (i + 1) as u64,
                },
            );
        }

        let mut local_entries = Vec::with_capacity(2 * ROOMS);
        for i in 0..(2 * ROOMS) {
            let (topic, room, key) = make_room(&scope, &format!("local-{i}"));
            registry.entries.insert(
                topic,
                Entry {
                    room: room.clone(),
                    key: Some(key.clone()),
                    visited: false,
                    clock: (ROOMS + i + 1) as u64,
                },
            );
            local_entries.push((topic, room, key));
        }

        let (extra_topic, _, _) = make_room(&scope, "extra-local");
        assert!(!registry.has_capacity_for(extra_topic, true));

        // Existing entries can still be revised or closed when local capacity is full.
        let (first_topic, first_room, first_key) = local_entries.remove(0);
        assert!(registry.has_capacity_for(first_topic, true));
        assert!(registry.has_capacity_for(first_topic, false));

        let closed = scope
            .revise_room(&first_room, &first_key, &first_room.name, true)
            .unwrap();
        registry.entries.insert(
            first_topic,
            Entry {
                room: closed,
                key: Some(first_key),
                visited: false,
                clock: (3 * ROOMS + 1) as u64,
            },
        );

        // Closure tombstone stays retained for replay protection, yet frees local creation quota.
        assert!(registry.entries[&first_topic].room.closed());
        assert!(registry.entries[&first_topic].key.is_some());
        assert!(registry.has_capacity_for(extra_topic, true));
    }

    #[test]
    fn remote_discovery_ignores_local_rows_and_tombstones_but_stays_bounded() {
        let scope = Scope::Public;
        let mut registry = Registry::empty(&scope);

        // Retain 2 * ROOMS local rows (half open, half closed tombstones).
        for i in 0..(2 * ROOMS) {
            let (topic, room, key) = make_room(&scope, &format!("local-{i}"));
            let room = if i % 2 == 0 {
                scope.revise_room(&room, &key, &room.name, true).unwrap()
            } else {
                room
            };
            registry.entries.insert(
                topic,
                Entry {
                    room,
                    key: Some(key),
                    visited: false,
                    clock: (i + 1) as u64,
                },
            );
        }

        let (probe_topic, _, _) = make_room(&scope, "probe-remote");
        assert!(registry.has_capacity_for(probe_topic, false));

        let mut existing_remote = None;
        for i in 0..(ROOMS - 1) {
            let (topic, room, key) = make_room(&scope, &format!("remote-{i}"));
            let room = if i % 3 == 0 {
                scope.revise_room(&room, &key, &room.name, true).unwrap()
            } else {
                room
            };
            if existing_remote.is_none() {
                existing_remote = Some(topic);
            }
            registry.entries.insert(
                topic,
                Entry {
                    room,
                    key: None,
                    visited: false,
                    clock: (2 * ROOMS + i + 1) as u64,
                },
            );
        }
        assert!(registry.has_capacity_for(probe_topic, false));

        // The ROOMS-th remote row (even when closed) exhausts the remote discovery quota.
        let (last_topic, last_room, last_key) = make_room(&scope, "remote-closed-last");
        let last_closed = scope
            .revise_room(&last_room, &last_key, &last_room.name, true)
            .unwrap();
        registry.entries.insert(
            last_topic,
            Entry {
                room: last_closed,
                key: None,
                visited: false,
                clock: (3 * ROOMS) as u64,
            },
        );
        assert!(!registry.has_capacity_for(probe_topic, false));

        // Existing remote rows can still be updated at full remote capacity.
        assert!(registry.has_capacity_for(existing_remote.unwrap(), false));
    }

    #[test]
    fn adopt_rows_is_two_phase_and_preserves_since_on_error() {
        let scope = Scope::Public;
        let mut registry = Registry::empty(&scope);

        let (t1, r1, k1) = make_room(&scope, "initial");
        let mut changed = Vec::new();
        registry
            .adopt_rows([Ok(row_json(&r1, Some(&k1), false, 1))], |topic| {
                changed.push(topic);
            })
            .unwrap();
        assert_eq!(registry.since, 1);
        assert_eq!(changed, vec![t1]);

        let (t2, r2, k2) = make_room(&scope, "second");
        let (t3, r3, _) = make_room(&scope, "third");

        // A corrupt row later in the batch must leave entries and `since` untouched.
        let mut failed_changes = Vec::new();
        let err = registry.adopt_rows(
            [
                Ok(row_json(&r2, Some(&k2), false, 2)),
                Ok("{not-valid-json".into()),
            ],
            |topic| failed_changes.push(topic),
        );
        assert!(err.is_err());
        assert_eq!(registry.since, 1);
        assert!(!registry.entries.contains_key(&t2));
        assert!(failed_changes.is_empty());

        // A non-string / read error in the batch also leaves state untouched.
        let err = registry.adopt_rows(
            [
                Ok(row_json(&r2, Some(&k2), false, 2)),
                Err(anyhow::anyhow!("corrupt row")),
            ],
            |topic| failed_changes.push(topic),
        );
        assert!(err.is_err());
        assert_eq!(registry.since, 1);
        assert!(!registry.entries.contains_key(&t2));
        assert!(failed_changes.is_empty());

        // Retrying with valid rows advances `since` and applies all updates.
        let mut retried_changes = Vec::new();
        registry
            .adopt_rows(
                [
                    Ok(row_json(&r2, Some(&k2), false, 2)),
                    Ok(row_json(&r3, None, true, 3)),
                ],
                |topic| retried_changes.push(topic),
            )
            .unwrap();
        assert_eq!(registry.since, 3);
        assert_eq!(retried_changes, vec![t2, t3]);
        assert!(registry.entries[&t2].key.is_some());
        assert!(registry.entries[&t3].key.is_none());
        assert!(registry.entries[&t3].visited);
    }
}
