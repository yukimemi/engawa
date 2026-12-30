use serde_json::{Value, json};

use super::*;
use protocol::{Packet, Room, SKEW, WINDOW};
use transcript::Transcript;

fn new_transcript(room: Room, now: i64) -> Transcript {
    let mut secret = [0; 32];
    getrandom::fill(&mut secret).unwrap();
    Transcript::new(room, now, ed25519_dalek::SigningKey::from_bytes(&secret))
}

fn incoming(ledger: &mut Transcript, packet: Packet, time: i64) -> Vec<Packet> {
    ledger.expire(time);
    match ledger.receive(packet, time).unwrap() {
        transcript::Incoming::Verified(record) => {
            ledger.apply(record);
            Vec::new()
        }
        transcript::Incoming::Replies(replies) => replies
            .into_iter()
            .map(|wire| serde_json::from_slice(&wire).unwrap())
            .collect(),
    }
}

/// Deliver `a`'s digest and every reply until both peers are silent. Returns the records sent.
fn settle(a: &mut Transcript, b: &mut Transcript, time: i64) -> Vec<protocol::Record> {
    let mut records = Vec::new();
    let mut queue: std::collections::VecDeque<_> = a
        .digest(time)
        .unwrap()
        .into_iter()
        .map(|wire| (true, serde_json::from_slice::<Packet>(&wire).unwrap()))
        .collect();
    while let Some((from_a, packet)) = queue.pop_front() {
        if let Packet::Item(record) = &packet {
            records.push(record.clone());
        }
        let to = if from_a { &mut *b } else { &mut *a };
        queue.extend(incoming(to, packet, time).into_iter().map(|p| (!from_a, p)));
    }
    records
}

#[test]
fn retained_avatar_removal_is_a_holding_without_posts() {
    let time = 2 * WINDOW;
    for retained in [false, true] {
        let room = Room::new("only a removal", retained).unwrap();
        let mut guest = new_transcript(room.clone(), time);
        assert!(!guest.has_holdings());
        let sender = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
        let removal = crate::profile::Update::new(&sender, &room.id, 2, None);
        assert!(guest.apply_profile(removal));
        guest.expire(time + 2 * WINDOW);
        assert!(messages(&guest).is_empty());
        assert_eq!(guest.has_holdings(), retained);
    }
}

#[test]
fn browser_avatar_sync_replaces_profiles_and_relays_removals_without_the_owner() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use image::{ImageFormat, Rgb, RgbImage};
    use protocol::UploadImage;

    fn avatar(color: [u8; 3]) -> String {
        let mut png = std::io::Cursor::new(Vec::new());
        RgbImage::from_pixel(80, 64, Rgb(color))
            .write_to(&mut png, ImageFormat::Png)
            .unwrap();
        profile::normalize(&UploadImage {
            mime: "image/png".into(),
            data: STANDARD.encode(png.into_inner()),
        })
        .unwrap()
    }

    fn request(holder: &Transcript, reader: &mut Transcript, time: i64) -> Vec<Packet> {
        holder
            .profile_offer()
            .unwrap()
            .into_iter()
            .flat_map(|wire| incoming(reader, serde_json::from_slice(&wire).unwrap(), time))
            .collect()
    }

    fn reconcile(holder: &mut Transcript, reader: &mut Transcript, time: i64) {
        let needs = request(holder, reader, time);
        assert_eq!(needs.len(), 1);
        let mut updates = incoming(holder, needs.into_iter().next().unwrap(), time);
        assert_eq!(updates.len(), 1);
        let Packet::Profile(update) = updates.pop().unwrap() else {
            panic!("expected a profile update");
        };
        assert!(update.verified(&reader.room().id));
        assert!(reader.apply_profile(update));
    }

    let first = avatar([220, 40, 40]);
    let replacement = avatar([40, 220, 40]);
    let time = 3 * WINDOW;
    for retained in [true, false] {
        let room = Room::new("browser avatars", retained).unwrap();
        let mut author = new_transcript(room.clone(), time);
        let mut holder = new_transcript(room.clone(), time);
        let mut late = new_transcript(room, time);
        let key = author.author().to_owned();
        let post = author.post("before the avatar", time, None, None).unwrap();
        incoming(
            &mut holder,
            serde_json::from_slice(&post.encode().unwrap()).unwrap(),
            time,
        );
        incoming(&mut late, post, time);
        assert_eq!(messages(&holder)[0]["sender_key"], key);
        assert!(holder.avatars().is_empty());

        let original = author.profile_update(1, Some(first.clone()));
        assert!(author.apply_profile(original.clone()));
        reconcile(&mut author, &mut holder, time);
        assert_eq!(holder.avatars().get(key.as_str()), Some(&first.as_str()));

        let newer = author.profile_update(2, Some(replacement.clone()));
        assert!(author.apply_profile(newer.clone()));
        reconcile(&mut author, &mut holder, time);
        assert_eq!(
            holder.avatars().get(key.as_str()),
            Some(&replacement.as_str())
        );

        assert!(author.apply_profile(author.profile_update(3, None)));
        reconcile(&mut author, &mut holder, time);
        reconcile(&mut holder, &mut late, time);
        assert!(!holder.apply_profile(newer));
        assert!(!late.apply_profile(original));
        assert!(holder.avatars().is_empty());
        assert!(late.avatars().is_empty());
        assert!(request(&holder, &mut late, time).is_empty());

        assert!(author.apply_profile(author.profile_update(4, Some(first.clone()))));
        let needs = request(&author, &mut late, time);
        assert_eq!(needs.len(), 1);
        author.moderation.rules.apply("block", &key).unwrap();
        assert!(incoming(&mut author, needs.into_iter().next().unwrap(), time).is_empty());
        holder.moderation.rules.apply("block", &key).unwrap();
        assert!(holder.profile_offer().unwrap().is_empty());
    }
}

fn messages(ledger: &Transcript) -> Vec<Value> {
    let state = serde_json::to_value(transcript::Messages(Some(ledger))).unwrap();
    state.as_array().unwrap().clone()
}

