use super::*;
use crate::blob::Kind;
use crate::cli_peer::Operation;
use crate::moderation::{LONG_MS, SHORT_MS};
use crate::protocol::{Image, Rich, UploadImage};

fn receive(model: &mut Model, room: &str, record: Record) -> Result<()> {
    model.event(Event::Room(room.to_owned(), Packet::Item(record).encode()?))?;
    Ok(())
}

fn rule(model: &mut Model, room: &str, action: &str, value: &str) -> Result<()> {
    assert!(
        model
            .action(
                "moderate",
                json!({"room":room,"action":action,"value":value})
            )?
            .is_empty()
    );
    Ok(())
}

fn need(model: &mut Model, room: &str, id: &str) -> Result<Vec<Vec<u8>>> {
    Ok(sent(model.event(Event::Room(
        room.to_owned(),
        Packet::Need(vec![(id.to_owned(), false)]).encode()?,
    ))?))
}

#[test]
fn rich_image_visibility_follows_current_room_and_live_policy() -> Result<()> {
    use base64::{Engine, engine::general_purpose::STANDARD};

    let dir = tempdir()?;
    let mut reader = public_model(dir.path())?;
    let room = enter(&mut reader, "images", true)?;
    let mut editor = public_model(dir.path())?;
    enter(&mut editor, "images", true)?;

    // A 1×1 GIF with a comment extension larger than a gossip packet.
    let mut image_bytes =
        STANDARD.decode("R0lGODlhAQABAIAAAP///wAAACH5BAEAAAAALAAAAAABAAEAAAICRAEAOw==")?;
    image_bytes.pop();
    image_bytes.extend([0x21, 0xfe]);
    for _ in 0..24 {
        image_bytes.push(255);
        image_bytes.extend([b'x'; 255]);
    }
    image_bytes.extend([0, 0x3b]);
    let image = Image::from_bytes(&image_bytes)?;
    let sender = SigningKey::from_bytes(&[11; 32]);
    let mine = reader.joined.as_ref().unwrap().author.clone();
    let reference = Record::new(&sender, &room, now() - 100, "reference")?;
    let original = reference.id(&room);
    receive(&mut reader, &room, reference)?;
    let mut post = Record::rich(
        &sender,
        &room,
        now(),
        "attached",
        None,
        Rich {
            reply_to: Some(original.clone()),
            mentions: vec![mine.clone()],
            image: Some(image.clone()),
            ..Rich::default()
        },
    )?;
    let id = post.id(&room);
    let key = post.author.clone();
    let wire = Packet::Item(post.clone()).encode()?;
    assert!(wire.len() <= FRAME);
    let mut q = VecDeque::new();
    let mut watch = reader
        .peer_command(Operation::Watch { room: room.clone() }, &mut q)?
        .events
        .unwrap();
    reader.event(Event::Room(room.clone(), wire.clone()))?;
    let message = watch.messages.try_recv()?;
    let expected = json!({"reply_to": original, "mentions": [mine],
        "image": image});
    assert_eq!(message["message"]["rich"], expected);
    assert_eq!(message["message"]["mentioned"], true);
    let state = reader.state()?;
    assert_eq!(state["rich_messages"], true);
    assert_eq!(state["messages"][0]["mentioned"], false);
    assert!(state["messages"][0].get("rich").is_none());
    assert_eq!(state["messages"][1]["rich"], expected);
    assert_eq!(state["messages"][1]["mentioned"], true);
    let read = reader.peer_command(
        Operation::Read {
            room: room.clone(),
            limit: 1,
        },
        &mut q,
    )?;
    assert_eq!(read.value["messages"][0]["rich"], expected);
    let ImageRequest::Fetch(blob_key) = reader.image(&id)? else {
        panic!("descriptor must not carry data")
    };
    assert!(reader.share_image(&blob_key, Kind::Original)?.is_none());
    // A successful explicit download attaches verified bytes to the retained post.
    assert!(reader.finish_image(&blob_key, b"invalid").is_err());
    let payload: UploadImage =
        serde_json::from_value(reader.finish_image(&blob_key, &image_bytes)?)?;
    assert_eq!(payload.bytes()?, image_bytes);
    let cli_image = reader.peer_command(
        Operation::Image {
            room: room.clone(),
            id: id.clone(),
        },
        &mut q,
    )?;
    assert_eq!(
        serde_json::from_value::<UploadImage>(cli_image.value)?.bytes()?,
        image_bytes
    );
    assert_eq!(need(&mut reader, &room, &id)?, [wire]);
    rule(&mut editor, &room, "mute", &key)?;
    assert!(reader.image(&id).is_err());
    assert_eq!(
        reader.share_image(&blob_key, Kind::Original)?,
        Some(image_bytes.clone())
    );
    rule(&mut editor, &room, "allow", &key)?;
    rule(&mut editor, &room, "add_word", "attached")?;
    assert!(reader.image(&id).is_err());
    assert_eq!(
        reader.share_image(&blob_key, Kind::Original)?,
        Some(image_bytes.clone())
    );
    rule(&mut editor, &room, "remove_word", "attached")?;
    rule(&mut editor, &room, "block", &key)?;
    assert!(reader.image(&id).is_err());
    assert!(reader.share_image(&blob_key, Kind::Original)?.is_none());
    rule(&mut editor, &room, "allow", &key)?;
    enter(&mut reader, "other images", true)?;
    assert!(reader.image(&id).is_err());
    enter(&mut reader, "images", true)?;
    let ImageRequest::Ready(image) = reader.image(&id)? else {
        panic!("download was not retained")
    };
    assert_eq!(image.bytes()?, image_bytes);
    post.erase(&sender, &room)?;
    receive(&mut editor, &room, post)?;
    // No tick/state refresh is needed to notice a retraction by another session.
    assert!(reader.image(&id).is_err());
    assert!(reader.share_image(&blob_key, Kind::Original)?.is_none());
    assert!(reader.finish_image(&blob_key, &image_bytes).is_err());
    assert_eq!(
        reader
            .durable
            .query_row("SELECT count(*) FROM attachments", [], |r| r
                .get::<_, i64>(0))?,
        0
    );
    Ok(())
}

