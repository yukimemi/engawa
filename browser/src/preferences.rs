use std::collections::BTreeMap;

use anyhow::{Context, Result, ensure};
use iroh_gossip::TopicId;
use js_sys::Function;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use wasm_bindgen::prelude::*;

use crate::{
    lobby_wire::room_topic,
    protocol::{ROOMS, Room},
    scope::Scope,
    storage::storage_error,
    tr,
};

#[wasm_bindgen(module = "/src/storage.js")]
extern "C" {
    #[wasm_bindgen(catch, js_name = listRoomPrefs)]
    async fn list_room_prefs(scope: &str, since: f64) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch, js_name = roomBlocked)]
    async fn room_blocked(scope: &str, id: &str) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch, js_name = changeRoomPref)]
    async fn change_room_pref(
        scope: &str,
        room: &str,
        action: &str,
        alias: &str,
        capacity: u32,
    ) -> Result<(), JsValue>;
    #[wasm_bindgen(js_name = watchRoomPrefs)]
    fn watch_room_prefs(callback: &Function) -> Function;
}

pub fn blocked_message() -> &'static str {
    tr(
        "This room is blocked on this device. Restore it first.",
        "この端末でブロックした部屋です。先にブロックを解除してください",
    )
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Visibility {
    Normal,
    Muted,
    Blocked,
}

#[derive(Deserialize)]
pub struct Preference {
    pub room: Room,
    pub visibility: Visibility,
    alias: Option<String>,
}

#[derive(Serialize)]
pub struct RoomView<'a> {
    #[serde(flatten)]
    room: &'a Room,
    alias: Option<&'a str>,
    pub visibility: Visibility,
    confirmed_devices: usize,
}

pub struct Preferences {
    namespace: String,
    version: u64,
    pub rows: BTreeMap<TopicId, Preference>,
}

impl Preferences {
    pub fn new(scope: &Scope) -> Self {
        Self {
            namespace: scope.scope_id().unwrap_or_else(|| "public".into()),
            version: 0,
            rows: BTreeMap::new(),
        }
    }

    pub async fn refresh(&mut self, scope: &Scope) -> Result<bool> {
        #[derive(Deserialize)]
        struct Snapshot {
            version: u64,
            rows: Vec<Preference>,
        }
        let value = list_room_prefs(&self.namespace, self.version as f64)
            .await
            .map_err(storage_error)?;
        if value.is_null() {
            return Ok(false);
        }
        let invalid = || {
            tr(
                "Invalid saved room preferences",
                "保存した部屋設定が不正です",
            )
        };
        let snapshot: Snapshot = serde_json::from_str(&value.as_string().context(invalid())?)?;
        ensure!(snapshot.rows.len() <= ROOMS, invalid());
        let mut rows = BTreeMap::new();
        for row in snapshot.rows {
            ensure!(scope.accepts(&row.room) && !row.room.closed(), invalid());
            if let Some(alias) = &row.alias {
                Room::validate_name(alias)?;
            }
            let topic = room_topic(&row.room.id).context(invalid())?;
            ensure!(rows.insert(topic, row).is_none(), invalid());
        }
        self.rows = rows;
        self.version = snapshot.version;
        Ok(true)
    }

    pub fn blocked(&self, topic: TopicId) -> bool {
        self.rows
            .get(&topic)
            .is_some_and(|p| p.visibility == Visibility::Blocked)
    }

    pub async fn blocked_now(&self, id: &str) -> Result<bool> {
        let value = room_blocked(&self.namespace, id)
            .await
            .map_err(storage_error)?;
        Ok(value.as_bool() != Some(false))
    }

    pub async fn ensure_allowed(&self, id: &str) -> Result<()> {
        ensure!(!self.blocked_now(id).await?, blocked_message());
        Ok(())
    }