#[test]
fn rich_images_reconcile_as_descriptors_and_remain_locally_filtered() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use protocol::{FRAME, Image, Rich};

    // A valid 1x1 GIF with a comment extension larger than a gossip packet.
    let mut bytes = STANDARD
        .decode("R0lGODlhAQABAPAAAP///wAAACwAAAAAAQABAAACAkQBADs=")
        .unwrap();
    assert_eq!(bytes.pop(), Some(0x3b));
    bytes.extend_from_slice(&[0x21, 0xfe]);
    for _ in 0..20 {
        bytes.push(255);
        bytes.extend_from_slice(&[b'x'; 255]);
    }
    bytes.extend_from_slice(&[0, 0x3b]);
    let image = Image::from_bytes(&bytes).unwrap();
    let time = 3 * WINDOW;
    let receiver_key = ed25519_dalek::SigningKey::from_bytes(&[42; 32]);
    let mention = hex::encode(receiver_key.verifying_key().to_bytes());
    for scope in [
        scope::Scope::Public,
        scope::Scope::from_key_hex(&"a".repeat(64)).unwrap(),
    ] {
        let (room, _) = scope.create_room("rich history", true).unwrap();
        let topic = room_topic(&room.id).unwrap();
        let mut sender = new_transcript(room.clone(), time - 1000);
        let mut recipient = Transcript::new(room.clone(), time, receiver_key.clone());
        let original = recipient.post("original", time - 1, None, None).unwrap();
        incoming(&mut recipient, original, time);
        let original = &messages(&recipient)[0];
        assert!(original.get("rich").is_none());
        assert_eq!(original["mentioned"], false);
        let reply_to = original["id"].as_str().unwrap().to_owned();
        let post = sender
            .post_rich(
                "attached image",
                time,
                Some("author"),
                None,
                Rich {
                    reply_to: Some(reply_to.clone()),
                    mentions: vec![mention.clone()],
                    image: Some(image.clone()),
                    ..Rich::default()
                },
            )
            .unwrap();
        incoming(&mut sender, post, time);
        assert_eq!(messages(&sender)[0]["mentioned"], false);

        let shared = messages(&sender)[0]["id"].as_str().unwrap().to_owned();
        let need = Packet::Need(vec![(shared, false)]);
        let transcript::Incoming::Replies(wires) = sender.receive(need, time).unwrap() else {
            panic!("expected history response");
        };
        assert_eq!(wires.len(), 1);
        assert!(wires[0].len() <= FRAME);
        let encoded = STANDARD.encode(&bytes);
        assert!(!String::from_utf8_lossy(&wires[0]).contains(encoded.as_str()));
        let endpoint = iroh::SecretKey::generate().public();
        let sealed = scope
            .seal_room(topic, wires.into_iter().next().unwrap(), endpoint, 1)
            .unwrap();
        let Packet::Item(record) = session::open_room_packet(&scope, topic, &sealed).unwrap()
        else {
            panic!("expected an image descriptor record");
        };
        let id = record.id(&room.id);
        // IndexedDB history contains signed descriptors and never the binary body.
        let saved: protocol::Record =
            serde_json::from_str(&serde_json::to_string(&record).unwrap()).unwrap();
        assert!(saved.verified(&room.id, time - WINDOW, time));
        incoming(&mut recipient, Packet::Item(record), time);
        let snapshot = messages(&recipient);
        assert_eq!(snapshot[1]["id"], id);
        assert_eq!(snapshot[1]["mentioned"], true);
        assert_eq!(
            snapshot[1]["rich"],
            json!({
                "reply_to": reply_to,
                "mentions": [mention],
                "image": {"mime": "image/gif", "size": bytes.len(), "hash": image.hash},
            })
        );
        assert_eq!(recipient.image(&id), Some(&image));

        let mut restored = Transcript::restore(
            room.clone(),
            time,
            storage::Stored {
                key: receiver_key.to_bytes(),
                revision: 1,
                history: history::History::default(),
                records: vec![saved],
                floor: None,
            },
        );
        assert_eq!(messages(&restored), snapshot[1..]);
        assert_eq!(restored.image(&id), Some(&image));
        let key = blob::BlobKey {
            room: room.id.clone(),
            post: id.clone(),
            image: image.clone(),
        };
        let cache = transcript::LiveBlobs::default();
        assert!(cache.get(&key).is_none());
        restored
            .moderation
            .rules
            .apply("add_word", "attached")
            .unwrap();
        assert!(restored.image(&id).is_none());
        assert_eq!(restored.shared_image(&id, time), Some(&image));
        assert!(messages(&restored).is_empty());
        restored
            .moderation
            .rules
            .apply("remove_word", "attached")
            .unwrap();
        let sender_key = snapshot[1]["sender_key"].as_str().unwrap();
        restored.moderation.rules.apply("mute", sender_key).unwrap();
        assert!(restored.image(&id).is_none());
        assert_eq!(restored.shared_image(&id, time), Some(&image));
        restored
            .moderation
            .rules
            .apply("allow", sender_key)
            .unwrap();
        assert!(restored.image(&id).is_some());
        restored
            .moderation
            .rules
            .apply("block", sender_key)
            .unwrap();
        assert!(restored.image(&id).is_none());
        assert!(restored.shared_image(&id, time).is_none());
        restored
            .moderation
            .rules
            .apply("allow", sender_key)
            .unwrap();
        incoming(
            &mut restored,
            sender.retract(&id, time + 1).unwrap(),
            time + 1,
        );
        assert!(restored.image(&id).is_none());
        assert!(restored.shared_image(&id, time + 1).is_none());
        assert!(messages(&restored).is_empty());
        recipient.expire(time + WINDOW);
        assert!(recipient.image(&id).is_none());

        // No kind of room packet may exceed the ordinary gossip limit.
        let mut padded = Packet::Hello.encode().unwrap();
        padded.resize(FRAME + 1, b' ');
        let sealed = scope.seal_room(topic, padded, endpoint, 100).unwrap();
        assert!(session::open_room_packet(&scope, topic, &sealed).is_none());
    }
}

#[test]
fn live_image_cache_is_lazy_and_drops_bytes_for_withdrawn_or_expired_records() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use protocol::{Image, Rich};
    let room = Room::new("live image", false).unwrap();
    let time = 2 * WINDOW;
    let mut sender = new_transcript(room.clone(), time);
    let mut receiver = new_transcript(room.clone(), time);
    let bytes = STANDARD
        .decode("R0lGODlhAQABAPAAAP///wAAACwAAAAAAQABAAACAkQBADs=")
        .unwrap();
    let image = Image::from_bytes(&bytes).unwrap();
    let mut cache = transcript::LiveBlobs::default();
    let post = sender
        .post_rich(
            "image",
            time,
            None,
            None,
            Rich {
                image: Some(image.clone()),
                ..Default::default()
            },
        )
        .unwrap();
    let Packet::Item(record) = post else {
        unreachable!()
    };
    incoming(&mut sender, Packet::Item(record.clone()), time);
    incoming(&mut receiver, Packet::Item(record), time);
    let id = messages(&receiver)[0]["id"].as_str().unwrap().to_owned();
    let key = blob::BlobKey {
        room: room.id,
        post: id.clone(),
        image,
    };
    assert_eq!(receiver.image(&id), Some(&key.image));
    assert!(
        cache.get(&key).is_none(),
        "receiving a descriptor does not receive an attachment"
    );
    cache.insert(key.clone(), bytes.clone());
    assert_eq!(cache.get(&key), Some(bytes.as_slice()));
    incoming(
        &mut receiver,
        sender.retract(&id, time + 1).unwrap(),
        time + 1,
    );
    cache.retain(|k| receiver.attachment(&k.post) == Some(&k.image));
    assert!(cache.get(&key).is_none());
    let post = sender
        .post_rich(
            "another",
            time + 2,
            None,
            None,
            Rich {
                image: Some(key.image.clone()),
                ..Default::default()
            },
        )
        .unwrap();
    incoming(&mut receiver, post, time + 2);
    let id = messages(&receiver)[0]["id"].as_str().unwrap().to_owned();
    let key = blob::BlobKey { post: id, ..key };
    cache.insert(key.clone(), bytes);
    receiver.expire(time + WINDOW + 2);
    cache.retain(|k| receiver.attachment(&k.post) == Some(&k.image));
    assert!(cache.get(&key).is_none());
}