#[test]
fn received_preview_is_independent_and_rechecked_against_current_visibility() -> Result<()> {
    use crate::thumbnail::Preview;

    let dir = tempdir()?;
    let mut reader = public_model(dir.path())?;
    let room = enter(&mut reader, "previews", true)?;
    let mut editor = public_model(dir.path())?;
    enter(&mut editor, "previews", true)?;
    let mut original = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(16, 12).write_to(&mut original, image::ImageFormat::Png)?;
    let image = Image::from_bytes(original.get_ref())?;
    // A remote author signs the same metadata a v0.14 peer receives.
    let sender = SigningKey::from_bytes(&[41; 32]);
    let mut post = Record::rich(
        &sender,
        &room,
        now(),
        "preview",
        None,
        Rich {
            image: Some(image),
            ..Rich::default()
        },
    )?;
    let id = post.id(&room);
    let author = post.author.clone();
    receive(&mut reader, &room, post.clone())?;
    let request = json!({"id":id});
    let ImageRequest::FetchThumbnail(key, expected_author) = reader.thumbnail_request(&request)?
    else {
        panic!("remote preview should be fetched on demand");
    };
    assert_eq!(expected_author, author);
    let preview = Preview::create(&sender, &key, original.get_ref()).context("valid preview")?;
    let wire = preview.encode()?;
    assert!(reader.finish_thumbnail(&key, b"invalid").is_err());
    assert!(reader.share_image(&key, Kind::Thumbnail)?.is_none());
    rule(&mut editor, &room, "mute", &author)?;
    assert!(reader.thumbnail_request(&request).is_err());
    assert!(reader.finish_thumbnail(&key, &wire).is_err());
    rule(&mut editor, &room, "allow", &author)?;
    enter(&mut reader, "other previews", true)?;
    assert!(reader.finish_thumbnail(&key, &wire).is_err());
    enter(&mut reader, "previews", true)?;
    let payload: UploadImage = serde_json::from_value(reader.finish_thumbnail(&key, &wire)?)?;
    assert_eq!(payload.data, preview.data);
    assert!(matches!(reader.image(&id)?, ImageRequest::Fetch(_)));
    assert!(reader.share_image(&key, Kind::Original)?.is_none());
    assert_eq!(
        reader.share_image(&key, Kind::Thumbnail)?,
        Some(wire.clone())
    );
    rule(&mut editor, &room, "block", &author)?;
    assert!(reader.share_image(&key, Kind::Thumbnail)?.is_none());
    assert!(reader.thumbnail_request(&request).is_err());
    rule(&mut editor, &room, "allow", &author)?;
    post.erase(&sender, &room)?;
    receive(&mut editor, &room, post)?;
    assert!(reader.thumbnail_request(&request).is_err());
    assert!(reader.finish_thumbnail(&key, &wire).is_err());
    assert!(reader.share_image(&key, Kind::Thumbnail)?.is_none());
    Ok(())
}

