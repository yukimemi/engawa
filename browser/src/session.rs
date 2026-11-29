use std::{collections::VecDeque, future::pending, time::Duration};

use anyhow::{Context, Result, ensure};
use ed25519_dalek::SigningKey;
use futures_lite::{StreamExt, stream};
use iroh::{
    Endpoint, EndpointId, RelayMode, RelayUrl, SecretKey, Watcher,
    address_lookup::{
        AddrFilter, AddressLookupBuilder,
        memory::MemoryLookup,
        pkarr::{PkarrPublisher, PkarrResolver},
    },
    endpoint::{RelayStatus, presets},
    protocol::Router,
};
use iroh_gossip::{Event, Gossip, GossipReceiver, GossipSender, JoinOptions, TopicId};
use js_sys::Function;
use n0_future::time;
use serde::Serialize;
use tokio::sync::mpsc;

use crate::{
    Action, Command,
    directory::{Directory, Rooms},
    history::LIVE_ROOMS,
    invite::{Bootstrap, Invite},
    lobby_wire::{InviteRelay, REFRESH, open_notice, room_topic, signed_notice},
    notify, now,
    protocol::{FRAME, MAX_ROOM_FRAME, Packet, Record, Room},
    public_lobby,
    scope::Scope,
    storage,
    transcript::{Incoming, Messages, Transcript},
};

struct Subscription {
    topic: TopicId,
    tx: GossipSender,
    rx: GossipReceiver,
}

impl Subscription {
    async fn new(
        gossip: &Gossip,
        topic: TopicId,
        peers: impl IntoIterator<Item = EndpointId>,
        capacity: usize,
    ) -> Result<Self> {
        let opts = JoinOptions::with_bootstrap(peers).with_subscription_capacity(capacity);
        let (tx, rx) = gossip.subscribe_with_opts(topic, opts).await?.split();
        Ok(Self { topic, tx, rx })
    }

    async fn next(sub: Option<&mut Self>) -> Result<Event> {
        match sub {
            Some(s) => Ok(s.rx.next().await.context("購読が終了しました")??),
            None => pending().await,
        }
    }
}

struct Joined {
    sub: Subscription,
    transcript: Transcript,
}

impl Joined {
    async fn reload(&mut self) -> Result<()> {
        let room = self.transcript.room().clone();
        let stored = storage::load(&room.id, now()).await?;
        self.transcript = Transcript::restore(room, now(), stored);
        Ok(())
    }

    async fn refresh_if_stale(&mut self) -> Result<bool> {
        if storage::revision(&self.transcript.room().id).await? == self.transcript.revision {
            return Ok(false);
        }
        self.reload().await?;
        Ok(true)
    }

    async fn commit(
        &mut self,
        record: Record,
        now: i64,
        outgoing: bool,
    ) -> Result<(bool, Option<Vec<u8>>)> {
        let merged = storage::put(&self.transcript.room().id, &record, now).await
            .map_err(|e| anyhow::anyhow!("履歴を保存できません。ブラウザーのサイトデータ設定と空き容量を確認してください: {e}"))?;
        let kept = merged.kept;
        let send = outgoing && kept && self.sub.rx.is_joined();
        let result = if merged.base != self.transcript.revision
            || merged.floor.as_ref() > self.transcript.floor()
        {
            self.reload().await?;
            let wire = if send {
                self.transcript
                    .current_wire(&record.id(&self.transcript.room().id), crate::now())?
            } else {
                None
            };
            (true, wire)
        } else {
            self.transcript.committed(record, merged, now, send)?
        };
        ensure!(
            !outgoing || kept,
            "履歴の保持範囲外です。端末の時計を確認してください"
        );
        Ok(result)
    }
}

struct LobbyState {
    sub: Subscription,
    directory: Directory,
    cache: VecDeque<Transcript>,
}

impl LobbyState {
    fn park(&mut self, transcript: Transcript) {
        // Retained rooms always reopen the store, including changes made by other tabs.
        // A parked live transcript has no subscription and never reaches IndexedDB.
        if transcript.retained() {
            return;
        }
        if self.cache.len() == LIVE_ROOMS {
            self.cache.pop_front();
        }
        self.cache.push_back(transcript);
    }
}