#[test]
fn live_preview_is_signed_by_posting_key_and_not_sent_in_the_transcript() {
    use image::{DynamicImage, ImageFormat, Rgb, RgbImage};
    use protocol::{Image, Rich};
    use thumbnail::Preview;

    let room = Room::new("live preview", false).unwrap();
    let time = 2 * WINDOW;
    let mut sender = new_transcript(room.clone(), time);
    let mut receiver = new_transcript(room.clone(), time);
    let trip_key = ed25519_dalek::SigningKey::from_bytes(&[19; 32]);
    let mut png = std::io::Cursor::new(Vec::new());
    DynamicImage::ImageRgb8(RgbImage::from_pixel(320, 200, Rgb([30, 70, 230])))
        .write_to(&mut png, ImageFormat::Png)
        .unwrap();
    let bytes = png.into_inner();
    let image = Image::from_bytes(&bytes).unwrap();
    let Packet::Item(record) = sender
        .post_rich(
            "preview",
            time,
            Some("sender"),
            Some(&trip_key),
            Rich {
                image: Some(image.clone()),
                ..Default::default()
            },
        )
        .unwrap()
    else {
        panic!("expected a signed post");
    };
    let key = blob::BlobKey {
        room: room.id.clone(),
        post: record.id(&room.id),
        image,
    };
    let preview = sender
        .preview(&record, &bytes)
        .expect("valid raster preview");
    let signed =
        Preview::verified(&preview, &key, &record.author).expect("signed by room posting key");
    assert!(
        Preview::verified(
            &preview,
            &key,
            &hex::encode(trip_key.verifying_key().to_bytes())
        )
        .is_none()
    );
    assert!(sender.preview(&record, b"broken image").is_none());
    let packet = Packet::Item(record.clone());
    let wire = packet.encode().unwrap();
    assert!(!String::from_utf8_lossy(&wire).contains(signed.data.as_str()));
    incoming(&mut sender, Packet::Item(record), time);
    incoming(&mut receiver, packet, time);

    let mut cache = transcript::LiveBlobs::thumbnails();
    assert!(
        cache.get(&key).is_none(),
        "gossip only carries the descriptor"
    );
    assert!(
        !serde_json::to_string(&messages(&receiver))
            .unwrap()
            .contains(signed.data.as_str())
    );
    cache.insert(key.clone(), preview);
    assert!(cache.get(&key).is_some());
    incoming(
        &mut receiver,
        sender.retract(&key.post, time + 1).unwrap(),
        time + 1,
    );
    cache.retain(|k| receiver.attachment(&k.post) == Some(&k.image));
    assert!(cache.get(&key).is_none());
}

#[test]
fn live_preview_cache_has_its_own_oldest_first_byte_budget() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use thumbnail::{MAX_LIVE_THUMBNAIL_BYTES, MAX_THUMBNAIL_WIRE};

    let original = STANDARD
        .decode("R0lGODlhAQABAPAAAP///wAAACwAAAAAAQABAAACAkQBADs=")
        .unwrap();
    let image = protocol::Image::from_bytes(&original).unwrap();
    let mut originals = transcript::LiveBlobs::default();
    let mut previews = transcript::LiveBlobs::thumbnails();
    let slots = MAX_LIVE_THUMBNAIL_BYTES / MAX_THUMBNAIL_WIRE;
    let keys: Vec<_> = (0..=slots)
        .map(|i| blob::BlobKey {
            room: format!("{i:064x}"),
            post: format!("{i:064x}"),
            image: image.clone(),
        })
        .collect();
    originals.insert(keys[0].clone(), original.clone());
    for key in &keys {
        previews.insert(key.clone(), vec![0; MAX_THUMBNAIL_WIRE]);
    }
    assert!(previews.get(&keys[0]).is_none());
    for key in &keys[1..] {
        assert!(previews.get(key).is_some());
    }
    assert_eq!(originals.get(&keys[0]), Some(original.as_slice()));
}

#[test]
fn live_image_cache_evicts_oldest_bytes_across_rooms() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use protocol::{Image, MAX_IMAGE_BYTES, MAX_LIVE_BLOB_BYTES};
    // A GIF with a large comment extension; each image is below 10 MiB.
    let mut bytes = STANDARD
        .decode("R0lGODlhAQABAPAAAP///wAAACwAAAAAAQABAAACAkQBADs=")
        .unwrap();
    bytes.pop();
    bytes.extend_from_slice(&[0x21, 0xfe]);
    while bytes.len() + 258 < MAX_IMAGE_BYTES {
        bytes.push(255);
        bytes.extend_from_slice(&[b'x'; 255]);
    }
    bytes.extend_from_slice(&[0, 0x3b]);
    let image = Image::from_bytes(&bytes).unwrap();
    let slots = MAX_LIVE_BLOB_BYTES / bytes.len();
    let mut cache = transcript::LiveBlobs::default();
    let keys: Vec<_> = (0..=slots)
        .map(|i| blob::BlobKey {
            room: format!("{i:064x}"),
            post: format!("{i:064x}"),
            image: image.clone(),
        })
        .collect();
    for key in &keys {
        cache.insert(key.clone(), bytes.clone());
    }
    assert!(cache.get(&keys[0]).is_none());
    for key in &keys[1..] {
        assert_eq!(cache.get(key), Some(bytes.as_slice()));
    }
}

#[test]
fn repost_snapshot_contains_only_the_reference_even_when_original_is_missing() {
    let room = Room::new("repost", false).unwrap();
    let time = 2 * WINDOW;
    let mut sender = new_transcript(room, time);
    let id = "1".repeat(64);
    let post = sender
        .post_rich(
            "",
            time,
            None,
            None,
            protocol::Rich {
                repost_of: Some(id.clone()),
                ..Default::default()
            },
        )
        .unwrap();
    incoming(&mut sender, post, time);
    let snapshot = messages(&sender);
    assert_eq!(snapshot[0]["rich"], json!({"repost_of": id}));
    assert_eq!(snapshot[0]["text"], "");
    assert!(sender.image(&id).is_none());
}