#[test]
fn stale_sessions_enforce_block_at_ingest_transfer_and_dispatch_without_erasing_archives()
-> Result<()> {
    let dir = tempdir()?;
    let mut reader = public_model(dir.path())?;
    let room = enter(&mut reader, "block-test", true)?;
    let mut editor = public_model(dir.path())?;
    enter(&mut editor, "block-test", true)?;
    let author = SigningKey::from_bytes(&[11; 32]);
    let other = SigningKey::from_bytes(&[12; 32]);
    let trip = SigningKey::from_bytes(&[13; 32]);
    let t = now() - 100;
    let post = Record::named(&author, &room, t, "kept on disk", "reader", Some(&trip))?;
    let id = post.id(&room);
    let key = post.author.clone();
    receive(&mut reader, &room, post.clone())?;
    let same_display = Record::named(&other, &room, t + 1, "not blocked", "reader", Some(&trip))?;
    let other_id = same_display.id(&room);
    receive(&mut reader, &room, same_display)?;
    let old = need(&mut reader, &room, &id)?.pop().unwrap();
    let mut dispatch = DispatchPolicy::default();
    dispatch.permits(
        &reader,
        &mut Cmd::Join(reader.joined.as_ref().unwrap().room.clone()),
    )?;
    let mut old_offer = Cmd::Send(
        Packet::Offer(vec![
            (id.clone(), false, t),
            (other_id.clone(), false, t + 1),
        ])
        .encode()?,
    );
    let mut q = VecDeque::new();
    let watcher = reader
        .peer_command(Operation::Watch { room: room.clone() }, &mut q)?
        .events
        .unwrap();
    rule(&mut editor, &room, "block", &key)?;
    assert!(need(&mut reader, &room, &id)?.is_empty());
    assert!(watcher.current.has_changed().is_err());
    assert!(!dispatch.permits(&reader, &mut Cmd::Send(old))?);
    assert!(dispatch.permits(&reader, &mut old_offer)?);
    let Cmd::Send(bytes) = old_offer else {
        unreachable!()
    };
    assert!(
        matches!(serde_json::from_slice(&bytes)?, Packet::Offer(items) if items == [(other_id.clone(), false, t + 1)])
    );
    let fresh = tempdir()?;
    let mut newcomer = public_model(fresh.path())?;
    enter(&mut newcomer, "block-test", true)?;
    let digest = reader.digest_room(&room, now())?;
    let shared = settle(&mut reader, &mut newcomer, &room, digest)?;
    assert_eq!(shared.len(), 1);
    assert_eq!(shared[0].id(&room), other_id);
    let unseen = Record::new(&author, &room, t + 2, "never store me")?;
    let lost = unseen.id(&room);
    receive(&mut reader, &room, unseen)?;
    assert_eq!(reader.state()?["messages"].as_array().unwrap().len(), 1);
    assert_eq!(reader.state()?["messages"][0]["text"], "not blocked");
    rule(&mut editor, &room, "allow", &key)?;
    assert_eq!(reader.state()?["messages"][0]["sender_key"], key);
    assert_eq!(need(&mut reader, &room, &id)?.len(), 1);
    assert!(need(&mut reader, &room, &lost)?.is_empty());
    rule(&mut editor, &room, "block", &key)?;
    let mut receipt = post;
    receipt.erase(&author, &room)?;
    receive(&mut reader, &room, receipt)?;
    let response = need(&mut reader, &room, &id)?.pop().unwrap();
    assert!(matches!(serde_json::from_slice(&response)?,Packet::Item(rec) if rec.dead()));
    assert!(dispatch.permits(&reader, &mut Cmd::Send(response))?);
    rule(&mut editor, &room, "allow", &key)?;
    assert_eq!(reader.state()?["messages"].as_array().unwrap().len(), 1);
    Ok(())
}

