//! A private veranda is a bearer capability. Display names are never key material.

use std::{borrow::Cow, fmt, sync::Arc};

use anyhow::{Result, ensure};
use chacha20poly1305::{AeadInOut, KeyInit, XChaCha20Poly1305};
use ed25519_dalek::SigningKey;
use iroh::EndpointId;
use iroh_gossip::TopicId;

use crate::{
    lobby_wire::lobby_topic,
    protocol::{DEFAULTS, MAX_ROOM_FRAME, ROOM_TRAILER, Room, digest, is_hex},
};

// v2: ciphertext | random nonce | version marker | authentication tag. With the v1
// room trailer stripped, the marker is still present and cannot be part of valid UTF-8 JSON.
const MARKER: &[u8] = b"\xffEG2";
const NONCE: usize = 24;
const TAG: usize = 16;
const OVERHEAD: usize = NONCE + MARKER.len() + TAG;

#[derive(Clone)]
pub(crate) enum Scope {
    Public,
    Private(Arc<PrivateScope>),
}

pub(crate) struct PrivateScope {
    root: [u8; 32],
    lobby: TopicId,
    cipher: XChaCha20Poly1305,
}

impl fmt::Debug for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Public => "Public",
            Self::Private(_) => "Private([REDACTED])",
        })
    }
}

pub(crate) fn valid_veranda_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 96
        && name.trim() == name
        && !name.chars().any(char::is_control)
        && !["{{", "{%", "{#"].iter().any(|s| name.contains(s))
}

impl PrivateScope {
    fn room_id(&self, name: &str, history: bool) -> Result<blake3::Hash> {
        let identity = Room::identity(name, history)?;
        Ok(digest(
            "engawa/v2/private-room",
            &[&self.root, identity.as_bytes()],
        ))
    }

    fn seal(&self, topic: TopicId, mut data: Vec<u8>) -> Result<Vec<u8>> {
        let mut nonce = [0u8; NONCE];
        getrandom::fill(&mut nonce)?;
        let tag = self.cipher.encrypt_inout_detached(
            (&nonce).into(),
            topic.as_bytes(),
            data.as_mut_slice().into(),
        )?;
        data.reserve(OVERHEAD);
        data.extend_from_slice(&nonce);
        data.extend_from_slice(MARKER);
        data.extend_from_slice(&tag);
        Ok(data)
    }

    fn open(&self, topic: TopicId, wire: &[u8], max: usize) -> Option<Vec<u8>> {
        if wire.len() <= OVERHEAD || wire.len() > max + OVERHEAD {
            return None;
        }
        let (body, tag) = wire.split_last_chunk::<TAG>()?;
        let (ciphertext, nonce) = body.strip_suffix(MARKER)?.split_last_chunk::<NONCE>()?;
        let mut data = ciphertext.to_vec();
        self.cipher
            .decrypt_inout_detached(
                nonce.into(),
                topic.as_bytes(),
                data.as_mut_slice().into(),
                tag.into(),
            )
            .ok()?;
        Some(data)
    }
}

impl Scope {
    pub(crate) fn from_key_hex(key: &str) -> Result<Self> {
        ensure!(is_hex(key, 64), crate::protocol::Validation::Key);
        let mut root = [0; 32];
        hex::decode_to_slice(key, &mut root)?;
        let lobby = TopicId::from_bytes(blake3::derive_key("engawa/v2/private-lobby", &root));
        let cipher =
            XChaCha20Poly1305::new(&blake3::derive_key("engawa/v2/private-payload", &root).into());
        Ok(Self::Private(Arc::new(PrivateScope {
            root,
            lobby,
            cipher,
        })))
    }

    pub(crate) fn key_hex(&self) -> Option<String> {
        match self {
            Self::Public => None,
            Self::Private(p) => Some(hex::encode(p.root)),
        }
    }