#[test]
fn guest_attachment_metadata_choices_and_localized_failure() {
    use base64::{Engine, engine::general_purpose::STANDARD};

    let clean = STANDARD
        .decode("R0lGODlhAQABAIAAAP///wAAACH5BAEAAAAALAAAAAABAAEAAAICRAEAOw==")
        .unwrap();
    let mut tagged = clean[..clean.len() - 1].to_vec();
    tagged.extend_from_slice(b"\x21\xfe\x0cGUEST_SECRET\0\x3b");
    let decode = |image| {
        serde_json::from_value::<protocol::RichInput>(json!({"image": image}))
            .unwrap()
            .decode()
    };
    let data = STANDARD.encode(&tagged);
    let (_, stripped) = decode(json!({"mime": "image/gif", "data": data})).unwrap();
    assert_eq!(stripped.unwrap(), clean);
    let (_, kept) =
        decode(json!({"mime": "image/gif", "data": data, "keep_metadata": true})).unwrap();
    assert_eq!(kept.unwrap(), tagged);

    tagged.pop();
    let error = decode(json!({"mime": "image/gif", "data": STANDARD.encode(tagged)})).unwrap_err();
    let english = diagnostic(&error);
    set_language("ja");
    let japanese = diagnostic(&error);
    set_language("en");
    assert!(english.contains("turn off metadata removal for this attachment"));
    assert!(japanese.contains("この添付のメタデータ削除をオフにしてください"));
}

#[test]
fn language_switch_only_changes_trusted_labels_and_errors() {
    assert!(!japanese());
    let time = 2 * WINDOW;
    let (room, owner) = scope::Scope::Public
        .create_room("名無しさん", false)
        .unwrap();
    let mut t = new_transcript(room.clone(), time);
    let anonymous = t.post("ロビーに接続しました", time, None, None).unwrap();
    let named = t
        .post("Anonymous", time + 1, Some("名無しさん"), None)
        .unwrap();
    incoming(&mut t, anonymous, time + 1);
    incoming(&mut t, named, time + 1);
    let original = messages(&t);
    assert_eq!(original[0]["author"], "Anonymous");
    assert_eq!(original[0]["anonymous"], true);
    assert_eq!(original[1]["anonymous"], false);
    let invalid = Room::new("", false).unwrap_err();
    let english = diagnostic(&invalid);
    let mut changes = JAPANESE.with(|lang| lang.subscribe());
    set_language("ja");
    assert!(changes.has_changed().unwrap());
    changes.borrow_and_update();
    let mut translated = messages(&t);
    assert_eq!(translated[0]["author"], "名無しさん");
    translated[0]["author"] = original[0]["author"].clone();
    assert_eq!(translated, original);
    assert_ne!(diagnostic(&invalid), english);
    assert_eq!(t.room().name, "名無しさん");
    let renamed = scope::Scope::Public
        .revise_room(&room, &owner, "Anonymous", false)
        .unwrap();
    t.update_room(&renamed);
    t.resume(time + 2);
    assert_eq!(t.room().name, "Anonymous");
    assert_eq!(messages(&t)[1]["author"], "名無しさん");
    assert!(t.digest(time + 2).unwrap().is_empty());
    set_language("ja");
    assert!(!changes.has_changed().unwrap());
    set_language("unsupported");
    assert_eq!(diagnostic(&invalid), english);
    assert_eq!(messages(&t), original);
}

#[test]
fn retained_room_reconciles_posts_and_receipts_across_ephemeral_signers() {
    let room = Room::new("テスト", true).unwrap();
    let now = 2 * WINDOW;
    let mut incumbent = new_transcript(room.clone(), now - 1000);
    let mut newcomer = new_transcript(room.clone(), now);
    let original = incumbent.post("履歴", now - 500, None, None).unwrap();
    let replay = original.encode().unwrap();
    incoming(&mut incumbent, original, now);
    assert_eq!(settle(&mut incumbent, &mut newcomer, now).len(), 1);
    let view = messages(&newcomer);
    assert_eq!(view.len(), 1);
    assert_eq!(view[0]["text"], "履歴");
    assert_eq!(view[0]["mine"], false);
    assert_eq!(view[0]["author"], "Anonymous");
    let id = view[0]["id"].as_str().unwrap();
    assert!(newcomer.retract(id, now).is_err());
    let deletion = incumbent.retract(id, now).unwrap();
    incoming(&mut incumbent, deletion, now);
    let later = now + 3000;
    let receipts = settle(&mut newcomer, &mut incumbent, later);
    assert!(matches!(&receipts[..], [r] if r.dead()));
    assert!(settle(&mut incumbent, &mut newcomer, later).is_empty());
    incoming(
        &mut newcomer,
        serde_json::from_slice(&replay).unwrap(),
        later,
    );
    assert!(messages(&newcomer).is_empty());
}

#[test]
fn live_room_ignores_reconciliation_and_old_or_tampered_posts() {
    let room = Room::new("ライブ", false).unwrap();
    let now = 2 * WINDOW;
    let mut guest = new_transcript(room.clone(), now);
    let old = guest.post("以前", now - SKEW - 1, None, None).unwrap();
    incoming(&mut guest, old, now);
    let Packet::Item(mut bad) = guest.post("改変前", now, None, None).unwrap() else {
        panic!()
    };
    bad.stamp += 1;
    incoming(&mut guest, Packet::Item(bad), now);
    assert!(messages(&guest).is_empty());
    let post = guest.post("今", now, None, None).unwrap();
    incoming(&mut guest, post, now);
    let view = messages(&guest);
    assert_eq!(view.len(), 1);
    assert_eq!(view[0]["mine"], true);
    assert_eq!(view[0]["author"], "Anonymous");
    let key = view[0]["id"].as_str().unwrap().to_owned();
    for packet in [
        Packet::Hello,
        Packet::Need(vec![(key.clone(), false)]),
        Packet::Offer(vec![(key, true, now)]),
    ] {
        assert!(incoming(&mut guest, packet, now).is_empty());
    }
    assert!(guest.expire(now + WINDOW));
    assert!(messages(&guest).is_empty());
}

#[test]
fn parser_binds_room_policy_and_only_accepts_public_relay_bootstrap() {
    let room = Room::new("雑談", true).unwrap();
    let id = iroh::SecretKey::generate().public().to_string();
    let fields = json!({"v": 1, "room": room.id, "name":room.name, "history":true,
                        "peer": id, "relay":"https://aps1-1.relay.n0.iroh.link./"});
    assert!(Invite::parse(&fields.to_string()).is_ok());
    for (key, value) in [
        ("v", json!(2)),
        ("name", json!("質問")),
        ("history", json!(false)),
        ("peer", json!("127.0.0.1:3333")),
        ("relay", json!("https://127.0.0.1/")),
        ("relay", json!("https://secret@relay.example.org/")),
        ("relay", json!("https://relay.example.org/?token=secret")),
        ("token", json!("no")),
    ] {
        let mut altered = fields.clone();
        altered[key] = value;
        assert!(Invite::parse(&altered.to_string()).is_err(), "{altered}");
    }
}