#[test]
fn display_rules_filter_before_cli_limit_and_watch_emission_but_never_stop_sync() -> Result<()> {
    let dir = tempdir()?;
    let mut m = public_model(dir.path())?;
    assert!(m.state()?["moderation"].is_null());
    let room = enter(&mut m, "display", true)?;
    let key = m.joined.as_ref().unwrap().author.clone();
    let allowed = Record::new(
        &SigningKey::from_bytes(&[19; 32]),
        &room,
        now() - 1000,
        "visible",
    )?;
    let allowed_id = allowed.id(&room);
    receive(&mut m, &room, allowed)?;
    rule(&mut m, &room, "add_word", "  Hidden ")?;
    let mut q = VecDeque::new();
    let mut watch = m
        .peer_command(Operation::Watch { room: room.clone() }, &mut q)?
        .events
        .unwrap();
    let wire = sent(m.action("send", json!({"text":"a Hidden line"}))?)
        .pop()
        .unwrap();
    let Packet::Item(post) = serde_json::from_slice(&wire)? else {
        unreachable!()
    };
    assert!(matches!(
        watch.messages.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));
    assert_eq!(need(&mut m, &room, &post.id(&room))?, [wire]);
    let read = m.peer_command(
        Operation::Read {
            room: room.clone(),
            limit: 1,
        },
        &mut q,
    )?;
    assert_eq!(read.value["messages"][0]["id"], allowed_id);
    rule(&mut m, &room, "mute", &key)?;
    assert!(watch.current.has_changed().is_err());
    rule(&mut m, &room, "remove_word", "Hidden")?;
    assert_eq!(m.state()?["messages"].as_array().unwrap().len(), 1);
    let different = enter(&mut m, "different", true)?;
    assert!(rule(&mut m, &room, "allow", &key).is_err());
    assert_eq!(m.state()?["moderation"]["muted"], json!([]));
    assert_ne!(different, room);
    drop(m);
    let mut reopened = public_model(dir.path())?;
    enter(&mut reopened, "display", true)?;
    assert_eq!(reopened.state()?["messages"].as_array().unwrap().len(), 1);
    assert_eq!(reopened.state()?["moderation"]["muted"], json!([key]));
    assert_eq!(need(&mut reopened, &room, &post.id(&room))?.len(), 1);
    rule(&mut reopened, &room, "allow", &key)?;
    assert_eq!(reopened.state()?["messages"][1]["text"], "a Hidden line");
    let mut private = Model::open(
        dir.path(),
        vec![],
        Scope::from_key_hex(&"a1".repeat(32))?,
        Some("private".into()),
        None,
        History::default(),
        Language::En,
    )?;
    rule(&mut reopened, &room, "add_word", "local only")?;
    enter(&mut private, "display", true)?;
    assert_eq!(private.state()?["moderation"]["words"], json!([]));
    Ok(())
}

