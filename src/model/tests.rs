use super::*;
use crate::protocol::DEFAULTS;
use tempfile::tempdir;

fn public_model(dir: &Path) -> Result<Model> {
    Model::open(
        dir,
        vec![],
        Scope::Public,
        None,
        None,
        History::default(),
        Language::En,
    )
}

fn notice_signer() -> EndpointId {
    iroh::SecretKey::from_bytes(&[17; 32]).public()
}

fn named(trip: bool) -> Identity {
    Identity {
        name: "ゆき".into(),
        profile_trip: trip,
        portable_key: None,
    }
}

fn enter(m: &mut Model, name: &str, history: bool) -> Result<String> {
    // Legacy invitations/advertisements can still be joined by their original deterministic ID.
    let legacy = m
        .scope
        .room(name.trim().trim_start_matches('#').trim(), history)?;
    m.event(Event::Lobby(
        legacy.clone(),
        notice_signer(),
        (now() / 1000) as u64,
    ))?;
    m.action("join", json!({"id": legacy.id}))?;
    Ok(m.joined.as_ref().unwrap().room.id.clone())
}

fn sent(cmds: Vec<Cmd>) -> Vec<Vec<u8>> {
    cmds.into_iter()
        .filter_map(|c| match c {
            Cmd::Send(b) => Some(b),
            _ => None,
        })
        .collect()
}

/// Deliver `a`'s packets and every reply until both peers are silent. Returns the records sent.
fn settle(a: &mut Model, b: &mut Model, room: &str, start: Vec<Cmd>) -> Result<Vec<Record>> {
    let mut records = Vec::new();
    let mut queue: VecDeque<_> = sent(start).into_iter().map(|p| (true, p)).collect();
    while let Some((from_a, bytes)) = queue.pop_front() {
        assert!(bytes.len() <= FRAME);
        if let Packet::Item(record) = serde_json::from_slice(&bytes)? {
            records.push(record);
        }
        let to = if from_a { &mut *b } else { &mut *a };
        let replies = sent(to.event(Event::Room(room.to_owned(), bytes))?);
        queue.extend(replies.into_iter().map(|p| (!from_a, p)));
    }
    Ok(records)
}

// Transparent two-frame PNG, GIF and WebP; the grayscale JPEG has six progressive scans.
fn metadata_fixtures() -> Result<[(Vec<u8>, Vec<u8>); 4]> {
    use base64::{Engine, engine::general_purpose::STANDARD};

    let png = STANDARD.decode(concat!(
        "iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAYAAABytg0kAAAACGFjVEwAAAACAAAAAPONk3AAAAAa",
        "ZmNUTAAAAAAAAAACAAAAAgAAAAAAAAAAAAEACgAA6FTcAAAAABBJREFUeJxjYEAG/xkY/gMABQ0B",
        "/zh9ShwAAAAaZmNUTAAAAAEAAAABAAAAAQAAAAAAAAABAAEABQAAbCeWjQAAABFmZEFUAAAAAnic",
        "Y2D4z/AfAAQBAf9i5+mcAAAAAElFTkSuQmCC",
    ))?;
    let mut tagged_png = png.clone();
    tagged_png.splice(
        33..33,
        hex::decode(concat!(
            "0000000f74455874436f6d6d656e74007072697661746540ec4767",
            "0000000e6558496649492a00080000000000000000006fca5c47",
            "0000001c69545874584d4c3a636f6d2e61646f62652e786d7000000000003c786d702f3e590c4d19",
            "000000187a545874436f6d6d656e740000789c2b28ca2c4b2c4905000c1802fc7a9626d1",
        ))?,
    );

    let jpeg = STANDARD.decode(concat!(
        "/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAAgGBgcGBQgHBwcJCQgKDBQNDAsLDBkSEw8UHRof",
        "Hh0aHBwgJC4nICIsIxwcKDcpLDAxNDQ0Hyc5PTgyPC4zNDL/wgALCAACAAIBAREA/8QAFAAB",
        "AAAAAAAAAAAAAAAAAAAABf/aAAgBAQAAAAEz/8QAFBABAAAAAAAAAAAAAAAAAAAAAP/aAAgBAQAB",
        "BQJ//8QAFBABAAAAAAAAAAAAAAAAAAAAAP/aAAgBAQAGPwJ//8QAFBABAAAAAAAAAAAAAAAAAAAAAP",
        "/aAAgBAQABPyF//9oACAEBAAAAEP8A/8QAFBABAAAAAAAAAAAAAAAAAAAAAP/aAAgBAQABPxB//9k=",
    ))?;
    let mut tagged_jpeg = jpeg.clone();
    let end = jpeg.len() - 2;
    tagged_jpeg.splice(end..end, *b"\xff\xfe\x00\x09private");
    tagged_jpeg.splice(
        157..157,
        *b"\xff\xe1\x00\x25http://ns.adobe.com/xap/1.0/\0<xmp/>",
    );
    tagged_jpeg.splice(20..20, *b"\xff\xe1\x00\x08Exif\0\0");
    // Include an embedded JFIF thumbnail. The retained JFIF header must match `jpeg`.
    tagged_jpeg[5] = 19;
    tagged_jpeg[18..20].copy_from_slice(&[1, 1]);
    tagged_jpeg.splice(20..20, [0xde, 0xad, 0xbe]);

    let gif = STANDARD.decode(concat!(
        "R0lGODlhAgACAIEAAAAAAP8AAAAAAAAAACH/C05FVFNDQVBFMi4wAwEAAAAh+QQBCgAAACwAAAAAAgAC",
        "AAAIBgABCAwQEAAh+QQBFAAAACwAAAEAAQABAIEAAAD/AAAA/wAAAAAIBAAFBAQAOw==",
    ))?;
    let mut tagged_gif = gif[..gif.len() - 1].to_vec();
    tagged_gif.extend_from_slice(b"\x21\xfe\x07private\0\x21\xff\x0bXMP DataXMP<xmp/>");
    tagged_gif.push(1);
    tagged_gif.extend((0..=255).rev());
    tagged_gif.extend_from_slice(b"\0\x3b");

    let webp = STANDARD.decode(concat!(
        "UklGRogAAABXRUJQVlA4WAoAAAASAAAAAQAAAQAAQU5JTQYAAAAAAAAAAABBTk1GKgAAAAAAAAAAAAEAA",
        "AEAAGQAAAJWUDhMEQAAAC8BQAAQDxDzH/MfjBGI6H8IAEFOTUYqAAAAAAAAAAAAAAAAAQAAyAAAAFZQ",
        "OEwRAAAALwBAABAPMP8R8x+MCYjofwgA",
    ))?;
    let mut tagged_webp = webp.clone();
    tagged_webp[20] |= 0x0c;
    // RFC 9649 permits extension chunks after the frame's pixel data.
    let extension = b"JUNK\x07\0\0\0private\0";
    let frame_size = u32::from_le_bytes(tagged_webp[48..52].try_into()?) as usize;
    let end = 52 + frame_size;
    let new_size = (frame_size + extension.len()) as u32;
    tagged_webp[48..52].copy_from_slice(&new_size.to_le_bytes());
    tagged_webp.splice(end..end, *extension);
    tagged_webp.extend_from_slice(b"EXIF\x06\0\0\0Exif\0\0XMP \x07\0\0\0private\0");
    let riff_size = (tagged_webp.len() - 8) as u32;
    tagged_webp[4..8].copy_from_slice(&riff_size.to_le_bytes());

    Ok([
        (png, tagged_png),
        (jpeg, tagged_jpeg),
        (gif, tagged_gif),
        (webp, tagged_webp),
    ])
}

#[test]
fn attachment_metadata_policy_applies_before_signing_and_storage() -> Result<()> {
    use crate::protocol::UploadImage;

    let dir = tempdir()?;
    let mut model = public_model(dir.path())?;
    for (clean, original) in metadata_fixtures()? {
        let upload = UploadImage::from_bytes(&original)?;
        let room = enter(&mut model, &upload.mime, true)?;
        for keep in [None, Some(false), Some(true)] {
            let mut image = serde_json::to_value(&upload)?;
            if let Some(keep) = keep {
                image["keep_metadata"] = json!(keep);
            }
            let data = json!({"text":"attachment","rich":{"image":image}});
            let wire = sent(model.action("send", data)?).pop().unwrap();
            let Packet::Item(record) = serde_json::from_slice(&wire)? else {
                panic!("expected a signed post");
            };
            let expected = if keep == Some(true) {
                &original
            } else {
                &clean
            };
            let descriptor = record.rich_data().unwrap().image.as_ref().unwrap();
            assert!(record.verified(&room, 0, now()));
            assert_eq!(descriptor.mime, upload.mime);
            assert_eq!(descriptor.hash, blake3::hash(expected).to_hex().as_str());
            assert_eq!(descriptor.size, expected.len());
            let ImageRequest::Ready(fetched) = model.image(&record.id(&room))? else {
                panic!("expected the stored shared image");
            };
            assert_eq!(&fetched.bytes()?, expected);
        }
    }
    Ok(())
}

#[test]
fn malformed_attachment_metadata_removal_never_posts_or_stores_the_original() -> Result<()> {
    use crate::protocol::{UploadImage, Validation};

    let dir = tempdir()?;
    let mut model = public_model(dir.path())?;
    enter(&mut model, "broken attachments", true)?;
    for (index, (_, mut tagged)) in metadata_fixtures()?.into_iter().enumerate() {
        let mut trailing = tagged.clone();
        trailing.push(0);
        match index {
            0 => tagged[33 + 26] ^= 1,              // tEXt CRC
            1 => tagged.truncate(tagged.len() - 1), // incomplete EOI
            2 => tagged.truncate(tagged.len() - 2), // missing XMP terminator and GIF trailer
            3 => tagged[72] = 0xff,                 // length of the first frame's nested VP8L chunk
            _ => unreachable!(),
        }
        for broken in [trailing, tagged] {
            let upload = UploadImage::from_bytes(&broken)?;
            let Err(error) = model.action("send", json!({"text":"broken","rich":{"image":upload}}))
            else {
                panic!("expected damaged image to be rejected");
            };
            assert!(matches!(
                error.downcast_ref::<Validation>(),
                Some(Validation::ImageMetadata)
            ));
        }
    }
    assert!(model.state()?["messages"].as_array().unwrap().is_empty());
    for query in [
        "SELECT count(*) FROM records",
        "SELECT count(*) FROM attachments",
    ] {
        assert_eq!(
            model
                .durable
                .query_row(query, [], |row| row.get::<_, u32>(0))?,
            0
        );
    }
    Ok(())
}