#[test]
fn managed_direct_invites_require_the_certificate_and_matching_version() {
    let private = "42".repeat(32);
    for (scope, version) in [
        (scope::Scope::Public, 3),
        (scope::Scope::from_key_hex(&private).unwrap(), 4),
    ] {
        let (original, key) = scope.create_room("最初の部屋", false).unwrap();
        let renamed = scope
            .revise_room(&original, &key, "新しい名前", false)
            .unwrap();
        let mut fields = json!({
            "v": version, "room": original.id, "name": original.name, "history": false,
            "owner": original.owner, "peer": iroh::SecretKey::generate().public().to_string(),
            "relay": "https://relay.example.org/",
        });
        if version == 4 {
            fields["key"] = json!(private);
            fields["veranda"] = json!("秘密の縁側");
        }
        let accepted = Invite::parse(&fields.to_string()).unwrap();
        assert!(renamed.supersedes(&accepted.room));
        for (field, invalid) in [
            ("name", json!("偽名")),
            ("history", json!(true)),
            ("v", json!(version - 2)),
            ("owner", Value::Null),
        ] {
            let mut changed = fields.clone();
            changed[field] = invalid;
            assert!(Invite::parse(&changed.to_string()).is_err());
        }
        let mut stripped = fields.clone();
        stripped.as_object_mut().unwrap().remove("owner");
        assert!(Invite::parse(&stripped.to_string()).is_err());
        stripped["v"] = json!(version - 2);
        assert!(Invite::parse(&stripped.to_string()).is_err());
        fields["name"] = json!(renamed.name);
        fields["owner"] = json!(renamed.owner);
        assert_eq!(
            Invite::parse(&fields.to_string()).unwrap().room.id,
            original.id
        );
        let closed = scope
            .revise_room(&renamed, &key, &renamed.name, true)
            .unwrap();
        fields["owner"] = json!(closed.owner);
        assert!(Invite::parse(&fields.to_string()).is_err());
        assert!(!fields.to_string().contains(&hex::encode(key.to_bytes())));
    }
}

#[test]
fn evicting_a_withdrawal_does_not_make_its_message_replayable() {
    use ed25519_dalek::SigningKey;
    use protocol::{POSTS, Record};

    let room = Room::new("上限", true).unwrap();
    let key = SigningKey::from_bytes(&[42; 32]);
    let now = 2 * WINDOW;
    let mut guest = new_transcript(room.clone(), now);
    let mut posts = Vec::new();
    for i in 0..=POSTS {
        let stamp = now - (POSTS - i) as i64 * 3 * moderation::SHORT_MS;
        let record = Record::new(&key, &room.id, stamp, "本文").unwrap();
        guest.apply(record.clone());
        posts.push(record);
    }
    assert_eq!(messages(&guest).len(), POSTS);
    let oldest = posts[0].clone();
    for mut record in posts {
        record.erase(&key, &room.id).unwrap();
        guest.apply(record);
    }
    incoming(&mut guest, Packet::Item(oldest), now + POSTS as i64);
    assert!(messages(&guest).is_empty());
}

#[test]
fn lobby_bootstrap_cannot_smuggle_a_room_or_alternate_address() {
    let id = iroh::SecretKey::generate().public().to_string();
    let fields = json!({"v": 1, "kind":"lobby", "peer":id, "relay":"https://relay.example.org/"});
    assert!(Bootstrap::lobby(&fields.to_string()).is_ok());
    assert!(Invite::parse(&fields.to_string()).is_err());
    for (key, value) in [
        ("v", json!(2)),
        ("kind", json!("room")),
        ("room", json!("arbitrary")),
        ("peer", json!("localhost:42")),
        ("relay", json!("http://relay.example.org")),
        ("relay", json!("https://localhost./")),
        ("relay", json!("https://[::1]/")),
        ("relay", json!("https://relay.example.org/api")),
        ("address", json!("wss://untrusted.example.org")),
    ] {
        let mut altered = fields.clone();
        altered[key] = value;
        assert!(Bootstrap::lobby(&altered.to_string()).is_err(), "{altered}");
    }
}

fn create_owned_veranda() -> Value {
    serde_json::from_str(&invite::new_veranda("同じ表示名").unwrap()).unwrap()
}

#[test]
fn browser_owned_verandas_keep_host_authority_separate_from_membership() {
    assert!(invite::new_veranda(" 空白").is_err());
    let a = create_owned_veranda();
    let b = create_owned_veranda();
    let invitation = a["invite"].to_string();
    let seed = a["hostSeed"].as_str().unwrap();
    let key = a["invite"]["key"].as_str().unwrap();
    let (host, endpoint) = Bootstrap::owned(&invitation, seed).unwrap();
    assert_eq!(host.host.id, endpoint.public());
    assert_eq!(host.relay.as_str(), "https://aps1-1.relay.n0.iroh.link/");
    assert_eq!(veranda_id(&invitation).unwrap(), a["id"]);
    assert!(a["id"] != key);
    assert!(seed != key);
    assert!(!invitation.contains(seed));
    assert!(!invitation.contains("hostSeed"));

    let guest = Bootstrap::lobby(&invitation).unwrap();
    assert_eq!(guest.scope.lobby_topic(), host.scope.lobby_topic());
    let (reopened, same_endpoint) = Bootstrap::owned(&invitation, seed).unwrap();
    assert_eq!(reopened.host, host.host);
    assert_eq!(same_endpoint.public(), endpoint.public());
    let other = Bootstrap::lobby(&b["invite"].to_string()).unwrap();
    assert_ne!(other.host.id, host.host.id);
    assert_ne!(other.scope.lobby_topic(), host.scope.lobby_topic());
    assert_ne!(a["id"], b["id"]);
    let mut forwarded = a["invite"].clone();
    forwarded["veranda"] = json!("別名");
    forwarded["peer"] = b["invite"]["peer"].clone();
    assert_eq!(veranda_id(&forwarded.to_string()).unwrap(), a["id"]);
}

#[test]
fn browser_host_rejects_foreign_or_shared_seeds_and_public_invitations() {
    let a = create_owned_veranda();
    let b = create_owned_veranda();
    let invitation = a["invite"].to_string();
    let key = a["invite"]["key"].as_str().unwrap();
    let seed = a["hostSeed"].as_str().unwrap();
    for bad in [key, b["hostSeed"].as_str().unwrap(), "invalid", ""] {
        assert!(Bootstrap::owned(&invitation, bad).is_err());
    }
    let mut leaked = a["invite"].clone();
    leaked["key"] = json!(seed);
    assert!(Bootstrap::owned(&leaked.to_string(), seed).is_err());

    let public = json!({
        "v": 1, "kind": "lobby", "peer": a["invite"]["peer"], "relay": a["invite"]["relay"],
    });
    assert_eq!(veranda_id(&public.to_string()).unwrap(), "public");
    assert!(Bootstrap::owned(&public.to_string(), seed).is_err());
}