#[test]
fn signed_window_budget_survives_duplicates_invalid_proofs_withdrawals_and_restart() -> Result<()> {
    let dir = tempdir()?;
    let mut m = public_model(dir.path())?;
    let room = enter(&mut m, "budget", true)?;
    let key = SigningKey::from_bytes(&[24; 32]);
    let t = (now().div_euclid(LONG_MS) - 2) * LONG_MS;
    let first = Record::new(&key, &room, t, "first")?;
    let mut forged = first.clone();
    if let Body::Message { text, .. } = &mut forged.body {
        *text = "forged".into();
    }
    receive(&mut m, &room, forged)?;
    for _ in 0..3 {
        receive(&mut m, &room, first.clone())?;
    }
    let mut only_receipt = Record::new(&key, &room, t, "never admitted")?;
    only_receipt.erase(&key, &room)?;
    receive(&mut m, &room, only_receipt)?;
    for _ in 1..5 {
        receive(&mut m, &room, Record::new(&key, &room, t, "ok")?)?;
    }
    receive(&mut m, &room, Record::new(&key, &room, t, "short excess")?)?;
    let mut mark = first;
    mark.erase(&key, &room)?;
    receive(&mut m, &room, mark)?;
    receive(
        &mut m,
        &room,
        Record::new(&key, &room, t, "no recycled slot")?,
    )?;
    drop(m);
    let mut m = public_model(dir.path())?;
    enter(&mut m, "budget", true)?;
    receive(&mut m, &room, Record::new(&key, &room, t, "still no slot")?)?;
    assert_eq!(m.state()?["messages"].as_array().unwrap().len(), 4);
    for bucket in 1..6 {
        for _ in 0..5 {
            receive(
                &mut m,
                &room,
                Record::new(&key, &room, t + bucket * SHORT_MS, "ok")?,
            )?;
        }
    }
    receive(
        &mut m,
        &room,
        Record::new(&key, &room, t + 7 * SHORT_MS, "long excess")?,
    )?;
    // Same arrival time, different signed window or different posting key: both admitted.
    receive(
        &mut m,
        &room,
        Record::new(&key, &room, t + LONG_MS, "next window")?,
    )?;
    receive(
        &mut m,
        &room,
        Record::new(&SigningKey::from_bytes(&[25; 32]), &room, t, "other key")?,
    )?;
    let state = m.state()?;
    assert_eq!(state["messages"].as_array().unwrap().len(), 31);
    assert!(!state.to_string().contains("excess"));
    Ok(())
}

#[test]
fn live_sends_fail_before_broadcast_without_persisting_the_live_rate_ledger() -> Result<()> {
    let dir = tempdir()?;
    let mut m = public_model(dir.path())?;
    let room = enter(&mut m, "live budget", false)?;
    let j = m.joined.as_ref().unwrap();
    let (key, author) = (j.key.clone(), j.author.clone());
    let t = now().div_euclid(SHORT_MS) * SHORT_MS;
    let mut first = String::new();
    for stamp in [t, t + SHORT_MS] {
        for _ in 0..5 {
            let body = Record::new(&key, &room, stamp, "live")?;
            if first.is_empty() {
                first = body.id(&room);
            }
            receive(&mut m, &room, body)?;
        }
    }
    assert!(
        m.action("send", json!({"text":"over budget"}))
            .unwrap_err()
            .to_string()
            .contains("Wait")
    );
    rule(&mut m, &room, "block", &author)?;
    assert!(
        m.action("send", json!({"text":"blocked"}))
            .unwrap_err()
            .to_string()
            .contains("Unblock")
    );
    assert_eq!(sent(m.action("retract", json!({"id":first}))?).len(), 1);
    rule(&mut m, &room, "allow", &author)?;
    assert!(
        m.action("send", json!({"text":"withdrawal did not free a slot"}))
            .unwrap_err()
            .to_string()
            .contains("Wait")
    );
    rule(&mut m, &room, "block", &author)?;
    let persisted: i64 = m
        .durable
        .query_row("SELECT count(*) FROM post_budget", [], |r| r.get(0))?;
    assert_eq!(persisted, 0);
    drop(m);
    let mut m = public_model(dir.path())?;
    enter(&mut m, "live budget", false)?;
    assert_eq!(m.state()?["moderation"]["blocked"], json!([author]));
    assert_eq!(m.state()?["messages"], json!([]));
    Ok(())
}