#[test]
fn local_image_upload_is_atomic_and_live_bytes_never_persist() -> Result<()> {
    use crate::blob::{BlobKey, Kind};
    use crate::protocol::{Image, UploadImage};
    let dir = tempdir()?;
    let mut model = public_model(dir.path())?;
    let room = enter(&mut model, "durable images", true)?;
    let mut image = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(16, 12).write_to(&mut image, image::ImageFormat::Png)?;
    let bytes = image.get_ref().as_slice();
    let data = json!({"text":"attachment","rich":{"image":UploadImage::from_bytes(bytes)?}});
    model.durable.execute_batch("CREATE TRIGGER fail_attachment BEFORE INSERT ON attachments BEGIN SELECT RAISE(ABORT,'attachment failure'); END;")?;
    assert!(model.action("send", data.clone()).is_err());
    assert!(model.state()?["messages"].as_array().unwrap().is_empty());
    assert_eq!(
        model
            .durable
            .query_row("SELECT count(*) FROM records", [], |r| r.get::<_, i64>(0))?,
        0
    );
    assert_eq!(
        model
            .durable
            .query_row("SELECT count(*) FROM post_budget", [], |r| r
                .get::<_, i64>(0))?,
        0
    );
    assert_eq!(
        model
            .durable
            .query_row("SELECT count(*) FROM thumbnails", [], |r| r
                .get::<_, i64>(0))?,
        0
    );
    model
        .durable
        .execute_batch("DROP TRIGGER fail_attachment")?;
    model.durable.execute_batch("CREATE TRIGGER fail_thumbnail BEFORE INSERT ON thumbnails BEGIN SELECT RAISE(ABORT,'thumbnail failure'); END;")?;
    let mut failed_preview_data = data.clone();
    failed_preview_data["text"] = json!("attachment without preview");
    let failed_preview_wire = sent(model.action("send", failed_preview_data)?)
        .pop()
        .unwrap();
    let Packet::Item(record) = serde_json::from_slice(&failed_preview_wire)? else {
        unreachable!()
    };
    let key = BlobKey {
        room: room.clone(),
        post: record.id(&room),
        image: Image::from_bytes(bytes)?,
    };
    assert_eq!(model.state()?["messages"].as_array().unwrap().len(), 1);
    assert_eq!(
        model.share_image(&key, Kind::Original)?.as_deref(),
        Some(bytes)
    );
    assert!(model.share_image(&key, Kind::Thumbnail)?.is_none());
    model.action("retract", json!({"id":key.post}))?;
    model.durable.execute_batch("DROP TRIGGER fail_thumbnail")?;
    let wire = sent(model.action("send", data.clone())?).pop().unwrap();
    let Packet::Item(record) = serde_json::from_slice(&wire)? else {
        unreachable!()
    };
    let id = record.id(&room);
    let key = BlobKey {
        room: room.clone(),
        post: id.clone(),
        image: Image::from_bytes(bytes)?,
    };
    assert_eq!(
        model.share_image(&key, Kind::Original)?.as_deref(),
        Some(bytes)
    );
    let preview_wire = model
        .share_image(&key, Kind::Thumbnail)?
        .context("missing local preview")?;
    let preview = crate::thumbnail::Preview::verified(&preview_wire, &key, &record.author)
        .context("invalid local preview")?;
    assert!(!model.state()?.to_string().contains(&preview.data));
    assert!(!std::str::from_utf8(&wire)?.contains(&preview.data));
    drop(model);

    let mut model = public_model(dir.path())?;
    model.action("join", json!({"id":room}))?;
    let ImageRequest::Ready(image) = model.image(&id)? else {
        panic!("attachment missing after restart")
    };
    assert_eq!(image.bytes()?, bytes);
    let ImageRequest::Ready(thumbnail) = model.thumbnail_request(&json!({"id":id}))? else {
        panic!("preview missing after restart")
    };
    assert_eq!(thumbnail.mime, "image/jpeg");
    assert_eq!(thumbnail.data, preview.data);
    model.action("retract", json!({"id":id}))?;
    assert!(model.share_image(&key, Kind::Original)?.is_none());
    assert!(model.share_image(&key, Kind::Thumbnail)?.is_none());
    assert_eq!(
        model
            .durable
            .query_row("SELECT count(*) FROM attachments", [], |r| r
                .get::<_, i64>(0))?,
        0
    );
    assert_eq!(
        model
            .durable
            .query_row("SELECT count(*) FROM thumbnails", [], |r| r
                .get::<_, i64>(0))?,
        0
    );

    let room = enter(&mut model, "live images", false)?;
    let wire = sent(model.action("send", data)?).pop().unwrap();
    let Packet::Item(record) = serde_json::from_slice(&wire)? else {
        unreachable!()
    };
    let key = BlobKey {
        room: room.clone(),
        post: record.id(&room),
        image: Image::from_bytes(bytes)?,
    };
    assert_eq!(
        model.share_image(&key, Kind::Original)?.as_deref(),
        Some(bytes)
    );
    assert!(model.share_image(&key, Kind::Thumbnail)?.is_some());
    assert_eq!(
        model
            .durable
            .query_row("SELECT count(*) FROM attachments", [], |r| r
                .get::<_, i64>(0))?,
        0
    );
    assert_eq!(
        model
            .volatile
            .query_row("SELECT count(*) FROM attachments", [], |r| r
                .get::<_, i64>(0))?,
        1
    );
    assert_eq!(
        model
            .durable
            .query_row("SELECT count(*) FROM thumbnails", [], |r| r
                .get::<_, i64>(0))?,
        0
    );
    assert_eq!(
        model
            .volatile
            .query_row("SELECT count(*) FROM thumbnails", [], |r| r
                .get::<_, i64>(0))?,
        1
    );
    model.action("leave", Value::Null)?;
    assert!(model.share_image(&key, Kind::Original)?.is_none());
    assert!(model.share_image(&key, Kind::Thumbnail)?.is_none());
    drop(model);
    let model = public_model(dir.path())?;
    assert!(model.share_image(&key, Kind::Original)?.is_none());
    assert!(model.share_image(&key, Kind::Thumbnail)?.is_none());
    Ok(())
}

#[test]
fn keep_metadata_allows_an_attachment_without_a_preview() -> Result<()> {
    use crate::blob::Kind;
    use crate::protocol::UploadImage;

    let dir = tempdir()?;
    let mut model = public_model(dir.path())?;
    enter(&mut model, "undecodable image", true)?;
    // Explicit preservation still uses the original header validation.
    let original = b"GIF89a\x01\x00\x01\x00";
    let upload = UploadImage::from_bytes(original)?;
    model.action(
        "send",
        json!({"text":"attachment","rich":{"image":{
            "mime": upload.mime, "data": upload.data, "keep_metadata": true,
        }}}),
    )?;
    let state = model.state()?;
    let id = state["messages"][0]["id"].as_str().unwrap();
    let ImageRequest::FetchThumbnail(key, _) = model.thumbnail_request(&json!({"id":id}))? else {
        panic!("original cannot be decoded to a preview");
    };
    assert!(model.share_image(&key, Kind::Thumbnail)?.is_none());
    let ImageRequest::Ready(image) = model.image(id)? else {
        panic!("original attachment should still be available");
    };
    assert_eq!(image.bytes()?, original.as_slice());
    Ok(())
}

#[test]
fn invite_requires_a_connected_relay_and_the_current_subscription() -> Result<()> {
    let dir = tempdir()?;
    let mut m = public_model(dir.path())?;
    let room = enter(&mut m, "本棚", false)?;
    assert!(m.state()?["invite"].is_null());
    let peer = "01".repeat(32);
    let relay = "https://relay.example.org/";
    m.event(Event::InviteEndpoint(Some((peer.clone(), relay.into()))))?;
    m.event(Event::Subscribed("ab".repeat(32)))?;
    assert!(m.state()?["invite"].is_null());
    m.event(Event::Subscribed(room.clone()))?;
    assert_eq!(
        m.state()?["invite"],
        json!({
            "v": 1, "room": room, "name": "本棚", "history": false, "peer": peer, "relay": relay
        })
    );
    let other = enter(&mut m, "本棚", true)?;
    assert!(m.state()?["invite"].is_null());
    m.event(Event::Subscribed(other.clone()))?;
    assert_eq!(m.state()?["invite"]["room"], other);
    m.event(Event::InviteEndpoint(None))?;
    assert!(m.state()?["invite"].is_null());
    m.action("leave", Value::Null)?;
    m.event(Event::InviteEndpoint(Some((peer, relay.into()))))?;
    assert!(m.state()?["invite"].is_null());
    Ok(())
}

#[test]
fn lobby_invite_needs_only_a_live_public_relay() -> Result<()> {
    let dir = tempdir()?;
    let mut model = public_model(dir.path())?;
    assert!(model.state()?["veranda"].is_null());
    assert!(model.state()?["lobby_invite"].is_null());
    let peer = "01".repeat(32);
    let relay = "https://relay.example.org/";
    let expected = json!({"v": 1, "kind": "lobby", "peer": peer, "relay": relay});
    model.event(Event::InviteEndpoint(Some((peer, relay.into()))))?;
    assert!(model.state()?["room"].is_null());
    assert!(model.state()?["invite"].is_null());
    assert_eq!(model.state()?["lobby_invite"], expected);
    let id = enter(&mut model, "本棚", false)?;
    model.event(Event::Subscribed(id))?;
    assert_eq!(model.state()?["lobby_invite"], expected);
    model.action("leave", Value::Null)?;
    assert!(model.state()?["invite"].is_null());
    assert_eq!(model.state()?["lobby_invite"], expected);
    model.event(Event::InviteEndpoint(None))?;
    assert!(model.state()?["lobby_invite"].is_null());
    Ok(())
}

#[tokio::test]
async fn transport_failure_invalidates_even_an_already_issued_invite() -> Result<()> {
    use tokio::sync::{mpsc, oneshot};

    let dir = tempdir()?;
    let key = "6b".repeat(32);
    let mut model = Model::open(
        dir.path(),
        vec![],
        Scope::from_key_hex(&key)?,
        Some("本の縁側".into()),
        None,
        History::default(),
        Language::En,
    )?;
    let id = enter(&mut model, "本棚", true)?;
    model.event(Event::Subscribed(id))?;
    model.event(Event::InviteEndpoint(Some((
        "01".repeat(32),
        "https://relay.example.org/".into(),
    ))))?;
    assert!(model.state()?["invite"].is_object());
    assert!(model.state()?["lobby_invite"].is_object());

    let (commands, network) = mpsc::channel(1);
    let (events, net_events) = mpsc::channel(1);
    drop((network, events));
    let (send, jobs) = mpsc::channel(1);
    let (reply, response) = oneshot::channel();
    assert!(
        send.try_send(crate::RequestJob::Editor {
            op: "state".into(),
            data: Value::Null,
            reply,
        })
        .is_ok()
    );
    drop(send);
    crate::worker(
        model,
        "https://site.example.org/".into(),
        jobs,
        commands,
        net_events,
        mpsc::channel(1).1,
        mpsc::channel(1).0,
    )
    .await;
    let state = response.await??;
    assert!(state["invite"].is_null());
    assert!(state["lobby_invite"].is_null());
    assert!(!state.to_string().contains(&key));
    Ok(())
}

#[test]
fn invite_urls_never_embed_credentials_or_direct_peer_addresses() -> Result<()> {
    use crate::{invite_base, protocol::public_relay};

    assert!(public_relay(&url::Url::parse(
        "https://relay.example.org./"
    )?));
    for invalid in [
        "http://relay.example.org/",
        "https://127.0.0.1/",
        "https://[::1]/",
        "https://localhost/",
        "https://router.home.arpa./",
        "https://relay.local/",
        "https://user:secret@relay.example.org/",
        "https://relay.example.org/?token=x",
        "https://relay.example.org/#token=x",
        "https://relay.example.org/private",
    ] {
        assert!(!public_relay(&url::Url::parse(invalid)?), "{invalid}");
    }
    for valid in ["https://static.example.org/chat/", "http://127.0.0.1:1234/"] {
        assert_eq!(invite_base(valid)?, valid);
    }
    for invalid in [
        "http://public.example.org/",
        "javascript:alert(1)",
        "https://secret@static.example.org/",
        "https://static.example.org/?token=x",
        "https://static.example.org/#token=x",
    ] {
        assert!(invite_base(invalid).is_err(), "{invalid}");
    }
    Ok(())
}

