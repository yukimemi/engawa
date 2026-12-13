//! Latest signed avatar (including removal) for each posting key in a room.
use std::collections::BTreeMap;

use anyhow::Result;
use base64::{Engine, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signer, SigningKey};
use image::{codecs::jpeg::JpegEncoder, imageops::FilterType};
use serde::{Deserialize, Serialize};

use crate::{
    protocol::{PAGE, Packet, UploadImage, Validation, digest, is_hex, verify_signature},
    thumbnail::{decode_image, rgb},
};

pub(crate) const MAX_PROFILES: usize = 512;
const SIDE: u32 = 64;
const MAX_BYTES: usize = 2304;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Update {
    pub author: String,
    pub revision: u64,
    pub image: Option<String>,
    pub signature: String,
}

impl Update {
    pub fn new(key: &SigningKey, room: &str, revision: u64, image: Option<String>) -> Self {
        let mut update = Self {
            author: hex::encode(key.verifying_key().to_bytes()),
            revision,
            image,
            signature: String::new(),
        };
        update.signature = hex::encode(key.sign(update.digest(room).as_bytes()).to_bytes());
        update
    }

    fn digest(&self, room: &str) -> blake3::Hash {
        let image = self
            .image
            .as_ref()
            .map(|data| blake3::hash(data.as_bytes()));
        digest(
            "engawa/v1/avatar-profile",
            &[
                room.as_bytes(),
                self.author.as_bytes(),
                &self.revision.to_be_bytes(),
                image
                    .as_ref()
                    .map_or(&[], |hash| hash.as_bytes().as_slice()),
            ],
        )
    }

    pub fn rank(&self, room: &str) -> (u64, String) {
        (self.revision, self.digest(room).to_hex().to_string())
    }

    pub fn verified(&self, room: &str) -> bool {
        self.revision != 0
            && self
                .image
                .as_ref()
                .is_none_or(|data| data.len() <= MAX_BYTES.div_ceil(3) * 4)
            && verify_signature(&self.author, &self.signature, self.digest(room))
            && self.image.as_deref().is_none_or(valid_image)
    }
}

fn valid_image(data: &str) -> bool {
    let Ok(bytes) = STANDARD.decode(data) else {
        return false;
    };
    bytes.len() <= MAX_BYTES
        && bytes.starts_with(b"\xff\xd8")
        && bytes.ends_with(b"\xff\xd9")
        && decode_image("image/jpeg", &bytes, SIDE)
            .is_some_and(|(image, _)| image.width() == SIDE && image.height() == SIDE)
}

pub(crate) fn normalize(upload: &UploadImage) -> Result<String> {
    let bytes = upload.bytes()?;
    let (image, orientation) = decode_image(&upload.mime, &bytes, 4096).ok_or(Validation::Image)?;
    let (width, height) = (image.width(), image.height());
    let side = width.min(height);
    let image = if width == height {
        image
    } else {
        image.crop_imm((width - side) / 2, (height - side) / 2, side, side)
    };
    let mut square = image.resize_exact(SIDE, SIDE, FilterType::Triangle);
    square.apply_orientation(orientation);
    let square = rgb(square);
    let mut jpeg = Vec::new();
    for side in [SIDE, 32, 16] {
        let smooth;
        let pixels = if side == SIDE {
            &square
        } else {
            smooth = image::imageops::resize(
                &image::imageops::resize(&square, side, side, FilterType::Triangle),
                SIDE,
                SIDE,
                FilterType::Triangle,
            );
            &smooth
        };
        for quality in [85, 65, 45, 25, 10] {
            jpeg.clear();
            JpegEncoder::new_with_quality(&mut jpeg, quality).encode_image(pixels)?;
            if jpeg.len() <= MAX_BYTES {
                return Ok(STANDARD.encode(&jpeg));
            }
        }
    }
    Err(Validation::Image.into())
}

pub(crate) type Entry = (String, u64, String);

#[derive(Default)]
pub(crate) struct Profiles(BTreeMap<String, Update>);

