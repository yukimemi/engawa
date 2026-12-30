use super::*;

fn pref(model: &mut Model, id: &str, action: &str, value: Option<&str>) -> Result<Vec<Cmd>> {
    model.action("room-pref", json!({"id":id,"action":action,"value":value}))
}

fn listed<'a>(state: &'a Value, list: &str, id: &str) -> Option<&'a Value> {
    state[list].as_array()?.iter().find(|r| r["id"] == id)
}

#[test]
fn nonowner_room_preferences_follow_the_id_and_never_change_wire_metadata() -> Result<()> {
    let owner_dir = tempdir()?;
    let local_dir = tempdir()?;
    let mut owner = public_model(owner_dir.path())?;
    let mut local = public_model(local_dir.path())?;
    owner.action("rooms", json!({"name":"same", "history":false}))?;
    let first = owner.joined.as_ref().unwrap().room.clone();
    owner.action("rooms", json!({"name":"same", "history":false}))?;
    let second = owner.joined.as_ref().unwrap().room.clone();
    assert_ne!(first.id, second.id);
    for room in [&first, &second] {
        local.event(Event::Lobby(
            room.clone(),
            notice_signer(),
            (now() / 1000) as u64,
        ))?;
    }
    local.action("join", json!({"id":first.id}))?;
    for invalid in ["#reserved", " bad", "bad\nlabel", &"a".repeat(97)] {
        assert!(pref(&mut local, &first.id, "alias", Some(invalid)).is_err());
    }
    assert!(pref(&mut local, &first.id, "alias", Some("my shelf"))?.is_empty());
    assert!(pref(&mut local, &first.id, "mute", None)?.is_empty());
    local.event(Event::Subscribed(first.id.clone()))?;
    local.event(Event::InviteEndpoint(Some((
        "01".repeat(32),
        "https://relay.example.org/".into(),
    ))))?;
    let state = local.state()?;
    assert!(listed(&state, "rooms", &first.id).is_none());
    assert!(listed(&state, "rooms", &second.id).unwrap()["alias"].is_null());
    assert_eq!(state["current_room"]["alias"], "my shelf");
    assert_eq!(state["current_room"]["name"], "same");
    assert_eq!(state["current_room"]["confirmed_devices"], 0);
    assert_eq!(state["invite"]["name"], "same");
    assert!(!state["invite"].to_string().contains("my shelf"));
    assert!(listed(&owner.state()?, "rooms", &first.id).unwrap()["alias"].is_null());
    owner.action("rename", json!({"id":first.id,"name":"renamed"}))?;
    let renamed = owner.listings[&first.id].room.clone();
    assert!(
        matches!(local.event(Event::Metadata(renamed.clone()))?.as_slice(), [Cmd::Update(r)] if r.name == "renamed")
    );
    drop(local);
    // Live room was neither retained nor rediscovered; preferences have only its directory data.
    let mut local = public_model(local_dir.path())?;
    let state = local.state()?;
    let hidden = listed(&state, "hidden_rooms", &first.id).unwrap();
    assert_eq!(hidden["name"], "renamed");
    assert_eq!(hidden["alias"], "my shelf");
    assert_eq!(hidden["visibility"], "muted");
    let cmds = local.action("join", json!({"id":first.id}))?;
    assert!(matches!(cmds.as_slice(), [Cmd::Join(r)] if r.name == "renamed"));
    pref(&mut local, &first.id, "show", None)?;
    assert_eq!(
        listed(&local.state()?, "rooms", &first.id).unwrap()["alias"],
        "my shelf"
    );
    pref(&mut local, &first.id, "alias", Some(""))?;
    assert!(local.state()?["current_room"]["alias"].is_null());
    let mut stale_reader = public_model(local_dir.path())?;
    stale_reader.event(Event::Lobby(
        renamed.clone(),
        notice_signer(),
        (now() / 1000) as u64,
    ))?;
    stale_reader.action("join", json!({"id":first.id}))?;
    pref(&mut local, &first.id, "block", None)?;
    let close = owner.action("close", json!({"id":first.id}))?;
    let [Cmd::Metadata(closed)] = close.as_slice() else {
        panic!("expected certificate")
    };
    local.event(Event::Metadata(closed.clone()))?;
    let stale_state = stale_reader.state()?;
    assert!(stale_state["room"].is_null());
    assert!(listed(&stale_state, "rooms", &first.id).is_none());
    assert!(listed(&stale_state, "hidden_rooms", &first.id).is_none());
    local.event(Event::Lobby(
        first.clone(),
        notice_signer(),
        (now() / 1000) as u64,
    ))?;
    drop(local);
    let mut local = public_model(local_dir.path())?;
    let state = local.state()?;
    assert!(listed(&state, "rooms", &first.id).is_none());
    assert!(listed(&state, "hidden_rooms", &first.id).is_none());
    assert!(local.action("join", json!({"id":first.id})).is_err());
    Ok(())
}

