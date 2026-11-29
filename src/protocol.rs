//! Shared room identities, signed records, and gossip payloads.

use anyhow::{Result, ensure};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use icu_properties::props::{DefaultIgnorableCodePoint, GeneralCategory};
use icu_properties::{CodePointMapData, CodePointSetData};
use serde::{Deserialize, Serialize};

pub(crate) const WEEK: i64 = 7 * 24 * 60 * 60 * 1000;
pub(crate) const SKEW: i64 = 60_000;
pub(crate) const POSTS: usize = 200;
pub(crate) const FRAME: usize = 3600;
pub(crate) const PAGE: usize = 20;
pub(crate) const ROOM_TRAILER: usize = 16;
pub(crate) const MAX_ROOM_FRAME: usize = 4096;
pub(crate) const PRESENCE: i64 = 90_000;
pub(crate) const ROOMS: usize = 512;
pub(crate) const DEFAULTS: [(&str, &str, bool); 3] = [
    ("雑談", "lounge", true),
    ("もくもく", "focus", false),
    ("質問", "questions", true),
];

#[derive(Clone, Copy, Debug)]
pub(crate) enum Validation {
    RoomName,
    Handle,
    Text,
    Withdrawal,
    Frame,
    Key,
    RoomPacket,
    RoomLength,
    WrongVeranda,
    Closed,
    Revision,
    Unmanaged,
    Immutable,
    NoticeLength,
    Unsigned,
}

impl Validation {
    pub(crate) fn text(self, japanese: bool) -> &'static str {
        let (en, ja) = match self {
            Self::RoomName => (
                "Enter a nonblank room name of at most 96 UTF-8 bytes without control characters.",
                "部屋名は空白だけにせず、96バイト以内で入力してください",
            ),
            Self::Handle => ("Invalid posting name.", "コテハンに使えない名前です"),
            Self::Text => (
                "Enter a nonblank message of at most 1024 UTF-8 bytes.",
                "本文は空白だけにせず、1024バイト以内で入力してください",
            ),
            Self::Withdrawal => (
                "You can only retract your own messages.",
                "自分の発言だけ取り消せます",
            ),
            Self::Frame => ("The packet is too large.", "パケットが大きすぎます"),
            Self::Key => (
                "Use 64 lowercase hexadecimal digits for the veranda key.",
                "縁側の鍵は64桁の小文字の16進数で指定してください",
            ),
            Self::RoomPacket => (
                "Cannot send a room packet to the veranda.",
                "縁側に部屋のパケットは送信できません",
            ),
            Self::RoomLength => (
                "Invalid room packet length.",
                "部屋のパケットの長さが不正です",
            ),
            Self::WrongVeranda => (
                "This room does not belong to this veranda.",
                "部屋はこの縁側に属していません",
            ),
            Self::Closed => ("This room is closed.", "閉じた部屋には参加できません"),
            Self::Revision => ("Invalid room revision.", "部屋の版番号が不正です"),
            Self::Unmanaged => (
                "Rooms without a creator cannot be changed.",
                "作成者のない部屋は変更できません",
            ),
            Self::Immutable => ("This room cannot be changed.", "この部屋は変更できません"),
            Self::NoticeLength => ("Invalid room metadata length.", "部屋情報の長さが不正です"),
            Self::Unsigned => (
                "Invalid signed room metadata for this veranda.",
                "この縁側の署名済み部屋情報ではありません",
            ),
        };
        if japanese { ja } else { en }
    }
}

impl std::fmt::Display for Validation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.text(true))
    }
}

impl std::error::Error for Validation {}

pub(crate) fn public_relay(url: &url::Url) -> bool {
    let Some(domain) = url.domain() else {
        return false;
    };
    let host = domain.strip_suffix('.').unwrap_or(domain);
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port() != Some(0)
        && url.query().is_none()
        && url.fragment().is_none()
        && url.path() == "/"
        && host.len() <= 253
        && host.contains('.')
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
        && !matches!(
            host.rsplit('.').next(),
            Some(
                "localhost"
                    | "local"
                    | "localdomain"
                    | "internal"
                    | "test"
                    | "invalid"
                    | "example"
                    | "onion"
                    | "arpa"
                    | "home"
                    | "lan"
                    | "corp"
                    | "alt"
            )
        )
}