#[test]
fn live_withdrawals_survive_an_unreadable_policy_table() -> Result<()> {
    withdrawals_survive_an_unreadable_policy_table(false)
}

#[test]
fn retained_withdrawals_survive_an_unreadable_policy_table() -> Result<()> {
    withdrawals_survive_an_unreadable_policy_table(true)
}

fn withdrawals_survive_an_unreadable_policy_table(history: bool) -> Result<()> {
    let dir = tempdir()?;
    let mut m = public_model(dir.path())?;
    let room = enter(&mut m, "policy outage", history)?;
    let mut dispatch = DispatchPolicy::default();
    dispatch.permits(&m, &mut Cmd::Join(m.joined.as_ref().unwrap().room.clone()))?;
    let mut local = m.action("send", json!({"text":"local"}))?.pop().unwrap();
    let Cmd::Send(bytes) = &local else {
        unreachable!()
    };
    let Packet::Item(post) = serde_json::from_slice(bytes)? else {
        unreachable!()
    };
    let mut withdrawal = m
        .action("retract", json!({"id":post.id(&room)}))?
        .pop()
        .unwrap();
    let author = SigningKey::from_bytes(&[29; 32]);
    let mut remote = Record::new(&author, &room, now(), "remote")?;
    receive(&mut m, &room, remote.clone())?;
    let remote_id = remote.id(&room);
    remote.erase(&author, &room)?;

    m.durable
        .execute_batch("ALTER TABLE local_rules RENAME TO unavailable_rules")?;
    assert!(dispatch.permits(&m, &mut local).is_err());
    assert!(dispatch.permits(&m, &mut withdrawal)?);
    assert!(receive(&mut m, &room, Record::new(&author, &room, now(), "new")?).is_err());
    receive(&mut m, &room, remote)?;
    let saved: bool = m.db(history).query_row(
        "SELECT dead FROM records WHERE room=?1 AND id=?2",
        params![room, remote_id],
        |r| r.get(0),
    )?;
    assert!(saved);
    m.durable
        .execute_batch("ALTER TABLE unavailable_rules RENAME TO local_rules")?;
    assert_eq!(m.state()?["messages"], json!([]));
    Ok(())
}

#[test]
fn migration_keeps_old_archive_filterable_and_counts_preexisting_verified_bodies() -> Result<()> {
    let dir = tempdir()?;
    let room = Room::new("migrated", true)?;
    let key = SigningKey::from_bytes(&[35; 32]);
    let t = (now().div_euclid(LONG_MS) - 1) * LONG_MS;
    let old = now() - WINDOW - 86_400_000;
    let db = Connection::open(dir.path().join("history.sqlite3"))?;
    setup(&db)?;
    for (stamp, text) in [
        (old, "archive marker"),
        (t, "one"),
        (t, "two"),
        (t, "three"),
        (t, "four"),
        (t, "five"),
    ] {
        let record = Record::new(&key, &room.id, stamp, text)?;
        assert!(record.verified(&room.id, old - 1, now()));
        let id = record.id(&room.id);
        let bytes = serde_json::to_string(&Packet::Item(record))?
            .replace("\"item\"", "\"\\u0069tem\"")
            .into_bytes();
        db.execute(
            "INSERT INTO records(room,id,stamp,dead,packet) VALUES(?1,?2,?3,0,?4)",
            params![room.id, id, stamp, bytes],
        )?;
    }
    drop(db);
    let open = || {
        Model::open(
            dir.path(),
            vec![room.clone()],
            Scope::Public,
            None,
            None,
            History {
                days: 60,
                posts: POSTS,
            },
            Language::En,
        )
    };
    let mut m = open()?;
    m.action("join", json!({"id":room.id}))?;
    receive(&mut m, &room.id, Record::new(&key, &room.id, t, "six")?)?;
    assert_eq!(m.state()?["messages"].as_array().unwrap().len(), 6);
    rule(&mut m, &room.id, "add_word", "marker")?;
    drop(m);
    let mut m = open()?;
    m.action("join", json!({"id":room.id}))?;
    assert_eq!(m.state()?["messages"].as_array().unwrap().len(), 5);
    rule(&mut m, &room.id, "remove_word", "marker")?;
    assert_eq!(m.state()?["messages"][0]["text"], "archive marker");
    Ok(())
}

