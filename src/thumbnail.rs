//! A preview is independently signed by the original post's room key. Its bytes and
//! signature are not part of the message record, preserving the v0.14 gossip format.
use std::io::Cursor;

use anyhow::{Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signer, SigningKey};
use image::{
    DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, Rgb, RgbImage,
    codecs::jpeg::JpegEncoder, metadata::Orientation,
};
use serde::{Deserialize, Serialize};

use crate::{
    blob::BlobKey,
    protocol::{UploadImage, digest, verify_signature},
};

pub(crate) const MAX_THUMBNAIL_BYTES: usize = 16 * 1024;
pub(crate) const MAX_THUMBNAIL_WIRE: usize = MAX_THUMBNAIL_BYTES.div_ceil(3) * 4 + 512;
pub(crate) const MAX_THUMBNAIL_CACHE_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_LIVE_THUMBNAIL_BYTES: usize = 4 * 1024 * 1024;
const MAX_SIDE: u32 = 256;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Preview {
    pub data: String,
    pub signature: String,
}

fn preview_digest(key: &BlobKey, jpeg: &[u8]) -> blake3::Hash {
    digest(
        "engawa/v1/image-thumbnail",
        &[
            key.room.as_bytes(),
            key.post.as_bytes(),
            key.image.hash.as_bytes(),
            blake3::hash(jpeg).as_bytes(),
        ],
    )
}

fn decode_original(key: &BlobKey, bytes: &[u8]) -> Option<(DynamicImage, Orientation)> {
    if !key.image.matches(bytes) {
        return None;
    }
    decode_image(&key.image.mime, bytes, 4096)
}

pub(crate) fn decode_image(
    mime: &str,
    bytes: &[u8],
    max_side: u32,
) -> Option<(DynamicImage, Orientation)> {
    let format = match mime {
        "image/png" => ImageFormat::Png,
        "image/jpeg" => ImageFormat::Jpeg,
        "image/gif" => ImageFormat::Gif,
        "image/webp" => ImageFormat::WebP,
        _ => return None,
    };
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(max_side);
    limits.max_image_height = Some(max_side);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder().ok()?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    limits.reserve(decoder.total_bytes()).ok()?;
    decoder.set_limits(limits).ok()?;
    Some((DynamicImage::from_decoder(decoder).ok()?, orientation))
}

pub(crate) fn rgb(image: DynamicImage) -> RgbImage {
    if !image.color().has_alpha() {
        return image.into_rgb8();
    }
    let rgba = image.into_rgba8();
    RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
        let [r, g, b, a] = rgba.get_pixel(x, y).0;
        let blend =
            |c: u8| ((u16::from(c) * u16::from(a) + 255 * (255 - u16::from(a))) / 255) as u8;
        Rgb([blend(r), blend(g), blend(b)])
    })
}

impl Preview {
    pub(crate) fn create(signing_key: &SigningKey, key: &BlobKey, original: &[u8]) -> Option<Self> {
        let (image, orientation) = decode_original(key, original)?;
        let mut jpeg = Vec::new();
        for side in [MAX_SIDE, 192, 128, 96] {
            let side = side.min(image.width().max(image.height()));
            let mut thumb = image.thumbnail(side, side);
            thumb.apply_orientation(orientation);
            let thumb = rgb(thumb);
            for quality in [75, 55, 35, 20] {
                jpeg.clear();
                JpegEncoder::new_with_quality(&mut jpeg, quality)
                    .encode_image(&thumb)
                    .ok()?;
                if jpeg.len() <= MAX_THUMBNAIL_BYTES {
                    return Some(Self {
                        data: STANDARD.encode(&jpeg),
                        signature: hex::encode(
                            signing_key
                                .sign(preview_digest(key, &jpeg).as_bytes())
                                .to_bytes(),
                        ),
                    });
                }
            }
        }
        None
    }

    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        let wire = serde_json::to_vec(self)?;
        ensure!(wire.len() <= MAX_THUMBNAIL_WIRE, "Thumbnail is too large");
        Ok(wire)
    }

    pub(crate) fn verified(wire: &[u8], key: &BlobKey, author: &str) -> Option<Self> {
        if wire.is_empty() || wire.len() > MAX_THUMBNAIL_WIRE {
            return None;
        }
        let preview: Self = serde_json::from_slice(wire).ok()?;
        if preview.data.len() > MAX_THUMBNAIL_BYTES.div_ceil(3) * 4 {
            return None;
        }
        let jpeg = STANDARD.decode(&preview.data).ok()?;
        if jpeg.is_empty()
            || jpeg.len() > MAX_THUMBNAIL_BYTES
            || !jpeg.starts_with(b"\xff\xd8")
            || !verify_signature(author, &preview.signature, preview_digest(key, &jpeg))
        {
            return None;
        }
        let (width, height) = ImageReader::with_format(Cursor::new(&jpeg), ImageFormat::Jpeg)
            .into_dimensions()
            .ok()?;
        (width > 0 && height > 0 && width <= MAX_SIDE && height <= MAX_SIDE).then_some(preview)
    }

    pub(crate) fn upload(&self) -> UploadImage {
        UploadImage {
            mime: "image/jpeg".into(),
            data: self.data.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Image;

    #[test]
    fn preview_is_small_and_bound_to_original_post_room_and_author() -> Result<()> {
        let original = RgbImage::from_fn(768, 512, |x, y| {
            Rgb([
                (x.wrapping_mul(187) ^ y.wrapping_mul(47)) as u8,
                (x.wrapping_mul(101) ^ y.wrapping_mul(53)) as u8,
                (x.wrapping_mul(67) ^ y.wrapping_mul(89)) as u8,
            ])
        });
        let mut png = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(original).write_to(&mut png, ImageFormat::Png)?;
        let original = png.into_inner();
        let key = BlobKey {
            room: "aa".repeat(32),
            post: "bb".repeat(32),
            image: Image::from_bytes(&original)?,
        };
        let signer = SigningKey::from_bytes(&[1; 32]);
        let author = hex::encode(signer.verifying_key().to_bytes());
        let preview = Preview::create(&signer, &key, &original).expect("valid PNG gets a preview");
        let wire = preview.encode()?;
        let verified = Preview::verified(&wire, &key, &author).expect("signed preview");
        let jpeg = verified.upload().bytes()?;
        assert!(jpeg.len() <= MAX_THUMBNAIL_BYTES);
        let (w, h) =
            ImageReader::with_format(Cursor::new(&jpeg), ImageFormat::Jpeg).into_dimensions()?;
        assert!(w <= MAX_SIDE && h <= MAX_SIDE && w > h);
        let mut other = key.clone();
        other.post = "cc".repeat(32);
        assert!(Preview::verified(&wire, &other, &author).is_none());
        other = key.clone();
        other.room = "cc".repeat(32);
        assert!(Preview::verified(&wire, &other, &author).is_none());
        other = key.clone();
        other.image.hash = "cc".repeat(32);
        assert!(Preview::verified(&wire, &other, &author).is_none());
        assert!(Preview::verified(&wire, &key, &"cc".repeat(32)).is_none());
        let mut altered = preview;
        let mut changed = jpeg;
        changed.push(0);
        altered.data = STANDARD.encode(changed);
        assert!(Preview::verified(&altered.encode()?, &key, &author).is_none());
        assert!(Preview::create(&signer, &key, b"not the original").is_none());
        Ok(())
    }
}
