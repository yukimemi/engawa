use serde_json::{Value, json};

use super::*;
use protocol::{Packet, Room, SKEW, WEEK};
use transcript::Transcript;

fn new_transcript(room: Room, now: i64) -> Transcript {
    let mut secret = [0; 32];
    getrandom::fill(&mut secret).unwrap();
    Transcript::new(room, now, ed25519_dalek::SigningKey::from_bytes(&secret))
}

fn incoming(ledger: &mut Transcript, packet: Packet, time: i64) -> Vec<Packet> {
    ledger
        .receive(packet, time)
        .unwrap()
        .1
        .into_iter()
        .map(|wire| serde_json::from_slice(&wire).unwrap())
        .collect()
}

fn messages(ledger: &Transcript) -> Vec<Value> {
    let state = serde_json::to_value(transcript::Messages(Some(ledger))).unwrap();
    state.as_array().unwrap().clone()
}

#[test]
fn retained_room_reconciles_posts_and_receipts_across_ephemeral_signers() {
    let room = Room::new("テスト", true).unwrap();
    let now = 2 * WEEK;
    let mut incumbent = new_transcript(room.clone(), now - 1000);
    let mut newcomer = new_transcript(room.clone(), now);
    let original = incumbent.post("履歴", now - 500).unwrap();
    let replay = original.encode().unwrap();
    incoming(&mut incumbent, original, now);
    let offer = incoming(&mut incumbent, Packet::Hello, now).pop().unwrap();
    let need = incoming(&mut newcomer, offer, now).pop().unwrap();
    let item = incoming(&mut incumbent, need, now).pop().unwrap();
    incoming(&mut newcomer, item, now);
    let view = messages(&newcomer);
    assert_eq!(view.len(), 1);
    assert_eq!(view[0]["text"], "履歴");
    assert_eq!(view[0]["mine"], false);
    let id = view[0]["id"].as_str().unwrap();
    assert!(newcomer.retract(id, now).is_err());
    let deletion = incumbent.retract(id, now).unwrap();
    incoming(&mut incumbent, deletion, now);
    let later = now + 3000;
    let offer = incoming(&mut incumbent, Packet::Hello, later)
        .pop()
        .unwrap();
    let need = incoming(&mut newcomer, offer, later).pop().unwrap();
    let receipt = incoming(&mut incumbent, need, later).pop().unwrap();
    incoming(&mut newcomer, receipt, later);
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
    let now = 2 * WEEK;
    let mut guest = new_transcript(room.clone(), now);
    let old = guest.post("以前", now - SKEW - 1).unwrap();
    incoming(&mut guest, old, now);
    let Packet::Item(mut bad) = guest.post("改変前", now).unwrap() else {
        panic!()
    };
    bad.stamp += 1;
    incoming(&mut guest, Packet::Item(bad), now);
    assert!(messages(&guest).is_empty());
    let post = guest.post("今", now).unwrap();
    incoming(&mut guest, post, now);
    let view = messages(&guest);
    assert_eq!(view.len(), 1);
    assert_eq!(view[0]["mine"], true);
    let key = view[0]["id"].as_str().unwrap().to_owned();
    for packet in [
        Packet::Hello,
        Packet::Need(vec![(key.clone(), false)]),
        Packet::Offer(vec![(key, true)]),
    ] {
        assert!(incoming(&mut guest, packet, now).is_empty());
    }
    assert!(guest.expire(now + WEEK));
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
fn evicting_a_withdrawal_does_not_make_its_message_replayable() {
    use ed25519_dalek::SigningKey;
    use protocol::{POSTS, Record};

    let room = Room::new("上限", true).unwrap();
    let key = SigningKey::from_bytes(&[42; 32]);
    let now = 2 * WEEK;
    let mut guest = new_transcript(room.clone(), now);
    let mut posts = Vec::new();
    for i in 0..=POSTS {
        let record = Record::new(&key, &room.id, now + i as i64, "本文").unwrap();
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

#[test]
fn switching_discards_live_bodies_but_retains_history_and_ownership() {
    let time = 2 * WEEK;
    for history in [false, true] {
        let mut ledger = new_transcript(Room::new("同じ名前", history).unwrap(), time);
        let packet = ledger.post("切り替え前", time).unwrap();
        incoming(&mut ledger, packet, time);
        let id = messages(&ledger)[0]["id"].as_str().unwrap().to_owned();
        ledger.leave();
        ledger.resume(time + 1);
        if history {
            assert!(messages(&ledger)[0]["mine"].as_bool().unwrap());
            assert!(ledger.retract(&id, time + 1).is_ok());
        } else {
            assert!(messages(&ledger).is_empty());
            assert!(ledger.retract(&id, time + 1).is_err());
        }
    }
    assert_eq!(
        serde_json::to_value(transcript::Messages(None)).unwrap(),
        json!([])
    );
}