    pub(crate) fn scope_id(&self) -> Option<String> {
        match self {
            Self::Public => None,
            Self::Private(p) => Some(hex::encode(blake3::derive_key(
                "engawa/v2/private-storage",
                &p.root,
            ))),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn rendezvous_secret(&self) -> Option<[u8; 32]> {
        match self {
            Self::Public => None,
            Self::Private(p) => Some(blake3::derive_key("engawa/v2/private-rendezvous", &p.root)),
        }
    }

    pub(crate) fn lobby_topic(&self) -> TopicId {
        match self {
            Self::Public => lobby_topic(),
            Self::Private(p) => p.lobby,
        }
    }

    pub(crate) fn room(&self, name: &str, history: bool) -> Result<Room> {
        match self {
            Self::Public => Room::new(name, history),
            Self::Private(p) => Ok(Room {
                id: p.room_id(name, history)?.to_hex().to_string(),
                name: name.to_owned(),
                history,
                owner: None,
            }),
        }
    }

    pub(crate) fn default_rooms(&self) -> Vec<Room> {
        match self {
            Self::Public => DEFAULTS
                .iter()
                .map(|(name, _, history)| self.room(name, *history).expect("valid built-in room"))
                .collect(),
            Self::Private(_) => Vec::new(),
        }
    }

    pub(crate) fn legacy_default_rooms(&self) -> Vec<Room> {
        match self {
            Self::Public => Vec::new(),
            Self::Private(_) => DEFAULTS
                .iter()
                .map(|(name, _, history)| self.room(name, *history).expect("valid built-in room"))
                .collect(),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn is_legacy_private_default(&self, room: &Room) -> bool {
        if room.owner.is_some() {
            return false;
        }
        let Self::Private(p) = self else {
            return false;
        };
        DEFAULTS.iter().any(|(name, _, history)| {
            *name == room.name
                && *history == room.history
                && p.room_id(name, *history)
                    .is_ok_and(|id| id.to_hex().as_str() == room.id)
        })
    }

    pub(crate) fn create_room(&self, name: &str, history: bool) -> Result<(Room, SigningKey)> {
        let mut seed = [0; 32];
        getrandom::fill(&mut seed)?;
        let key = SigningKey::from_bytes(&seed);
        let room = Room::signed(self.lobby_topic().as_bytes(), &key, name, history, 1, false)?;
        Ok((room, key))
    }

    pub(crate) fn revise_room(
        &self,
        current: &Room,
        key: &SigningKey,
        name: &str,
        closed: bool,
    ) -> Result<Room> {
        let owner = current
            .owner
            .as_ref()
            .ok_or(crate::protocol::Validation::Unmanaged)?;
        let lobby = self.lobby_topic();
        ensure!(
            !owner.closed
                && current.owned_by(key)
                && current.verified_owner(lobby.as_bytes(), owner),
            crate::protocol::Validation::Immutable
        );
        Room::signed(
            lobby.as_bytes(),
            key,
            name,
            current.history,
            owner.revision + 1,
            closed,
        )
    }

    pub(crate) fn accepts(&self, room: &Room) -> bool {
        if let Some(owner) = &room.owner {
            return room.verified_owner(self.lobby_topic().as_bytes(), owner);
        }
        match self {
            Self::Public => Room::identity(&room.name, room.history)
                .is_ok_and(|hash| hash.to_hex().as_str() == room.id),
            Self::Private(p) => p
                .room_id(&room.name, room.history)
                .is_ok_and(|id| id.to_hex().as_str() == room.id),
        }
    }

    pub(crate) fn seal_notice(&self, notice: Vec<u8>) -> Result<Vec<u8>> {
        ensure!(
            !notice.is_empty() && notice.len() <= crate::lobby_wire::MAX_SIGNED_NOTICE,
            crate::protocol::Validation::NoticeLength
        );
        match self {
            Self::Public => Ok(notice),
            Self::Private(p) => p.seal(p.lobby, notice),
        }
    }

    pub(crate) fn open_notice<'a>(&self, wire: &'a [u8], max: usize) -> Option<Cow<'a, [u8]>> {
        match self {
            Self::Public => (wire.len() <= max).then_some(Cow::Borrowed(wire)),
            Self::Private(p) => p.open(p.lobby, wire, max).map(Cow::Owned),
        }
    }

    pub(crate) fn seal_room(
        &self,
        topic: TopicId,
        mut payload: Vec<u8>,
        me: EndpointId,
        seq: u64,
    ) -> Result<Vec<u8>> {
        ensure!(
            topic != self.lobby_topic(),
            crate::protocol::Validation::RoomPacket
        );
        ensure!(
            !payload.is_empty() && payload.len() <= MAX_ROOM_FRAME,
            crate::protocol::Validation::RoomLength
        );
        match self {
            Self::Public => {
                // v1 uses the origin and sequence to avoid content-hash deduplication.
                payload.reserve(ROOM_TRAILER);
                payload.extend_from_slice(&me.as_bytes()[..8]);
                payload.extend_from_slice(&seq.to_be_bytes());
                Ok(payload)
            }
            Self::Private(p) => p.seal(topic, payload),
        }
    }

    pub(crate) fn open_room<'a>(&self, topic: TopicId, wire: &'a [u8]) -> Option<Cow<'a, [u8]>> {
        if topic == self.lobby_topic() {
            return None;
        }
        match self {
            Self::Public => {
                let (payload, _) = wire.split_last_chunk::<ROOM_TRAILER>()?;
                (!payload.is_empty()
                    && payload.len() <= MAX_ROOM_FRAME
                    && !payload.ends_with(MARKER))
                .then_some(Cow::Borrowed(payload))
            }
            Self::Private(p) => p.open(topic, wire, MAX_ROOM_FRAME).map(Cow::Owned),
        }
    }
}

