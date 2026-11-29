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
        #[derive(Deserialize)]
        struct Row {
            room: Room,
            seed: Option<String>,
            visited: bool,
            clock: u64,
        }
        let row: Row = serde_json::from_str(&value.as_string().with_context(|| {
            tr(
                "The saved room management information is invalid",
                "保存した部屋の管理情報が不正です",
            )
        })?)?;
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

    fn adopt(&mut self, rows: Array, mut changed: impl FnMut(TopicId)) -> Result<()> {
        for value in rows.iter() {
            let entry = Entry::decode(&self.scope, value)?;
            let topic = room_topic(&entry.room.id)
                .with_context(|| tr("The saved room ID is invalid", "保存した部屋IDが不正です"))?;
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
            // Keep a separate reserve for rooms created on this device.
            let capacity = if key.is_some() { 2 * ROOMS } else { ROOMS };
            if old.is_none() && self.entries.len() >= capacity {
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