#[test]
fn room_counts_follow_signed_live_notices_and_the_open_room() -> Result<()> {
    let dir = tempdir()?;
    let mut model = public_model(dir.path())?;
    let (room, owner) = model.scope.create_room("retained", true)?;
    let other = model.scope.default_rooms().remove(0);
    let first = notice_signer();
    let second = iroh::SecretKey::from_bytes(&[18; 32]).public();
    let holder = iroh::SecretKey::from_bytes(&[19; 32]).public();
    let counts = |model: &Model, time| -> Result<[u64; 2]> {
        let (rows, _) = model.known_rooms(time)?;
        Ok([&room, &other].map(|room| {
            rows.iter().find(|r| r["id"] == room.id).unwrap()["confirmed_devices"]
                .as_u64()
                .unwrap()
        }))
    };

    model.receive_notice(room.clone(), 100, 100_000, None)?;
    assert_eq!(counts(&model, 100_000)?, [0, 0]);
    model.receive_notice(room.clone(), 100, 110_000, Some(first))?;
    assert_eq!(counts(&model, 110_000)?, [1, 0]);
    let renamed = model.scope.revise_room(&room, &owner, "renamed", false)?;
    model.event(Event::Metadata(renamed))?;
    assert_eq!(model.listings[&room.id].room.name, "renamed");
    assert_eq!(counts(&model, 110_000)?, [1, 0]);
    for (signer, stamp, received) in [
        (first, 100, 111_000),
        (first, 99, 112_000),
        (holder, 116, 114_000),
        (second, 105, 115_000),
        (holder, 116, 115_000),
    ] {
        model.receive_notice(room.clone(), stamp, received, Some(signer))?;
    }
    assert_eq!(counts(&model, 115_999)?, [2, 0]);
    assert_eq!(counts(&model, 116_000)?, [3, 0]);
    model.action("join", json!({"id":room.id}))?;
    assert_eq!(counts(&model, 189_999)?, [4, 0]);
    model.action("join", json!({"id":other.id}))?;
    assert_eq!(counts(&model, 189_999)?, [3, 1]);
    model.action("leave", Value::Null)?;
    assert_eq!(counts(&model, 189_999)?, [3, 0]);
    assert_eq!(counts(&model, 190_000)?, [2, 0]);
    assert_eq!(counts(&model, 195_000)?, [1, 0]);
    assert_eq!(counts(&model, 203_999)?, [1, 0]);
    assert_eq!(counts(&model, 204_000)?, [0, 0]);
    Ok(())
}

#[test]
fn skewed_notice_does_not_keep_a_discovered_room_after_its_deadline() -> Result<()> {
    let dir = tempdir()?;
    let mut model = public_model(dir.path())?;
    let room = model.scope.room("temporary", false)?;
    model.receive_notice(room.clone(), 200, 100_000, Some(notice_signer()))?;
    let (rows, _) = model.known_rooms(189_999)?;
    assert_eq!(
        rows.iter().find(|row| row["id"] == room.id).unwrap()["confirmed_devices"],
        0
    );
    model.tick_at(190_000)?;
    let (rows, _) = model.known_rooms(190_000)?;
    assert!(!rows.iter().any(|row| row["id"] == room.id));
    Ok(())
}

#[test]
fn room_counts_exclude_live_notices_received_while_blocked() -> Result<()> {
    let dir = tempdir()?;
    let mut model = public_model(dir.path())?;
    let second = iroh::SecretKey::from_bytes(&[18; 32]).public();
    for room in [
        model.scope.create_room("retained", true)?.0,
        model.scope.room("live only", false)?,
    ] {
        let count_at = |model: &Model, time| -> Result<u64> {
            let (rows, _) = model.known_rooms(time)?;
            let row = rows.iter().find(|r| r["id"] == room.id).unwrap();
            Ok(row["confirmed_devices"].as_u64().unwrap())
        };
        model.receive_notice(room.clone(), 100, 100_000, Some(notice_signer()))?;
        model.room_pref(&room.id, "block", None)?;
        model.receive_notice(room.clone(), 110, 110_000, Some(second))?;
        model.receive_notice(room.clone(), 110, 110_000, Some(notice_signer()))?;
        model.room_pref(&room.id, "show", None)?;
        assert_eq!(count_at(&model, 110_000)?, 1);
        assert_eq!(count_at(&model, 190_000)?, 0);

        model.receive_notice(room.clone(), 190, 190_000, Some(second))?;
        assert_eq!(count_at(&model, 190_000)?, 1);
    }
    Ok(())
}

#[test]
fn history_policy_is_part_of_immutable_advertised_identity() -> Result<()> {
    let dir = tempdir()?;
    let mut m = public_model(dir.path())?;
    assert_eq!(m.state()?["rooms"].as_array().unwrap().len(), 3);
    let r = Room::new("本棚", true)?;
    let ephemeral = Room::new("本棚", false)?;
    assert_ne!(r.id, ephemeral.id);
    let seconds = (now() / 1000) as u64;
    m.event(Event::Lobby(r.clone(), notice_signer(), seconds - 100))?;
    assert!(!m.listings.contains_key(&r.id));
    m.event(Event::Lobby(r.clone(), notice_signer(), seconds))?;
    assert!(m.listings[&r.id].room.history);
    assert_eq!(enter(&mut m, " #本棚 ", true)?, r.id);
    assert_eq!(enter(&mut m, "本棚", false)?, ephemeral.id);
    drop(m);
    let mut offline = public_model(dir.path())?;
    offline.action("join", json!({"id": r.id}))?;
    assert!(offline.action("join", json!({"id": ephemeral.id})).is_err());
    Ok(())
}

#[test]
fn proofs_bind_room_body_author_and_original_expiry() -> Result<()> {
    let key = SigningKey::from_bytes(&[7; 32]);
    let other = SigningKey::from_bytes(&[9; 32]);
    let room = Room::new("a", true)?;
    let mut r = Record::new(&key, &room.id, WINDOW, "first")?;
    let id = r.id(&room.id);
    assert!(r.verified(&room.id, 0, WINDOW));
    assert!(!r.verified("different room", 0, WINDOW));
    assert!(!r.verified(&room.id, WINDOW, 2 * WINDOW));
    assert!(!r.verified(&room.id, 0, WINDOW - SKEW - 1));
    let Body::Message { text, .. } = &mut r.body else {
        unreachable!()
    };
    text.push('!');
    assert!(!r.verified(&room.id, 0, WINDOW));
    assert!(r.erase(&other, &room.id).is_err());
    r.erase(&key, &room.id)?;
    assert_eq!(id, r.id(&room.id));
    assert!(r.verified(&room.id, 0, 2 * WINDOW));
    assert!(!r.verified(&room.id, WINDOW, 2 * WINDOW));
    let original_author = r.author.clone();
    r.author = hex::encode(other.verifying_key().to_bytes());
    assert!(!r.verified(&room.id, 0, WINDOW));
    assert_ne!(r.id(&room.id), id);
    r.author = original_author;
    r.stamp += 1;
    assert!(!r.verified(&room.id, 0, WINDOW));
    Ok(())
}

#[test]
fn withdrawal_precedes_post_and_survives_restart_and_replay() -> Result<()> {
    let da = tempdir()?;
    let db = tempdir()?;
    let mut a = public_model(da.path())?;
    let mut b = public_model(db.path())?;
    let room = enter(&mut a, "proof", true)?;
    enter(&mut b, "proof", true)?;
    let original = sent(a.action("send", json!({"text": "should-not-survive"}))?)
        .pop()
        .unwrap();
    let id = a.state()?["messages"][0]["id"].clone();
    let mark = sent(a.action("retract", json!({"id": id}))?).pop().unwrap();
    b.event(Event::Room(room.clone(), mark))?;
    b.event(Event::Room(room.clone(), original.clone()))?;
    assert_eq!(b.state()?["messages"], json!([]));
    drop(b);
    let mut b = public_model(db.path())?;
    b.action("join", json!({"id": room}))?;
    b.event(Event::Room(room, original))?;
    assert_eq!(b.state()?["messages"], json!([]));
    let disk = std::fs::read(da.path().join("history.sqlite3"))?;
    assert!(
        !disk
            .windows(b"should-not-survive".len())
            .any(|s| s == b"should-not-survive")
    );
    Ok(())
}

#[test]
fn stale_dashboard_room_cannot_send_or_leave_another_room() -> Result<()> {
    let dir = tempdir()?;
    let mut model = public_model(dir.path())?;
    let previous = enter(&mut model, "First room", false)?;
    let current = enter(&mut model, "Current room", false)?;

    assert!(
        model
            .action("send", json!({"room": previous, "text": "Stale draft"}))
            .is_err()
    );
    assert!(model.action("leave", json!({"room": previous})).is_err());
    let state = model.state()?;
    assert_eq!(state["room"], current);
    assert_eq!(state["messages"], json!([]));

    model.action("send", json!({"room": current, "text": "Current draft"}))?;
    assert_eq!(model.state()?["messages"][0]["text"], "Current draft");
    model.action("leave", json!({"room": current}))?;
    assert_eq!(model.state()?["room"], Value::Null);
    Ok(())
}