pub enum Entry {
    Public,
    Room(Invite),
    JoinLobby(Bootstrap),
    HostLobby(Bootstrap, SecretKey),
}

pub struct Session {
    gossip: Gossip,
    key: SecretKey,
    seed: Option<EndpointId>,
    public_routes: Option<MemoryLookup>,
    discovery_available: Option<bool>,
    relay: Option<RelayUrl>,
    sequence: u64,
    scope: Scope,
    trip_key: Option<SigningKey>,
    lobby: Option<LobbyState>,
    room: Option<Joined>,
    last_hello: time::Instant,
    notice: Option<String>,
}

fn seconds() -> u64 {
    (now().max(0) as u64) / 1000
}

fn live_relay(statuses: &[RelayStatus]) -> Option<&RelayUrl> {
    statuses.iter().find(|r| r.is_connected()).map(|r| r.url())
}

impl Session {
    pub async fn connect(
        entry: Entry,
        owner: &mut Option<Router>,
        callback: &Function,
    ) -> Result<Self> {
        let invited = |relay: &RelayUrl| {
            Endpoint::builder(presets::Minimal).relay_mode(RelayMode::custom([relay.clone()]))
        };
        let mut public_routes = None;
        let (builder, scope, seed, direct) = match entry {
            Entry::Public => {
                let routes = MemoryLookup::new();
                let builder = Endpoint::builder(presets::N0).address_lookup(routes.clone());
                public_routes = Some(routes);
                (builder, Scope::Public, None, None)
            }
            Entry::HostLobby(bootstrap, key) => (
                invited(&bootstrap.relay)
                    .secret_key(key)
                    .address_lookup(InviteRelay(bootstrap.relay)),
                bootstrap.scope,
                None,
                None,
            ),
            // Older native peers advertise their endpoint IDs, not their relay URLs.
            Entry::JoinLobby(bootstrap) => (
                invited(&bootstrap.relay)
                    .address_lookup(InviteRelay(bootstrap.relay))
                    .address_lookup(PkarrPublisher::n0_dns())
                    .address_lookup(PkarrResolver::n0_dns()),
                bootstrap.scope,
                Some(bootstrap.host.id),
                None,
            ),
            Entry::Room(Invite { bootstrap, room }) => {
                let seed = bootstrap.host.id;
                (
                    invited(&bootstrap.relay)
                        .address_lookup(MemoryLookup::from_endpoint_info([bootstrap.host]))
                        .address_lookup(InviteRelay(bootstrap.relay)),
                    bootstrap.scope,
                    Some(seed),
                    Some(room),
                )
            }
        };
        let builder = builder.addr_filter(AddrFilter::relay_only());
        #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
        let builder = builder.clear_ip_transports();
        let ep = builder.bind().await.context("ピアを起動できません")?;
        let key = ep.secret_key().clone();
        let gossip = Gossip::builder()
            .max_message_size(MAX_ROOM_FRAME + 128)
            .spawn(ep.clone());
        *owner = Some(
            Router::builder(ep.clone())
                .accept(iroh_gossip::ALPN, gossip.clone())
                .spawn(),
        );
        ep.online().await;
        let mut session = Self {
            gossip,
            key,
            seed,
            public_routes,
            discovery_available: None,
            relay: None,
            sequence: 0,
            scope,
            trip_key: None,
            lobby: None,
            room: None,
            last_hello: time::Instant::now(),
            notice: None,
        };
        if let Some(room) = direct {
            session.enter(room).await?;
            session
                .room
                .as_mut()
                .expect("just entered")
                .sub
                .rx
                .joined()
                .await
                .context("部屋のピアに接続できません")?;
            session.hello().await?;
        } else {
            let mut sub =
                Subscription::new(&session.gossip, session.scope.lobby_topic(), seed, 128).await?;
            if seed.is_some() {
                sub.rx
                    .joined()
                    .await
                    .context("ロビーのピアに接続できません")?;
            }
            session.lobby = Some(LobbyState {
                sub,
                directory: Directory::new(&session.scope),
                cache: VecDeque::new(),
            });
        }
        session.relay = live_relay(&ep.home_relay_status().get()).cloned();
        session.update(callback)?;
        Ok(session)
    }

