use super::*;
use crate::blob::{BlobKey, Kind};
use crate::moderation::Rules;
use crate::protocol::{Image, MAX_BLOB_CACHE_BYTES, MAX_LIVE_BLOB_BYTES, UploadImage};
use crate::thumbnail::{
    MAX_LIVE_THUMBNAIL_BYTES, MAX_THUMBNAIL_CACHE_BYTES, MAX_THUMBNAIL_WIRE, Preview,
};
use rusqlite::TransactionBehavior;

pub(crate) enum ImageRequest {
    Ready(UploadImage),
    Fetch(BlobKey),
    FetchThumbnail(BlobKey, String),
}

pub(super) fn setup(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS attachments(
            seq INTEGER PRIMARY KEY, room TEXT NOT NULL, post TEXT NOT NULL,
            data BLOB NOT NULL, UNIQUE(room,post));
        CREATE TRIGGER IF NOT EXISTS attachment_delete AFTER DELETE ON records BEGIN
            DELETE FROM attachments WHERE room=OLD.room AND post=OLD.id;
        END;
        CREATE TRIGGER IF NOT EXISTS attachment_withdraw AFTER UPDATE OF dead ON records
        WHEN NEW.dead=1 BEGIN
            DELETE FROM attachments WHERE room=OLD.room AND post=OLD.id;
        END;
        CREATE TABLE IF NOT EXISTS thumbnails(
            seq INTEGER PRIMARY KEY, room TEXT NOT NULL, post TEXT NOT NULL,
            data BLOB NOT NULL, UNIQUE(room,post));
        CREATE TRIGGER IF NOT EXISTS thumbnail_delete AFTER DELETE ON records BEGIN
            DELETE FROM thumbnails WHERE room=OLD.room AND post=OLD.id;
        END;
        CREATE TRIGGER IF NOT EXISTS thumbnail_withdraw AFTER UPDATE OF dead ON records
        WHEN NEW.dead=1 BEGIN
            DELETE FROM thumbnails WHERE room=OLD.room AND post=OLD.id;
        END;",
    )?;
    Ok(())
}

// Call with the record's transaction held. FIFO eviction affects only the byte
// cache; the signed metadata stays available for a later explicit download.
pub(super) fn store(
    db: &Connection,
    room: &str,
    post: &str,
    image: &Image,
    data: &[u8],
    durable: bool,
) -> Result<()> {
    ensure!(image.matches(data), "invalid image data");
    let cap = if durable {
        MAX_BLOB_CACHE_BYTES
    } else {
        MAX_LIVE_BLOB_BYTES
    };
    store_with_cap(db, Kind::Original, room, post, data, cap)
}

pub(super) fn store_thumbnail(
    db: &Connection,
    room: &str,
    post: &str,
    wire: &[u8],
    durable: bool,
) -> Result<()> {
    let cap = if durable {
        MAX_THUMBNAIL_CACHE_BYTES
    } else {
        MAX_LIVE_THUMBNAIL_BYTES
    };
    ensure!(wire.len() <= MAX_THUMBNAIL_WIRE, "invalid thumbnail data");
    store_with_cap(db, Kind::Thumbnail, room, post, wire, cap)
}

fn table(kind: Kind) -> &'static str {
    match kind {
        Kind::Original => "attachments",
        Kind::Thumbnail => "thumbnails",
    }
}

fn store_with_cap(
    db: &Connection,
    kind: Kind,
    room: &str,
    post: &str,
    data: &[u8],
    cap: usize,
) -> Result<()> {
    let table = table(kind);
    db.prepare_cached(&format!("DELETE FROM {table} WHERE room=?1 AND post=?2"))?
        .execute(params![room, post])?;
    db.prepare_cached(&format!(
        "DELETE FROM {table} WHERE seq IN (
            SELECT seq FROM (SELECT seq, SUM(length(data)) OVER (ORDER BY seq DESC) AS total FROM {table})
            WHERE total>?1)"
    ))?
    .execute([(cap - data.len()) as i64])?;
    db.prepare_cached(&format!(
        "INSERT INTO {table}(room,post,data) VALUES(?1,?2,?3)"
    ))?
    .execute(params![room, post, data])?;
    Ok(())
}

fn cached(db: &Connection, key: &BlobKey) -> Result<Option<Vec<u8>>> {
    let data: Option<Vec<u8>> = db
        .query_row(
            "SELECT data FROM attachments WHERE room=?1 AND post=?2 AND length(data)=?3",
            params![key.room, key.post, key.image.size as i64],
            |row| row.get(0),
        )
        .optional()?;
    Ok(data.filter(|data| key.image.matches(data)))
}