#[test]
fn private_room_invite_binds_the_key_and_policy_but_not_the_display_label() {
    let key = "ab".repeat(32);
    let scope = scope::Scope::from_key_hex(&key).unwrap();
    let room = scope.room("質問", true).unwrap();
    let fields = json!({
        "v": 2, "room": room.id, "name": room.name, "history": true,
        "peer": iroh::SecretKey::generate().public().to_string(),
        "relay": "https://relay.example.org/", "veranda": "友人の縁側", "key": key,
    });
    let direct = Invite::parse(&fields.to_string()).unwrap();
    let directory = directory::Directory::new(&direct.bootstrap.scope);
    let topic = room_topic(&direct.room.id).unwrap();
    assert_eq!(direct.room.id, room.id);
    assert!(direct.bootstrap.scope.accepts(&direct.room));
    // Private verandas do not pre-seed legacy defaults; direct v2 invites still validate.
    assert!(directory.room(topic).is_err());
    let public_directory = directory::Directory::new(&scope::Scope::Public);
    assert!(public_directory.room(topic).is_err());
    assert_eq!(
        public_directory
            .room(room_topic(&Room::new("質問", true).unwrap().id).unwrap())
            .unwrap()
            .name,
        "質問"
    );

    let mut renamed = fields.clone();
    renamed["veranda"] = json!("同じ鍵の別名");
    assert_eq!(
        Invite::parse(&renamed.to_string()).unwrap().room.id,
        room.id
    );
    for (key, value) in [
        ("key", json!("ce".repeat(32))),
        ("key", json!("AB".repeat(32))),
        ("key", json!("ab")),
        ("room", json!(Room::new("質問", true).unwrap().id)),
        ("history", json!(false)),
        ("v", json!(1)),
        ("veranda", json!("")),
        ("veranda", json!("改\n行")),
    ] {
        let mut invalid = fields.clone();
        invalid[key] = value;
        assert!(Invite::parse(&invalid.to_string()).is_err(), "{key}");
    }
    let mut stripped = fields;
    stripped["v"] = json!(1);
    stripped.as_object_mut().unwrap().remove("key");
    stripped.as_object_mut().unwrap().remove("veranda");
    assert!(Invite::parse(&stripped.to_string()).is_err());
}