#[test]
fn same_profile_room_block_cancels_watch_ingest_invites_and_queued_sync() -> Result<()> {
    use crate::cli_peer::Operation;
    let dir = tempdir()?;
    let mut active = public_model(dir.path())?;
    let id = enter(&mut active, "history", true)?;
    let room = active.joined.as_ref().unwrap().room.clone();
    let mut pending = VecDeque::new();
    let watch = active
        .peer_command(Operation::Watch { room: id.clone() }, &mut pending)?
        .events
        .unwrap();
    let mut policy = DispatchPolicy::default();
    assert!(policy.permits(&active, &mut Cmd::Join(room.clone()))?);
    let mut queued = active
        .action("send", json!({"text":"keep this"}))?
        .pop()
        .unwrap();
    let post = active.state()?["messages"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut other = public_model(dir.path())?;
    other.action("join", json!({"id":id}))?;
    assert!(matches!(
        pref(&mut other, &id, "block", None)?.as_slice(),
        [Cmd::Leave]
    ));
    assert!(pref(&mut other, &id, "mute", None).is_err());
    pref(&mut other, &id, "alias", Some("local only"))?;
    assert_eq!(other.room_visibility(&id)?, "blocked");
    assert!(!policy.permits(&active, &mut queued)?);
    for packet in [
        Packet::Hello,
        Packet::Offer(vec![(post.clone(), false, now())]),
        Packet::Need(vec![(post.clone(), false)]),
    ] {
        assert!(!policy.permits(&active, &mut Cmd::Send(packet.encode()?))?);
    }
    let mut stale_join = Cmd::Join(room.clone());
    assert!(policy.permits(&active, &mut stale_join)?);
    assert!(matches!(stale_join, Cmd::Leave));
    let author = SigningKey::from_bytes(&[3; 32]);
    let remote = Packet::Item(Record::new(&author, &id, now(), "forbidden")?).encode()?;
    assert!(matches!(
        active.event(Event::Room(id.clone(), remote))?.as_slice(),
        [Cmd::Leave]
    ));
    assert!(watch.current.has_changed().is_err());
    assert!(active.action("send", json!({"text":"no"})).is_err());
    assert!(active.action("join", json!({"id":id})).is_err());
    assert!(active.event(Event::Ready(id.clone()))?.is_empty());
    for packet in [Packet::Hello, Packet::Need(vec![(post.clone(), false)])] {
        assert!(
            active
                .event(Event::Room(id.clone(), packet.encode()?))?
                .is_empty()
        );
    }
    let state = active.state()?;
    assert!(state["invite"].is_null() && state["current_room"].is_null());
    assert_eq!(state["messages"], json!([]));
    drop(other);
    let mut other = public_model(dir.path())?;
    assert_eq!(
        listed(&other.state()?, "hidden_rooms", &id).unwrap()["visibility"],
        "blocked"
    );
    pref(&mut other, &id, "show", None)?;
    assert!(other.state()?["room"].is_null());
    other.action("join", json!({"id":id}))?;
    let state = other.state()?;
    assert_eq!(state["current_room"]["alias"], "local only");
    assert_eq!(state["messages"].as_array().unwrap().len(), 1);
    assert_eq!(state["messages"][0]["id"], post);
    assert_eq!(state["messages"][0]["text"], "keep this");
    Ok(())
}

#[test]
fn live_room_preferences_recover_offline_without_crossing_scopes_or_saving_posts() -> Result<()> {
    let dir = tempdir()?;
    let mut public = public_model(dir.path())?;
    let id = enter(&mut public, "quiet", false)?;
    public.action("send", json!({"text":"never save this live body"}))?;
    pref(&mut public, &id, "mute", None)?;
    let key = "ba".repeat(32);
    let mut private = Model::open(
        dir.path(),
        vec![],
        Scope::from_key_hex(&key)?,
        Some("quiet".into()),
        None,
        History::default(),
        Language::En,
    )?;
    let scoped = enter(&mut private, "quiet", false)?;
    assert_ne!(id, scoped);
    assert!(
        private.state()?["hidden_rooms"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(pref(&mut private, &id, "alias", Some("wrong scope")).is_err());
    pref(&mut private, &scoped, "block", None)?;
    drop(public);
    let mut public = public_model(dir.path())?;
    assert_eq!(public.room_visibility(&id)?, "muted");
    assert_eq!(public.room_visibility(&scoped)?, "normal");
    assert!(!public.listings.contains_key(&id));
    public.action("join", json!({"id":id}))?;
    assert_eq!(public.state()?["messages"], json!([]));
    let body = b"never save this live body";
    let bytes = std::fs::read(dir.path().join("history.sqlite3"))?;
    assert!(!bytes.windows(body.len()).any(|w| w == body));
    assert!(!bytes.windows(key.len()).any(|w| w == key.as_bytes()));
    Ok(())
}

#[test]
fn preference_capacity_preserves_existing_blocks_and_clear_frees_one_slot() -> Result<()> {
    let dir = tempdir()?;
    let mut m = public_model(dir.path())?;
    let id = enter(&mut m, "full store", false)?;
    let first = Room::new(DEFAULTS[0].0, DEFAULTS[0].2)?.id;
    pref(&mut m, &first, "block", None)?;
    // Fill this bounded ledger in one transaction, without creating hundreds of rooms.
    m.durable.execute(
        "WITH RECURSIVE numbers(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM numbers WHERE n<?1)
        INSERT INTO room_prefs SELECT printf('%064x',n),'offline',0,NULL,'blocked' FROM numbers",
        [ROOMS as i64 - 1],
    )?;
    assert!(pref(&mut m, &id, "alias", Some("too many")).is_err());
    assert_eq!(m.room_visibility(&first)?, "blocked");
    pref(&mut m, &first, "alias", Some("existing"))?;
    pref(&mut m, &first, "alias", Some(""))?;
    pref(&mut m, &first, "show", None)?;
    pref(&mut m, &id, "alias", Some("fits"))?;
    assert_eq!(m.room_alias(&id)?.as_deref(), Some("fits"));
    Ok(())
}

#[test]
fn rapid_room_restore_does_not_release_a_preblock_send_queue() -> Result<()> {
    let dir = tempdir()?;
    let mut model = public_model(dir.path())?;
    let id = enter(&mut model, "blocked", true)?;
    let blocked = model.joined.as_ref().unwrap().room.clone();
    let other = Room::new(DEFAULTS[0].0, DEFAULTS[0].2)?;
    let mut policy = DispatchPolicy::default();
    policy.permits(&model, &mut Cmd::Join(blocked.clone()))?;
    let mut pending = VecDeque::from([
        Cmd::Send(vec![1]),
        Cmd::Join(other.clone()),
        Cmd::Send(vec![2]),
        Cmd::Join(blocked),
        Cmd::Send(vec![3]),
        Cmd::Leave,
    ]);
    pref(&mut model, &id, "block", None)?;
    policy.cancel_room(&model.cancel_queued_room.take().unwrap(), &mut pending);
    pref(&mut model, &id, "show", None)?;
    assert!(matches!(pending.pop_front(), Some(Cmd::Leave)));
    assert!(matches!(pending.pop_front(), Some(Cmd::Join(r)) if r.id == other.id));
    assert!(matches!(pending.pop_front(), Some(Cmd::Send(b)) if b == [2]));
    assert!(pending.iter().all(|c| matches!(c, Cmd::Leave)));
    Ok(())
}

#[tokio::test]
async fn room_preferences_still_block_and_restore_with_disconnected_transport() -> Result<()> {
    use tokio::sync::{mpsc, oneshot};
    let dir = tempdir()?;
    let mut model = public_model(dir.path())?;
    let id = enter(&mut model, "offline", true)?;
    let (commands, network) = mpsc::channel(1);
    let (events, net_events) = mpsc::channel(1);
    drop((network, events));
    let (send, jobs) = mpsc::channel(4);
    let ask = |op: &str, data: Value| {
        let (reply, response) = oneshot::channel();
        assert!(
            send.try_send(crate::RequestJob::Editor {
                op: op.into(),
                data,
                reply
            })
            .is_ok()
        );
        response
    };
    let blocked = ask("room-pref", json!({"id":id, "action":"block"}));
    let while_blocked = ask("state", Value::Null);
    let restored = ask("room-pref", json!({"id":id, "action":"show"}));
    let after_restore = ask("state", Value::Null);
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
    blocked.await??;
    let state = while_blocked.await??;
    assert!(state["room"].is_null());
    assert_eq!(
        listed(&state, "hidden_rooms", &id).unwrap()["visibility"],
        "blocked"
    );
    restored.await??;
    let state = after_restore.await??;
    assert!(state["room"].is_null());
    assert_eq!(
        listed(&state, "rooms", &id).unwrap()["visibility"],
        "normal"
    );
    Ok(())
}