fn cached_thumbnail(
    db: &Connection,
    key: &BlobKey,
    author: &str,
) -> Result<Option<(Vec<u8>, Preview)>> {
    let wire: Option<Vec<u8>> = db
        .query_row(
            "SELECT data FROM thumbnails WHERE room=?1 AND post=?2 AND length(data)<=?3",
            params![key.room, key.post, MAX_THUMBNAIL_WIRE as i64],
            |row| row.get(0),
        )
        .optional()?;
    Ok(wire.and_then(|wire| {
        let preview = Preview::verified(&wire, key, author)?;
        Some((wire, preview))
    }))
}

fn record(db: &Connection, room: &str, post: &str, cutoff: i64) -> Result<Option<Record>> {
    let packet: Option<Vec<u8>> = db
        .query_row(
            "SELECT packet FROM records WHERE room=?1 AND id=?2 AND dead=0 AND stamp>?3",
            params![room, post, cutoff],
            |row| row.get(0),
        )
        .optional()?;
    let Some(packet) = packet else {
        return Ok(None);
    };
    let Packet::Item(item) = serde_json::from_slice(&packet)? else {
        return Ok(None);
    };
    Ok((item.id(room) == post && item.verified(room, cutoff, now())).then_some(item))
}

fn visible_record(
    db: &Connection,
    joined: &Joined,
    post: &str,
    cutoff: i64,
    unavailable: &'static str,
) -> Result<(Image, String)> {
    ensure!(
        joined
            .visible
            .iter()
            .any(|v| v.id == post && v.stamp > cutoff),
        unavailable
    );
    let item = record(db, &joined.room.id, post, cutoff)?.context(unavailable)?;
    let Body::Message { text, rich, .. } = item.body else {
        bail!(unavailable)
    };
    ensure!(
        !joined.policy.rules.hidden(&item.author, &text),
        unavailable
    );
    let image = rich
        .and_then(|r| r.image)
        .filter(Image::valid)
        .context(unavailable)?;
    Ok((image, item.author))
}

impl Model {
    fn image_access(
        &mut self,
        post: &str,
        kind: Kind,
        download: Option<(&BlobKey, &[u8])>,
    ) -> Result<ImageRequest> {
        let unavailable = self
            .language
            .text("Image is not available.", "画像を利用できません。");
        ensure!(is_hex(post, 64), unavailable);
        self.sync_room_block()?;
        let joined = self.joined.as_mut().context(unavailable)?;
        let durable = joined.room.history;
        let policy_tx =
            self.durable
                .transaction_with_behavior(if download.is_some() && durable {
                    TransactionBehavior::Immediate
                } else {
                    TransactionBehavior::Deferred
                })?;
        ensure!(
            preferences::available(&policy_tx, &joined.room.id)?,
            unavailable
        );
        policy::sync(&policy_tx, joined, &mut self.watchers)?;
        let cutoff = now()
            - if durable {
                self.history.age_ms()
            } else {
                WINDOW
            };
        let live_tx = (!durable)
            .then(|| self.volatile.transaction())
            .transpose()?;
        let db = live_tx.as_deref().unwrap_or(&policy_tx);
        let (image, author) = visible_record(db, joined, post, cutoff, unavailable)?;
        let key = BlobKey {
            room: joined.room.id.clone(),
            post: post.into(),
            image,
        };
        let result = match kind {
            Kind::Original => {
                if let Some((expected, bytes)) = download {
                    ensure!(&key == expected, unavailable);
                    store(db, &key.room, post, &key.image, bytes, durable)?;
                    ImageRequest::Ready(UploadImage::from_verified(&key.image, bytes))
                } else if let Some(bytes) = cached(db, &key)? {
                    ImageRequest::Ready(UploadImage::from_verified(&key.image, &bytes))
                } else {
                    ImageRequest::Fetch(key)
                }
            }
            Kind::Thumbnail => {
                if let Some((expected, bytes)) = download {
                    ensure!(&key == expected, unavailable);
                    let preview = Preview::verified(bytes, &key, &author).context(unavailable)?;
                    store_thumbnail(db, &key.room, &key.post, bytes, durable)?;
                    ImageRequest::Ready(preview.upload())
                } else if let Some((_, preview)) = cached_thumbnail(db, &key, &author)? {
                    ImageRequest::Ready(preview.upload())
                } else {
                    ImageRequest::FetchThumbnail(key, author)
                }
            }
        };
        if let Some(tx) = live_tx {
            tx.commit()?;
        }
        policy_tx.commit()?;
        Ok(result)
    }