#[test]
fn concurrent_receivers_share_one_atomic_budget() -> Result<()> {
    let dir = tempdir()?;
    let mut a = public_model(dir.path())?;
    let room = enter(&mut a, "race", true)?;
    let mut b = public_model(dir.path())?;
    enter(&mut b, "race", true)?;
    let key = SigningKey::from_bytes(&[88; 32]);
    let stamp = now() - 100;
    let gate = std::sync::Barrier::new(2);
    std::thread::scope(|scope| -> Result<()> {
        let run = |mut m: Model| -> Result<()> {
            gate.wait();
            for _ in 0..5 {
                receive(&mut m, &room, Record::new(&key, &room, stamp, "race")?)?;
            }
            Ok(())
        };
        let first = scope.spawn(move || run(a));
        run(b)?;
        first.join().unwrap()
    })?;
    let mut m = public_model(dir.path())?;
    enter(&mut m, "race", true)?;
    assert_eq!(m.state()?["messages"].as_array().unwrap().len(), 5);
    Ok(())
}

#[tokio::test]
async fn disconnected_actor_accepts_only_current_room_moderation() -> Result<()> {
    use tokio::sync::{mpsc, oneshot};
    let dir = tempdir()?;
    let mut m = public_model(dir.path())?;
    let room = enter(&mut m, "offline", true)?;
    let (jobs, requests) = mpsc::channel(3);
    let (commands, outgoing) = mpsc::channel(1);
    let (incoming, events) = mpsc::channel(1);
    drop((outgoing, incoming));
    let mut replies = Vec::new();
    for (op, data) in [
        (
            "moderate",
            json!({"room":room,"action":"add_word","value":"local"}),
        ),
        (
            "moderate",
            json!({"room":"stale","action":"remove_word","value":"local"}),
        ),
        ("state", Value::Null),
    ] {
        let (reply, response) = oneshot::channel();
        assert!(
            jobs.try_send(crate::RequestJob::Editor {
                op: op.into(),
                data,
                reply
            })
            .is_ok()
        );
        replies.push(response);
    }
    drop(jobs);
    crate::worker(
        m,
        "https://example.org/".into(),
        requests,
        commands,
        events,
        mpsc::channel(1).1,
        mpsc::channel(1).0,
    )
    .await;
    let mut replies = replies.into_iter();
    replies.next().unwrap().await??;
    assert!(replies.next().unwrap().await?.is_err());
    assert_eq!(
        replies.next().unwrap().await??["moderation"]["words"],
        json!(["local"])
    );
    Ok(())
}

#[test]
fn ledger_expiry_releases_only_whole_ineligible_buckets_and_their_room_counts() -> Result<()> {
    let dir = tempdir()?;
    let mut m = public_model(dir.path())?;
    let key = SigningKey::from_bytes(&[73; 32]);
    let t = (now().div_euclid(LONG_MS) - 3) * LONG_MS;
    let a = enter(&mut m, "earlier", true)?;
    receive(&mut m, &a, Record::new(&key, &a, t + 1, "earlier")?)?;
    let b = enter(&mut m, "later", true)?;
    receive(&mut m, &b, Record::new(&key, &b, t + LONG_MS + 1, "later")?)?;
    let sizes = |room: &str| -> Result<(i64, Option<i64>)> {
        Ok(m.durable.query_row(
            "SELECT n,(SELECT n FROM room_budget_size WHERE room=?1) FROM budget_size",
            [room],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    };
    policy::expire(&m.durable, t + WINDOW + 2)?;
    assert_eq!(sizes(&a)?, (2, Some(1)));
    policy::expire(&m.durable, t + WINDOW + LONG_MS)?;
    assert_eq!(sizes(&a)?, (1, None));
    assert_eq!(sizes(&b)?, (1, Some(1)));
    Ok(())
}