#[test]
fn ephemeral_chat_never_writes_to_profile_or_sends_history() -> Result<()> {
    let dir = tempdir()?;
    let mut m = public_model(dir.path())?;
    m.session = [12; 32];
    let id = enter(&mut m, "ephemeral-only", false)?;
    let cmds = m.action("send", json!({"text":"ram-only-marker"}))?;
    let original = sent(cmds).pop().unwrap();
    let author = m.joined.as_ref().unwrap().author.clone();
    assert_eq!(m.state()?["messages"][0]["author"], "Anonymous");
    // Live rooms reconcile avatars, but must never offer retained chat bodies.
    let ready = sent(m.event(Event::Ready(id.clone()))?);
    assert_eq!(ready, [Packet::Hello.encode()?]);
    assert!(
        m.event(Event::Room(id.clone(), Packet::Hello.encode()?))?
            .is_empty()
    );
    let known = m.state()?["messages"][0]["id"].as_str().unwrap().to_owned();
    let req = Packet::Need(vec![(known.clone(), false)]).encode()?;
    assert!(m.event(Event::Room(id.clone(), req))?.is_empty());
    let offer = Packet::Offer(vec![("42".repeat(32), false, now())]).encode()?;
    assert!(m.event(Event::Room(id.clone(), offer))?.is_empty());
    m.action("retract", json!({"id":known}))?;
    m.action("send", json!({"text":"not-withdrawn-either"}))?;
    m.action("leave", json!({}))?;
    enter(&mut m, "ephemeral-only", false)?;
    m.event(Event::Room(id, original))?;
    let state = m.state()?;
    let messages = state["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["text"], "not-withdrawn-either");
    assert_eq!(messages[0]["retractable"], true);
    enter(&mut m, "other-ephemeral", false)?;
    m.action("send", json!({"text":"same anonymous user"}))?;
    assert_ne!(author, m.joined.as_ref().unwrap().author);
    assert_eq!(m.state()?["messages"][0]["author"], "Anonymous");
    drop(m);
    let mut reopened = public_model(dir.path())?;
    enter(&mut reopened, "ephemeral-only", false)?;
    assert_eq!(reopened.state()?["messages"], json!([]));
    for file in std::fs::read_dir(dir.path())? {
        let bytes = std::fs::read(file?.path())?;
        for needle in [&b"ram-only-marker"[..], b"ephemeral-only"] {
            assert!(!bytes.windows(needle.len()).any(|s| s == needle));
        }
    }
    Ok(())
}

#[test]
fn sync_requests_only_missing_records_and_gives_withdrawals_precedence() -> Result<()> {
    let da = tempdir()?;
    let db = tempdir()?;
    let mut a = public_model(da.path())?;
    let mut b = public_model(db.path())?;
    let room = enter(&mut a, "sync", true)?;
    enter(&mut b, "sync", true)?;
    let known = sent(a.action("send", json!({"text":"known"}))?)
        .pop()
        .unwrap();
    b.event(Event::Room(room.clone(), known))?;
    let id = b.state()?["messages"][0]["id"].clone();
    assert!(b.action("retract", json!({"id":id})).is_err());
    a.action("retract", json!({"id":id}))?;
    let shared = sent(a.action("send", json!({"text":"shared"}))?)
        .pop()
        .unwrap();
    b.event(Event::Room(room.clone(), shared))?;
    a.action("send", json!({"text":"missing"}))?;
    let ready = a.event(Event::Ready(room.clone()))?;
    assert_eq!(settle(&mut a, &mut b, &room, ready)?.len(), 2);
    // Once they agree, a digest gets no reply at all.
    let digests = sent(b.digest_room(&room, now())?);
    assert_eq!(digests.len(), 1);
    assert!(
        a.event(Event::Room(room.clone(), digests[0].clone()))?
            .is_empty()
    );
    let state = b.state()?;
    let messages = state["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert!(messages.iter().all(|m| m["mine"] == false && m["id"] != id));
    assert_eq!(messages[0]["author"], messages[1]["author"]);
    Ok(())
}

#[test]
fn retained_posts_are_trimmed_by_time_then_id_without_evicting_withdrawals() -> Result<()> {
    let dir = tempdir()?;
    let mut m = public_model(dir.path())?;
    let room = enter(&mut m, "bounded", true)?;
    // Only this disposable fixture omits fsync; it exercises a full retention window.
    m.durable.execute_batch("PRAGMA synchronous=OFF")?;
    let base = now() - (POSTS as i64 + 1) * 30_000;
    let key = SigningKey::from_bytes(&[10; 32]);
    let original = Record::new(&key, &room, base, "deleted")?;
    let original = Packet::Item(original).encode()?;
    let Packet::Item(mut mark) = serde_json::from_slice(&original)? else {
        unreachable!()
    };
    mark.erase(&key, &room)?;
    m.event(Event::Room(room.clone(), Packet::Item(mark).encode()?))?;
    for i in 0..=POSTS {
        let post = Record::new(&key, &room, base + (i as i64 + 1) * 30_000, &i.to_string())?;
        m.event(Event::Room(room.clone(), Packet::Item(post).encode()?))?;
    }
    let mut watch = m.peer_command(
        crate::cli_peer::Operation::Watch { room: room.clone() },
        &mut VecDeque::new(),
    )?;
    let events = &mut watch.events.as_mut().unwrap().messages;
    let old = Packet::Item(Record::new(&key, &room, base, "too old")?).encode()?;
    for _ in 0..2 {
        m.event(Event::Room(room.clone(), old.clone()))?;
        assert!(matches!(
            events.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
    }
    m.event(Event::Room(room.clone(), original))?;
    assert_eq!(m.joined.as_ref().unwrap().visible.len(), POSTS);
    assert_eq!(m.state()?["messages"][0]["text"], "1");
    let counts: (i64, i64) =
        m.durable
            .query_row("SELECT count(*),sum(dead) FROM records", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
    assert_eq!(counts, (POSTS as i64 + 1, 1));
    assert!(m.action("send", json!({"text": "x".repeat(1025)})).is_err());
    let worst = sent(m.action("send", json!({"text": "\"".repeat(1024)}))?);
    let event = events.try_recv()?;
    assert_eq!(event["type"], "message");
    assert_eq!(event["message"]["text"], "\"".repeat(1024));
    assert!(worst[0].len() <= FRAME);
    assert!(m.event(Event::Room(room, vec![0; FRAME + 1]))?.is_empty());
    // Age every stored row out to exercise the global (not only current room) cleanup path.
    m.action("leave", json!({}))?;
    m.durable
        .execute("UPDATE records SET stamp=?1", [base - WINDOW])?;
    m.tick()?;
    assert_eq!(
        m.durable
            .query_row("SELECT count(*) FROM records", [], |r| r.get::<_, i64>(0))?,
        0
    );
    Ok(())
}

#[test]
fn private_invites_expose_the_key_only_while_the_endpoint_is_live() -> Result<()> {
    let dir = tempdir()?;
    let name = "yukimemi さん家の縁側";
    let key = "19".repeat(32);
    let scope = Scope::from_key_hex(&key)?;
    let mut model = Model::open(
        dir.path(),
        vec![],
        scope,
        Some(name.into()),
        Some(named(true)),
        History::default(),
        Language::En,
    )?;
    assert_eq!(model.state()?["veranda"], name);
    assert!(!model.state()?.to_string().contains(&key));
    let peer = "01".repeat(32);
    let relay = "https://relay.example.org/";
    model.event(Event::InviteEndpoint(Some((peer.clone(), relay.into()))))?;
    let lobby =
        json!({"v": 2, "kind": "lobby", "peer": peer, "relay": relay, "veranda": name, "key": key});
    assert_eq!(model.state()?["lobby_invite"], lobby);
    let room = enter(&mut model, "読書", false)?;
    assert!(model.state()?["invite"].is_null());
    model.event(Event::Subscribed(room.clone()))?;
    assert_eq!(
        model.state()?["invite"],
        json!({"v": 2, "room": room, "name": "読書", "history": false,
            "peer": peer, "relay": relay, "veranda": name, "key": key})
    );
    model.action("leave", Value::Null)?;
    assert!(model.state()?["invite"].is_null());
    assert_eq!(model.state()?["lobby_invite"], lobby);
    model.event(Event::InviteEndpoint(None))?;
    assert!(!model.state()?.to_string().contains(&key));
    Ok(())
}

#[test]
fn private_favorites_defaults_and_adverts_use_scoped_room_ids() -> Result<()> {
    let dir = tempdir()?;
    let scope = Scope::from_key_hex(&"1a".repeat(32))?;
    let public = Room::new("読書", true)?;
    let favorite = scope.room(&public.name, public.history)?;
    let mut model = Model::open(
        dir.path(),
        vec![public.clone(), public.clone()],
        scope.clone(),
        Some("縁側".into()),
        None,
        History::default(),
        Language::En,
    )?;
    assert_eq!(model.favorites, [favorite.id.as_str()]);
    assert_eq!(model.state()?["rooms"].as_array().unwrap().len(), 1);
    assert_eq!(model.state()?["rooms"][0]["id"], favorite.id);
    for (name, _, history) in DEFAULTS {
        assert!(!model.listings.contains_key(&scope.room(name, history)?.id));
        assert!(!model.listings.contains_key(&Room::new(name, history)?.id));
    }
    let stamp = (now() / 1000) as u64;
    model.event(Event::Lobby(public.clone(), notice_signer(), stamp))?;
    assert!(model.action("join", json!({"id": public.id})).is_err());
    model.action("join", json!({"id": favorite.id}))?;
    assert_eq!(model.state()?["room"], favorite.id);
    let stranger = Scope::from_key_hex(&"2b".repeat(32))?.room("庭", false)?;
    model.event(Event::Lobby(stranger.clone(), notice_signer(), stamp))?;
    assert!(model.action("join", json!({"id": stranger.id})).is_err());
    let local = scope.room("庭", false)?;
    model.event(Event::Lobby(local.clone(), notice_signer(), stamp))?;
    model.action("join", json!({"id": local.id}))?;
    assert_eq!(model.state()?["room"], local.id);
    Ok(())
}

#[test]
fn private_veranda_starts_empty_across_reopen_while_public_keeps_defaults() -> Result<()> {
    let dir = tempdir()?;
    let mut public = public_model(dir.path())?;
    let public_rooms = public.state()?["rooms"].as_array().unwrap().clone();
    assert_eq!(public_rooms.len(), DEFAULTS.len());
    for (name, _, history) in DEFAULTS {
        let expected = Room::new(name, history)?;
        assert!(
            public_rooms
                .iter()
                .any(|r| r["id"] == expected.id && r["name"] == name && r["history"] == history)
        );
    }

    let scope = Scope::from_key_hex(&"51".repeat(32))?;
    for _ in 0..2 {
        let mut private = Model::open(
            dir.path(),
            vec![],
            scope.clone(),
            Some("空き縁側".into()),
            None,
            History::default(),
            Language::En,
        )?;
        let state = private.state()?;
        assert_eq!(state["rooms"], json!([]));
        assert_eq!(state["hidden_rooms"], json!([]));
        assert!(state["room"].is_null());
        private.event(Event::InviteEndpoint(Some((
            "01".repeat(32),
            "https://relay.example.org/".into(),
        ))))?;
        let state = private.state()?;
        assert_eq!(state["lobby_invite"]["v"], 2);
        assert_eq!(state["lobby_invite"]["kind"], "lobby");
        assert!(state["invite"].is_null());
    }
    Ok(())
}

#[test]
fn private_legacy_migration_restores_only_used_or_configured_defaults_without_forging_ownership()
-> Result<()> {
    let dir = tempdir()?;
    let scope = Scope::from_key_hex(&"62".repeat(32))?;
    let lounge = scope.room("雑談", true)?;
    let focus = scope.room("もくもく", false)?;
    let questions = scope.room("質問", true)?;
    let custom = scope.room("本棚", true)?;
    let time = now();
    let author = SigningKey::from_bytes(&[11; 32]);

    let post = Record::new(&author, &questions.id, time - 60_000, "既存の会話")?;
    let post_id = post.id(&questions.id);
    let post_wire = Packet::Item(post).encode()?;
    let mut receipt = Record::new(&author, &lounge.id, time - 60_000, "取り消し済み")?;
    receipt.erase(&author, &lounge.id)?;
    let receipt_id = receipt.id(&lounge.id);
    let receipt_wire = Packet::Item(receipt).encode()?;

    // Seed an existing pre-migration private veranda database:
    // - `rooms` has an unused `雑談` row (removed below when testing receipt-only rescue)
    // - `records` has an unexpired post in `質問` even without a `rooms` row
    // - `rooms` has a legacy custom room `本棚`
    // - `room_prefs` has an alias on live-only `もくもく`
    {
        let model = Model::open(
            dir.path(),
            vec![],
            scope.clone(),
            Some("移行テスト".into()),
            None,
            History::default(),
            Language::En,
        )?;
        model.durable.execute(
            "INSERT INTO rooms(id,name,touched) VALUES(?1,?2,?3)",
            params![lounge.id, lounge.name, time],
        )?;
        model.durable.execute(
            "INSERT INTO rooms(id,name,touched) VALUES(?1,?2,?3)",
            params![custom.id, custom.name, time],
        )?;
        model.durable.execute(
            "INSERT INTO records(room,id,stamp,dead,packet,local_withdrawal) VALUES(?1,?2,?3,0,?4,NULL)",
            params![questions.id, post_id, time - 60_000, post_wire],
        )?;
        model.durable.execute(
            "INSERT INTO room_prefs(id,name,history,alias,visibility) VALUES(?1,?2,?3,?4,'normal')",
            params![focus.id, focus.name, focus.history, "作業部屋"],
        )?;
    }

    // Reopen: unused `雑談` (bare `rooms` row, no records) is NOT restored;
    // `質問` (saved post, no `rooms` row), `本棚` (legacy custom), and `もくもく` (alias pref) ARE.
    let mut migrated = Model::open(
        dir.path(),
        vec![],
        scope.clone(),
        Some("移行テスト".into()),
        None,
        History::default(),
        Language::En,
    )?;
    let state = migrated.state()?;
    let rooms = state["rooms"].as_array().unwrap();
    assert!(!rooms.iter().any(|r| r["id"] == lounge.id));
    let q_row = rooms.iter().find(|r| r["id"] == questions.id).unwrap();
    assert_eq!(q_row["name"], "質問");
    assert_eq!(q_row["managed"], false);
    assert_eq!(q_row["owned"], false);
    assert!(rooms.iter().any(|r| r["id"] == custom.id));
    let focus_row = rooms.iter().find(|r| r["id"] == focus.id).unwrap();
    assert_eq!(focus_row["alias"], "作業部屋");

    // Existing saved history remains readable; ownership is never forged.
    migrated.action("join", json!({"id": questions.id}))?;
    assert_eq!(migrated.state()?["messages"][0]["text"], "既存の会話");
    assert!(
        migrated
            .action("rename", json!({"id": questions.id, "name": "改名"}))
            .is_err()
    );
    assert!(
        migrated
            .action("close", json!({"id": questions.id}))
            .is_err()
    );

    // An unexpired withdrawal receipt alone also rescues `雑談` even without a `rooms` row.
    migrated
        .durable
        .execute("DELETE FROM rooms WHERE id=?1", [&lounge.id])?;
    migrated.durable.execute(
        "INSERT INTO records(room,id,stamp,dead,packet,local_withdrawal) VALUES(?1,?2,?3,1,?4,NULL)",
        params![lounge.id, receipt_id, time - 60_000, receipt_wire],
    )?;
    drop(migrated);

    let mut with_receipt = Model::open(
        dir.path(),
        vec![],
        scope.clone(),
        Some("移行テスト".into()),
        None,
        History::default(),
        Language::En,
    )?;
    assert!(
        with_receipt.state()?["rooms"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == lounge.id)
    );

    // Once records expire past the retention window, the legacy default is no longer restored.
    with_receipt.durable.execute(
        "UPDATE records SET stamp=?1 WHERE room=?2",
        params![time - WINDOW - 1000, lounge.id],
    )?;
    drop(with_receipt);

    let mut expired = Model::open(
        dir.path(),
        vec![],
        scope,
        Some("移行テスト".into()),
        None,
        History::default(),
        Language::En,
    )?;
    assert!(
        !expired.state()?["rooms"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == lounge.id)
    );
    Ok(())
}

#[test]
fn private_legacy_default_advert_is_temporary_and_signed_namesake_is_independent() -> Result<()> {
    let dir = tempdir()?;
    let scope = Scope::from_key_hex(&"73".repeat(32))?;
    let legacy = scope.room("雑談", true)?;
    let mut model = Model::open(
        dir.path(),
        vec![],
        scope.clone(),
        Some("互換テスト".into()),
        None,
        History::default(),
        Language::En,
    )?;
    assert_eq!(model.state()?["rooms"], json!([]));

    // Stale presence for a legacy default is ignored.
    let seconds = (now() / 1000) as u64;
    model.event(Event::Lobby(
        legacy.clone(),
        notice_signer(),
        seconds - (PRESENCE / 1000) as u64 - 5,
    ))?;
    assert_eq!(model.state()?["rooms"], json!([]));

    // Fresh presence from an older peer occupying legacy `雑談` shows it temporarily.
    model.event(Event::Lobby(legacy.clone(), notice_signer(), seconds))?;
    let rooms = model.state()?["rooms"].as_array().unwrap().clone();
    assert_eq!(rooms.len(), 1);
    assert_eq!(rooms[0]["id"], legacy.id);
    assert_eq!(rooms[0]["confirmed_devices"], 1);
    assert_eq!(rooms[0]["managed"], false);
    assert!(!model.listings[&legacy.id].pinned);

    // Once presence expires, it disappears without persisting.
    model.tick_at(seconds as i64 * 1000 + PRESENCE)?;
    assert_eq!(model.state()?["rooms"], json!([]));

    // Reopening also remains empty because the advert never wrote to disk.
    drop(model);
    let mut reopened = Model::open(
        dir.path(),
        vec![],
        scope.clone(),
        Some("互換テスト".into()),
        None,
        History::default(),
        Language::En,
    )?;
    assert_eq!(reopened.state()?["rooms"], json!([]));

    // Creating a signed room with the same name/policy is independent of the legacy default.
    reopened.action("rooms", json!({"name": "雑談", "history": true}))?;
    let signed = reopened.joined.as_ref().unwrap().room.clone();
    assert_ne!(signed.id, legacy.id);
    assert!(signed.owner.is_some());
    reopened.action("rename", json!({"id": signed.id, "name": "新しい雑談"}))?;
    assert_eq!(reopened.joined.as_ref().unwrap().room.name, "新しい雑談");
    reopened.action("close", json!({"id": signed.id}))?;
    assert_eq!(reopened.state()?["rooms"], json!([]));
    Ok(())
}

#[test]
fn shared_data_dir_keeps_each_verandas_history_and_sync_separate() -> Result<()> {
    let dir = tempdir()?;
    let groups = [
        (Scope::Public, None, "public"),
        (
            Scope::from_key_hex(&"3c".repeat(32))?,
            Some("縁側"),
            "first",
        ),
        (
            Scope::from_key_hex(&"4d".repeat(32))?,
            Some("縁側"),
            "second",
        ),
    ];
    let mut records = Vec::new();
    for (scope, name, text) in &groups {
        let mut model = Model::open(
            dir.path(),
            vec![],
            scope.clone(),
            name.map(String::from),
            Some(named(true)),
            History::default(),
            Language::En,
        )?;
        let room = enter(&mut model, "本棚", true)?;
        assert_eq!(model.state()?["messages"], json!([]));
        model.action("send", json!({"text": text}))?;
        let id = model.state()?["messages"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let author = model.state()?["messages"][0]["author"].clone();
        assert!(records.iter().all(|(_, _, other)| other != &author));
        records.push((room, id, author));
    }
    for (index, (scope, name, text)) in groups.iter().enumerate() {
        // Renaming a veranda keeps its history; the same display name with a different
        // key grants no access to it.
        let mut model = Model::open(
            dir.path(),
            vec![],
            scope.clone(),
            name.map(|_| "別の呼び名".into()),
            Some(named(true)),
            History::default(),
            Language::En,
        )?;
        let (room, own_id, author) = &records[index];
        model.action("join", json!({"id": room}))?;
        let state = model.state()?;
        assert_eq!(state["messages"].as_array().unwrap().len(), 1);
        assert_eq!(state["messages"][0]["text"], *text);
        assert_eq!(&state["messages"][0]["author"], author);
        assert_eq!(state["messages"][0]["mine"], true);
        let rows: i64 = model
            .durable
            .query_row("SELECT count(*) FROM records", [], |r| r.get(0))?;
        assert_eq!(rows, 1);
        for (other, (other_room, id, _)) in records.iter().enumerate() {
            if other != index {
                assert!(model.action("join", json!({"id": other_room})).is_err());
            }
            let need = Packet::Need(vec![(id.clone(), false)]).encode()?;
            let replies = sent(model.event(Event::Room(room.clone(), need))?);
            assert_eq!(replies.len(), usize::from(other == index));
        }
        let mark = sent(model.action("retract", json!({"id": own_id}))?)
            .pop()
            .unwrap();
        let Packet::Item(receipt) = serde_json::from_slice(&mark)? else {
            panic!("expected withdrawal receipt");
        };
        assert_eq!(&receipt.id(room), own_id);
        assert!(receipt.verified(room, now() - WINDOW, now()));
        assert!(receipt.dead() && receipt.display_author().is_none());
        let wire = std::str::from_utf8(&mark)?;
        assert!(!wire.contains("ゆき") && !wire.contains("\"trip\""));
        assert_eq!(model.state()?["messages"], json!([]));
        enter(&mut model, "ライブ", false)?;
        model.action("send", json!({"text": "別の部屋"}))?;
        assert_eq!(&model.state()?["messages"][0]["author"], author);
    }
    Ok(())
}

#[test]
fn identity_posts_display_for_peers_and_only_trip_creates_a_key() -> Result<()> {
    let a = tempdir()?;
    let b = tempdir()?;
    let mut peer = public_model(b.path())?;
    let mut stored = false;
    for identity in [None, Some(named(false)), Some(named(true)), None] {
        let trip = identity.as_ref().is_some_and(|i| i.profile_trip);
        let expected = if identity.is_some() {
            "ゆき"
        } else {
            "Anonymous"
        };
        let mut model = Model::open(
            a.path(),
            vec![],
            Scope::Public,
            None,
            identity,
            History::default(),
            Language::En,
        )?;
        let room = enter(&mut peer, "ライブ", false)?;
        enter(&mut model, "ライブ", false)?;
        let packet = sent(model.action("send", json!({"text": "テスト"}))?)
            .pop()
            .unwrap();
        let state = model.state()?;
        let post = &state["messages"][0];
        if trip {
            let tag = post["author"]
                .as_str()
                .unwrap()
                .strip_prefix("ゆき ◆")
                .unwrap();
            assert_eq!(tag.len(), 16);
            assert!(
                tag.bytes()
                    .all(|b| crate::protocol::TRIP_ALPHABET.contains(&b))
            );
        } else {
            assert_eq!(post["author"], expected);
        }
        assert_eq!(post["mine"], true);
        peer.event(Event::Room(room, packet))?;
        let state = peer.state()?;
        let copy = state["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == post["id"])
            .unwrap();
        assert_eq!(copy["author"], post["author"]);
        assert_eq!(copy["mine"], false);
        assert!(peer.action("retract", json!({"id": post["id"]})).is_err());
        peer.action("leave", Value::Null)?;
        stored |= trip;
        assert_eq!(model.durable.table_exists(None, "trip_key")?, stored);
    }
    Ok(())
}

#[test]
fn portable_trip_shares_the_display_not_post_ownership_or_the_profile_trip() -> Result<()> {
    let a = tempdir()?;
    let b = tempdir()?;
    let portable = crate::protocol::PortableTrip::generate()?;
    let open = |dir: &Path, use_portable: bool| {
        let identity = if use_portable {
            Identity {
                portable_key: Some(portable.signing_key(&Scope::Public)),
                ..named(false)
            }
        } else {
            named(true)
        };
        Model::open(
            dir,
            vec![],
            Scope::Public,
            None,
            Some(identity),
            History::default(),
            Language::En,
        )
    };
    let mut original = open(a.path(), false)?;
    let room = enter(&mut original, "shared", true)?;
    original.action("send", json!({"text":"before import"}))?;
    let old = original.state()?["messages"][0].clone();
    drop(original);

    let mut sender = open(a.path(), true)?;
    let mut peer = open(b.path(), true)?;
    enter(&mut sender, "shared", true)?;
    assert_eq!(sender.state()?["messages"][0], old);
    enter(&mut peer, "shared", true)?;
    let packet = sent(sender.action("send", json!({"text":"after import"}))?)
        .pop()
        .unwrap();
    let state = sender.state()?;
    let post = state["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["text"] == "after import")
        .unwrap();
    assert_ne!(post["author"], old["author"]);
    sender.action("retract", json!({"id":old["id"]}))?;
    peer.event(Event::Room(room, packet))?;
    let remote = &peer.state()?["messages"][0];
    assert_eq!(remote["author"], post["author"]);
    assert_eq!(remote["mine"], false);
    assert!(peer.action("retract", json!({"id":post["id"]})).is_err());
    peer.action("send", json!({"text":"from second profile"}))?;
    let state = peer.state()?;
    let other = state["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["mine"] == true)
        .unwrap();
    assert_eq!(other["author"], post["author"]);
    assert_ne!(other["sender_key"], post["sender_key"]);
    assert!(!peer.durable.table_exists(None, "trip_key")?);
    drop(sender);

    let mut original = open(a.path(), false)?;
    enter(&mut original, "another room", true)?;
    original.action("send", json!({"text":"after opt-out"}))?;
    assert_eq!(original.state()?["messages"][0]["author"], old["author"]);
    Ok(())
}

#[test]
fn archive_is_readable_but_never_widens_sync_or_direct_need() -> Result<()> {
    let dir = tempdir()?;
    let history = History {
        days: 60,
        posts: 2000,
    };
    let open = || {
        Model::open(
            dir.path(),
            vec![],
            Scope::Public,
            None,
            None,
            history,
            Language::En,
        )
    };
    let mut m = open()?;
    let room = enter(&mut m, "archive", true)?;
    m.durable.execute_batch("PRAGMA synchronous=OFF")?;
    let time = now();
    let key = m.joined.as_ref().unwrap().key.clone();
    // Populate the local store as if these signed posts arrived at their original times.
    // Two eligible-by-age posts have since fallen past the transfer count.
    let mut ids = Vec::new();
    let mut replay = Vec::new();
    for i in 0..POSTS + 3 {
        let stamp = if i == 0 {
            time - WINDOW - 1000
        } else {
            time - (POSTS as i64 + 3 - i as i64) * 30_000
        };
        let record = Record::new(&key, &room, stamp, &i.to_string())?;
        ids.push(record.id(&room));
        let packet = Packet::Item(record);
        let bytes = packet.encode()?;
        let Packet::Item(record) = packet else {
            unreachable!()
        };
        m.apply(record, &bytes)?;
        if i == 1 {
            replay = bytes;
        }
    }
    drop(m);
    let mut m = open()?;
    m.action("join", json!({"id": room}))?;
    m.tick()?;
    let state = m.state()?;
    assert_eq!(state["history"], json!({"days":60,"posts":2000}));
    assert_eq!(state["messages"].as_array().unwrap().len(), ids.len());
    assert_eq!(state["messages"][0]["text"], "0");
    assert_eq!(state["messages"][0]["mine"], true);
    assert_eq!(state["messages"][0]["retractable"], false);
    assert!(m.action("retract", json!({"id": ids[0]})).is_err());
    assert_eq!(state["messages"][2]["text"], "2");
    assert_eq!(state["messages"][2]["retractable"], true);

    let fresh = tempdir()?;
    let mut newcomer = public_model(fresh.path())?;
    enter(&mut newcomer, "archive", true)?;
    newcomer.durable.execute_batch("PRAGMA synchronous=OFF")?;
    let ready = m.event(Event::Ready(room.clone()))?;
    let mut shared: Vec<_> = settle(&mut m, &mut newcomer, &room, ready)?
        .iter()
        .map(|record| record.id(&room))
        .collect();
    shared.sort_unstable();
    let mut expected = ids[3..].to_vec();
    expected.sort_unstable();
    assert_eq!(shared, expected);
    let need = Packet::Need(ids[..4].iter().map(|id| (id.clone(), false)).collect());
    let replies = sent(m.event(Event::Room(room.clone(), need.encode()?))?);
    assert_eq!(replies.len(), 1);
    let Packet::Item(shared) = serde_json::from_slice(&replies[0])? else {
        panic!()
    };
    assert_eq!(shared.id(&room), ids[3]);

    // A receipt still reaches the archived body even if nobody is offering that body.
    let offer = Packet::Offer(vec![(ids[1].clone(), true, time)]).encode()?;
    let needs = sent(m.event(Event::Room(room.clone(), offer))?);
    assert!(
        matches!(serde_json::from_slice::<Packet>(&needs[0])?, Packet::Need(keys) if keys == [(ids[1].clone(), true)])
    );
    let Packet::Item(mut mark) = serde_json::from_slice(&replay)? else {
        panic!()
    };
    mark.erase(&key, &room)?;
    let receipt = Packet::Item(mark).encode()?;
    m.event(Event::Room(room.clone(), receipt.clone()))?;
    m.event(Event::Room(room.clone(), replay.clone()))?;
    assert!(
        m.state()?["messages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|v| v["id"] != ids[1])
    );
    let need = Packet::Need(vec![(ids[1].clone(), false)]).encode()?;
    assert_eq!(sent(m.event(Event::Room(room.clone(), need))?), [receipt]);
    drop(m);

    // Reopen with both settings reduced. Prune disk even before re-entering the room.
    let mut m = public_model(dir.path())?;
    let counts: (i64, i64) =
        m.durable
            .query_row("SELECT count(*),sum(dead) FROM records", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
    assert_eq!(counts, (POSTS as i64 + 1, 1));
    m.action("join", json!({"id": room}))?;
    m.event(Event::Room(room, replay))?;
    let state = m.state()?;
    assert_eq!(state["messages"].as_array().unwrap().len(), POSTS);
    assert_eq!(state["messages"][0]["id"], ids[3]);
    Ok(())
}

#[test]
fn a_full_archive_ignores_older_posts_but_refills_a_withdrawn_slot() -> Result<()> {
    let long_dir = tempdir()?;
    let short_dir = tempdir()?;
    let mut long = public_model(long_dir.path())?;
    let mut short = Model::open(
        short_dir.path(),
        vec![],
        Scope::Public,
        None,
        None,
        History {
            days: 30,
            posts: 200,
        },
        Language::En,
    )?;
    let room = enter(&mut long, "slots", true)?;
    enter(&mut short, "slots", true)?;
    let key = SigningKey::from_bytes(&[71; 32]);
    let time = now();
    // Oldest first: the short archive admits and then trims the first post.
    let posts = (0..=200)
        .map(|i| Record::new(&key, &room, time - (201 - i) * 30_000, &i.to_string()))
        .collect::<Result<Vec<_>>>()?;
    for m in [&mut long, &mut short] {
        m.durable.execute_batch("PRAGMA synchronous=OFF")?;
        for post in &posts {
            let bytes = Packet::Item(post.clone()).encode()?;
            m.event(Event::Room(room.clone(), bytes))?;
        }
    }
    let charged = |m: &Model| -> Result<i64> {
        Ok(m.durable
            .query_row("SELECT n FROM budget_size", [], |r| r.get(0))?)
    };
    assert_eq!(charged(&short)?, 201);
    let overheard = Record::new(&key, &room, time - 300 * 30_000, "too old to keep")?;
    let bytes = Packet::Item(overheard).encode()?;
    short.event(Event::Room(room.clone(), bytes))?;
    assert_eq!(charged(&short)?, 201);

    let mut receipt = posts[200].clone();
    receipt.erase(&key, &room)?;
    let bytes = Packet::Item(receipt).encode()?;
    for m in [&mut long, &mut short] {
        m.event(Event::Room(room.clone(), bytes.clone()))?;
    }
    assert_eq!(short.state()?["messages"].as_array().unwrap().len(), 199);
    let digest = short.digest_room(&room, now())?;
    let shared = settle(&mut short, &mut long, &room, digest)?;
    assert_eq!(shared.len(), 1);
    assert_eq!(short.state()?["messages"][0]["text"], "0");
    assert_eq!(charged(&short)?, 201);
    let digest = long.digest_room(&room, now())?;
    assert!(settle(&mut long, &mut short, &room, digest)?.is_empty());
    Ok(())
}

#[test]
fn a_withdrawal_survives_a_temporarily_shorter_archive() -> Result<()> {
    let dir = tempdir()?;
    let open = |days| {
        Model::open(
            dir.path(),
            vec![],
            Scope::Public,
            None,
            None,
            History { days, posts: POSTS },
            Language::En,
        )
    };
    let mut m = open(30)?;
    let room = enter(&mut m, "resized", true)?;
    let key = SigningKey::from_bytes(&[72; 32]);
    let stamp = now() - 10 * 24 * 60 * 60 * 1000;
    let post = Record::new(&key, &room, stamp, "withdrawn")?;
    let mut receipt = post.clone();
    receipt.erase(&key, &room)?;
    let post = Packet::Item(post).encode()?;
    m.event(Event::Room(room.clone(), post.clone()))?;
    m.event(Event::Room(room.clone(), Packet::Item(receipt).encode()?))?;
    drop(m);
    open(7)?.tick()?;
    let mut m = open(30)?;
    m.action("join", json!({"id": room}))?;
    m.event(Event::Room(room, post))?;
    assert_eq!(m.state()?["messages"], json!([]));
    Ok(())
}

#[test]
fn live_room_cache_is_recent_bounded_and_does_not_receive_while_away() -> Result<()> {
    let dir = tempdir()?;
    let mut m = public_model(dir.path())?;
    let id = enter(&mut m, "live-0", false)?;
    let original = sent(m.action("send", json!({"text":"withdrawn"}))?)
        .pop()
        .unwrap();
    let dead = m.state()?["messages"][0]["id"].clone();
    m.action("retract", json!({"id": dead}))?;
    let kept = sent(m.action("send", json!({"text":"kept"}))?)
        .pop()
        .unwrap();
    let key = SigningKey::from_bytes(&[31; 32]);
    enter(&mut m, "live-1", false)?;
    let away = Record::new(&key, &id, now(), "not received")?;
    m.event(Event::Room(id.clone(), Packet::Item(away).encode()?))?;
    m.action("join", json!({"id": id}))?;
    assert_eq!(m.state()?["messages"].as_array().unwrap().len(), 1);
    assert_eq!(m.state()?["messages"][0]["text"], "kept");
    for i in 2..=LIVE_ROOMS {
        enter(&mut m, &format!("live-{i}"), false)?;
    }
    // Room 1 was least recently visited, not room 0; revisit it to evict room 0.
    assert_eq!(m.live_rooms.len(), LIVE_ROOMS);
    assert_eq!(m.live_rooms[0].id, id);
    enter(&mut m, "live-1", false)?;
    let count: i64 =
        m.volatile
            .query_row("SELECT count(*) FROM records WHERE room=?1", [&id], |r| {
                r.get(0)
            })?;
    assert_eq!(count, 0);
    enter(&mut m, "live-0", false)?;
    m.event(Event::Room(id.clone(), original))?;
    assert_eq!(m.state()?["messages"], json!([]));
    // Even if the old post's ID is known, no body is returned from a live room.
    let Packet::Item(record) = serde_json::from_slice(&kept)? else {
        panic!()
    };
    let req = Packet::Need(vec![(record.id(&id), false)]).encode()?;
    assert!(m.event(Event::Room(id, req))?.is_empty());
    Ok(())
}

#[test]
fn quiet_rooms_keep_local_age_separate_from_the_wire_and_receipt_expiry() -> Result<()> {
    let dir = tempdir()?;
    let history = History {
        days: 60,
        posts: POSTS,
    };
    let mut model = Model::open(
        dir.path(),
        vec![],
        Scope::Public,
        None,
        None,
        history,
        Language::En,
    )?;
    let room = enter(&mut model, "quiet", true)?;
    let key = SigningKey::from_bytes(&[42; 32]);
    let stamp = now() - WINDOW - 1000;
    let archived = Record::new(&key, &room, stamp, "still local")?;
    let id = archived.id(&room);
    let mut withdrawn = Record::new(&key, &room, stamp, "withdrawn")?;
    withdrawn.erase(&key, &room)?;
    for record in [archived, withdrawn] {
        let packet = Packet::Item(record);
        let bytes = packet.encode()?;
        let Packet::Item(record) = packet else {
            unreachable!()
        };
        model.apply(record, &bytes)?;
    }
    model.tick()?;
    assert_eq!(model.state()?["messages"][0]["text"], "still local");
    let fresh = tempdir()?;
    let mut newcomer = public_model(fresh.path())?;
    enter(&mut newcomer, "quiet", true)?;
    let digest = sent(model.digest_room(&room, now())?).pop().unwrap();
    assert!(
        newcomer
            .event(Event::Room(room.clone(), digest))?
            .is_empty()
    );
    let need = Packet::Need(vec![(id, false)]).encode()?;
    assert!(model.event(Event::Room(room.clone(), need))?.is_empty());
    let receipts: i64 =
        model
            .durable
            .query_row("SELECT count(*) FROM records WHERE dead=1", [], |r| {
                r.get(0)
            })?;
    assert_eq!(receipts, 0);
    drop(model);
    let mut smaller = public_model(dir.path())?;
    smaller.action("join", json!({"id":room}))?;
    assert_eq!(smaller.state()?["messages"], json!([]));
    Ok(())
}

#[test]
fn signed_lifecycle_survives_restart_without_claiming_names_or_erasing_history() -> Result<()> {
    let a = tempdir()?;
    let b = tempdir()?;
    let mut creator = public_model(a.path())?;
    let mut guest = public_model(b.path())?;
    let legacy = enter(&mut creator, "本棚", true)?;
    assert!(
        creator
            .action("rename", json!({"id": legacy, "name":"別名"}))
            .is_err()
    );
    assert!(creator.action("close", json!({"id": legacy})).is_err());
    creator.action("rooms", json!({"name":" #本棚 ", "history":true}))?;
    let original = creator.joined.as_ref().unwrap().room.clone();
    let id = &original.id;
    assert_ne!(id, &legacy);
    creator.event(Event::InviteEndpoint(Some((
        "01".repeat(32),
        "https://relay.example.org/".into(),
    ))))?;
    creator.event(Event::Subscribed(id.clone()))?;
    let invite = creator.state()?["invite"].clone();
    assert_eq!(invite["v"], 3);
    assert_eq!(invite["owner"], json!(original.owner));
    let seed: [u8; 32] =
        creator
            .durable
            .query_row("SELECT seed FROM managed_rooms WHERE id=?1", [id], |r| {
                r.get(0)
            })?;
    assert!(!creator.state()?.to_string().contains(&hex::encode(seed)));
    let state = creator.state()?;
    let own = state["rooms"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == *id)
        .unwrap();
    assert_eq!(own["managed"], true);
    assert_eq!(own["owned"], true);
    guest.event(Event::Lobby(
        original.clone(),
        notice_signer(),
        (now() / 1000) as u64,
    ))?;
    guest.action("join", json!({"id":id}))?;
    assert!(!guest.listings[id].owned);
    assert!(
        guest
            .action("rename", json!({"id":id,"name":"偽物"}))
            .is_err()
    );
    assert!(guest.action("close", json!({"id":id})).is_err());
    let packet = sent(creator.action("send", json!({"text":"before rename"}))?)
        .pop()
        .unwrap();
    guest.event(Event::Room(id.clone(), packet))?;
    let post = guest.state()?["messages"][0]["id"].clone();
    drop(creator);
    let mut creator = public_model(a.path())?;
    assert!(creator.listings[id].owned);
    creator.action("rename", json!({"id":id,"name":"新しい本棚"}))?;
    let rename = creator.listings[id].room.clone();
    let mut forged = rename.clone();
    forged.name = "偽物".into();
    assert!(guest.event(Event::Metadata(forged))?.is_empty());
    assert_eq!(guest.joined.as_ref().unwrap().room.name, original.name);
    assert!(matches!(
        guest.event(Event::Metadata(rename.clone()))?.as_slice(),
        [Cmd::Update(_)]
    ));
    assert_eq!(guest.joined.as_ref().unwrap().room.name, rename.name);
    assert_eq!(guest.state()?["messages"][0]["id"], post);
    drop(guest);
    let mut guest = public_model(b.path())?;
    let corrections = guest.event(Event::Lobby(
        original.clone(),
        notice_signer(),
        (now() / 1000) as u64,
    ))?;
    assert!(matches!(corrections.as_slice(), [Cmd::Metadata(r)] if r.name == rename.name));
    guest.action("join", json!({"id":id}))?;
    assert_eq!(guest.joined.as_ref().unwrap().room.name, rename.name);
    assert_eq!(guest.state()?["messages"][0]["id"], post);
    let cmds = creator.action("close", json!({"id":id}))?;
    let [Cmd::Metadata(closed)] = cmds.as_slice() else {
        panic!("offline close was not advertised")
    };
    assert!(closed.closed());
    assert!(matches!(
        guest.event(Event::Metadata(closed.clone()))?.as_slice(),
        [Cmd::Leave]
    ));
    assert!(guest.state()?["room"].is_null());
    drop((creator, guest));
    for dir in [a.path(), b.path()] {
        let mut model = public_model(dir)?;
        assert!(!model.listings.contains_key(id));
        for stale in [&original, &rename] {
            let corrections = model.event(Event::Lobby(
                stale.clone(),
                notice_signer(),
                (now() / 1000) as u64,
            ))?;
            assert!(matches!(corrections.as_slice(), [Cmd::Metadata(r)] if r.closed()));
        }
        assert!(model.action("join", json!({"id":id})).is_err());
        assert!(
            model
                .action("rename", json!({"id":id,"name":"復活"}))
                .is_err()
        );
        assert!(
            model
                .tick()?
                .iter()
                .any(|c| matches!(c, Cmd::Metadata(r) if r.closed()))
        );
        let stored: i64 = model.durable.query_row(
            "SELECT count(*) FROM records WHERE room=?1 AND id=?2",
            params![id, post.as_str().unwrap()],
            |r| r.get(0),
        )?;
        assert_eq!(stored, 1);
    }
    Ok(())
}

#[test]
fn live_withdrawal_after_rejoining_can_remove_an_older_cached_body() -> Result<()> {
    let dir = tempdir()?;
    let mut model = public_model(dir.path())?;
    let id = enter(&mut model, "live", false)?;
    let key = SigningKey::from_bytes(&[27; 32]);
    let stamp = now() - SKEW * 3;
    let record = Record::new(&key, &id, stamp, "received during first visit")?;
    let packet = Packet::Item(record);
    let bytes = packet.encode()?;
    let Packet::Item(record) = packet else {
        unreachable!()
    };
    model.apply(record, &bytes)?;
    model.action("leave", Value::Null)?;
    model.action("join", json!({"id":id}))?;
    assert_eq!(model.state()?["messages"].as_array().unwrap().len(), 1);
    let Packet::Item(mut mark) = serde_json::from_slice(&bytes)? else {
        unreachable!()
    };
    mark.erase(&key, &id)?;
    model.event(Event::Room(id.clone(), Packet::Item(mark).encode()?))?;
    model.event(Event::Room(id, bytes))?;
    assert_eq!(model.state()?["messages"], json!([]));
    Ok(())
}

#[test]
fn private_managed_ids_keys_and_direct_invitations_are_scoped() -> Result<()> {
    let dir = tempdir()?;
    let key = "76".repeat(32);
    let mut private = Model::open(
        dir.path(),
        vec![],
        Scope::from_key_hex(&key)?,
        Some("読書会".into()),
        None,
        History::default(),
        Language::En,
    )?;
    private.action("rooms", json!({"name":"読書", "history":false}))?;
    let original = private.joined.as_ref().unwrap().room.clone();
    let id = original.id.clone();
    private.event(Event::InviteEndpoint(Some((
        "01".repeat(32),
        "https://relay.example.org/".into(),
    ))))?;
    private.event(Event::Subscribed(id.clone()))?;
    let invite = private.state()?["invite"].clone();
    assert_eq!(invite["v"], 4);
    assert_eq!(invite["key"], key);
    assert_eq!(invite["veranda"], "読書会");
    assert_eq!(invite["owner"], json!(original.owner));
    private.action("send", json!({"text":"ephemeral-body-never-on-disk"}))?;
    private.action("rooms", json!({"name":"読書", "history":false}))?;
    let other = &private.joined.as_ref().unwrap().room;
    assert_ne!(other.id, id);
    assert_ne!(json!(other.owner)["key"], invite["owner"]["key"]);
    drop(private);
    for entry in std::fs::read_dir(dir.path().join("verandas"))? {
        let bytes = std::fs::read(entry?.path().join("history.sqlite3"))?;
        let marker = b"ephemeral-body-never-on-disk";
        assert!(!bytes.windows(marker.len()).any(|s| s == marker));
    }
    let mut public = public_model(dir.path())?;
    public.event(Event::Lobby(
        original.clone(),
        notice_signer(),
        (now() / 1000) as u64,
    ))?;
    public.event(Event::Metadata(original))?;
    assert!(!public.listings.contains_key(&id));
    assert!(public.action("close", json!({"id":id})).is_err());
    Ok(())
}

#[test]
fn concurrent_owner_sessions_advance_one_revision_and_honor_a_stored_close() -> Result<()> {
    let dir = tempdir()?;
    let mut a = public_model(dir.path())?;
    a.action("rooms", json!({"name":"shared profile","history":true}))?;
    let id = a.joined.as_ref().unwrap().room.id.clone();
    let mut b = public_model(dir.path())?;
    b.action("join", json!({"id":id}))?;
    a.action("rename", json!({"id":id,"name":"first change"}))?;
    b.action("rename", json!({"id":id,"name":"second change"}))?;
    assert_eq!(
        b.joined
            .as_ref()
            .unwrap()
            .room
            .owner
            .as_ref()
            .unwrap()
            .revision,
        3
    );
    a.tick()?;
    assert_eq!(a.joined.as_ref().unwrap().room.name, "second change");
    b.action("close", json!({"id":id}))?;
    assert!(a.action("send", json!({"text":"already closed"})).is_err());
    assert!(
        a.action("rename", json!({"id":id,"name":"cannot reopen"}))
            .is_err()
    );
    assert!(a.tick()?.iter().any(|cmd| matches!(cmd, Cmd::Leave)));
    assert!(a.state()?["room"].is_null());
    Ok(())
}

#[test]
fn empty_background_rooms_are_not_holders_and_expire() -> Result<()> {
    let dir = tempdir()?;
    let mut model = public_model(dir.path())?;
    let empty = model.scope.room("abandoned empty room", true)?;
    let retained = model.scope.room("retained room", true)?;
    let time = now();
    for room in [&empty, &retained] {
        model.event(Event::Lobby(
            room.clone(),
            notice_signer(),
            (time / 1000) as u64,
        ))?;
    }
    let record = Record::new(
        &SigningKey::from_bytes(&[12; 32]),
        &retained.id,
        time,
        "retained history",
    )?;
    model.event(Event::Room(
        retained.id.clone(),
        Packet::Item(record).encode()?,
    ))?;
    let Cmd::SyncRooms(rooms) = model.background_snapshot()? else {
        unreachable!();
    };
    assert!(
        rooms
            .iter()
            .any(|(room, held)| room.id == empty.id && !held)
    );
    assert!(
        rooms
            .iter()
            .any(|(room, held)| room.id == retained.id && *held)
    );
    model.tick_at(time + PRESENCE)?;
    assert!(!model.listings.contains_key(&empty.id));
    assert!(!model.background.contains_key(&empty.id));
    assert!(model.listings.contains_key(&retained.id));
    Ok(())
}

#[test]
fn profile_only_background_room_is_advertised_without_presence_or_posts() -> Result<()> {
    let dir = tempdir()?;
    let mut model = public_model(dir.path())?;
    let room = model.scope.room("profile-only holder", true)?;
    let key = SigningKey::from_bytes(&[12; 32]);
    let update = crate::profile::Update::new(&key, &room.id, 1, None);
    let mut forged =
        crate::profile::Update::new(&SigningKey::from_bytes(&[13; 32]), &room.id, 2, None);
    forged.author.clone_from(&update.author);
    let stamp = (now() / 1000) as u64;
    model.event(Event::Lobby(room.clone(), notice_signer(), stamp))?;
    model.event(Event::Room(
        room.id.clone(),
        Packet::Profile(forged).encode()?,
    ))?;
    let Cmd::SyncRooms(rooms) = model.background_snapshot()? else {
        unreachable!()
    };
    assert!(rooms.iter().any(|(r, held)| r.id == room.id && !held));

    model.event(Event::Room(
        room.id.clone(),
        Packet::Profile(update).encode()?,
    ))?;
    model.listings.get_mut(&room.id).unwrap().seen = Some(now() - PRESENCE - 1);
    let advertised = |cmds: Vec<Cmd>| {
        cmds.into_iter().any(|cmd| {
            matches!(cmd, Cmd::SyncRooms(rooms) if rooms.iter().any(|(r, held)| r.id == room.id && *held))
        })
    };
    assert!(advertised(model.tick()?));
    model.durable.execute(
        "UPDATE rooms SET touched=?1 WHERE id=?2",
        params![now() - WINDOW - 1, room.id],
    )?;
    drop(model);
    let mut reopened = public_model(dir.path())?;
    assert!(advertised(reopened.tick()?));
    Ok(())
}

#[test]
fn retained_history_reconciles_in_background_without_presence_or_selection() -> Result<()> {
    let sender_dir = tempdir()?;
    let reader_dir = tempdir()?;
    let mut sender = public_model(sender_dir.path())?;
    let mut reader = public_model(reader_dir.path())?;
    sender.action("rooms", json!({"name":"background history","history":true}))?;
    let room = sender.joined.as_ref().unwrap().room.clone();
    let other = enter(&mut reader, "foreground only", false)?;
    let removed = sent(sender.action("send", json!({"text":"withdrawn while offline"}))?)
        .pop()
        .unwrap();
    let kept = sent(sender.action("send", json!({"text":"retained while offline"}))?)
        .pop()
        .unwrap();
    let Packet::Item(removed_item) = serde_json::from_slice(&removed)? else {
        panic!()
    };
    let removed_id = removed_item.id(&room.id);
    sender.action("retract", json!({"id":removed_id}))?;
    reader.event(Event::Holding(room.clone(), (now() / 1000) as u64))?;
    let listed = reader.state()?["rooms"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == room.id)
        .unwrap()
        .clone();
    assert_eq!(listed["confirmed_devices"], 0);
    assert_eq!(reader.state()?["room"], other);
    let watch = reader
        .peer_command(
            crate::cli_peer::Operation::Watch {
                room: other.clone(),
            },
            &mut VecDeque::new(),
        )?
        .events
        .unwrap();
    let mut stream = watch.messages;
    // Reconcile as usual, but replies must route to the retained room rather than
    // the active watch on the unrelated live room.
    let mut queue: VecDeque<_> = sent(sender.event(Event::Ready(room.id.clone()))?).into();
    while let Some(bytes) = queue.pop_front() {
        for command in reader.event(Event::Room(room.id.clone(), bytes))? {
            let Cmd::SendRoom(id, reply) = command else {
                panic!("wrong reply route")
            };
            assert_eq!(id, room.id);
            queue.extend(sent(sender.event(Event::Room(id, reply))?));
        }
    }
    // A duplicate body and a replay of a withdrawn body cannot add either row again.
    reader.event(Event::Room(room.id.clone(), kept))?;
    reader.event(Event::Room(room.id.clone(), removed))?;
    assert!(matches!(
        stream.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));
    assert_eq!(reader.state()?["messages"], json!([]));
    assert_eq!(
        reader.durable.query_row(
            "SELECT count(*),sum(dead) FROM records WHERE room=?1",
            [&room.id],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        )?,
        (2, 1)
    );
    drop(reader);
    let mut reader = public_model(reader_dir.path())?;
    assert!(reader.joined.is_none());
    assert!(reader.listings.contains_key(&room.id));
    let reply = reader.peer_command(
        crate::cli_peer::Operation::Read {
            room: room.id.clone(),
            limit: POSTS,
        },
        &mut VecDeque::new(),
    )?;
    assert_eq!(reply.value["messages"].as_array().unwrap().len(), 1);
    assert_eq!(reply.value["messages"][0]["text"], "retained while offline");
    Ok(())
}

#[test]
fn passive_rooms_apply_moderation_closure_and_veranda_scope() -> Result<()> {
    let sender_dir = tempdir()?;
    let reader_dir = tempdir()?;
    let mut sender = public_model(sender_dir.path())?;
    let mut reader = public_model(reader_dir.path())?;
    sender.action(
        "rooms",
        json!({"name":"controlled retained","history":true}),
    )?;
    let room = sender.joined.as_ref().unwrap().room.clone();
    let key = sender.joined.as_ref().unwrap().author.clone();
    let old = sent(sender.action("send", json!({"text":"old body"}))?)
        .pop()
        .unwrap();
    let Packet::Item(item) = serde_json::from_slice(&old)? else {
        panic!()
    };
    let old_id = item.id(&room.id);
    reader.event(Event::Holding(room.clone(), (now() / 1000) as u64))?;
    reader.event(Event::Room(room.id.clone(), old))?;
    reader.action("join", json!({"id":room.id}))?;
    reader.action(
        "moderate",
        json!({"room":room.id,"action":"block","value":key}),
    )?;
    let other = enter(&mut reader, "different foreground", false)?;
    let batch = reader.refresh_background(now(), Some(&room.id), false)?;
    let mut dispatch = DispatchPolicy::default();
    for mut command in batch {
        assert!(dispatch.permits(&reader, &mut command)?);
    }
    let payload = sent(sender.action("send", json!({"text":"blocked body"}))?)
        .pop()
        .unwrap();
    assert!(!dispatch.permits(
        &reader,
        &mut Cmd::SendRoom(room.id.clone(), payload.clone())
    )?);
    reader.event(Event::Room(room.id.clone(), payload))?;
    let mark = sent(sender.action("retract", json!({"id":old_id}))?)
        .pop()
        .unwrap();
    assert!(dispatch.permits(&reader, &mut Cmd::SendRoom(room.id.clone(), mark.clone()))?);
    reader.event(Event::Room(room.id.clone(), mark.clone()))?;
    assert_eq!(
        reader.durable.query_row(
            "SELECT count(*),sum(dead) FROM records WHERE room=?1",
            [&room.id],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        )?,
        (1, 1)
    );
    reader.room_pref(&room.id, "block", None)?;
    assert!(!dispatch.permits(&reader, &mut Cmd::SendRoom(room.id.clone(), mark))?);
    assert!(reader.event(Event::Ready(room.id.clone()))?.is_empty());
    assert!(!reader.background.contains_key(&room.id));
    assert_eq!(reader.state()?["room"], other);
    reader.room_pref(&room.id, "show", None)?;
    reader.refresh_background(now(), Some(&room.id), false)?;
    let close = sender
        .action("close", json!({"id":room.id}))?
        .into_iter()
        .find_map(|command| {
            if let Cmd::Metadata(r) = command {
                Some(r)
            } else {
                None
            }
        })
        .unwrap();
    reader.event(Event::Metadata(close))?;
    assert!(!reader.background.contains_key(&room.id));
    reader.event(Event::Holding(room.clone(), (now() / 1000) as u64))?;
    assert!(!reader.listings.contains_key(&room.id));
    assert!(reader.event(Event::Ready(room.id.clone()))?.is_empty());

    let private_dir = tempdir()?;
    let scope = Scope::from_key_hex(&"3a".repeat(32))?;
    let mut private = Model::open(
        private_dir.path(),
        vec![],
        scope.clone(),
        Some("isolated".into()),
        None,
        History::default(),
        Language::En,
    )?;
    let stamp = (now() / 1000) as u64;
    private.event(Event::Holding(room, stamp))?;
    let live = scope.room("private live", false)?;
    private.event(Event::Holding(live.clone(), stamp))?;
    assert!(private.listings.is_empty());
    private.event(Event::Lobby(live.clone(), notice_signer(), stamp))?;
    private.refresh_background(now(), None, true)?;
    assert!(private.background.is_empty());
    let rec = Record::new(
        &SigningKey::from_bytes(&[12; 32]),
        &live.id,
        now(),
        "must not retain",
    )?;
    private.event(Event::Room(live.id, Packet::Item(rec).encode()?))?;
    assert_eq!(
        private
            .durable
            .query_row("SELECT count(*) FROM records", [], |r| r.get::<_, i64>(0))?,
        0
    );
    assert_eq!(
        private
            .volatile
            .query_row("SELECT count(*) FROM records", [], |r| r.get::<_, i64>(0))?,
        0
    );
    Ok(())
}

mod avatars;
mod moderation;
mod room_preferences;