pub(crate) fn digest(domain: &'static str, fields: &[&[u8]]) -> blake3::Hash {
    let mut h = blake3::Hasher::new_derive_key(domain);
    for field in fields {
        h.update(&(field.len() as u64).to_be_bytes());
        h.update(field);
    }
    h.finalize()
}

pub(crate) fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) const TRIP_ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";

/// First 80 fingerprint bits as unpadded lowercase RFC 4648 Base32.
pub(crate) fn trip_mark(public_key_hex: &[u8]) -> [u8; 16] {
    let hash = digest("engawa/v1/trip-fingerprint", &[public_key_hex]);
    let mut mark = [0; 16];
    let (chunks, _) = hash.as_bytes()[..10].as_chunks::<5>();
    for (&[a, b, c, d, e], out) in chunks.iter().zip(mark.as_chunks_mut::<8>().0) {
        let bits = u64::from_be_bytes([0, 0, 0, a, b, c, d, e]);
        for (i, ch) in out.iter_mut().enumerate() {
            *ch = TRIP_ALPHABET[((bits >> (35 - 5 * i)) & 31) as usize];
        }
    }
    mark
}

/// The printable recovery code belongs to the user; only a veranda-derived key signs posts.
pub(crate) struct PortableTrip([u8; 32]);

impl PortableTrip {
    const PREFIX: &'static str = "engawa-trip-v1-";
    const INVALID: &'static str = "Invalid portable trip recovery code";

    pub(crate) fn generate() -> Result<Self> {
        let mut seed = [0; 32];
        getrandom::fill(&mut seed)?;
        Ok(Self(seed))
    }

    fn checksum(&self) -> blake3::Hash {
        digest("engawa/v1/portable-trip-checksum", &[&self.0])
    }

    pub(crate) fn phrase(&self) -> String {
        let mut bytes = Vec::with_capacity(Self::PREFIX.len() + 72);
        bytes.extend_from_slice(Self::PREFIX.as_bytes());
        bytes.resize(Self::PREFIX.len() + 72, 0);
        let (seed, check) = bytes[Self::PREFIX.len()..].split_at_mut(64);
        hex::encode_to_slice(self.0, seed).expect("64 hex digits");
        hex::encode_to_slice(&self.checksum().as_bytes()[..4], check).expect("8 hex digits");
        String::from_utf8(bytes).expect("ASCII recovery code")
    }

    pub(crate) fn parse(text: &str) -> Result<Self> {
        let hex = text.trim().strip_prefix(Self::PREFIX).unwrap_or("");
        ensure!(is_hex(hex, 72), Self::INVALID);
        let mut decoded = [0; 36];
        hex::decode_to_slice(hex, &mut decoded).expect("validated hex");
        let (seed, check) = decoded.split_first_chunk().expect("32-byte seed");
        let trip = Self(*seed);
        ensure!(&trip.checksum().as_bytes()[..4] == check, Self::INVALID);
        Ok(trip)
    }