#[cfg(test)]
mod tests {
    use iroh::SecretKey;

    use super::*;
    use crate::protocol::{Packet, Record};

    #[test]
    fn veranda_labels_are_bounded_literal_text_not_templates() {
        assert!(valid_veranda_name("yukimemi さん家の縁側"));
        assert!(valid_veranda_name(&"家".repeat(32)));
        assert!(!valid_veranda_name(&"家".repeat(33)));
        for bad in ["", " 家", "家 ", "家\n族", "{{ x }}", "a{% b", "{# c"] {
            assert!(!valid_veranda_name(bad));
        }
    }

    #[test]
    fn capability_is_canonical_redacted_and_distinct_from_identifiers() {
        let hex = "ab".repeat(32);
        let a = Scope::from_key_hex(&hex).unwrap();
        for bad in [hex.to_uppercase(), hex[..63].to_string(), "g0".repeat(32)] {
            let err = Scope::from_key_hex(&bad).unwrap_err().to_string();
            assert!(!err.contains(&bad));
        }
        assert_eq!(a.key_hex().as_deref(), Some(hex.as_str()));
        assert!(!format!("{a:?}").contains(&hex));
        let b = Scope::from_key_hex(&"bc".repeat(32)).unwrap();
        let room = a.room("本棚", true).unwrap();
        assert!(a.accepts(&room));
        assert!(!b.accepts(&room));
        assert!(!Scope::Public.accepts(&room));
        assert!(!a.accepts(&Scope::Public.room("本棚", true).unwrap()));
        assert_ne!(a.room("本棚", false).unwrap().id, room.id);
        assert_ne!(a.scope_id(), b.scope_id());
        assert_ne!(a.lobby_topic(), b.lobby_topic());
        let ids = [
            hex,
            a.scope_id().unwrap(),
            a.lobby_topic().to_string(),
            room.id,
        ];
        for (i, id) in ids.iter().enumerate() {
            assert!(!ids[..i].contains(id));
        }
    }