    fn current(&self) -> Option<TopicId> {
        self.room.as_ref().map(|r| r.sub.topic)
    }

    fn update(&self, callback: &Function) -> Result<()> {
        #[derive(Serialize)]
        struct PublicInvite<'a> {
            v: u8,
            kind: &'static str,
            peer: EndpointId,
            relay: &'a RelayUrl,
        }
        #[derive(Serialize)]
        struct LobbyView<'a> {
            room: Option<&'a str>,
            rooms: Rooms<'a>,
        }
        #[derive(Serialize)]
        struct Snapshot<'a> {
            status: &'a str,
            connected: bool,
            ready: bool,
            #[serde(rename = "publicInvite")]
            public_invite: Option<PublicInvite<'a>>,
            #[serde(flatten)]
            lobby: Option<LobbyView<'a>>,
            messages: Messages<'a>,
            archive: Option<crate::history::History>,
        }
        let room = self.room.as_ref();
        let room_connected = room.is_some_and(|r| r.sub.rx.is_joined());
        let public = self.public_routes.is_some();
        let relay = self.relay.as_ref();
        let connected = match (&self.lobby, self.seed) {
            (Some(_), None) if !public => relay.is_some(),
            (Some(lobby), _) => lobby.sub.rx.is_joined(),
            (None, _) => room_connected,
        };
        let status = match (&self.lobby, connected, room, room_connected) {
            _ if public && relay.is_none() => "公開の縁側のリレーに再接続中",
            _ if public
                && (!connected || self.discovery_available == Some(false) || room.is_none()) =>
            {
                public_lobby::status(connected, self.discovery_available)
            }
            (Some(_), false, _, _) => "ロビーに再接続中",
            (Some(_), true, None, _) => "ロビーに接続しました",
            (_, _, _, true) => "部屋に接続しました",
            (Some(_), _, Some(_), false) => "入室しました。他の参加者を待っています",
            _ => "ピアとの接続が切れました",
        };
        let snapshot = Snapshot {
            status: self.notice.as_deref().unwrap_or(status),
            connected,
            ready: if public { relay.is_some() } else { connected },
            public_invite: relay.filter(|_| public).map(|relay| PublicInvite {
                v: 1,
                kind: "lobby",
                peer: self.key.public(),
                relay,
            }),
            lobby: self.lobby.as_ref().map(|p| LobbyView {
                room: room.map(|r| r.transcript.room().id.as_str()),
                rooms: Rooms(&p.directory, self.current()),
            }),
            messages: Messages(room.map(|r| &r.transcript)),
            archive: room
                .filter(|r| r.transcript.retained())
                .map(|r| r.transcript.history()),
        };
        notify(callback, &serde_json::to_string(&snapshot)?)
    }

    fn peers(&self, topic: TopicId) -> Vec<EndpointId> {
        if let Some(p) = &self.lobby {
            p.directory.peers(topic, seconds()).collect()
        } else {
            self.seed.into_iter().collect()
        }
    }

    async fn enter(&mut self, room: Room) -> Result<bool> {
        let topic = room_topic(&room.id).context("部屋IDが不正です")?;
        ensure!(
            topic != self.scope.lobby_topic(),
            "ロビーは部屋として開けません"
        );
        if self.current() == Some(topic) {
            return Ok(false);
        }
        let peers = self.peers(topic);
        // subscribe only; awaiting joined() here would deadlock the first occupant, and
        // prevent us from reading the first advertiser that could actually connect it.
        let sub = Subscription::new(&self.gossip, topic, peers, 256).await?;
        let retained = if room.history {
            Some(storage::load(&room.id, now()).await.map_err(|e| anyhow::anyhow!(
                "履歴を開けません。ブラウザーのサイトデータ設定を確認するか、履歴なしの部屋を選んでください: {e}"
            ))?)
        } else {
            None
        };
        let mut cached = None;
        if let Some(p) = &mut self.lobby {
            p.directory.select(topic, &room, seconds())?;
            if let Some(index) = p.cache.iter().position(|t| t.room().id == room.id) {
                cached = p.cache.remove(index);
            }
            if let Some(old) = self.room.take() {
                p.park(old.transcript);
            }
            if !room.history && p.cache.len() == LIVE_ROOMS {
                p.cache.pop_front(); // Count the live room we are entering, too.
            }
        }
        let transcript = if let Some(stored) = retained {
            Transcript::restore(room, now(), stored)
        } else if let Some(mut t) = cached {
            t.resume(now());
            t
        } else {
            let secret = blake3::keyed_hash(&self.key.to_bytes(), room.id.as_bytes());
            Transcript::new(room, now(), SigningKey::from_bytes(secret.as_bytes()))
        };
        self.room = Some(Joined { sub, transcript });
        self.notice = None;
        self.announce().await?;
        Ok(true)
    }

    async fn announce(&mut self) -> Result<()> {
        if let (Some(p), Some(r)) = (&self.lobby, &self.room) {
            self.sequence += 1;
            let notice = signed_notice(
                &self.scope,
                &self.key,
                seconds(),
                self.sequence,
                r.transcript.room(),
            )?;
            p.sub.tx.broadcast(notice.into()).await?;
        }
        Ok(())
    }

    async fn broadcast(&mut self, bytes: Vec<u8>) -> Result<()> {
        let room = self.room.as_ref().context("入室していません")?;
        self.sequence += 1;
        let bytes =
            self.scope
                .seal_room(room.sub.topic, bytes, self.key.public(), self.sequence)?;
        room.sub
            .tx
            .broadcast(bytes.into())
            .await
            .context("送信できません")
    }

    async fn hello(&mut self) -> Result<()> {
        if let Some(r) = self.room.as_mut().filter(|r| r.transcript.retained()) {
            r.refresh_if_stale().await?;
            // Announce our inventory to a new neighbor even if its Hello is rate-limited.
            for offer in r.transcript.inventory(now())? {
                self.broadcast(offer).await?;
            }
            self.broadcast(Packet::Hello.encode()?).await?;
        }
        self.last_hello = time::Instant::now();
        Ok(())
    }

    async fn action(&mut self, action: Action, endpoint: &Endpoint) -> Result<bool> {
        let t = now();
        let packet = match action {
            Action::Enter(topic) => {
                let room = self
                    .lobby
                    .as_ref()
                    .context("ロビーではありません")?
                    .directory
                    .room(topic)?
                    .clone();
                return self.enter(room).await;
            }
            Action::Create(name, history) => {
                let room = self.scope.room(&name, history)?;
                return self.enter(room).await;
            }
            Action::Leave => {
                if self.lobby.is_none() {
                    // A direct invitation starts with only the inviter's room. Upgrade the same
                    // session on demand rather than discarding its live records or signing key.
                    let sub =
                        Subscription::new(&self.gossip, self.scope.lobby_topic(), self.seed, 128)
                            .await?;
                    let mut directory = Directory::new(&self.scope);
                    if let Some(r) = &self.room {
                        directory.select(r.sub.topic, r.transcript.room(), seconds())?;
                    }
                    let routes = endpoint.address_lookup()?;
                    let publisher = PkarrPublisher::n0_dns().into_address_lookup(endpoint)?;
                    let resolver = PkarrResolver::n0_dns().into_address_lookup(endpoint)?;
                    routes.add(publisher);
                    routes.add(resolver);
                    self.lobby = Some(LobbyState {
                        sub,
                        directory,
                        cache: VecDeque::new(),
                    });
                }
                let p = self.lobby.as_mut().expect("opened directory");
                if let Some(r) = self.room.take() {
                    p.park(r.transcript);
                    self.notice = None;
                    return Ok(true);
                }
                return Ok(false);
            }
            Action::ReloadHistory => {
                if let Some(r) = self.room.as_mut().filter(|r| r.transcript.retained()) {
                    r.reload().await?;
                    return Ok(true);
                }
                return Ok(false);
            }
            Action::Send { text, handle, trip } => {
                let key = if trip {
                    if self.trip_key.is_none() {
                        let veranda = self.scope.scope_id();
                        self.trip_key =
                            Some(storage::trip_key(veranda.as_deref().unwrap_or("public")).await?);
                    }
                    self.trip_key.as_ref()
                } else {
                    None
                };
                self.writable()?.post(&text, t, handle.as_deref(), key)?
            }
            Action::Retract(id) => self.writable()?.retract(&id, t)?,
        };
        let r = self.room.as_mut().expect("writable room");
        if r.transcript.retained() {
            let Packet::Item(record) = packet else {
                unreachable!()
            };
            let (changed, wire) = r.commit(record, t, true).await?;
            let cleared = self.notice.take().is_some();
            if let Some(wire) = wire
                && self.broadcast(wire).await.is_err()
            {
                self.notice = Some("履歴は保存しました。ピアに再接続したときに同期します".into());
                return Ok(true);
            }
            return Ok(changed || cleared);
        }
        self.broadcast(packet.encode()?).await?;
        let Packet::Item(record) = packet else {
            unreachable!()
        };
        Ok(self
            .room
            .as_mut()
            .expect("sent to room")
            .transcript
            .apply(record))
    }

    fn writable(&self) -> Result<&Transcript> {
        let r = self.room.as_ref().context("入室していません")?;
        ensure!(
            self.lobby.is_some() || r.sub.rx.is_joined(),
            "部屋に接続していません"
        );
        Ok(&r.transcript)
    }

    async fn lobby_event(&mut self, event: Event) -> Result<bool> {
        let current = self.current();
        let p = self.lobby.as_mut().expect("lobby event requires lobby");
        match event {
            Event::Received(msg) => {
                let t = seconds();
                let Some((peer, topic, room, stamp)) = open_notice(&self.scope, &msg.content, t)
                else {
                    return Ok(false);
                };
                if peer == self.key.public() || topic == p.sub.topic {
                    return Ok(false);
                }
                let changed = p.directory.observe(topic, room, peer, stamp, t);
                if let Some(r) = &self.room
                    && current == Some(topic)
                    && (!r.sub.rx.is_joined()
                        || (self.public_routes.is_some()
                            && !r.sub.rx.neighbors().any(|id| id == peer)))
                    && p.directory.peers(topic, t).any(|id| id == peer)
                {
                    r.sub.tx.join_peers(vec![peer]).await?;
                }
                Ok(changed)
            }
            Event::NeighborUp(_) => {
                self.announce().await?;
                Ok(true)
            }
            Event::NeighborDown(_) => Ok(true),
            Event::Lagged => {
                p.sub = Subscription::new(&self.gossip, p.sub.topic, self.seed, 128).await?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    async fn room_event(&mut self, event: Event) -> Result<bool> {
        let r = self.room.as_mut().expect("room event requires room");
        match event {
            Event::NeighborUp(_) => {
                self.hello().await?;
                Ok(true)
            }
            Event::NeighborDown(_) => Ok(true),
            Event::Lagged => {
                let topic = r.sub.topic;
                let peers = self.peers(topic);
                let sub = Subscription::new(&self.gossip, topic, peers, 256).await?;
                self.room.as_mut().expect("current room").sub = sub;
                Ok(true)
            }
            Event::Received(msg) => {
                let Some(wire) = self.scope.open_room(r.sub.topic, &msg.content) else {
                    return Ok(false);
                };
                if wire.len() > FRAME {
                    return Ok(false);
                }
                let Ok(packet) = serde_json::from_slice(&wire) else {
                    return Ok(false);
                };
                let reloaded = if r.transcript.retained()
                    && matches!(packet, Packet::Hello | Packet::Need(_))
                {
                    r.refresh_if_stale().await?
                } else {
                    false
                };
                let t = now();
                let changed = r.transcript.expire(t) || reloaded;
                match r.transcript.receive(packet, t)? {
                    Incoming::Verified(record) if r.transcript.retained() => {
                        match r.commit(record, t, false).await {
                            Ok((visible, _)) => Ok(visible || changed),
                            Err(err) if self.lobby.is_some() => {
                                // Don't continue serving a history that missed a withdrawal.
                                self.room = None;
                                self.notice = Some(format!("部屋を退出しました: {err}"));
                                Ok(true)
                            }
                            Err(err) => Err(err),
                        }
                    }
                    Incoming::Verified(record) => Ok(r.transcript.apply(record) || changed),
                    Incoming::Replies(replies) => {
                        for bytes in replies {
                            self.broadcast(bytes).await?;
                        }
                        Ok(changed)
                    }
                }
            }
            _ => Ok(false),
        }
    }

    async fn refresh(&mut self) -> Result<bool> {
        let current = self.current();
        let mut changed = false;
        if let Some(p) = &mut self.lobby {
            changed |= p.directory.expire(seconds(), current);
            for cached in &mut p.cache {
                cached.expire(now());
            }
            if let Some(seed) = self.seed
                && !p.sub.rx.is_joined()
            {
                p.sub.tx.join_peers(vec![seed]).await?;
            }
            self.announce().await?;
        }
        if let Some(r) = &mut self.room {
            changed |= r.transcript.expire(now());
            if !r.sub.rx.is_joined() {
                let topic = r.sub.topic;
                let peers = self.peers(topic);
                if !peers.is_empty() {
                    self.room
                        .as_ref()
                        .expect("current room")
                        .sub
                        .tx
                        .join_peers(peers)
                        .await?;
                }
            } else if self.last_hello.elapsed() >= Duration::from_secs(60) {
                self.hello().await?;
            }
        }
        Ok(changed)
    }

    pub async fn serve(
        &mut self,
        mut commands: mpsc::Receiver<Command>,
        callback: &Function,
        endpoint: &Endpoint,
    ) -> Result<()> {
        let mut tick = time::interval_at(time::Instant::now() + REFRESH, REFRESH);
        tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        let hosted = self.seed.is_none();
        let public = self.public_routes.is_some();
        let mut public_events =
            std::pin::pin!(public_lobby::events(endpoint, self.public_routes.clone()));
        let mut relays =
            stream::iter(hosted.then(|| endpoint.home_relay_status().stream())).flatten();
        loop {
            // There is no forwarding task for a room: replacing its subscription drops
            // the old receiver (and any buffered events) before the next poll.
            let changed = tokio::select! {
                Some(change) = public_events.next(), if public => match change {
                    public_lobby::Event::Available(value) => self.discovery_available.replace(value) != Some(value),
                    public_lobby::Event::Peer(id) => {
                        let sub = &self.lobby.as_ref().expect("public lobby").sub;
                        if !sub.rx.neighbors().any(|neighbor| neighbor == id) {
                            sub.tx.join_peers(vec![id]).await?;
                        }
                        false
                    }
                },
                Some(statuses) = relays.next(), if hosted => {
                    let next = live_relay(&statuses);
                    if self.relay.as_ref() == next {
                        false
                    } else {
                        self.relay = next.cloned();
                        true
                    }
                }
                cmd = commands.recv() => {
                    let Some(Command(action, reply)) = cmd else { return Ok(()) };
                    let result = self.action(action, endpoint).await;
                    let changed = !matches!(result, Ok(false));
                    let _ = reply.send(result.map(|_| ()));
                    changed
                }
                event = Subscription::next(self.lobby.as_mut().map(|p| &mut p.sub)) => self.lobby_event(event?).await?,
                event = Subscription::next(self.room.as_mut().map(|r| &mut r.sub)) => self.room_event(event?).await?,
                _ = tick.tick() => self.refresh().await?,
            };
            if changed {
                self.update(callback)?;
            }
        }
    }
}