#[test]
fn lobby_parser_never_guesses_the_version_or_ignores_a_present_field() {
    let public = json!({
        "v": 1, "kind": "lobby", "peer": iroh::SecretKey::generate().public().to_string(),
        "relay": "https://relay.example.org/",
    });
    let mut private = public.clone();
    private["v"] = json!(2);
    private["key"] = json!("ef".repeat(32));
    private["veranda"] = json!("うちの縁側");
    assert_ne!(
        Bootstrap::lobby(&private.to_string())
            .unwrap()
            .scope
            .lobby_topic(),
        Bootstrap::lobby(&public.to_string())
            .unwrap()
            .scope
            .lobby_topic(),
    );
    for field in ["key", "veranda"] {
        let mut missing = private.clone();
        missing.as_object_mut().unwrap().remove(field);
        assert!(Bootstrap::lobby(&missing.to_string()).is_err());
        for value in [Value::Null, private[field].clone()] {
            let mut extra = public.clone();
            extra[field] = value;
            assert!(Bootstrap::lobby(&extra.to_string()).is_err());
        }
    }
    let duplicate = private.to_string().replacen('{', r#"{"key":"other","#, 1);
    assert!(Bootstrap::lobby(&duplicate).is_err());
    private["room"] = Value::Null;
    assert!(Bootstrap::lobby(&private.to_string()).is_err());
}

#[test]
fn live_reentry_keeps_local_posts_without_serving_them() {
    let time = 2 * WINDOW;
    let mut ledger = new_transcript(Room::new("中継のみ", false).unwrap(), time);
    let packet = ledger.post("切り替え前", time, None, None).unwrap();
    incoming(&mut ledger, packet, time);
    let id = messages(&ledger)[0]["id"].as_str().unwrap().to_owned();
    let rejoined = time + SKEW + 1;
    ledger.resume(rejoined);
    assert_eq!(messages(&ledger)[0]["id"], id);
    let receipt = ledger.retract(&id, rejoined).unwrap();
    assert!(incoming(&mut ledger, Packet::Need(vec![(id, false)]), rejoined).is_empty());
    assert!(ledger.digest(rejoined).unwrap().is_empty());
    incoming(&mut ledger, receipt, rejoined);
    assert!(messages(&ledger).is_empty());
    assert_eq!(
        serde_json::to_value(transcript::Messages(None)).unwrap(),
        json!([])
    );
}

#[test]
fn restored_signer_can_withdraw_its_post_and_sync_offline_work() {
    let time = 2 * WINDOW;
    let room = Room::new("再入室", true).unwrap();
    let secret = [21; 32];
    let key = ed25519_dalek::SigningKey::from_bytes(&secret);
    let trip = ed25519_dalek::SigningKey::from_bytes(&[37; 32]);
    let own =
        protocol::Record::named(&key, &room.id, time, "一人で投稿", "縁", Some(&trip)).unwrap();
    let label = own.display_author().unwrap();
    let id = own.id(&room.id);
    let mut guest = Transcript::restore(
        room.clone(),
        time + 1,
        storage::Stored {
            revision: 0,
            history: history::History::default(),
            key: secret,
            records: vec![own],
            floor: None,
        },
    );
    assert_eq!(messages(&guest)[0]["mine"], true);
    assert_eq!(messages(&guest)[0]["author"], label);
    let mut peer = new_transcript(room, time + 1);
    assert_eq!(settle(&mut guest, &mut peer, time + 1).len(), 1);
    assert_eq!(messages(&peer)[0]["text"], "一人で投稿");
    assert_eq!(messages(&peer)[0]["author"], label);
    assert_eq!(messages(&peer)[0]["mine"], false);
    assert!(peer.retract(&id, time + 1).is_err());
    let withdrawal = guest.retract(&id, time + 1).unwrap();
    incoming(&mut peer, withdrawal, time + 1);
    assert!(messages(&peer).is_empty());
}

#[test]
fn private_archive_is_readable_but_sync_and_explicit_need_only_serve_the_wire_window() {
    let time = 3 * WINDOW;
    let room = scope::Scope::from_key_hex(&"73".repeat(32))
        .unwrap()
        .room("個人用", true)
        .unwrap();
    let secret = [45; 32];
    let key = ed25519_dalek::SigningKey::from_bytes(&secret);
    let old = protocol::Record::new(&key, &room.id, time - WINDOW, "端末のみ").unwrap();
    let mut records = vec![old.clone()];
    for i in 0..=protocol::POSTS {
        records.push(protocol::Record::new(&key, &room.id, time - 500 + i as i64, "投稿").unwrap());
    }
    let excess = records[1].clone();
    let recent = records.last().unwrap().clone();
    let id = |r: &protocol::Record| r.id(&room.id);
    let mut t = Transcript::restore(
        room.clone(),
        time,
        storage::Stored {
            revision: 0,
            key: secret,
            records,
            floor: None,
            history: history::History {
                days: 60,
                posts: 2000,
            },
        },
    );
    let view = messages(&t);
    assert_eq!(view.len(), protocol::POSTS + 2);
    assert_eq!(view[0]["id"], id(&old));
    assert_eq!(view[1]["id"], id(&excess));
    assert_eq!(view[0]["mine"], true);
    assert_eq!(view[0]["retractable"], false);
    assert!(t.retract(&id(&old), time).is_err());
    let mut newcomer = new_transcript(room.clone(), time);
    let shared: std::collections::BTreeSet<_> =
        settle(&mut newcomer, &mut t, time).iter().map(id).collect();
    assert_eq!(shared.len(), protocol::POSTS);
    for r in [&old, &excess] {
        assert!(!shared.contains(&id(r)));
        assert!(incoming(&mut t, Packet::Need(vec![(id(r), false)]), time).is_empty());
    }
    assert_eq!(
        incoming(&mut t, Packet::Need(vec![(id(&recent), false)]), time).len(),
        1
    );
    let mut receipt = excess.clone();
    receipt.erase(&key, &room.id).unwrap();
    incoming(&mut t, Packet::Item(receipt), time);
    incoming(&mut t, Packet::Item(excess.clone()), time);
    assert!(!messages(&t).iter().any(|m| m["id"] == id(&excess)));
    let replies = incoming(&mut t, Packet::Need(vec![(id(&excess), true)]), time);
    assert!(matches!(&replies[..], [Packet::Item(r)] if r.dead()));
}

#[test]
fn handle_changes_and_equal_names_never_change_old_labels_or_ownership() {
    let time = 2 * WINDOW;
    let room = Room::new("投稿名", true).unwrap();
    let mut me = new_transcript(room.clone(), time);
    let peer = new_transcript(room, time);
    for packet in [
        me.post("設定前", time, None, None).unwrap(),
        me.post("設定後", time + 1, Some("同じ名"), None).unwrap(),
        peer.post("別の人", time + 2, Some("同じ名"), None).unwrap(),
        me.post("解除後", time + 3, None, None).unwrap(),
    ] {
        incoming(&mut me, packet, time + 3);
    }
    let view = messages(&me);
    let expected = [
        ("Anonymous", true),
        ("同じ名", true),
        ("同じ名", false),
        ("Anonymous", true),
    ];
    assert_eq!(view.len(), expected.len());
    for (post, (label, mine)) in view.iter().zip(expected) {
        assert_eq!(post["author"], label);
        assert_eq!(post["mine"], mine);
    }
}

#[test]
fn restore_floor_and_unseen_withdrawal_prevent_peer_replays() {
    let time = 2 * WINDOW;
    let room = Room::new("保持境界", true).unwrap();
    let secret = [31; 32];
    let key = ed25519_dalek::SigningKey::from_bytes(&secret);
    let old = protocol::Record::new(&key, &room.id, time - 1, "境界上").unwrap();
    let post = protocol::Record::new(&key, &room.id, time, "取り消し済み").unwrap();
    let mut receipt = post.clone();
    receipt.erase(&key, &room.id).unwrap();
    let floor = Some((old.stamp, old.id(&room.id)));
    let mut peer = new_transcript(room.clone(), time);
    incoming(&mut peer, Packet::Item(old.clone()), time);
    let mut guest = Transcript::restore(
        room,
        time,
        storage::Stored {
            revision: 0,
            history: history::History::default(),
            key: secret,
            records: vec![old.clone(), receipt],
            floor,
        },
    );
    for replay in [old, post] {
        incoming(&mut guest, Packet::Item(replay), time);
    }
    assert!(messages(&guest).is_empty());
    // The peer learns of the withdrawal, and its older post is not requested again.
    let shared = settle(&mut peer, &mut guest, time);
    assert!(matches!(&shared[..], [r] if r.dead()));
}

#[test]
fn an_eviction_floor_still_lets_a_held_post_be_withdrawn() {
    let time = 2 * WINDOW;
    let room = Room::new("保持境界", true).unwrap();
    let key = ed25519_dalek::SigningKey::from_bytes(&[32; 32]);
    let held = protocol::Record::new(&key, &room.id, time - 2, "保存済み").unwrap();
    let unseen = protocol::Record::new(&key, &room.id, time - 2, "未取得").unwrap();
    let evicted = protocol::Record::new(&key, &room.id, time - 1, "破棄済み").unwrap();
    let mut peer = new_transcript(room.clone(), time);
    for post in [&held, &unseen] {
        let mut receipt = post.clone();
        receipt.erase(&key, &room.id).unwrap();
        incoming(&mut peer, Packet::Item(receipt), time);
    }
    let mut guest = Transcript::restore(
        room.clone(),
        time,
        storage::Stored {
            revision: 0,
            history: history::History::default(),
            key: [33; 32],
            records: vec![held.clone()],
            floor: Some((evicted.stamp, evicted.id(&room.id))),
        },
    );
    assert_eq!(messages(&guest).len(), 1);
    // IndexedDB applies this withdrawal below the floor; the other one has nothing to erase.
    let shared = settle(&mut peer, &mut guest, time);
    assert!(matches!(&shared[..], [r] if r.dead() && r.id(&room.id) == held.id(&room.id)));
}

#[test]
fn stale_tab_adopts_transaction_winner_and_does_not_forward_replayed_body() {
    let time = 2 * WINDOW;
    let room = Room::new("複数タブ", true).unwrap();
    let key = ed25519_dalek::SigningKey::from_bytes(&[15; 32]);
    let post = protocol::Record::new(&key, &room.id, time, "古い表示").unwrap();
    let mut receipt = post.clone();
    receipt.erase(&key, &room.id).unwrap();
    let mut guest = new_transcript(room, time);
    guest.apply(post.clone());
    let (changed, wire) = guest
        .committed(
            post.clone(),
            storage::Merge {
                base: 0,
                revision: 1,
                history: history::History::default(),
                kept: false,
                withdrawal: Some(receipt),
                rejected: None,
                floor: None,
            },
            time,
            true,
        )
        .unwrap();
    assert!(changed && wire.is_none());
    incoming(&mut guest, Packet::Item(post), time);
    assert!(messages(&guest).is_empty());
}

#[test]
fn only_in_window_room_bound_records_reach_persistence() {
    let time = 2 * WINDOW;
    let room = Room::new("検証", true).unwrap();
    let foreign = Room::new("別室", true).unwrap();
    let key = ed25519_dalek::SigningKey::from_bytes(&[17; 32]);
    let mut invalid_receipt = protocol::Record::new(&key, &room.id, time, "改変").unwrap();
    invalid_receipt.erase(&key, &room.id).unwrap();
    invalid_receipt.stamp -= 1;
    let mut guest = new_transcript(room.clone(), time);
    for invalid in [
        invalid_receipt,
        protocol::Record::new(&key, &foreign.id, time, "別室の発言").unwrap(),
        protocol::Record::new(&key, &room.id, time - WINDOW, "期限切れ").unwrap(),
        protocol::Record::new(&key, &room.id, time + SKEW + 1, "未来").unwrap(),
    ] {
        assert!(matches!(
            guest.receive(Packet::Item(invalid), time).unwrap(),
            transcript::Incoming::Replies(replies) if replies.is_empty()
        ));
    }
}

#[test]
fn local_rules_filter_the_snapshot_not_the_signed_archive() {
    let time = 3 * WINDOW;
    let room = Room::new("filtered archive", true).unwrap();
    let author = ed25519_dalek::SigningKey::from_bytes(&[13; 32]);
    let other = ed25519_dalek::SigningKey::from_bytes(&[14; 32]);
    let record = |key, stamp, text| {
        protocol::Record::named(key, &room.id, stamp, text, "same label", None).unwrap()
    };
    let old = record(&author, time - WINDOW, "OLD Secret");
    let visible = record(&other, time - 1, "not secret");
    let post = record(&author, time, "[Secret] body");
    let id = post.id(&room.id);
    let key = post.author.clone();
    let fresh = record(&author, time, "never stored");
    let mut receipt = post.clone();
    receipt.erase(&author, &room.id).unwrap();
    let mut t = Transcript::restore(
        room.clone(),
        time,
        storage::Stored {
            revision: 0,
            history: history::History {
                days: 60,
                posts: 500,
            },
            key: author.to_bytes(),
            records: vec![old, visible, post],
            floor: None,
        },
    );
    let original = messages(&t);
    assert_eq!(original[2]["sender_key"], key);
    t.moderation.rules.apply("add_word", " Secret ").unwrap();
    assert_eq!(messages(&t), vec![original[1].clone()]);
    assert!(t.current_wire(&id, time).unwrap().is_some());
    t.moderation.rules.apply("remove_word", "Secret").unwrap();
    t.moderation.rules.apply("add_word", "same label").unwrap();
    assert_eq!(messages(&t), original); // Display names are not message bodies.
    t.moderation.rules.apply("mute", &key).unwrap();
    assert_eq!(messages(&t), vec![original[1].clone()]);
    let pending = t.current_wire(&id, time).unwrap().unwrap();
    let old_offer = Packet::Offer(vec![(id.clone(), false, time)])
        .encode()
        .unwrap();
    t.moderation.rules.apply("block", &key).unwrap();
    assert!(t.refresh_wire(pending.clone(), time).unwrap().is_none());
    assert!(t.refresh_wire(old_offer.clone(), time).unwrap().is_none());
    assert!(t.post("blocked locally", time, None, None).is_err());
    assert!(t.retract(&id, time).is_ok());
    incoming(&mut t, Packet::Item(fresh), time);
    let shared = settle(&mut t, &mut new_transcript(room.clone(), time), time);
    assert!(matches!(&shared[..], [r] if original[1]["id"] == r.id(&room.id)));
    assert!(incoming(&mut t, Packet::Need(vec![(id.clone(), false)]), time).is_empty());
    t.moderation.rules.apply("allow", &key).unwrap();
    assert_eq!(messages(&t), original);
    t.moderation.rules.apply("block", &key).unwrap();
    incoming(&mut t, Packet::Item(receipt), time);
    let wire = t.refresh_wire(pending, time).unwrap().unwrap();
    assert!(
        matches!(serde_json::from_slice::<Packet>(&wire).unwrap(), Packet::Item(r) if r.dead())
    );
    let wire = t.refresh_wire(old_offer, time).unwrap().unwrap();
    assert!(
        matches!(serde_json::from_slice::<Packet>(&wire).unwrap(), Packet::Offer(entries) if entries == vec![(id.clone(), true, time)])
    );
    let replies = incoming(&mut t, Packet::Need(vec![(id, true)]), time);
    assert!(matches!(&replies[..], [Packet::Item(r)] if r.dead()));
    t.moderation.rules.apply("allow", &key).unwrap();
    assert_eq!(messages(&t), original[..2]);
}

#[test]
fn signed_buckets_ignore_replays_invalid_items_and_receipt_only_ids() {
    use moderation::{LONG_MS, SHORT_MS};
    let room = Room::new("signed windows", true).unwrap();
    let start = 2 * WINDOW; // Exactly on both UTC boundaries.
    let arrival = start + WINDOW - 1;
    let author = ed25519_dalek::SigningKey::from_bytes(&[22; 32]);
    let other = ed25519_dalek::SigningKey::from_bytes(&[23; 32]);
    let item = |key, stamp| protocol::Record::new(key, &room.id, stamp, "post").unwrap();
    let mut t = new_transcript(room.clone(), arrival);
    let mut forgery = item(&author, start);
    forgery.stamp += 1;
    incoming(&mut t, Packet::Item(forgery), arrival);
    let mut receipt_only = item(&author, start);
    receipt_only.erase(&author, &room.id).unwrap();
    incoming(&mut t, Packet::Item(receipt_only), arrival);
    let first = item(&author, start);
    incoming(&mut t, Packet::Item(first.clone()), arrival);
    incoming(&mut t, Packet::Item(first.clone()), arrival);
    for _ in 1..5 {
        incoming(&mut t, Packet::Item(item(&author, start)), arrival);
    }
    assert_eq!(messages(&t).len(), 5);
    let mut withdrawal = first;
    withdrawal.erase(&author, &room.id).unwrap();
    incoming(&mut t, Packet::Item(withdrawal), arrival);
    incoming(
        &mut t,
        Packet::Item(item(&author, start + SHORT_MS - 1)),
        arrival,
    );
    assert_eq!(messages(&t).len(), 4); // Withdrawing does not refund a slot.
    for bucket in 1..6 {
        for _ in 0..5 {
            incoming(
                &mut t,
                Packet::Item(item(&author, start + bucket * SHORT_MS)),
                arrival,
            );
        }
    }
    incoming(
        &mut t,
        Packet::Item(item(&author, start + LONG_MS - 1)),
        arrival,
    );
    assert_eq!(messages(&t).len(), 29);
    incoming(&mut t, Packet::Item(item(&other, start)), arrival);
    incoming(
        &mut t,
        Packet::Item(item(&author, start + LONG_MS)),
        arrival,
    );
    assert_eq!(messages(&t).len(), 31);
}

#[test]
fn live_sender_budget_survives_the_display_cache_and_is_room_scoped() {
    let room = Room::new("first", false).unwrap();
    let time = 2 * WINDOW;
    let key = ed25519_dalek::SigningKey::from_bytes(&[9; 32]);
    let mut first = Transcript::new(room.clone(), time, key.clone());
    for _ in 0..5 {
        let post = first.post("live", time, None, None).unwrap();
        incoming(&mut first, post, time);
    }
    let budget = first.budget.take().unwrap();
    drop(first);
    let mut returned = Transcript::new(room, time, key.clone());
    returned.budget = Some(budget.clone());
    assert!(messages(&returned).is_empty());
    assert!(returned.post("sixth", time, None, None).is_err());
    assert!(
        returned
            .post("next window", time + moderation::SHORT_MS, None, None)
            .is_ok()
    );
    let mut other = Transcript::new(Room::new("second", false).unwrap(), time, key);
    other.budget = Some(budget);
    assert!(other.post("different room", time, None, None).is_ok());
}