    pub(crate) fn image_request(&mut self, data: &Value) -> Result<ImageRequest> {
        self.image_access(field(self.language, data, "id")?, Kind::Original, None)
    }

    pub(crate) fn image(&mut self, post: &str) -> Result<ImageRequest> {
        self.image_access(post, Kind::Original, None)
    }

    pub(crate) fn thumbnail_request(&mut self, data: &Value) -> Result<ImageRequest> {
        self.image_access(field(self.language, data, "id")?, Kind::Thumbnail, None)
    }

    pub(crate) fn finish_image(&mut self, key: &BlobKey, bytes: &[u8]) -> Result<Value> {
        let ImageRequest::Ready(image) =
            self.image_access(&key.post, Kind::Original, Some((key, bytes)))?
        else {
            unreachable!()
        };
        Ok(serde_json::to_value(image)?)
    }

    pub(crate) fn finish_thumbnail(&mut self, key: &BlobKey, bytes: &[u8]) -> Result<Value> {
        let ImageRequest::Ready(image) =
            self.image_access(&key.post, Kind::Thumbnail, Some((key, bytes)))?
        else {
            unreachable!()
        };
        Ok(serde_json::to_value(image)?)
    }

    pub(crate) fn share_image(&self, key: &BlobKey, kind: Kind) -> Result<Option<Vec<u8>>> {
        if !key.image.valid() || !is_hex(&key.room, 64) || !is_hex(&key.post, 64) {
            return Ok(None);
        }
        let tx = self.durable.unchecked_transaction()?;
        if !preferences::available(&tx, &key.room)? {
            return Ok(None);
        }
        let time = now();
        let room = self.listings.get(&key.room).map(|l| &l.room);
        let Some(room) = room else { return Ok(None) };
        if !self.scope.accepts(room) || room.closed() {
            return Ok(None);
        }
        let (db, cutoff) = if room.history {
            (&*tx, time - self.history.sync_ms())
        } else {
            if !self.joined.as_ref().is_some_and(|j| j.room.id == key.room) {
                return Ok(None);
            }
            (&self.volatile, time - WINDOW)
        };
        let Some(item) = record(db, &key.room, &key.post, cutoff)? else {
            return Ok(None);
        };
        if room.history {
            let floor = transfer_floor(db, &key.room, time, self.history)?;
            if floor.is_some_and(|(stamp, id)| (item.stamp, &key.post) < (stamp, &id)) {
                return Ok(None);
            }
        }
        if item.rich_data().and_then(|r| r.image.as_ref()) != Some(&key.image) {
            return Ok(None);
        }
        let rules: Option<String> = tx
            .query_row(
                "SELECT rules FROM local_rules WHERE room=?1",
                [&key.room],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(rules) = rules
            && serde_json::from_str::<Rules>(&rules)?.is_blocked(&item.author)
        {
            return Ok(None);
        }
        match kind {
            Kind::Original => cached(db, key),
            Kind::Thumbnail => Ok(cached_thumbnail(db, key, &item.author)?.map(|(wire, _)| wire)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eviction_preserves_metadata_and_record_lifecycle_removes_bytes() -> Result<()> {
        let db = Connection::open_in_memory()?;
        super::super::setup(&db)?;
        for (i, post) in ["first", "second", "third"].iter().enumerate() {
            db.execute(
                "INSERT INTO records(room,id,stamp,dead,packet) VALUES('room',?1,?2,0,x'00')",
                params![post, i as i64],
            )?;
            store_with_cap(&db, Kind::Original, "room", post, &[i as u8; 10], 30)?;
            store_with_cap(&db, Kind::Thumbnail, "room", post, &[i as u8; 10], 20)?;
        }
        assert_eq!(
            db.query_row("SELECT count(*) FROM records", [], |r| r.get::<_, i64>(0))?,
            3
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM attachments", [], |r| r
                .get::<_, i64>(0))?,
            3
        );
        store_with_cap(&db, Kind::Original, "room", "third", &[2; 10], 20)?;
        for table in ["attachments", "thumbnails"] {
            assert_eq!(
                db.query_row(&format!("SELECT sum(length(data)) FROM {table}"), [], |r| r
                    .get::<_, i64>(0))?,
                20
            );
            assert!(!db.query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE post='first')"),
                [],
                |r| r.get::<_, bool>(0)
            )?);
        }
        db.execute("UPDATE records SET dead=1 WHERE id='second'", [])?;
        db.execute("DELETE FROM records WHERE id='third'", [])?;
        for table in ["attachments", "thumbnails"] {
            assert_eq!(
                db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                    .get::<_, i64>(0))?,
                0
            );
        }
        Ok(())
    }
}
