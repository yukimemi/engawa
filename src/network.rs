//! Mainline bootstraps only the chosen lobby. Room payloads never enter the DHT.
//! With `ENGAWA_PEER` set, use loopback QUIC instead: an empty value starts a seed;
//! `<endpoint-id>@127.0.0.1:<port>` connects to a seed's `local peer ...` status.

use std::{
    collections::{HashMap, VecDeque},
    env,
    future::pending,
    net::{Ipv4Addr, SocketAddrV4},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, ensure};
use distributed_topic_tracker::{AutoDiscoveryGossip, RecordPublisher, TopicId as TrackerId};
use ed25519_dalek::SigningKey;
use futures_lite::StreamExt;
use iroh::{
    Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl, SecretKey, Watcher,
    address_lookup::memory::MemoryLookup,
    endpoint::{NetReportConfig, PortmapperConfig, presets},
    protocol::Router,
};
use iroh_gossip::{
    Event as GossipEvent, Gossip, GossipReceiver, GossipSender, JoinOptions, TopicId,
};
use tokio::{sync::mpsc, task::JoinSet, time};

use crate::config::Language;
use crate::lobby_wire::{
    HINT_TTL, InviteRelay, MAX_HINT_ROOMS, MAX_ROOM_PEERS, REFRESH, open_notice, room_topic,
    signed_metadata, signed_notice,
};
use crate::protocol::{MAX_ROOM_FRAME, Room, public_relay};
use crate::public_lobby;
use crate::scope::Scope;

const LOBBY: &str = "engawa/public-lobby/v1";

fn tracker_config(scope: &Scope) -> (TrackerId, Vec<u8>) {
    let topic = TrackerId::from_hash(scope.lobby_topic().as_bytes());
    let secret = scope
        .rendezvous_secret()
        .map_or_else(|| LOBBY.as_bytes().to_vec(), |s| s.to_vec());
    (topic, secret)
}

#[derive(Debug)]
pub enum Cmd {
    Join(Room),
    Leave,
    Send(Vec<u8>),
    Update(Room),
    Metadata(Room),
}

#[derive(Debug)]
pub enum Event {
    Lobby(Room, u64),
    Metadata(Room),
    Room(String, Vec<u8>),
    Subscribed(String),
    InviteEndpoint(Option<(String, String)>),
    Ready(String),
    Status(String),
}

struct Subscription {
    room: Room,
    topic: TopicId,
    tx: GossipSender,
    rx: GossipReceiver,
}

#[derive(Default)]
struct Hints(HashMap<TopicId, VecDeque<(EndpointId, u64)>>);

impl Hints {
    fn remember(&mut self, topic: TopicId, peer: EndpointId, stamp: u64) {
        if self.0.len() >= MAX_HINT_ROOMS && !self.0.contains_key(&topic) {
            // Do not let unknown rooms displace live rooms on every packet.
            return;
        }
        let peers = self.0.entry(topic).or_default();
        if let Some(entry) = peers.iter_mut().find(|p| p.0 == peer) {
            entry.1 = entry.1.max(stamp);
            return;
        }
        if peers.len() == MAX_ROOM_PEERS {
            peers.pop_front();
        }
        peers.push_back((peer, stamp));
    }

    fn peers(&self, topic: TopicId, now: u64) -> impl Iterator<Item = EndpointId> + '_ {
        self.0
            .get(&topic)
            .into_iter()
            .flatten()
            .filter_map(move |&(peer, stamp)| {
                (now.saturating_sub(stamp) <= HINT_TTL.as_secs()).then_some(peer)
            })
    }

    fn expire(&mut self, now: u64) {
        self.0.retain(|_, peers| {
            peers.retain(|&(_, stamp)| now.saturating_sub(stamp) <= HINT_TTL.as_secs());
            !peers.is_empty()
        });
    }
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

async fn announce(
    scope: &Scope,
    tx: &GossipSender,
    room: Option<&Subscription>,
    key: &SecretKey,
    seq: &mut u64,
) -> Result<()> {
    if let Some(r) = room {
        *seq += 1;
        tx.broadcast(signed_notice(scope, key, unix_seconds(), *seq, &r.room)?.into())
            .await?;
    }
    Ok(())
}

fn explicit_peer(value: &str) -> Result<Option<EndpointAddr>> {
    if value.is_empty() || value == "loopback" {
        return Ok(None);
    }
    let (id, addr) = value
        .split_once('@')
        .context("expected ENGAWA_PEER=<id>@127.0.0.1:<port>")?;
    let id = id.parse().context("invalid ENGAWA_PEER endpoint id")?;
    let addr: SocketAddrV4 = addr.parse().context("invalid ENGAWA_PEER socket address")?;
    ensure!(
        addr.ip().is_loopback() && addr.port() != 0,
        "ENGAWA_PEER requires an IPv4 loopback address and a nonzero port"
    );
    Ok(Some(EndpointAddr::new(id).with_ip_addr(addr.into())))
}