    pub(crate) fn signing_key(&self, scope: &crate::scope::Scope) -> SigningKey {
        let seed = digest(
            "engawa/v1/portable-trip-signing-key",
            &[&self.0, scope.lobby_topic().as_bytes()],
        );
        SigningKey::from_bytes(seed.as_bytes())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Room {
    pub id: String,
    pub name: String,
    pub history: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<RoomOwner>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RoomOwner {
    pub key: String,
    pub revision: u64,
    pub closed: bool,
    pub signature: String,
}

impl Room {
    pub(crate) fn validate_name(name: &str) -> Result<()> {
        ensure!(
            !name.is_empty()
                && name.len() <= 96
                && name.trim() == name
                && !name.starts_with('#')
                && !name.chars().any(char::is_control),
            Validation::RoomName
        );
        Ok(())
    }

    pub(crate) fn identity(name: &str, history: bool) -> Result<blake3::Hash> {
        Self::validate_name(name)?;
        let builtin = DEFAULTS
            .iter()
            .find(|(n, _, h)| *n == name && *h == history);
        let (kind, key) = builtin.map_or(("custom", name), |(_, slug, _)| ("builtin", *slug));
        Ok(digest(
            "engawa/v1/room",
            &[kind.as_bytes(), key.as_bytes(), &[u8::from(history)]],
        ))
    }

    pub(crate) fn new(name: &str, history: bool) -> Result<Self> {
        Ok(Self {
            id: Self::identity(name, history)?.to_hex().to_string(),
            name: name.into(),
            history,
            owner: None,
        })
    }

    // The topic commits to the scope, immutable history policy and creator's public key.
    // Signing this topic authenticates all three without putting a veranda capability on wire.
    fn managed_id(lobby: &[u8; 32], history: bool, key: &str) -> blake3::Hash {
        digest(
            "engawa/v1/owned-room-topic",
            &[lobby, &[u8::from(history)], key.as_bytes()],
        )
    }

    fn metadata(id: &str, name: &str, revision: u64, closed: bool) -> blake3::Hash {
        digest(
            "engawa/v1/owned-room-metadata",
            &[
                id.as_bytes(),
                name.as_bytes(),
                &revision.to_be_bytes(),
                &[u8::from(closed)],
            ],
        )
    }

    fn valid_revision(revision: u64, closed: bool) -> bool {
        // Direct invitations pass through JSON.parse; reserve the last exact integer for close.
        const MAX: u64 = (1 << 53) - 1;
        if closed {
            (2..=MAX).contains(&revision)
        } else {
            (1..MAX).contains(&revision)
        }
    }

    pub(crate) fn signed(
        lobby: &[u8; 32],
        key: &SigningKey,
        name: &str,
        history: bool,
        revision: u64,
        closed: bool,
    ) -> Result<Self> {
        Self::validate_name(name)?;
        ensure!(Self::valid_revision(revision, closed), Validation::Revision);
        let public = hex::encode(key.verifying_key().to_bytes());
        let id = Self::managed_id(lobby, history, &public)
            .to_hex()
            .to_string();
        let message = Self::metadata(&id, name, revision, closed);
        Ok(Self {
            id,
            name: name.to_owned(),
            history,
            owner: Some(RoomOwner {
                key: public,
                revision,
                closed,
                signature: hex::encode(key.sign(message.as_bytes()).to_bytes()),
            }),
        })
    }

    pub(crate) fn verified_owner(&self, lobby: &[u8; 32], owner: &RoomOwner) -> bool {
        Self::valid_revision(owner.revision, owner.closed)
            && Self::validate_name(&self.name).is_ok()
            && is_hex(&owner.key, 64)
            && Self::managed_id(lobby, self.history, &owner.key)
                .to_hex()
                .as_str()
                == self.id
            && verify_signature(
                &owner.key,
                &owner.signature,
                Self::metadata(&self.id, &self.name, owner.revision, owner.closed),
            )
    }

    pub(crate) fn closed(&self) -> bool {
        self.owner.as_ref().is_some_and(|owner| owner.closed)
    }

    pub(crate) fn owned_by(&self, key: &SigningKey) -> bool {
        self.owner.as_ref().is_some_and(|owner| {
            let mut bytes = [0; 32];
            hex::decode_to_slice(&owner.key, &mut bytes).is_ok()
                && bytes == key.verifying_key().to_bytes()
        })
    }

    /// Compare already scope-authenticated snapshots. A signed close wins even if an
    /// older backup of the same owner key produced a conflicting branch of revisions.
    pub(crate) fn supersedes(&self, current: &Self) -> bool {
        match (&self.owner, &current.owner) {
            (Some(next), Some(old)) => {
                self.id == current.id
                    && !old.closed
                    && (next.closed || next.revision > old.revision)
            }
            _ => false,
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Identity {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    trip: Option<Trip>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Trip {
    key: String,
    signature: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Body {
    Message {
        nonce: String,
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        identity: Option<Identity>,
    },
    Withdrawal {
        signature: String,
    },
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Record {
    pub author: String,
    pub stamp: i64,
    // The original post signature identifies it even when its nonce and text are erased.
    pub reference: String,
    pub body: Body,
}

pub(crate) fn valid_handle(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 48
        && name.trim() == name
        && name.chars().all(|c| {
            !matches!(
                c,
                '◆' | '◇' | '♦' | '♢' | '⬥' | '⬩' | '🔶' | '🔷' | '🔸' | '🔹' | '\u{2800}'
            ) && !CodePointSetData::new::<DefaultIgnorableCodePoint>().contains(c)
                && !matches!(
                    CodePointMapData::<GeneralCategory>::new().get(c),
                    GeneralCategory::Control
                        | GeneralCategory::Format
                        | GeneralCategory::LineSeparator
                        | GeneralCategory::ParagraphSeparator
                )
        })
}

fn verify_signature(key: &str, sig: &str, data: blake3::Hash) -> bool {
    if !is_hex(key, 64) || !is_hex(sig, 128) {
        return false;
    }
    let mut key_bytes = [0; 32];
    let mut sig_bytes = [0; 64];
    hex::decode_to_slice(key, &mut key_bytes).is_ok()
        && hex::decode_to_slice(sig, &mut sig_bytes).is_ok()
        && VerifyingKey::from_bytes(&key_bytes).is_ok_and(|k| {
            k.verify_strict(data.as_bytes(), &Signature::from_bytes(&sig_bytes))
                .is_ok()
        })
}

fn valid_text(text: &str) -> bool {
    !text.trim().is_empty()
        && text.len() <= 1024
        && !text
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\t')
}

impl Record {
    fn post_digest(room: &str, stamp: i64, nonce: &str, text: &str) -> blake3::Hash {
        digest(
            "engawa/v1/post",
            &[
                room.as_bytes(),
                &stamp.to_be_bytes(),
                nonce.as_bytes(),
                text.as_bytes(),
            ],
        )
    }

    fn named_digest(
        room: &str,
        stamp: i64,
        nonce: &str,
        text: &str,
        author: &str,
        name: &str,
        trip_key: &str,
    ) -> blake3::Hash {
        digest(
            "engawa/v1/named-post",
            &[
                room.as_bytes(),
                &stamp.to_be_bytes(),
                nonce.as_bytes(),
                text.as_bytes(),
                author.as_bytes(),
                name.as_bytes(),
                trip_key.as_bytes(),
            ],
        )
    }

    fn trip_proof(post: blake3::Hash) -> blake3::Hash {
        digest("engawa/v1/trip-proof", &[post.as_bytes()])
    }

    // Commit the room author's reference to the exact trip proof (or its absence).
    fn named_reference(post: blake3::Hash, signature: &str) -> blake3::Hash {
        digest(
            "engawa/v1/named-reference",
            &[post.as_bytes(), signature.as_bytes()],
        )
    }

    pub(crate) fn new(key: &SigningKey, room: &str, stamp: i64, text: &str) -> Result<Self> {
        Self::post(key, room, stamp, text, None)
    }

    pub(crate) fn named(
        key: &SigningKey,
        room: &str,
        stamp: i64,
        text: &str,
        name: &str,
        trip: Option<&SigningKey>,
    ) -> Result<Self> {
        ensure!(valid_handle(name), Validation::Handle);
        Self::post(key, room, stamp, text, Some((name, trip)))
    }

    fn post(
        key: &SigningKey,
        room: &str,
        stamp: i64,
        text: &str,
        identity: Option<(&str, Option<&SigningKey>)>,
    ) -> Result<Self> {
        ensure!(valid_text(text), Validation::Text);
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce)?;
        let nonce = hex::encode(nonce);
        let author = hex::encode(key.verifying_key().to_bytes());
        let (message, identity) = if let Some((name, trip)) = identity {
            let trip_key =
                trip.map_or_else(String::new, |k| hex::encode(k.verifying_key().to_bytes()));
            let post = Self::named_digest(room, stamp, &nonce, text, &author, name, &trip_key);
            let trip = trip.map(|k| Trip {
                key: trip_key,
                signature: hex::encode(k.sign(Self::trip_proof(post).as_bytes()).to_bytes()),
            });
            let reference = Self::named_reference(
                post,
                trip.as_ref().map_or("", |trip| trip.signature.as_str()),
            );
            (
                reference,
                Some(Identity {
                    name: name.into(),
                    trip,
                }),
            )
        } else {
            (Self::post_digest(room, stamp, &nonce, text), None)
        };
        Ok(Self {
            author,
            stamp,
            reference: hex::encode(key.sign(message.as_bytes()).to_bytes()),
            body: Body::Message {
                nonce,
                text: text.into(),
                identity,
            },
        })
    }

    pub(crate) fn display_author(&self) -> Option<String> {
        let Body::Message {
            identity: Some(identity),
            ..
        } = &self.body
        else {
            return None;
        };
        Some(match &identity.trip {
            None => identity.name.clone(),
            Some(trip) => {
                let mark = trip_mark(trip.key.as_bytes());
                format!(
                    "{} ◆{}",
                    identity.name,
                    str::from_utf8(&mark).expect("Base32 is ASCII")
                )
            }
        })
    }

    pub(crate) fn id(&self, room: &str) -> String {
        digest(
            "engawa/v1/post-id",
            &[
                room.as_bytes(),
                self.author.as_bytes(),
                &self.stamp.to_be_bytes(),
                self.reference.as_bytes(),
            ],
        )
        .to_hex()
        .to_string()
    }

    pub(crate) fn erase(&mut self, key: &SigningKey, room: &str) -> Result<()> {
        ensure!(
            self.author == hex::encode(key.verifying_key().to_bytes()) && !self.dead(),
            Validation::Withdrawal
        );
        let proof = digest("engawa/v1/withdraw", &[self.id(room).as_bytes()]);
        self.body = Body::Withdrawal {
            signature: hex::encode(key.sign(proof.as_bytes()).to_bytes()),
        };
        Ok(())
    }

    pub(crate) fn dead(&self) -> bool {
        matches!(self.body, Body::Withdrawal { .. })
    }

    pub(crate) fn verified(&self, room: &str, oldest: i64, time: i64) -> bool {
        if self.stamp <= oldest || self.stamp > time + SKEW {
            return false;
        }
        let (sig, data) = match &self.body {
            Body::Message {
                nonce,
                text,
                identity,
            } if valid_text(text) && is_hex(nonce, 32) => {
                let data = if let Some(identity) = identity {
                    if !valid_handle(&identity.name) {
                        return false;
                    }
                    let trip_key = identity.trip.as_ref().map_or("", |trip| trip.key.as_str());
                    let post = Self::named_digest(
                        room,
                        self.stamp,
                        nonce,
                        text,
                        &self.author,
                        &identity.name,
                        trip_key,
                    );
                    let signature = if let Some(trip) = &identity.trip {
                        if !verify_signature(&trip.key, &trip.signature, Self::trip_proof(post)) {
                            return false;
                        }
                        trip.signature.as_str()
                    } else {
                        ""
                    };
                    Self::named_reference(post, signature)
                } else {
                    Self::post_digest(room, self.stamp, nonce, text)
                };
                (&self.reference, data)
            }
            Body::Withdrawal { signature } if is_hex(&self.reference, 128) => (
                signature,
                digest("engawa/v1/withdraw", &[self.id(room).as_bytes()]),
            ),
            _ => return false,
        };
        verify_signature(&self.author, sig, data)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Packet {
    Item(Record),
    Hello,
    Offer(Vec<(String, bool)>),
    Need(Vec<(String, bool)>),
}

impl Packet {
    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        let bytes = serde_json::to_vec(self)?;
        ensure!(bytes.len() <= FRAME, Validation::Frame);
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn handle_validation_bounds_bytes_and_reserves_trip_display() {
        for name in ["ゆき", "Alice 2", "e\u{0301}", &"猫".repeat(16)] {
            assert!(valid_handle(name), "{name:?}");
        }
        for name in [
            "",
            " ",
            " bob",
            "a　",
            "a\tb",
            "a\nb",
            "a\u{2028}b",
            "a\u{202e}b",
            "a\u{2066}b",
            "a\u{200b}b",
            "a\u{0600}b",
            "a\u{fe0f}",
            "a\u{e0100}",
            "a ◆0000000000000000",
            "a ♦0000000000000000",
            &"猫".repeat(17),
        ] {
            assert!(!valid_handle(name), "{name:?}");
        }
    }

    #[test]
    fn anonymous_wire_remains_v1_and_named_withdrawal_erases_identity() -> Result<()> {
        let key = SigningKey::from_bytes(&[1; 32]);
        let author = hex::encode(key.verifying_key().to_bytes());
        let nonce = "12".repeat(16);
        let stamp: i64 = 10;
        let post = digest(
            "engawa/v1/post",
            &[b"room", &stamp.to_be_bytes(), nonce.as_bytes(), b"text"],
        );
        let wire = json!({
            "author": author,
            "stamp": stamp,
            "reference": hex::encode(key.sign(post.as_bytes()).to_bytes()),
            "body": {"message": {"nonce": nonce, "text": "text"}}
        });
        let record: Record = serde_json::from_value(wire.clone())?;
        assert!(record.verified("room", 0, stamp));
        assert_eq!(record.display_author(), None);
        assert_eq!(serde_json::to_value(&record)?, wire);
        let fresh = Record::new(&key, "room", stamp, "text")?;
        assert!(
            serde_json::to_value(fresh)?["body"]["message"]
                .get("identity")
                .is_none()
        );

        let trip = SigningKey::from_bytes(&[2; 32]);
        let mut named = Record::named(&key, "room", stamp, "text", "ゆき", Some(&trip))?;
        let id = named.id("room");
        assert!(named.erase(&trip, "room").is_err());
        named.erase(&key, "room")?;
        assert_eq!(id, named.id("room"));
        assert_eq!(named.display_author(), None);
        let withdrawal = serde_json::to_value(&named)?;
        assert_eq!(
            withdrawal["body"]["withdrawal"].as_object().unwrap().len(),
            1
        );
        assert!(named.verified("room", 0, stamp));
        Ok(())
    }

    #[test]
    fn portable_trip_requires_an_intact_code_and_only_shares_within_a_veranda() -> Result<()> {
        use crate::scope::Scope;
        let original = PortableTrip::generate()?;
        let code = original.phrase();
        let imported = PortableTrip::parse(&format!("{code}\r\n"))?;
        let public = original.signing_key(&Scope::Public).verifying_key();
        assert_eq!(public, imported.signing_key(&Scope::Public).verifying_key());
        let private = Scope::from_key_hex(&"ab".repeat(32))?;
        let other = Scope::from_key_hex(&"cd".repeat(32))?;
        let first = imported.signing_key(&private).verifying_key();
        assert_eq!(first, original.signing_key(&private).verifying_key());
        assert_ne!(first, public);
        assert_ne!(first, imported.signing_key(&other).verifying_key());
        let mut typo = code.into_bytes();
        let digit = &mut typo[PortableTrip::PREFIX.len()];
        *digit = if *digit == b'0' { b'1' } else { b'0' };
        for bad in ["#cat", std::str::from_utf8(&typo)?] {
            assert_eq!(
                PortableTrip::parse(bad).err().unwrap().to_string(),
                PortableTrip::INVALID
            );
        }
        Ok(())
    }

    #[test]
    fn portable_v1_codes_recover_the_same_identity_after_upgrades() -> Result<()> {
        use crate::scope::Scope;
        let code = concat!(
            "engawa-trip-v1-000102030405060708090a0b0c0d0e0f",
            "101112131415161718191a1b1c1d1e1f79c9f53d"
        );
        let trip = PortableTrip::parse(code)?;
        assert_eq!(trip.phrase(), code);
        for (scope, expected) in [
            (Scope::Public, "fixture ◆shfo3kwnonmaoxy2"),
            (
                Scope::from_key_hex(&"ab".repeat(32))?,
                "fixture ◆crh755yfc3r56rne",
            ),
        ] {
            let room_key = SigningKey::from_bytes(&[42; 32]);
            let key = trip.signing_key(&scope);
            let record = Record::named(&room_key, "room", 10, "post", "fixture", Some(&key))?;
            assert_eq!(record.display_author().as_deref(), Some(expected));
        }
        Ok(())
    }

    #[test]
    fn trip_label_follows_trip_key_not_room_author_or_nonce() -> Result<()> {
        let key = SigningKey::from_bytes(&[1; 32]);
        let trip = SigningKey::from_bytes(&[2; 32]);
        let other = SigningKey::from_bytes(&[3; 32]);
        let a = Record::named(&key, "a", 10, "first", "ゆき", Some(&trip))?;
        let b = Record::named(&other, "b", 20, "second", "ゆき", Some(&trip))?;
        let c = Record::named(&key, "a", 10, "first", "ゆき", Some(&other))?;
        let plain = Record::named(&key, "a", 10, "first", "ゆき", None)?;
        assert!(a.verified("a", 0, 10));
        assert!(b.verified("b", 0, 20));
        assert!(c.verified("a", 0, 10));
        assert!(plain.verified("a", 0, 10));
        let label = a.display_author().unwrap();
        let mark = label.strip_prefix("ゆき ◆").unwrap();
        assert_eq!(mark.len(), 16);
        assert!(mark.bytes().all(|b| TRIP_ALPHABET.contains(&b)));
        assert_eq!(b.display_author().as_ref(), Some(&label));
        assert_ne!(c.display_author().as_ref(), Some(&label));
        assert_eq!(plain.display_author().as_deref(), Some("ゆき"));
        let largest = Record::named(
            &key,
            "a",
            10,
            &"\"".repeat(1024),
            &"\\".repeat(48),
            Some(&trip),
        )?;
        Packet::Item(largest).encode()?;
        Ok(())
    }

    #[test]
    fn author_signature_prevents_adding_or_stripping_identity() -> Result<()> {
        let key = SigningKey::from_bytes(&[1; 32]);
        let trip = SigningKey::from_bytes(&[2; 32]);
        let named = Record::named(&key, "a", 10, "text", "ゆき", Some(&trip))?;
        let plain = Record::named(&key, "a", 10, "text", "ゆき", None)?;
        let anonymous = Record::new(&key, "a", 10, "text")?;
        let (mut named, mut plain, mut anon) = (
            serde_json::to_value(named)?,
            serde_json::to_value(plain)?,
            serde_json::to_value(anonymous)?,
        );
        let message = &mut named["body"]["message"];
        let identity = message.as_object_mut().unwrap().remove("identity").unwrap();
        anon["body"]["message"]["identity"] = identity.clone();
        plain["body"]["message"]["identity"]["trip"] = identity["trip"].clone();
        let mut stripped = named.clone();
        stripped["body"]["message"]["identity"] = json!({"name": "ゆき"});
        for wire in [named, stripped, plain, anon] {
            assert!(!serde_json::from_value::<Record>(wire)?.verified("a", 0, 10));
        }
        Ok(())
    }

    #[test]
    fn trip_proof_cannot_be_transplanted_even_with_a_fresh_author_signature() -> Result<()> {
        let key = SigningKey::from_bytes(&[1; 32]);
        let trip = SigningKey::from_bytes(&[2; 32]);
        let other = SigningKey::from_bytes(&[3; 32]);
        let record = Record::named(&key, "a", 10, "text", "ゆき", Some(&trip))?;
        let original = serde_json::to_value(record)?;
        for (field, value) in [
            ("room", json!("b")),
            ("/stamp", json!(11)),
            (
                "/author",
                json!(hex::encode(other.verifying_key().to_bytes())),
            ),
            ("/body/message/nonce", json!("ab".repeat(16))),
            ("/body/message/text", json!("changed")),
            ("/body/message/identity/name", json!("other")),
            (
                "/body/message/identity/trip/key",
                json!(hex::encode(other.verifying_key().to_bytes())),
            ),
            (
                "/body/message/identity/trip/signature",
                json!("00".repeat(64)),
            ),
        ] {
            let mut wire = original.clone();
            let room = if field == "room" { "b" } else { "a" };
            if field != "room" {
                *wire.pointer_mut(field).unwrap() = value;
            }
            let signer = if field == "/author" { &other } else { &key };
            let message = &wire["body"]["message"];
            let identity = &message["identity"];
            let post = Record::named_digest(
                room,
                wire["stamp"].as_i64().unwrap(),
                message["nonce"].as_str().unwrap(),
                message["text"].as_str().unwrap(),
                wire["author"].as_str().unwrap(),
                identity["name"].as_str().unwrap(),
                identity["trip"]["key"].as_str().unwrap(),
            );
            let reference =
                Record::named_reference(post, identity["trip"]["signature"].as_str().unwrap());
            wire["reference"] =
                Value::String(hex::encode(signer.sign(reference.as_bytes()).to_bytes()));
            assert!(
                !serde_json::from_value::<Record>(wire)?.verified(room, 0, 11),
                "{field}"
            );
        }
        Ok(())
    }

    #[test]
    fn correctly_signed_post_with_forged_display_marker_is_rejected_on_receipt() -> Result<()> {
        let key = SigningKey::from_bytes(&[1; 32]);
        let fake = "ゆき ◆1234567890abcdef";
        assert!(Record::named(&key, "room", 10, "text", fake, None).is_err());
        let mut record = Record::named(&key, "room", 10, "text", "ゆき", None)?;
        let Body::Message {
            nonce,
            text,
            identity: Some(identity),
        } = &mut record.body
        else {
            unreachable!()
        };
        identity.name = fake.into();
        let post = Record::named_digest("room", 10, nonce, text, &record.author, fake, "");
        let reference = Record::named_reference(post, "");
        record.reference = hex::encode(key.sign(reference.as_bytes()).to_bytes());
        assert!(!record.verified("room", 0, 10));
        Ok(())
    }
}