    #[test]
    fn every_room_packet_requires_the_same_capability_and_topic() {
        let a = Scope::from_key_hex(&"ab".repeat(32)).unwrap();
        let b = Scope::from_key_hex(&"bc".repeat(32)).unwrap();
        let room = a.room("本棚", true).unwrap();
        let topic = room.id.parse().unwrap();
        let other_room = a.room("台所", true).unwrap().id.parse().unwrap();
        let signer = ed25519_dalek::SigningKey::from_bytes(&[1; 32]);
        let me = SecretKey::generate().public();
        let post = Record::new(&signer, &room.id, 1000, "秘密のメッセージ").unwrap();
        let id = post.id(&room.id);
        let mut dead = post.clone();
        dead.erase(&signer, &room.id).unwrap();
        for packet in [
            Packet::Hello,
            Packet::Item(post),
            Packet::Offer(vec![(id.clone(), false, 1000)]),
            Packet::Need(vec![(id, true)]),
            Packet::Item(dead),
        ] {
            let bytes = packet.encode().unwrap();
            let wire = a.seal_room(topic, bytes.clone(), me, 7).unwrap();
            assert_eq!(a.open_room(topic, &wire).unwrap(), bytes);
            assert_ne!(a.seal_room(topic, bytes.clone(), me, 7).unwrap(), wire);
            assert!(b.open_room(topic, &wire).is_none());
            assert!(a.open_room(other_room, &wire).is_none());
            assert!(Scope::Public.open_room(topic, &wire).is_none());
            assert!(a.open_room(topic, &bytes).is_none());
            assert!(a.open_notice(&wire, MAX_ROOM_FRAME).is_none());
            let public = Scope::Public
                .seal_room(topic, bytes.clone(), me, 7)
                .unwrap();
            assert_eq!(&public[..bytes.len()], bytes);
            assert_eq!(&public[bytes.len()..bytes.len() + 8], &me.as_bytes()[..8]);
            assert_eq!(&public[bytes.len() + 8..], &7_u64.to_be_bytes());
            assert!(a.open_room(topic, &public).is_none());
            for offset in [0, bytes.len(), wire.len() - TAG - 1, wire.len() - 1] {
                let mut bad = wire.clone();
                bad[offset] ^= 1;
                assert!(a.open_room(topic, &bad).is_none());
            }
        }
    }

    #[test]
    fn owned_rooms_cannot_be_claimed_or_transplanted() -> Result<()> {
        let private = Scope::from_key_hex(&"ab".repeat(32))?;
        let elsewhere = Scope::from_key_hex(&"bc".repeat(32))?;
        for scope in [&Scope::Public, &private] {
            let legacy = scope.room("雑談", true)?;
            let (room, key) = scope.create_room(&legacy.name, legacy.history)?;
            let (same_name, impostor) = scope.create_room(&legacy.name, legacy.history)?;
            assert_ne!(room.id, legacy.id);
            assert_ne!(room.id, same_name.id);
            assert!(scope.accepts(&room));
            assert!(room.owned_by(&key));
            assert!(!room.owned_by(&impostor));
            assert!(!legacy.owned_by(&key));
            assert!(!elsewhere.accepts(&room));
            assert!(
                elsewhere
                    .revise_room(&room, &key, "別の部屋", false)
                    .is_err()
            );
            assert!(scope.revise_room(&legacy, &key, "乗っ取り", false).is_err());
            assert!(
                scope
                    .revise_room(&room, &impostor, &room.name, true)
                    .is_err()
            );
            let mut claim = same_name.clone();
            claim.id.clone_from(&legacy.id);
            assert!(!scope.accepts(&claim));
            claim.id.clone_from(&room.id);
            assert!(!scope.accepts(&claim));
            let mut stripped = room.clone();
            stripped.owner = None;
            assert!(!scope.accepts(&stripped));
            let wire = serde_json::to_value(&room)?;
            for (field, value) in [
                ("/name", serde_json::json!("改名")),
                ("/history", serde_json::json!(false)),
                ("/owner/closed", serde_json::json!(true)),
                ("/owner/revision", serde_json::json!(2)),
                (
                    "/owner/key",
                    serde_json::json!(hex::encode(impostor.verifying_key().to_bytes())),
                ),
                ("/owner/signature", serde_json::json!("00".repeat(64))),
            ] {
                let mut forged = wire.clone();
                *forged.pointer_mut(field).unwrap() = value;
                assert!(!scope.accepts(&serde_json::from_value(forged)?), "{field}");
            }
            assert!(!wire.to_string().contains(&hex::encode(key.to_bytes())));
        }
        Ok(())
    }