fn explicit_relay(value: &str) -> Result<RelayUrl> {
    let relay: RelayUrl = value.parse().context("invalid ENGAWA_INVITE_RELAY URL")?;
    ensure!(
        public_relay(&relay),
        "ENGAWA_INVITE_RELAY requires a public HTTPS relay origin"
    );
    Ok(relay)
}

async fn emit(tx: &mpsc::Sender<Event>, event: Event) -> Result<()> {
    tx.send(event)
        .await
        .map_err(|_| anyhow!("local event receiver closed"))
}

pub async fn run(
    mut cmd: mpsc::Receiver<Cmd>,
    events: mpsc::Sender<Event>,
    scope: Scope,
    language: Language,
) -> Result<()> {
    let local = env::var_os("ENGAWA_PEER");
    let relay = env::var_os("ENGAWA_INVITE_RELAY");
    ensure!(
        local.is_none() || relay.is_none(),
        "choose ENGAWA_PEER or ENGAWA_INVITE_RELAY, not both"
    );
    let discover = local.is_none() && relay.is_none();
    let public = discover && matches!(scope, Scope::Public);
    let public_routes = public.then(MemoryLookup::new);
    let (endpoint, seed) = if let Some(value) = &local {
        let peer = explicit_peer(value.to_str().context("ENGAWA_PEER must be UTF-8")?)?;
        let seed = peer.as_ref().map(|p| p.id);
        let endpoint = Endpoint::builder(presets::Minimal)
            .clear_ip_transports()
            .bind_addr(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))?
            .address_lookup(MemoryLookup::from_endpoint_info(peer))
            .portmapper_config(PortmapperConfig::Disabled)
            .net_report_config(NetReportConfig::minimal())
            .bind()
            .await?;
        (endpoint, seed)
    } else if let Some(value) = &relay {
        let relay = explicit_relay(
            value
                .to_str()
                .context("ENGAWA_INVITE_RELAY must be UTF-8")?,
        )?;
        let endpoint = Endpoint::builder(presets::Minimal)
            .address_lookup(InviteRelay(relay.clone()))
            .relay_mode(RelayMode::custom([relay]))
            .clear_ip_transports()
            .portmapper_config(PortmapperConfig::Disabled)
            .bind()
            .await?;
        (endpoint, None)
    } else {
        let builder = Endpoint::builder(presets::N0);
        let builder = match &public_routes {
            Some(routes) => builder.address_lookup(routes.clone()),
            None => builder,
        };
        (builder.bind().await?, None)
    };
    let key = endpoint.secret_key();
    let me = endpoint.id();
    let gossip = Gossip::builder()
        .max_message_size(MAX_ROOM_FRAME + 128)
        .spawn(endpoint.clone());
    let router = Router::builder(endpoint.clone())
        .accept(iroh_gossip::ALPN, gossip.clone())
        .spawn();
    let lobby_id = scope.lobby_topic();
    let (lobby_tx, mut lobby_rx) = gossip
        .subscribe_with_opts(
            lobby_id,
            JoinOptions::with_bootstrap(seed).with_subscription_capacity(128),
        )
        .await?
        .split();

    // DHT startup can take a long time. Relay invitations do not depend on it.
    let mut discovery = JoinSet::new();
    let mut tracker = None;
    if discover && !(public && cfg!(feature = "rendezvous-test")) {
        let (topic, secret) = tracker_config(&scope);
        let publisher =
            RecordPublisher::builder(topic, SigningKey::from_bytes(&key.to_bytes()), secret)
                .build();
        let gossip = gossip.clone();
        discovery.spawn(async move {
            gossip
                .subscribe_and_join_with_auto_discovery_no_wait(publisher)
                .await
        });
    }
    let mut relay_status = endpoint.home_relay_status().stream();
    let mut public_events = std::pin::pin!(public_lobby::events(&endpoint, public_routes));
    let mut available = None;
    let public_status = |joined, available| match language {
        Language::En => public_lobby::status_pair(joined, available).0,
        Language::Ja => public_lobby::status(joined, available),
    };
    let private_search = language.text(
        "Looking for peers on the private veranda.",
        "非公開の縁側で参加者を探しています。",
    );
    let relay_connecting = language.text(
        "Connecting to the invitation relay.",
        "招待用リレーに接続中",
    );
    let status = if local.is_some() {
        let addr = endpoint
            .bound_sockets()
            .into_iter()
            .find(|a| a.ip().is_loopback())
            .context("missing loopback socket")?;
        format!("local peer {me}@{addr}")
    } else if !discover {
        relay_connecting.into()
    } else if public {
        public_status(false, None).into()
    } else {
        private_search.into()
    };
    emit(&events, Event::Status(status)).await?;
    let mut room: Option<Subscription> = None;
    let mut hints = Hints::default();
    let mut seq = 0u64;
    let mut refresh = time::interval_at(time::Instant::now() + REFRESH, REFRESH);
    refresh.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            Some(change) = public_events.next(), if public => match change {
                public_lobby::Event::Peer(id) => {
                    if !lobby_rx.neighbors().any(|peer| peer == id) {
                        lobby_tx.join_peers(vec![id]).await?;
                    }
                }
                public_lobby::Event::Available(value) => {
                    available = Some(value);
                    emit(&events, Event::Status(public_status(lobby_rx.is_joined(), available).into())).await?;
                }
            },
            Some(result) = discovery.join_next(), if !discovery.is_empty() => {
                match result.context("veranda discovery task stopped").and_then(|r| r) {
                    Ok(topic) => tracker = Some(topic),
                    Err(e) => {
                        eprintln!("engawa: veranda unavailable: {e:#}");
                        let status = if public {
                            language.text("DHT discovery is unavailable. Public peer discovery and invitations are still available.", "DHT探索を利用できません（公開ピア探索と招待で参加できます）").into()
                        } else {
                            language.text("Cannot connect to the private veranda. You can still join by invitation.", "非公開の縁側に接続できません（招待で参加できます）").into()
                        };
                        emit(&events, Event::Status(status)).await?;
                    }
                }
            },
            change = relay_status.next(), if local.is_none() => {
                let statuses = change.context("relay status stream closed")?;
                let addr = statuses.iter()
                    .find(|r| r.is_connected() && public_relay(r.url()))
                    .map(|r| (me.to_string(), r.url().to_string()));
                if let Some(err) = statuses.iter().find_map(|r| r.last_error()) && addr.is_none() {
                    let status = format!("{}: {err:#}", language.text("Cannot connect to the invitation relay", "招待用リレーに接続できません"));
                    eprintln!("engawa: invitation relay unavailable: {err:#}");
                    emit(&events, Event::Status(status)).await?;
                } else if !discover {
                    let status = if addr.is_some() { language.text("Connected to the invitation relay.", "招待用リレーに接続") } else { relay_connecting };
                    emit(&events, Event::Status(status.into())).await?;
                }
                emit(&events, Event::InviteEndpoint(addr)).await?;
            },
            command = cmd.recv() => match command {
                None => break,
                Some(Cmd::Leave) => room = None,
                Some(Cmd::Join(meta)) => {
                    ensure!(scope.accepts(&meta) && !meta.closed(), "room is closed or does not belong to this veranda");
                    let topic = room_topic(&meta.id).context("invalid room id")?;
                    ensure!(topic != lobby_id, "cannot open the veranda as a room");
                    if room.as_ref().is_some_and(|r| r.topic == topic) { continue; }
                    let opts = JoinOptions::with_bootstrap(hints.peers(topic, unix_seconds())).with_subscription_capacity(256);
                    let (tx, rx) = gossip.subscribe_with_opts(topic, opts).await?.split();
                    emit(&events, Event::Subscribed(meta.id.clone())).await?;
                    room = Some(Subscription { topic, room: meta, tx, rx });
                    announce(&scope, &lobby_tx, room.as_ref(), key, &mut seq).await?;
                }
                Some(Cmd::Update(meta)) => {
                    if let Some(r) = &mut room && r.room.id == meta.id
                        && scope.accepts(&meta) && !meta.closed() && meta.supersedes(&r.room) {
                        r.room = meta;
                        announce(&scope, &lobby_tx, room.as_ref(), key, &mut seq).await?;
                    }
                }
                Some(Cmd::Metadata(meta)) => {
                    seq += 1;
                    lobby_tx.broadcast(signed_metadata(&scope, key, unix_seconds(), seq, &meta)?.into()).await?;
                }
                Some(Cmd::Send(payload)) => {
                    if let Some(r) = &room && !payload.is_empty() && payload.len() <= MAX_ROOM_FRAME {
                        seq += 1;
                        let wire = scope.seal_room(r.topic, payload, me, seq)?;
                        r.tx.broadcast(wire.into()).await?;
                    }
                }
            },
            event = lobby_rx.next() => match event.context("veranda subscription closed")?? {
                GossipEvent::Received(msg) => {
                    let now = unix_seconds();
                    if let Some((peer, topic, meta, stamp, live)) = open_notice(&scope, &msg.content, now)
                        && peer != me {
                        if !live {
                            emit(&events, Event::Metadata(meta)).await?;
                            continue;
                        }
                        hints.remember(topic, peer, stamp.min(now));
                        if let Some(r) = &room && r.topic == topic
                            && (!r.rx.is_joined() || (public
                                && !r.rx.neighbors().any(|id| id == peer)
                                && hints.peers(topic, now).any(|id| id == peer))) {
                            r.tx.join_peers(vec![peer]).await?;
                        }
                        emit(&events, Event::Lobby(meta, stamp)).await?;
                    }
                }
                GossipEvent::NeighborUp(_) => {
                    announce(&scope, &lobby_tx, room.as_ref(), key, &mut seq).await?;
                    if public {
                        emit(&events, Event::Status(public_status(true, available).into())).await?;
                    } else if discover {
                        emit(&events, Event::Status(language.text("Connected to the private veranda.", "非公開の縁側に接続しました").into())).await?;
                    }
                }
                GossipEvent::NeighborDown(_) if discover && !lobby_rx.is_joined() => {
                    let status = if public { public_status(false, available) } else { private_search }.into();
                    emit(&events, Event::Status(status)).await?;
                }
                _ => {}
            },
            event = async { match &mut room { Some(r) => r.rx.next().await, None => pending().await } } => {
                let r = room.as_ref().expect("room event requires subscription");
                match event.context("room subscription closed")?? {
                    GossipEvent::Received(msg) => {
                        if let Some(payload) = scope.open_room(r.topic, &msg.content) {
                            emit(&events, Event::Room(r.room.id.clone(), payload.into_owned())).await?;
                        }
                    }
                    GossipEvent::NeighborUp(_) | GossipEvent::Lagged => {
                        emit(&events, Event::Ready(r.room.id.clone())).await?;
                    }
                    _ => {}
                }
            },
            _ = refresh.tick() => {
                hints.expire(unix_seconds());
                if !lobby_rx.is_joined() && let Some(seed) = seed {
                    lobby_tx.join_peers(vec![seed]).await?;
                }
                announce(&scope, &lobby_tx, room.as_ref(), key, &mut seq).await?;
            }
            _ = events.closed() => break,
        }
    }
    drop((room, lobby_tx, lobby_rx, tracker));
    router.shutdown().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lobby_topic_matches_the_native_discovery_tracker() {
        assert_eq!(
            Scope::Public.lobby_topic(),
            TopicId::from_bytes(TrackerId::from(LOBBY).hash())
        );
        assert_eq!(
            tracker_config(&Scope::Public),
            (TrackerId::from(LOBBY), LOBBY.as_bytes().to_vec())
        );
    }

    #[test]
    fn private_discovery_uses_the_scoped_lobby_and_a_separate_rendezvous_secret() {
        let root = [7; 32];
        let a = Scope::from_key_hex(&hex::encode(root)).unwrap();
        let b = Scope::from_key_hex(&"01".repeat(32)).unwrap();
        let (topic, secret) = tracker_config(&a);
        assert_eq!(&topic.hash(), a.lobby_topic().as_bytes());
        assert_ne!(topic, TrackerId::from(LOBBY));
        assert_ne!(topic.hash(), root);
        assert_ne!(secret.as_slice(), root.as_slice());
        assert_ne!(secret.as_slice(), topic.hash().as_slice());
        let (other_topic, other_secret) = tracker_config(&b);
        assert_ne!(topic, other_topic);
        assert_ne!(secret, other_secret);
    }

    #[test]
    fn forwarded_or_replayed_notices_do_not_extend_origin_hint_ttl() {
        let mut hints = Hints::default();
        let room = Room::new("本棚", false).unwrap();
        let key = SecretKey::generate();
        let wire = signed_notice(&Scope::Public, &key, 1000, 7, &room).unwrap();
        let (peer, topic, _, stamp, live) = open_notice(&Scope::Public, &wire, 1119).unwrap();
        assert!(live);
        hints.remember(topic, peer, stamp);
        assert_eq!(hints.peers(topic, 1120).next(), Some(key.public()));
        assert!(hints.peers(topic, 1121).next().is_none());
        hints.expire(1121);
        assert!(hints.0.is_empty());
    }

    #[test]
    fn local_bootstrap_rejects_external_addresses() {
        let id = SecretKey::generate().public();
        assert!(explicit_peer("").unwrap().is_none());
        assert!(explicit_peer(&format!("{id}@192.0.2.1:1")).is_err());
        assert!(explicit_peer(&format!("{id}@127.0.0.1:0")).is_err());
        assert_eq!(
            explicit_peer(&format!("{id}@127.0.0.1:1"))
                .unwrap()
                .unwrap()
                .id,
            id
        );
    }
}