    pub fn view<'a>(
        &'a self,
        topic: TopicId,
        room: &'a Room,
        confirmed_devices: usize,
    ) -> RoomView<'a> {
        let pref = self.rows.get(&topic);
        let visibility = pref.map_or(Visibility::Normal, |p| p.visibility);
        let room = pref
            .filter(|p| p.room.supersedes(room))
            .map_or(room, |p| &p.room);
        RoomView {
            room,
            alias: pref.and_then(|p| p.alias.as_deref()),
            visibility,
            confirmed_devices: if visibility == Visibility::Normal {
                confirmed_devices
            } else {
                0
            },
        }
    }

    pub async fn change(&self, room: &Room, action: &str, value: Option<&str>) -> Result<()> {
        let alias = value.unwrap_or("");
        ensure!(
            matches!(action, "alias" | "mute" | "block" | "show")
                && (action == "alias" || value.is_none()),
            tr("Invalid room preference", "部屋設定が不正です")
        );
        if !alias.is_empty() {
            Room::validate_name(alias)?;
        }
        change_room_pref(
            &self.namespace,
            &serde_json::to_string(room)?,
            action,
            alias,
            ROOMS as u32,
        )
        .await
        .map_err(storage_error)
    }
}

// IDB remains authoritative. Notifications only wake idle subscribers promptly.
pub struct Changes {
    pub receiver: watch::Receiver<()>,
    unsubscribe: Function,
    _callback: Closure<dyn FnMut()>,
}

impl Changes {
    pub fn listen() -> Self {
        let (tx, receiver) = watch::channel(());
        let callback = Closure::wrap(Box::new(move || {
            tx.send_replace(());
        }) as Box<dyn FnMut()>);
        let unsubscribe = watch_room_prefs(callback.as_ref().unchecked_ref());
        Self {
            receiver,
            unsubscribe,
            _callback: callback,
        }
    }
}

impl Drop for Changes {
    fn drop(&mut self) {
        let _ = self.unsubscribe.call0(&JsValue::UNDEFINED);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::directory::{Directory, Rooms};

    #[test]
    fn hidden_rows_survive_lost_presence_without_hiding_a_namesake() {
        let scope = Scope::Public;
        let mut prefs = Preferences::new(&scope);
        let mut directory = Directory::new(&scope);
        let (hidden, key) = scope.create_room("same", false).unwrap();
        let (visible, _) = scope.create_room("same", false).unwrap();
        let topic = room_topic(&hidden.id).unwrap();
        directory.metadata(room_topic(&visible.id).unwrap(), &visible, true);
        let renamed = scope.revise_room(&hidden, &key, "renamed", false).unwrap();
        assert!(directory.observe(
            topic,
            hidden.clone(),
            iroh::SecretKey::from_bytes(&[17; 32]).public(),
            1,
            1,
        ));
        prefs.rows.insert(
            topic,
            Preference {
                room: renamed,
                alias: Some("mine".into()),
                visibility: Visibility::Muted,
            },
        );
        let listing = |directory: &Directory, hidden, now| {
            serde_json::to_value(Rooms {
                directory: Some(directory),
                prefs: &prefs,
                current: None,
                now,
                hidden,
            })
            .unwrap()
        };
        assert!(
            listing(&directory, false, 1)
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["id"] == visible.id && r["alias"].is_null())
        );
        assert_eq!(listing(&directory, true, 1)[0]["confirmed_devices"], 0);
        assert!(directory.expire(100, None, |_| false));
        assert!(directory.room(topic).is_err());
        let hidden_rows = listing(&directory, true, 100);
        assert_eq!(hidden_rows.as_array().unwrap().len(), 1);
        let row = &hidden_rows[0];
        assert_eq!(row["id"], hidden.id);
        assert_eq!(row["name"], "renamed");
        assert_eq!(row["alias"], "mine");
        assert_eq!(row["visibility"], "muted");
        assert_eq!(row["confirmed_devices"], 0);
        let invite_view = serde_json::to_value(prefs.view(topic, &hidden, 0)).unwrap();
        assert_eq!(invite_view["name"], "renamed");
        let canonical = serde_json::to_value(hidden).unwrap();
        assert!(canonical.get("alias").is_none() && canonical.get("visibility").is_none());
    }
}