    #[test]
    fn durable_signed_order_keeps_history_and_close_beats_open_forks() -> Result<()> {
        let scope = Scope::Public;
        let (room, key) = scope.create_room("before", true)?;
        let renamed = scope.revise_room(&room, &key, "after", false)?;
        let newer = scope.revise_room(&renamed, &key, "last", false)?;
        let closed = scope.revise_room(&room, &key, &room.name, true)?;
        assert_eq!(renamed.id, room.id);
        assert_eq!(renamed.history, room.history);
        let record = Record::new(&SigningKey::from_bytes(&[1; 32]), &room.id, 100, "stored")?;
        assert!(record.verified(&renamed.id, 0, 100));
        let stored: Room = serde_json::from_slice(&serde_json::to_vec(&closed)?)?;
        assert!(scope.accepts(&stored));
        assert!(renamed.supersedes(&room));
        assert!(!room.supersedes(&renamed));
        assert!(!renamed.supersedes(&renamed));
        assert!(stored.supersedes(&renamed));
        assert!(stored.supersedes(&newer));
        assert!(!newer.supersedes(&stored));
        assert!(!stored.supersedes(&stored));
        assert!(!stored.supersedes(&scope.create_room(&room.name, true)?.0));
        assert!(scope.revise_room(&stored, &key, "reopen", false).is_err());
        let last_open = Room::signed(
            scope.lobby_topic().as_bytes(),
            &key,
            "last",
            true,
            (1 << 53) - 2,
            false,
        )?;
        assert!(
            scope
                .revise_room(&last_open, &key, "beyond", false)
                .is_err()
        );
        assert!(scope.accepts(&scope.revise_room(&last_open, &key, "last", true)?));
        Ok(())
    }

    #[test]
    fn room_wire_limits_apply_to_plaintext_before_and_after_wrapping() {
        let me = SecretKey::generate().public();
        for scope in [
            Scope::Public,
            Scope::from_key_hex(&"01".repeat(32)).unwrap(),
        ] {
            let topic = scope.room("本棚", false).unwrap().id.parse().unwrap();
            assert!(scope.seal_room(topic, vec![], me, 0).is_err());
            assert!(
                scope
                    .seal_room(topic, vec![0; MAX_ROOM_FRAME + 1], me, 0)
                    .is_err()
            );
            let mut wire = scope
                .seal_room(topic, vec![0; MAX_ROOM_FRAME], me, 0)
                .unwrap();
            assert_eq!(scope.open_room(topic, &wire).unwrap().len(), MAX_ROOM_FRAME);
            wire.push(0);
            assert!(scope.open_room(topic, &wire).is_none());
            assert!(scope.open_room(topic, &[]).is_none());
        }
    }

    #[test]
    fn public_keeps_default_rooms_while_private_starts_empty_and_identifies_legacy_defaults()
    -> Result<()> {
        let public_defaults = Scope::Public.default_rooms();
        assert_eq!(public_defaults.len(), DEFAULTS.len());
        for (room, (name, _, history)) in public_defaults.iter().zip(DEFAULTS) {
            assert_eq!(room.name, name);
            assert_eq!(room.history, history);
            assert!(room.owner.is_none());
            assert!(Scope::Public.accepts(room));
            #[cfg(not(target_arch = "wasm32"))]
            assert!(!Scope::Public.is_legacy_private_default(room));
        }
        assert!(Scope::Public.legacy_default_rooms().is_empty());

        let private = Scope::from_key_hex(&"5a".repeat(32))?;
        let other = Scope::from_key_hex(&"6b".repeat(32))?;
        assert!(private.default_rooms().is_empty());
        let legacy_defaults = private.legacy_default_rooms();
        assert_eq!(legacy_defaults.len(), DEFAULTS.len());
        for (room, (name, _, history)) in legacy_defaults.iter().zip(DEFAULTS) {
            assert_eq!(room.name, name);
            assert_eq!(room.history, history);
            assert!(room.owner.is_none());
            assert!(private.accepts(room));
            assert_ne!(room.id, Scope::Public.room(name, history)?.id);
            #[cfg(not(target_arch = "wasm32"))]
            {
                assert!(private.is_legacy_private_default(room));
                assert!(!other.is_legacy_private_default(room));
                assert!(!Scope::Public.is_legacy_private_default(room));
            }
            // A newly created signed room with the same name/policy is not a legacy default.
            let (signed, _) = private.create_room(name, history)?;
            assert_ne!(signed.id, room.id);
            #[cfg(not(target_arch = "wasm32"))]
            assert!(!private.is_legacy_private_default(&signed));
        }
        let custom = private.room("本棚", true)?;
        #[cfg(not(target_arch = "wasm32"))]
        assert!(!private.is_legacy_private_default(&custom));
        Ok(())
    }
}