impl Profiles {
    // Callers verify the update and consult room moderation before admission.
    pub fn apply(&mut self, room: &str, update: Update) -> bool {
        if let Some(old) = self.get(&update.author) {
            if update.rank(room) <= old.rank(room) {
                return false;
            }
        } else if self.0.len() >= MAX_PROFILES {
            return false;
        }
        self.0.insert(update.author.clone(), update);
        true
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn get(&self, author: &str) -> Option<&Update> {
        self.0.get(author)
    }

    pub fn view(&self, allowed: impl Fn(&str) -> bool) -> BTreeMap<&str, &str> {
        self.0
            .iter()
            .filter_map(|(author, update)| {
                let data = update.image.as_deref()?;
                allowed(author).then_some((author.as_str(), data))
            })
            .collect()
    }

    pub fn offer(&self, room: &str, allowed: impl Fn(&str) -> bool) -> Result<Vec<Vec<u8>>> {
        let mut replies = Vec::new();
        if self.is_empty() {
            return Ok(replies);
        }
        let mut page = Vec::with_capacity(PAGE);
        for update in self.0.values().filter(|update| allowed(&update.author)) {
            let (revision, digest) = update.rank(room);
            page.push((update.author.clone(), revision, digest));
            if page.len() == PAGE {
                replies.push(Packet::ProfileOffer(std::mem::take(&mut page)).encode()?);
            }
        }
        if !page.is_empty() {
            replies.push(Packet::ProfileOffer(page).encode()?);
        }
        Ok(replies)
    }

    pub fn need(
        &self,
        room: &str,
        mut items: Vec<Entry>,
        allowed: impl Fn(&str) -> bool,
    ) -> Result<Vec<Vec<u8>>> {
        if !valid_page(&items) {
            return Ok(Vec::new());
        }
        items.retain(|(author, revision, digest)| {
            allowed(author)
                && self.get(author).is_none_or(|update| {
                    let rank = update.rank(room);
                    (rank.0, &rank.1) < (*revision, digest)
                })
        });
        if items.is_empty() {
            return Ok(Vec::new());
        }
        Ok(vec![Packet::ProfileNeed(items).encode()?])
    }

    pub fn serve(
        &self,
        room: &str,
        mut items: Vec<Entry>,
        allowed: impl Fn(&str) -> bool,
    ) -> Result<Vec<Vec<u8>>> {
        if !valid_page(&items) {
            return Ok(Vec::new());
        }
        items.sort_unstable();
        items.dedup_by(|a, b| a.0 == b.0);
        items
            .into_iter()
            .filter_map(|(author, revision, digest)| {
                let update = self.get(&author)?;
                (allowed(&author) && update.rank(room) >= (revision, digest))
                    .then(|| Packet::Profile(update.clone()).encode())
            })
            .collect()
    }
}

pub(crate) fn valid_page(items: &[Entry]) -> bool {
    items.len() <= PAGE
        && items.iter().all(|(author, revision, digest)| {
            *revision != 0 && is_hex(author, 64) && is_hex(digest, 64)
        })
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use image::{ImageFormat, Rgb, RgbImage};

    use super::*;
    use crate::{
        protocol::{FRAME, MAX_IMAGE_BYTES, MAX_ROOM_FRAME},
        scope::Scope,
    };

    fn avatar() -> Result<String> {
        let image = RgbImage::from_fn(128, 96, |x, y| {
            Rgb([(x ^ y) as u8, (x * y) as u8, (x + y) as u8])
        });
        let mut png = Cursor::new(Vec::new());
        image.write_to(&mut png, ImageFormat::Png)?;
        normalize(&UploadImage {
            mime: "image/png".into(),
            data: STANDARD.encode(png.into_inner()),
        })
    }

    #[test]
    fn avatar_rejects_forgery_corruption_wrong_room_and_input_limits() -> Result<()> {
        let key = SigningKey::from_bytes(&[1; 32]);
        let room = "room";
        let image = avatar()?;
        let update = Update::new(&key, room, 1, Some(image.clone()));
        assert!(update.verified(room));
        assert!(!update.verified("other"));
        let mut forged = Update::new(&SigningKey::from_bytes(&[2; 32]), room, 2, None);
        forged.author = update.author;
        assert!(!forged.verified(room));
        let mut bytes = Vec::new();
        JpegEncoder::new(&mut bytes).encode_image(&RgbImage::from_pixel(
            SIDE,
            SIDE,
            Rgb([0, 127, 20]),
        ))?;
        let mut padded = vec![0xff, 0xd8, 0xff, 0xfe];
        let padding = MAX_BYTES - bytes.len();
        // Use a JPEG comment segment to exercise a valid maximum-size wire update.
        assert!(padding >= 4);
        padded.extend_from_slice(&((padding - 2) as u16).to_be_bytes());
        padded.resize(padding + 2, 0);
        padded.extend_from_slice(&bytes[2..]);
        assert_eq!(padded.len(), MAX_BYTES);
        let max = Update::new(&key, room, u64::MAX, Some(STANDARD.encode(&padded)));
        assert!(max.verified(room));
        let packet = Packet::Profile(max).encode()?;
        assert!(packet.len() <= FRAME);
        let scope = Scope::from_key_hex(&"01".repeat(32))?;
        let topic = scope.room(room, true)?.id.parse()?;
        let peer = iroh::SecretKey::generate().public();
        let wire = scope.seal_room(topic, packet.clone(), peer, 1)?;
        assert!(wire.len() <= MAX_ROOM_FRAME);
        assert_eq!(scope.open_room(topic, &wire).unwrap(), packet);
        padded.push(0);
        assert!(!Update::new(&key, room, 1, Some(STANDARD.encode(padded))).verified(room));
        let bad = bytes.split_off(3);
        for corrupt in [&bad[..], b"\xff\xd8\xff\xd9"] {
            assert!(!Update::new(&key, room, 1, Some(STANDARD.encode(corrupt))).verified(room));
        }
        let input = |data| UploadImage {
            mime: "image/gif".into(),
            data,
        };
        assert!(normalize(&input(STANDARD.encode(b"GIF89a\x01\x10\x01\0"))).is_err());
        assert!(normalize(&input(STANDARD.encode(b"GIF89a\x01\0\x01\0"))).is_err());
        assert!(normalize(&input(STANDARD.encode(vec![0; MAX_IMAGE_BYTES + 1]))).is_err());
        Ok(())
    }

    #[test]
    fn avatar_inventory_relays_replacements_and_removals_without_the_owner() -> Result<()> {
        let room = "room";
        let key = SigningKey::from_bytes(&[1; 32]);
        let first = Update::new(&key, room, 1, Some(avatar()?));
        let remove = Update::new(&key, room, 2, None);
        let conflict = Update::new(&key, room, 2, first.image.clone());
        let mut holding = Profiles::default();
        let mut offline = Profiles::default();
        let allows = |_: &str| true;
        assert!(holding.apply(room, first.clone()));
        assert!(offline.apply(room, first.clone()));
        assert!(holding.apply(room, remove.clone()));
        holding.apply(room, conflict.clone());
        let Packet::ProfileOffer(page) = serde_json::from_slice(&holding.offer(room, allows)?[0])?
        else {
            unreachable!()
        };
        assert!(offline.need(room, page.clone(), |_| false)?.is_empty());
        let Packet::ProfileNeed(items) =
            serde_json::from_slice(&offline.need(room, page, allows)?[0])?
        else {
            unreachable!()
        };
        let Packet::Profile(update) =
            serde_json::from_slice(&holding.serve(room, items, allows)?[0])?
        else {
            unreachable!()
        };
        assert!(update.verified(room));
        assert!(offline.apply(room, update));
        assert_eq!(
            offline.get(&first.author).unwrap().rank(room),
            remove.rank(room).max(conflict.rank(room))
        );
        assert!(!offline.apply(room, first.clone()));
        let gone = Update::new(&key, room, 3, None);
        assert!(offline.apply(room, gone));
        assert!(offline.view(allows).is_empty());
        assert!(!offline.apply(room, first));
        Ok(())
    }

    #[test]
    fn avatar_capacity_keeps_removal_and_pages_are_bounded() -> Result<()> {
        let room = "room";
        let mut profiles = Profiles::default();
        let owner = SigningKey::from_bytes(&[1; 32]);
        let removal = Update::new(&owner, room, u64::MAX, None);
        assert!(profiles.apply(room, removal.clone()));
        for n in 0..MAX_PROFILES {
            let seed = blake3::hash(&n.to_be_bytes());
            let key = SigningKey::from_bytes(seed.as_bytes());
            assert_eq!(
                profiles.apply(room, Update::new(&key, room, u64::MAX, None)),
                n < MAX_PROFILES - 1
            );
        }
        assert_eq!(profiles.get(&removal.author).unwrap().revision, u64::MAX);
        assert!(!profiles.apply(room, Update::new(&owner, room, 1, Some(avatar()?))));
        let pages = profiles.offer(room, |_| true)?;
        assert_eq!(pages.len(), MAX_PROFILES.div_ceil(PAGE));
        let scope = Scope::from_key_hex(&"01".repeat(32))?;
        let topic = scope.room(room, true)?.id.parse()?;
        let peer = iroh::SecretKey::generate().public();
        let empty = Profiles::default();
        for (i, offer) in pages.into_iter().enumerate() {
            let Packet::ProfileOffer(items) = serde_json::from_slice(&offer)? else {
                unreachable!()
            };
            assert!(valid_page(&items));
            assert_eq!(items.len(), (MAX_PROFILES - i * PAGE).min(PAGE));
            let needs = empty.need(room, items.clone(), |_| true)?;
            assert_eq!(needs.len(), 1);
            let Packet::ProfileNeed(requested) = serde_json::from_slice(&needs[0])? else {
                unreachable!()
            };
            assert_eq!(requested, items);
            for (seq, payload) in std::iter::once(offer).chain(needs).enumerate() {
                assert!(payload.len() <= FRAME);
                let wire = scope.seal_room(topic, payload, peer, (i * 2 + seq) as u64)?;
                assert!(wire.len() <= MAX_ROOM_FRAME);
            }
        }
        Ok(())
    }
}
