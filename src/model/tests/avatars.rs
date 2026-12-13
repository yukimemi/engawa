use super::*;
use crate::protocol::UploadImage;

fn upload() -> Result<UploadImage> {
    let mut out = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
        12,
        8,
        image::Rgb([200, 90, 30]),
    ))
    .write_to(&mut out, image::ImageFormat::Png)?;
    UploadImage::from_bytes(out.get_ref())
}

#[test]
fn retained_avatar_mutation_is_atomic_and_updates_older_posts_after_reopen() -> Result<()> {
    let dir = tempdir()?;
    let mut first = public_model(dir.path())?;
    let room = enter(&mut first, "durable avatar", true)?;
    first.action("send", json!({"text":"posted before the avatar"}))?;
    let post = first.state()?["messages"][0].clone();
    let author = post["sender_key"].as_str().unwrap();
    let payload = json!({"room":room, "image":upload()?});

    first.durable.execute_batch(
        "CREATE TRIGGER fail_avatar BEFORE INSERT ON room_profiles
         BEGIN SELECT RAISE(ABORT,'profile write failed'); END;",
    )?;
    assert!(first.action("avatar", payload.clone()).is_err());
    let failed = first.state()?;
    assert!(failed["avatar"].is_null());
    assert_eq!(failed["avatars"], json!({}));
    first.durable.execute_batch("DROP TRIGGER fail_avatar")?;

    let mut second = public_model(dir.path())?;
    second.action("join", json!({"id":room}))?;
    let wire = sent(first.action("avatar", payload)?).pop().unwrap();
    let Packet::Profile(update) = serde_json::from_slice(&wire)? else {
        panic!("expected avatar publication");
    };
    assert!(update.verified(&room));
    assert_eq!(update.author, author);
    let visible = second.state()?;
    assert_eq!(visible["messages"][0]["sender_key"], author);
    assert!(visible["avatar"].is_string());
    assert_eq!(visible["avatars"][author], visible["avatar"]);

    let removed = sent(second.action("avatar", json!({"room":room,"image":null}))?)
        .pop()
        .unwrap();
    let Packet::Profile(tombstone) = serde_json::from_slice(&removed)? else {
        panic!("expected avatar removal");
    };
    assert_eq!(tombstone.author, author);
    assert!(tombstone.revision > update.revision && tombstone.image.is_none());
    let mut dispatch = DispatchPolicy::default();
    assert!(dispatch.permits(
        &first,
        &mut Cmd::Join(first.joined.as_ref().unwrap().room.clone()),
    )?);
    let mut queued = Cmd::Send(wire.clone());
    assert!(dispatch.permits(&first, &mut queued)?);
    assert_eq!(sent(vec![queued]), [removed]);
    drop(first);
    drop(second);

    let mut reopened = public_model(dir.path())?;
    reopened.action("join", json!({"id":room}))?;
    reopened.event(Event::Room(room.clone(), wire))?;
    let state = reopened.state()?;
    assert_eq!(state["messages"][0]["sender_key"], author);
    assert!(state["avatar"].is_null());
    assert_eq!(state["avatars"], json!({}));
    Ok(())
}

#[test]
fn live_avatars_reconcile_without_the_owner_and_never_persist_on_receivers() -> Result<()> {
    let origin_dir = tempdir()?;
    let relay_dir = tempdir()?;
    let late_dir = tempdir()?;
    let mut origin = public_model(origin_dir.path())?;
    let mut relay = public_model(relay_dir.path())?;
    let mut late = public_model(late_dir.path())?;
    let room = enter(&mut origin, "live avatars", false)?;
    enter(&mut relay, "live avatars", false)?;
    enter(&mut late, "live avatars", false)?;
    let author = origin.joined.as_ref().unwrap().author.clone();
    let post = sent(origin.action("send", json!({"room":room,"text":"existing post"}))?)
        .pop()
        .unwrap();
    late.event(Event::Room(room.clone(), post.clone()))?;
    relay.event(Event::Room(room.clone(), post.clone()))?;
    let wire = sent(origin.action("avatar", json!({"room":room,"image":upload()?}))?)
        .pop()
        .unwrap();
    relay.event(Event::Room(room.clone(), wire.clone()))?;
    let selected = origin.state()?["avatar"].clone();

    let offers = sent(relay.event(Event::Room(room.clone(), Packet::Hello.encode()?))?);
    assert_eq!(offers.len(), 1);
    assert!(matches!(
        serde_json::from_slice::<Packet>(&offers[0])?,
        Packet::ProfileOffer(_)
    ));
    let need = sent(late.event(Event::Room(
        room.clone(),
        offers.into_iter().next().unwrap(),
    ))?)
    .pop()
    .unwrap();
    let mut republished = relay
        .event(Event::Room(room.clone(), need.clone()))?
        .pop()
        .unwrap();
    let Cmd::Send(bytes) = &republished else {
        panic!("expected foreground send")
    };
    late.event(Event::Room(room.clone(), bytes.clone()))?;
    assert_eq!(late.state()?["avatars"][author.as_str()], selected);
    assert!(late.state()?["avatar"].is_null());

    relay.action(
        "moderate",
        json!({"room":room,"action":"block","value":author}),
    )?;
    assert_eq!(relay.state()?["avatars"], json!({}));
    let mut dispatch = DispatchPolicy::default();
    assert!(dispatch.permits(
        &relay,
        &mut Cmd::Join(relay.joined.as_ref().unwrap().room.clone())
    )?);
    assert!(!dispatch.permits(&relay, &mut republished)?);
    assert!(relay.event(Event::Room(room.clone(), need))?.is_empty());

    assert!(sent(relay.event(Event::Ready(room.clone()))?).contains(&Packet::Hello.encode()?));
    relay.joined.as_mut().unwrap().last_profile_hello =
        Some(now() - crate::model::avatars::HELLO_INTERVAL);
    assert!(sent(relay.tick()?).contains(&Packet::Hello.encode()?));
    drop(relay);
    drop(late);
    for dir in [&relay_dir, &late_dir] {
        let mut reopened = public_model(dir.path())?;
        assert!(
            !reopened
                .durable
                .prepare(
                    "SELECT 1 FROM room_profiles WHERE room=?1
             UNION ALL SELECT 1 FROM room_posting_keys WHERE room=?1",
                )?
                .exists([&room])?
        );
        enter(&mut reopened, "live avatars", false)?;
        reopened.action(
            "moderate",
            json!({"room":room,"action":"allow","value":author}),
        )?;
        reopened.event(Event::Room(room.clone(), post.clone()))?;
        let state = reopened.state()?;
        assert_eq!(state["messages"][0]["sender_key"], author);
        assert_eq!(state["avatars"], json!({}));
        assert!(state["avatar"].is_null());
    }
    let mut reopened_origin = public_model(origin_dir.path())?;
    let other_room = enter(&mut reopened_origin, "another live room", false)?;
    reopened_origin.action("send", json!({"room":other_room,"text":"reused avatar"}))?;
    let state = reopened_origin.state()?;
    let new_author = reopened_origin.joined.as_ref().unwrap().author.as_str();
    assert_ne!(room, other_room);
    assert_ne!(author, new_author);
    assert_eq!(state["avatar"], selected);
    assert_eq!(state["avatars"], json!({(new_author):selected}));
    Ok(())
}
