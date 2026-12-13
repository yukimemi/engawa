use crate::tr;

use std::{
    collections::{BTreeMap, VecDeque},
    future::{Future, pending, poll_fn},
    pin::Pin,
    task::Poll,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use ed25519_dalek::SigningKey;
use futures_lite::{Stream, StreamExt};
use futures_util::stream::FuturesUnordered;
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
use tokio::sync::{mpsc, oneshot};

use crate::{
    Action, Command,
    blob::{self, BlobHandler, BlobKey, Kind, Lookup},
    directory::{Directory, Rooms},
    history::LIVE_ROOMS,
    invite::{Bootstrap, Invite},
    lobby_wire::{
        InviteRelay, NoticeKind, REFRESH, open_notice, room_topic, signed_holding, signed_metadata,
        signed_notice,
    },
    management::Registry,
    notify, now,
    preferences::{Changes, Preferences, RoomView, blocked_message},
    profile::{self, Update},
    protocol::{FRAME, MAX_ROOM_FRAME, Packet, Record, Room, UploadImage},
    public_lobby,
    scope::Scope,
    storage,
    sync_rooms::{BACKGROUND_LIMIT, Rotation},
    thumbnail::Preview,
    transcript::{Incoming, LiveBlobs, Messages, Transcript},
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
            Some(s) => Ok(s
                .rx
                .next()
                .await
                .with_context(|| tr("The subscription ended", "購読が終了しました"))??),
            None => pending().await,
        }
    }
}

struct LiveIdentity {
    // Hosting may reuse an endpoint key across sessions. Live posting keys must
    // have the same lifetime as the revision counter, not the endpoint key.
    key: SecretKey,
    revision: u64,
}

impl LiveIdentity {
    fn new() -> Self {
        Self {
            key: SecretKey::generate(),
            revision: 0,
        }
    }

    fn transcript(&self, room: Room, now: i64) -> Transcript {
        let secret = blake3::keyed_hash(&self.key.to_bytes(), room.id.as_bytes());
        Transcript::new(room, now, SigningKey::from_bytes(secret.as_bytes()))
    }

    fn prepare(
        &self,
        t: &Transcript,
        image: Option<String>,
        explicit: bool,
    ) -> Result<Option<Update>> {
        let previous = t.profiles.get(t.author());
        let unchanged = match previous {
            Some(old) => old.image == image,
            // After eviction this key may still have an avatar on other peers.
            // Publish the saved removal without waiting to hear the old avatar.
            None => image.is_none() && self.revision == 0,
        };
        if !explicit && unchanged {
            return Ok(None);
        }
        let revision =
            next_avatar_revision(self.revision.max(previous.map_or(0, |old| old.revision)))?;
        Ok(Some(t.profile_update(revision, image)))
    }

    fn publish(&mut self, t: &mut Transcript, update: Update) {
        self.revision = update.revision;
        t.apply_profile(update);
    }
}

#[cfg(test)]
mod avatar_regressions {
    use super::*;

    #[test]
    fn live_avatar_replacement_and_removal_outlive_transcript_eviction() -> Result<()> {
        use base64::{Engine, engine::general_purpose::STANDARD};
        use image::{Rgb, RgbImage, codecs::jpeg::JpegEncoder};

        fn image(color: [u8; 3]) -> Option<String> {
            let mut bytes = Vec::new();
            JpegEncoder::new(&mut bytes)
                .encode_image(&RgbImage::from_pixel(64, 64, Rgb(color)))
                .unwrap();
            Some(STANDARD.encode(bytes))
        }

        let room = Room::new("live cache eviction", false)?;
        let mut live = LiveIdentity::new();
        let mut receiver = Transcript::new(room.clone(), 0, SigningKey::from_bytes(&[7; 32]));
        let mut evicted = live.transcript(room.clone(), 0);
        let mut newest = None;
        for color in [[240, 0, 0], [0, 240, 0]] {
            let update = live.prepare(&evicted, image(color), true)?.unwrap();
            live.publish(&mut evicted, update.clone());
            assert!(update.verified(&room.id));
            assert!(receiver.apply_profile(update.clone()));
            newest = Some(update);
        }
        drop(evicted);
        let mut fresh = live.transcript(room.clone(), 0);
        let replacement = live.prepare(&fresh, image([0, 0, 240]), false)?.unwrap();
        assert_eq!(fresh.author(), newest.as_ref().unwrap().author);
        assert!(replacement.verified(&room.id));
        live.publish(&mut fresh, replacement.clone());
        assert!(receiver.apply_profile(replacement.clone()));

        // Clearing the saved preference while the transcript is absent must
        // send a removal even before a peer has told us what it still holds.
        let fresh = live.transcript(room.clone(), 0);
        let removal = live.prepare(&fresh, None, false)?.unwrap();
        assert!(removal.verified(&room.id));
        assert!(receiver.apply_profile(removal));
        assert!(!receiver.apply_profile(replacement));
        assert!(!receiver.apply_profile(newest.unwrap()));
        assert!(
            receiver
                .profiles
                .get(fresh.author())
                .unwrap()
                .image
                .is_none()
        );
        assert_ne!(
            LiveIdentity::new().transcript(room, 0).author(),
            fresh.author()
        );
        Ok(())
    }
}

fn next_avatar_revision(revision: u64) -> Result<u64> {
    revision.checked_add(1).context(tr(
        "The avatar revision limit has been reached",
        "アバターの更新上限に達しました",
    ))
}

struct Joined {
    scope: String,
    sub: Subscription,
    transcript: Transcript,
    snapshot_stale: bool,
    last_hello: time::Instant,
    last_profile_offer: Option<time::Instant>,
}

impl Joined {
    async fn reload(&mut self) -> Result<()> {
        let room = self.transcript.room().clone();
        let stored = storage::load(&room.id, now()).await?;
        let mut next = Transcript::restore(room, now(), stored);
        next.moderation = std::mem::take(&mut self.transcript.moderation);
        next.profiles = std::mem::take(&mut self.transcript.profiles);
        next.profile_revision = self.transcript.profile_revision;
        self.transcript = next;
        Ok(())
    }

    async fn refresh_if_stale(&mut self) -> Result<bool> {
        let mut changed = false;
        loop {
            let (revision, rules_changed) = self.transcript.sync_state(&self.scope).await?;
            if revision == self.transcript.revision {
                return Ok(changed || rules_changed);
            }
            self.reload().await?;
            changed = true;
        }
    }

    async fn commit(
        &mut self,
        record: Record,
        now: i64,
        outgoing: bool,
        upload: Option<&[u8]>,
        preview: Option<&[u8]>,
    ) -> Result<(bool, Option<Vec<u8>>)> {
        let merged = storage::put(
            &self.scope,
            &self.transcript.room().id,
            &record,
            now,
            upload,
            preview,
        )
        .await
        .map_err(|e| {
            anyhow::anyhow!(
                "{}: {e}",
                tr(
                    "Could not save history. Check site data permissions and free space",
                    "履歴を保存できません。ブラウザーのサイトデータ設定と空き容量を確認してください"
                )
            )
        })?;
        if let Some(reason) = merged.rejected {
            ensure!(!outgoing, reason.message());
            // A blocked replay does not erase a body that predated the block.
            return Ok((self.refresh_if_stale().await?, None));
        }
        let kept = merged.kept;
        let withdrawal = record.dead() || merged.withdrawal.is_some();
        let send = outgoing && kept && self.sub.rx.is_joined();
        let mut result = if merged.base != self.transcript.revision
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
            tr(
                "The post is outside the retention window. Check this device’s clock.",
                "履歴の保持範囲外です。端末の時計を確認してください"
            )
        );
        if !withdrawal && result.1.is_some() && self.refresh_if_stale().await? {
            result.1 = self
                .transcript
                .refresh_wire(result.1.take().expect("pending wire"), crate::now())?;
            result.0 = true;
        }
        Ok(result)
    }

    async fn receive_profile(&mut self, update: Update) -> Result<bool> {
        if !update.verified(&self.transcript.room().id) {
            return Ok(false);
        }
        let mut refreshed = self.refresh_if_stale().await?;
        let t = &mut self.transcript;
        if t.moderation.rules.is_blocked(&update.author) {
            return Ok(refreshed);
        }
        if !t.retained() {
            if t.profiles.get(&update.author).is_none()
                && t.profiles.get(t.author()).is_none()
                && t.profiles.len() >= profile::MAX_PROFILES - 1
            {
                return Ok(refreshed);
            }
            return Ok(t.apply_profile(update) || refreshed);
        }
        refreshed |= t.refresh_profiles(&self.scope).await?;
        loop {
            let previous = t.profiles.get(&update.author);
            if previous.is_some_and(|old| old.rank(&t.room().id) >= update.rank(&t.room().id)) {
                return Ok(refreshed);
            }
            let revision = storage::merge_profile(
                &self.scope,
                &t.room().id,
                t.author(),
                previous.map_or("", |old| &old.signature),
                &update,
                false,
                false,
            )
            .await?;
            if revision < 0 {
                return Ok(refreshed);
            }
            if revision == 0 {
                ensure!(
                    t.refresh_profiles(&self.scope).await?,
                    "Profile could not be reloaded"
                );
                refreshed = true;
                continue;
            }
            Self::apply_saved_profile(t, &self.scope, update, revision as u64).await?;
            return Ok(true);
        }
    }

    async fn apply_saved_profile(
        t: &mut Transcript,
        scope: &str,
        update: Update,
        revision: u64,
    ) -> Result<()> {
        if revision == t.profile_revision + 1 {
            t.apply_profile(update);
            t.profile_revision = revision;
        } else {
            t.refresh_profiles(scope).await?;
        }
        Ok(())
    }

    // None applies the already saved preference; Some is an explicit edit.
    async fn set_avatar(
        &mut self,
        choice: Option<Option<String>>,
        live: &mut LiveIdentity,
    ) -> Result<Option<Vec<u8>>> {
        self.refresh_if_stale().await?;
        let t = &mut self.transcript;
        if t.moderation.rules.is_blocked(t.author()) {
            ensure!(choice.is_none(), storage::Rejection::Blocked.message());
            return Ok(None);
        }
        if !t.retained() {
            let explicit = choice.is_some();
            let image = match choice {
                Some(image) => image,
                None => storage::avatar_choice().await?,
            };
            let Some(update) = live.prepare(t, image, explicit)? else {
                return Ok(None);
            };
            let wire = Packet::Profile(update.clone()).encode()?;
            if explicit {
                storage::save_avatar(&self.scope, &t.room().id, t.author(), update.image.clone())
                    .await?;
            }
            live.publish(t, update);
            return Ok(Some(wire));
        }
        t.refresh_profiles(&self.scope).await?;
        loop {
            let image = match &choice {
                Some(image) => image.clone(),
                None => storage::avatar_choice().await?,
            };
            let previous = t.profiles.get(t.author());
            if choice.is_none() && previous.and_then(|old| old.image.as_ref()) == image.as_ref() {
                return Ok(None);
            }
            let revision = next_avatar_revision(previous.map_or(0, |old| old.revision))?;
            let update = t.profile_update(revision, image);
            let wire = Packet::Profile(update.clone()).encode()?;

            let revision = storage::merge_profile(
                &self.scope,
                &t.room().id,
                t.author(),
                previous.map_or("", |old| &old.signature),
                &update,
                true,
                choice.is_some(),
            )
            .await?;
            if revision == 0 {
                ensure!(
                    t.refresh_profiles(&self.scope).await?,
                    "Profile could not be reloaded"
                );
                continue;
            }
            if revision == -3 {
                continue;
            }
            if revision == -2 {
                return Ok(None);
            }
            ensure!(
                revision > 0,
                tr(
                    "The room avatar limit has been reached",
                    "部屋のアバター保存上限に達しました"
                )
            );
            Self::apply_saved_profile(t, &self.scope, update, revision as u64).await?;
            return Ok(Some(wire));
        }
    }

    async fn profile_offer(&mut self) -> Result<Vec<Vec<u8>>> {
        if self.transcript.refresh_profiles(&self.scope).await.is_err() {
            return Ok(Vec::new());
        }
        self.last_profile_offer = Some(time::Instant::now());
        self.transcript.profile_offer()
    }

    async fn broadcast(
        &self,
        bytes: Vec<u8>,
        scope: &Scope,
        key: &SecretKey,
        sequence: &mut u64,
        prefs: &Preferences,
    ) -> Result<()> {
        prefs.ensure_allowed(&self.transcript.room().id).await?;
        *sequence += 1;
        let bytes = scope.seal_room(self.sub.topic, bytes, key.public(), *sequence)?;
        self.sub
            .tx
            .broadcast(bytes.into())
            .await
            .with_context(|| tr("Could not send", "送信できません"))
    }

    async fn broadcast_pages(
        &mut self,
        pages: Vec<Vec<u8>>,
        scope: &Scope,
        key: &SecretKey,
        sequence: &mut u64,
        prefs: &Preferences,
    ) -> Result<bool> {
        let mut stale = false;
        for (i, bytes) in pages.into_iter().enumerate() {
            if i != 0 {
                match self.refresh_if_stale().await {
                    Ok(refreshed) => stale |= refreshed,
                    Err(_) => return Ok(true),
                }
            }
            let wire = if stale {
                self.transcript.refresh_wire(bytes, now())?
            } else {
                Some(bytes)
            };
            if let Some(wire) = wire {
                self.broadcast(wire, scope, key, sequence, prefs).await?;
            }
        }
        Ok(stale)
    }

    async fn hello(
        &mut self,
        scope: &Scope,
        key: &SecretKey,
        sequence: &mut u64,
        prefs: &Preferences,
    ) -> Result<()> {
        if self.refresh_if_stale().await.is_ok() {
            let mut pages = self.transcript.inventory(now())?;
            pages.extend(self.profile_offer().await?);
            self.broadcast_pages(pages, scope, key, sequence, prefs)
                .await?;
            self.broadcast(Packet::Hello.encode()?, scope, key, sequence, prefs)
                .await?;
        }
        self.last_hello = time::Instant::now();
        Ok(())
    }
}

struct LobbyState {
    sub: Subscription,
    directory: Directory,
    cache: VecDeque<Transcript>,
    background: BTreeMap<TopicId, Joined>,
    rotation: Rotation,
    poll_cursor: Option<TopicId>,
    retry_after: BTreeMap<TopicId, time::Instant>,
}

impl LobbyState {
    fn park(&mut self, transcript: Transcript) {
        // Retained rooms use the durable store and the separate sync subscriptions.
        // A parked live transcript has no subscription and never reaches IndexedDB.
        if transcript.retained() {
            return;
        }
        if self.cache.len() == LIVE_ROOMS {
            self.cache.pop_front();
        }
        self.cache.push_back(transcript);
    }

    // Poll each receiver directly, with no intermediary unbounded queue or
    // forwarding task. Rotate the starting receiver after each ready event.
    async fn next_background(
        background: &mut BTreeMap<TopicId, Joined>,
        poll_cursor: &mut Option<TopicId>,
    ) -> (Option<TopicId>, Result<Event>) {
        poll_fn(|cx| {
            use std::ops::Bound::{Excluded, Unbounded};
            let cursor = *poll_cursor;
            let mut ready = None;
            for (topic, joined) in
                background.range_mut((cursor.map_or(Unbounded, Excluded), Unbounded))
            {
                if let Poll::Ready(event) = Pin::new(&mut joined.sub.rx).poll_next(cx) {
                    ready = Some((*topic, event));
                    break;
                }
            }
            if ready.is_none()
                && let Some(cursor) = cursor
            {
                for (topic, joined) in background.range_mut(..=cursor) {
                    if let Poll::Ready(event) = Pin::new(&mut joined.sub.rx).poll_next(cx) {
                        ready = Some((*topic, event));
                        break;
                    }
                }
            }
            if let Some((topic, event)) = ready {
                *poll_cursor = Some(topic);
                Poll::Ready((
                    Some(topic),
                    event
                        .context("Background subscription ended")
                        .and_then(|e| Ok(e?)),
                ))
            } else {
                Poll::Pending
            }
        })
        .await
    }

    async fn next(lobby: Option<&mut Self>) -> (Option<TopicId>, Result<Event>) {
        let Some(lobby) = lobby else {
            return pending().await;
        };
        tokio::select! {
            event = Subscription::next(Some(&mut lobby.sub)) => (None, event),
            event = Self::next_background(&mut lobby.background, &mut lobby.poll_cursor) => event,
        }
    }

    fn retire(&mut self, room: Joined) {
        if room.transcript.retained() {
            if self.background.len() < BACKGROUND_LIMIT {
                self.background.insert(room.sub.topic, room);
            }
        } else {
            self.park(room.transcript);
        }
    }
}

pub enum Entry {
    Public,
    Room(Invite),
    JoinLobby(Bootstrap),
    HostLobby(Bootstrap, SecretKey),
}

#[derive(Clone, Copy)]
enum Notice {
    Closed,
    Blocked,
    MetadataSaved,
    HistorySaved,
    HistoryFailed,
    ProfileSaveFailed,
}

impl Notice {
    fn text(self) -> &'static str {
        match self {
            Self::Blocked => blocked_message(),
            Self::Closed => tr(
                "The creator closed this room",
                "作成者がこの部屋を閉じました",
            ),
            Self::MetadataSaved => tr(
                "Room changes saved on this device. They will sync on reconnection.",
                "変更はこの端末に保存しました。再接続時に他の参加者と同期します",
            ),
            Self::HistorySaved => tr(
                "History saved on this device. It will sync when a peer reconnects.",
                "履歴は保存しました。ピアに再接続したときに同期します",
            ),
            Self::HistoryFailed => tr(
                "Left the room because history could not be saved. Check site data permissions and free space.",
                "履歴を保存できず、部屋を退出しました。サイトデータ設定と空き容量を確認してください",
            ),
            Self::ProfileSaveFailed => tr(
                "Could not save a received avatar. Check site data permissions and free space.",
                "受信したアバターを保存できませんでした。サイトデータ設定と空き容量を確認してください。",
            ),
        }
    }
}

pub struct Session {
    gossip: Gossip,
    key: SecretKey,
    seed: Option<EndpointId>,
    public_routes: Option<MemoryLookup>,
    discovery_available: Option<bool>,
    relay: Option<RelayUrl>,
    sequence: u64,
    lookups: mpsc::Receiver<Lookup>,
    live_blobs: LiveBlobs,
    live_thumbnails: LiveBlobs,
    scope: Scope,
    management: Registry,
    prefs: Preferences,
    pref_changes: Changes,
    metadata_cursor: Option<TopicId>,
    last_correction: Option<time::Instant>,
    direct: bool,
    live_budget: Option<crate::transcript::SharedBudget>,
    live_avatars: LiveIdentity,
    lobby: Option<LobbyState>,
    room: Option<Joined>,
    notice: Option<Notice>,
}

fn seconds() -> u64 {
    (now().max(0) as u64) / 1000
}

fn live_relay(statuses: &[RelayStatus]) -> Option<&RelayUrl> {
    statuses.iter().find(|r| r.is_connected()).map(|r| r.url())
}

pub(super) fn open_room_packet(scope: &Scope, topic: TopicId, wire: &[u8]) -> Option<Packet> {
    let payload = scope.open_room(topic, wire)?;
    if payload.len() > FRAME {
        return None;
    }
    serde_json::from_slice(&payload).ok()
}

enum ImageStart {
    Cached(String),
    Fetch(BlobKey, String, Vec<EndpointId>),
}

type ImageReply = oneshot::Sender<Result<String>>;
type ImageFetch = Pin<Box<dyn Future<Output = (BlobKey, ImageReply, Result<Vec<u8>>)>>>;

fn image_json(kind: Kind, key: &BlobKey, author: &str, bytes: &[u8]) -> Result<String> {
    let image = match kind {
        Kind::Original => UploadImage::from_verified(&key.image, bytes),
        Kind::Thumbnail => Preview::verified(bytes, key, author)
            .context(image_missing())?
            .upload(),
    };
    Ok(serde_json::to_string(&image)?)
}

fn image_missing() -> &'static str {
    tr("Image not found", "画像が見つかりません")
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
        let mut prefs = Preferences::new(&scope);
        let pref_changes = Changes::listen();
        prefs.refresh(&scope).await?;
        if let Some(room) = &direct {
            let topic = room_topic(&room.id).expect("validated invite");
            ensure!(!prefs.blocked(topic), blocked_message());
        }
        // Legacy direct invites need neither directory metadata nor a management database.
        let mut management = if direct.as_ref().is_some_and(|room| room.owner.is_none()) {
            Registry::empty(&scope)
        } else {
            Registry::load(&scope).await?
        };
        let direct = match direct {
            Some(room) if room.owner.is_some() => {
                let topic = room_topic(&room.id)
                    .with_context(|| tr("Invalid room ID", "部屋IDが不正です"))?;
                let winner = management
                    .merge(topic, &room, None)
                    .await?
                    .with_context(|| {
                        tr(
                            "The managed room limit has been reached",
                            "管理する部屋の上限に達しました",
                        )
                    })?;
                ensure!(
                    !winner.room.closed(),
                    tr("This room is closed", "この部屋は閉じられています")
                );
                Some(winner.room.clone())
            }
            other => other,
        };
        let builder = builder.addr_filter(AddrFilter::relay_only());
        #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
        let builder = builder.clear_ip_transports();
        let ep = builder
            .bind()
            .await
            .with_context(|| tr("Could not start the peer", "ピアを起動できません"))?;
        let key = ep.secret_key().clone();
        let gossip = Gossip::builder()
            .max_message_size(MAX_ROOM_FRAME + 128)
            .spawn(ep.clone());
        let (lookup, lookups) = mpsc::channel(4);
        *owner = Some(
            Router::builder(ep.clone())
                .accept(iroh_gossip::ALPN, gossip.clone())
                .accept(
                    blob::ALPN,
                    BlobHandler::new(scope.clone(), ep.id(), lookup.clone()),
                )
                .accept(
                    blob::THUMBNAIL_ALPN,
                    BlobHandler::thumbnail(scope.clone(), ep.id(), lookup),
                )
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
            lookups,
            live_blobs: LiveBlobs::default(),
            live_thumbnails: LiveBlobs::thumbnails(),
            scope,
            management,
            prefs,
            pref_changes,
            metadata_cursor: None,
            last_correction: None,
            direct: direct.is_some(),
            live_budget: None,
            live_avatars: LiveIdentity::new(),
            lobby: None,
            room: None,
            notice: None,
        };
        if direct.as_ref().is_none_or(|room| room.owner.is_some()) {
            let mut sub =
                Subscription::new(&session.gossip, session.scope.lobby_topic(), seed, 128).await?;
            if seed.is_some() {
                sub.rx.joined().await.with_context(|| {
                    tr(
                        "Could not connect to a peer on the veranda",
                        "縁側のピアに接続できません",
                    )
                })?;
            }
            let directory = session.directory().await;
            session.lobby = Some(LobbyState {
                sub,
                directory,
                cache: VecDeque::new(),
                background: BTreeMap::new(),
                rotation: Rotation::default(),
                poll_cursor: None,
                retry_after: BTreeMap::new(),
            });
        }
        if let Some(room) = direct {
            session.enter(room).await?;
            if session.lobby.is_none() {
                let r = session.room.as_mut().expect("just entered");
                loop {
                    tokio::select! {
                        result = r.sub.rx.joined() => {
                            result.with_context(|| tr("Could not connect to a peer in the room", "部屋のピアに接続できません"))?;
                            break;
                        }
                        _ = session.pref_changes.receiver.changed() => {
                            session.prefs.ensure_allowed(&r.transcript.room().id).await?;
                        }
                    }
                }
                session
                    .prefs
                    .ensure_allowed(&r.transcript.room().id)
                    .await?;
                session.hello().await?;
            }
        }
        if !session.direct {
            session.reconcile_background(None).await;
        }
        session.relay = live_relay(&ep.home_relay_status().get()).cloned();
        session.update(callback).await?;
        Ok(session)
    }

    async fn directory(&self) -> Directory {
        let mut directory = Directory::new(&self.scope);
        let entries = &self.management.entries;
        for (topic, entry) in entries
            .iter()
            .filter(|(_, e)| e.key.is_some())
            .chain(entries.iter().filter(|(_, e)| e.key.is_none() && e.visited))
        {
            directory.metadata(*topic, &entry.room, true);
        }
        for (topic, pref) in &self.prefs.rows {
            if pref.room.history && !self.prefs.blocked(*topic) {
                let room = entries.get(topic).map_or(&pref.room, |entry| &entry.room);
                directory.metadata(*topic, room, true);
            }
        }
        let legacy: Vec<Room> = self
            .scope
            .legacy_default_rooms()
            .into_iter()
            .filter(|room| room.history)
            .collect();
        if !legacy.is_empty() && !self.management.unavailable {
            let ids: Vec<&str> = legacy.iter().map(|room| room.id.as_str()).collect();
            if let Ok(found) = storage::existing_rooms(&ids, now()).await {
                for room in legacy {
                    if found.iter().any(|id| id == &room.id)
                        && let Some(topic) = room_topic(&room.id)
                    {
                        directory.metadata(topic, &room, true);
                    }
                }
            }
        }
        directory
    }

    fn enable_directory_routes(&mut self, endpoint: &Endpoint) -> Result<()> {
        if self.direct {
            let routes = endpoint.address_lookup()?;
            let publisher = PkarrPublisher::n0_dns().into_address_lookup(endpoint)?;
            let resolver = PkarrResolver::n0_dns().into_address_lookup(endpoint)?;
            routes.add(publisher);
            routes.add(resolver);
            self.direct = false;
        }
        Ok(())
    }

    fn current(&self) -> Option<TopicId> {
        self.room.as_ref().map(|r| r.sub.topic)
    }

    async fn refresh_prefs(&mut self) -> Result<bool> {
        let changed = self.prefs.refresh(&self.scope).await?;
        if let Some(lobby) = &mut self.lobby {
            lobby
                .background
                .retain(|topic, _| !self.prefs.blocked(*topic));
            if changed {
                for (topic, pref) in &self.prefs.rows {
                    if pref.room.history && !self.prefs.blocked(*topic) {
                        let room = self
                            .management
                            .entries
                            .get(topic)
                            .map_or(&pref.room, |e| &e.room);
                        lobby.directory.metadata(*topic, room, true);
                    }
                }
            }
        }
        if self.current().is_some_and(|id| self.prefs.blocked(id)) {
            let old = self.room.take().expect("blocked current room");
            if let Some(p) = &mut self.lobby {
                p.park(old.transcript);
            }
            self.notice = Some(Notice::Blocked);
            return Ok(true);
        }
        Ok(changed)
    }

    fn known_room(&self, topic: TopicId) -> Result<&Room> {
        self.room
            .as_ref()
            .filter(|r| r.sub.topic == topic)
            .map(|r| r.transcript.room())
            .or_else(|| {
                self.lobby
                    .as_ref()
                    .and_then(|p| p.directory.room(topic).ok())
            })
            .or_else(|| self.prefs.rows.get(&topic).map(|p| &p.room))
            .with_context(|| tr("Room not found", "部屋が見つかりません"))
    }

    async fn update(&mut self, callback: &Function) -> Result<()> {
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
            #[serde(rename = "statusDetail")]
            status_detail: bool,
            connected: bool,
            #[serde(rename = "roomConnected")]
            room_connected: bool,
            ready: bool,
            #[serde(rename = "currentRoom")]
            current_room: Option<RoomView<'a>>,
            #[serde(rename = "hiddenRooms")]
            hidden_rooms: Rooms<'a>,
            #[serde(rename = "closedRooms")]
            closed_rooms: Vec<&'a str>,
            #[serde(rename = "canManage")]
            can_manage: bool,
            endpoint: EndpointId,
            relay: Option<&'a RelayUrl>,
            #[serde(rename = "publicInvite")]
            public_invite: Option<PublicInvite<'a>>,
            #[serde(flatten)]
            lobby: Option<LobbyView<'a>>,
            messages: Messages<'a>,
            moderation: Option<&'a crate::moderation::Rules>,
            archive: Option<crate::history::History>,
            avatar: Option<String>,
            avatars: BTreeMap<&'a str, &'a str>,
        }
        let profile_snapshot_stale = if let Some(r) = &mut self.room {
            r.snapshot_stale = r.refresh_if_stale().await.is_err();
            r.transcript.refresh_profiles(&r.scope).await.is_err()
        } else {
            false
        };
        self.refresh_prefs().await?;
        let observed_at = seconds();
        let room = self.room.as_ref();
        let room_connected = room.is_some_and(|r| r.sub.rx.is_joined());
        let public = self.public_routes.is_some();
        let relay = self.relay.as_ref();
        let connected = match (&self.lobby, self.seed) {
            _ if self.direct && room.is_some() => room_connected,
            (Some(_), None) if !public => relay.is_some(),
            (Some(lobby), _) => lobby.sub.rx.is_joined(),
            (None, _) => room_connected,
        };
        let status = match (&self.lobby, connected, room, room_connected) {
            _ if public && relay.is_none() => tr(
                "Reconnecting to the public veranda relay",
                "公開の縁側のリレーに再接続中",
            ),
            _ if public
                && (!connected || self.discovery_available == Some(false) || room.is_none()) =>
            {
                if crate::japanese() {
                    public_lobby::status(connected, self.discovery_available)
                } else {
                    public_lobby::status_pair(connected, self.discovery_available).0
                }
            }
            (Some(_), false, _, _) => tr("Reconnecting to the veranda", "縁側に再接続中"),
            (Some(_), true, None, _) => tr("Connected to the veranda", "縁側に接続しました"),
            (_, _, _, true) => tr("Connected to the room", "部屋に接続しました"),
            (Some(_), _, Some(_), false) => tr(
                "Joined the room. Waiting for other participants.",
                "入室しました。他の参加者を待っています",
            ),
            _ => tr("Disconnected from the peer", "ピアとの接続が切れました"),
        };
        let snapshot = Snapshot {
            status: if room.is_some_and(|r| r.snapshot_stale) {
                tr(
                    "Could not refresh room settings or history. Check site data permissions.",
                    "部屋の設定または履歴を更新できません。サイトデータ設定を確認してください。",
                )
            } else {
                self.notice.map_or(status, Notice::text)
            },
            status_detail: !connected
                || !room_connected
                || (public && (relay.is_none() || self.discovery_available == Some(false)))
                || self.notice.is_some()
                || room.is_some_and(|r| r.snapshot_stale),
            current_room: room.map(|r| {
                let remote = self.lobby.as_ref().map_or(0, |p| {
                    p.directory.confirmed_devices(r.sub.topic, observed_at)
                });
                self.prefs
                    .view(r.sub.topic, r.transcript.room(), remote + 1)
            }),
            can_manage: self
                .current()
                .and_then(|id| self.management.entries.get(&id))
                .is_some_and(|e| e.key.is_some()),
            endpoint: self.key.public(),
            relay,
            connected,
            room_connected,
            ready: if public { relay.is_some() } else { connected },
            public_invite: relay.filter(|_| public).map(|relay| PublicInvite {
                v: 1,
                kind: "lobby",
                peer: self.key.public(),
                relay,
            }),
            lobby: self.lobby.as_ref().map(|p| LobbyView {
                room: room.map(|r| r.transcript.room().id.as_str()),
                rooms: Rooms {
                    directory: Some(&p.directory),
                    prefs: &self.prefs,
                    current: self.current(),
                    now: observed_at,
                    hidden: false,
                },
            }),
            hidden_rooms: Rooms {
                directory: self.lobby.as_ref().map(|p| &p.directory),
                prefs: &self.prefs,
                current: self.current(),
                now: observed_at,
                hidden: true,
            },
            closed_rooms: self
                .management
                .entries
                .values()
                .filter(|entry| entry.room.closed())
                .map(|entry| entry.room.id.as_str())
                .collect(),
            messages: Messages(
                room.filter(|r| !r.snapshot_stale || !r.transcript.retained())
                    .map(|r| &r.transcript),
            ),
            moderation: room.map(|r| &r.transcript.moderation.rules),
            avatar: if room.is_some() {
                storage::avatar_choice().await.unwrap_or_default()
            } else {
                None
            },
            avatars: room
                .filter(|r| !r.snapshot_stale && !profile_snapshot_stale)
                .map_or_else(BTreeMap::new, |r| r.transcript.avatars()),
            archive: room
                .filter(|r| r.transcript.retained())
                .map(|r| r.transcript.history()),
        };
        notify(callback, &serde_json::to_string(&snapshot)?)
    }

    fn peers(&self, topic: TopicId) -> Vec<EndpointId> {
        let mut peers: Vec<_> = self
            .lobby
            .as_ref()
            .into_iter()
            .flat_map(|p| p.directory.peers(topic, seconds()))
            .collect();
        if self.direct
            && let Some(seed) = self.seed
            && !peers.contains(&seed)
        {
            peers.push(seed);
        }
        peers
    }

    async fn enter(&mut self, room: Room) -> Result<bool> {
        let topic =
            room_topic(&room.id).with_context(|| tr("Invalid room ID", "部屋IDが不正です"))?;
        self.prefs.ensure_allowed(&room.id).await?;
        let room = if room.owner.is_some() {
            self.management.reload(&room, room.history).await?;
            self.apply_metadata(topic);
            let entry = self.management.entries.get(&topic).with_context(|| {
                tr(
                    "Room management information is missing",
                    "部屋の管理情報がありません",
                )
            })?;
            ensure!(
                !entry.room.closed(),
                tr("This room is closed", "この部屋は閉じられています")
            );
            entry.room.clone()
        } else {
            room
        };
        ensure!(
            topic != self.scope.lobby_topic(),
            tr(
                "A veranda cannot be opened as a room",
                "縁側は部屋として開けません"
            )
        );
        if self.current() == Some(topic) {
            return Ok(false);
        }
        let peers = self.peers(topic);
        // subscribe only; awaiting joined() here would deadlock the first occupant, and
        // prevent us from reading the first advertiser that could actually connect it.
        self.prefs.ensure_allowed(&room.id).await?;
        if let Some(joined) = self
            .lobby
            .as_mut()
            .and_then(|p| p.background.get_mut(&topic))
        {
            joined.refresh_if_stale().await?;
            self.prefs.ensure_allowed(&room.id).await?;
        }
        let background = self
            .lobby
            .as_mut()
            .and_then(|p| p.background.remove(&topic));
        let sub = if background.is_none() {
            Some(Subscription::new(&self.gossip, topic, peers, 256).await?)
        } else {
            None
        };
        let retained = if room.history && background.is_none() {
            Some(storage::load(&room.id, now()).await.map_err(|e| anyhow::anyhow!(
                "{}: {e}", tr("Could not open history. Check site data permissions or choose a live-only room", "履歴を開けません。ブラウザーのサイトデータ設定を確認するか、履歴なしの部屋を選んでください")
            ))?)
        } else {
            None
        };
        let mut cached = None;
        if let Some(p) = &mut self.lobby {
            p.directory.select(topic, &room, seconds())?;
            if self
                .management
                .entries
                .get(&topic)
                .is_some_and(|entry| entry.key.is_some())
            {
                p.directory.metadata(topic, &room, true);
            }
            if let Some(index) = p.cache.iter().position(|t| t.room().id == room.id) {
                cached = p.cache.remove(index);
            }
            if let Some(old) = self.room.take() {
                p.retire(old);
            }
            if !room.history && p.cache.len() == LIVE_ROOMS {
                p.cache.pop_front(); // Count the live room we are entering, too.
            }
        }
        if let Some(mut joined) = background {
            // The durable snapshot was refreshed before retiring the old room.
            joined.transcript.update_room(&room);
            self.room = Some(joined);
            self.notice = None;
            let _ = self.sync_avatar(None).await;
            self.hello().await?;
            self.announce().await?;
            return Ok(true);
        }
        let mut transcript = if let Some(stored) = retained {
            Transcript::restore(room, now(), stored)
        } else if let Some(mut t) = cached {
            t.resume(now());
            t.update_room(&room);
            t
        } else {
            self.live_avatars.transcript(room, now())
        };
        if !transcript.retained() {
            transcript.budget = Some(
                self.live_budget
                    .get_or_insert_with(Default::default)
                    .clone(),
            );
        }
        self.prefs.ensure_allowed(&transcript.room().id).await?;
        let scope = self.scope.scope_id().unwrap_or_else(|| "public".into());
        self.room = Some(Joined {
            sub: sub.expect("new subscription"),
            transcript,
            scope,
            snapshot_stale: false,
            last_hello: time::Instant::now(),
            last_profile_offer: None,
        });
        self.notice = None;
        let _ = self.sync_avatar(None).await;
        self.announce().await?;
        Ok(true)
    }

    fn apply_metadata(&mut self, topic: TopicId) -> bool {
        let entry = self
            .management
            .entries
            .get(&topic)
            .expect("verified management entry");
        let room = &entry.room;
        let mut changed = false;
        if let Some(lobby) = &mut self.lobby {
            changed |= lobby
                .directory
                .metadata(topic, room, entry.key.is_some() || entry.visited);
            if room.closed() {
                lobby.cache.retain(|t| t.room().id != room.id);
                lobby.background.remove(&topic);
            } else if let Some(joined) = lobby.background.get_mut(&topic) {
                joined.transcript.update_room(room);
            }
        }
        if let Some(active) = &mut self.room
            && active.sub.topic == topic
        {
            if room.closed() {
                self.room = None;
                self.notice = Some(Notice::Closed);
                changed = true;
            } else if active.transcript.room().owner != room.owner {
                active.transcript.update_room(room);
                changed = true;
            }
        }
        changed
    }

    async fn broadcast_metadata(&mut self, topic: TopicId) -> Result<()> {
        if let Some(p) = &self.lobby {
            let room = &self.management.entries[&topic].room;
            self.sequence += 1;
            let wire = signed_metadata(&self.scope, &self.key, seconds(), self.sequence, room)?;
            p.sub.tx.broadcast(wire.into()).await?;
        }
        Ok(())
    }

    async fn publish_metadata(&mut self, topic: TopicId) -> Result<()> {
        if self.lobby.is_some() {
            let room_id = self.management.entries[&topic].room.id.clone();
            if self.prefs.blocked_now(&room_id).await? {
                return Ok(());
            }
            self.broadcast_metadata(topic).await?;
        }
        Ok(())
    }

    async fn publish_batch(&mut self) -> Result<()> {
        use std::ops::Bound::{Excluded, Unbounded};
        // Only changes (including tombstones) need forwarding when the room is idle.
        // The initial name of an unoccupied room is not a perpetual public announcement.
        let cursor = self.metadata_cursor;
        let entries = &self.management.entries;
        let mut updates = entries
            .range((cursor.map_or(Unbounded, Excluded), Unbounded))
            .chain(
                entries
                    .iter()
                    .take_while(|(id, _)| cursor.is_some_and(|end| **id <= end)),
            )
            .filter(|(_, entry)| entry.room.owner.as_ref().is_some_and(|o| o.revision > 1))
            .map(|(id, _)| *id);
        let batch: [_; 4] = std::array::from_fn(|_| updates.next());
        for topic in batch.into_iter().flatten() {
            let room_id = self.management.entries[&topic].room.id.clone();
            if !self.prefs.blocked_now(&room_id).await.unwrap_or(true) {
                self.broadcast_metadata(topic).await?;
            }
            self.metadata_cursor = Some(topic);
        }
        Ok(())
    }

    async fn announce(&mut self) -> Result<()> {
        if let (Some(p), Some(r)) = (&self.lobby, &self.room) {
            if self.prefs.blocked_now(&r.transcript.room().id).await? {
                return Ok(());
            }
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
        let room = self
            .room
            .as_ref()
            .with_context(|| tr("Join a room first", "入室していません"))?;
        room.broadcast(
            bytes,
            &self.scope,
            &self.key,
            &mut self.sequence,
            &self.prefs,
        )
        .await
    }

    async fn sync_avatar(&mut self, choice: Option<Option<String>>) -> Result<bool> {
        let room = self
            .room
            .as_mut()
            .with_context(|| tr("Join a room first", "入室していません"))?;
        let wire = room.set_avatar(choice, &mut self.live_avatars).await?;
        if let Some(wire) = wire {
            if room.sub.rx.is_joined() {
                // Already saved. The next inventory retries delivery after disconnection.
                let _ = self.broadcast(wire).await;
            }
            return Ok(true);
        }
        Ok(false)
    }

    async fn hello(&mut self) -> Result<()> {
        if let Some(r) = &mut self.room {
            r.hello(&self.scope, &self.key, &mut self.sequence, &self.prefs)
                .await?;
        }
        Ok(())
    }

    async fn publish_holding(&mut self, topic: TopicId) -> Result<()> {
        let Some(joined) = self.lobby.as_ref().and_then(|p| p.background.get(&topic)) else {
            return Ok(());
        };
        let room = joined.transcript.room();
        self.prefs.ensure_allowed(&room.id).await?;
        if room.owner.is_some() {
            self.management.reload(room, false).await?;
            self.apply_metadata(topic);
        }
        let lobby = self.lobby.as_mut().expect("background requires veranda");
        let Some(joined) = lobby.background.get_mut(&topic) else {
            return Ok(());
        };
        joined.refresh_if_stale().await?;
        let _ = joined.transcript.refresh_profiles(&joined.scope).await;
        joined.transcript.expire(now());
        if !joined.transcript.has_holdings() {
            return Ok(());
        }
        let room = joined.transcript.room();
        self.sequence += 1;
        let wire = signed_holding(&self.scope, &self.key, seconds(), self.sequence, room)?;
        lobby.sub.tx.broadcast(wire.into()).await?;
        Ok(())
    }

    async fn reconcile_background(&mut self, priority: Option<TopicId>) {
        if self.direct || self.lobby.is_none() {
            return;
        }
        let lobby = self.lobby.as_mut().expect("veranda");
        let instant = time::Instant::now();
        lobby
            .retry_after
            .retain(|topic, until| *until > instant && lobby.directory.room(*topic).is_ok());
        let priority = priority
            .and_then(|topic| lobby.directory.room(topic).ok())
            .map(|r| r.id.as_str());
        let selected = lobby.rotation.select(
            now(),
            lobby
                .directory
                .sync_candidates(&self.prefs)
                .map(|room| room.id.as_str()),
            self.room.as_ref().map(|r| r.transcript.room().id.as_str()),
            lobby
                .background
                .values()
                .map(|r| r.transcript.room().id.as_str()),
            priority,
        );
        lobby
            .background
            .retain(|_, room| selected.iter().any(|id| id == &room.transcript.room().id));
        for id in selected {
            let Some(topic) = room_topic(&id) else {
                continue;
            };
            let lobby = self.lobby.as_ref().expect("veranda");
            if lobby.background.contains_key(&topic) || lobby.retry_after.contains_key(&topic) {
                continue;
            }
            if self.open_background(topic).await.is_ok() {
                let _ = self.publish_holding(topic).await;
            } else {
                self.lobby
                    .as_mut()
                    .expect("veranda")
                    .retry_after
                    .insert(topic, instant + REFRESH);
            }
        }
    }

    async fn open_background(&mut self, topic: TopicId) -> Result<()> {
        let mut room = self
            .lobby
            .as_ref()
            .expect("veranda")
            .directory
            .room(topic)?
            .clone();
        if room.owner.is_some() {
            self.management.reload(&room, false).await?;
            self.apply_metadata(topic);
            room = self.management.entries[&topic].room.clone();
        }
        ensure!(
            room.history && !room.closed() && self.scope.accepts(&room),
            "Invalid retained room"
        );
        self.prefs.ensure_allowed(&room.id).await?;
        let stored = storage::load(&room.id, now()).await?;
        self.prefs.ensure_allowed(&room.id).await?;
        let mut joined = Joined {
            scope: self.scope.scope_id().unwrap_or_else(|| "public".into()),
            sub: Subscription::new(&self.gossip, topic, self.peers(topic), 64).await?,
            transcript: Transcript::restore(room, now(), stored),
            snapshot_stale: false,
            last_hello: time::Instant::now(),
            last_profile_offer: None,
        };
        joined.refresh_if_stale().await?;
        let _ = joined.transcript.refresh_profiles(&joined.scope).await;
        self.remember_holdings(&joined).await?;
        if !self
            .management
            .entries
            .get(&topic)
            .is_some_and(|entry| entry.room.closed())
        {
            self.lobby
                .as_mut()
                .expect("veranda")
                .background
                .insert(topic, joined);
        }
        Ok(())
    }

    // Keep directory metadata across restarts even when only profiles remain.
    async fn remember_holdings(&mut self, joined: &Joined) -> Result<bool> {
        if !joined.transcript.has_holdings() {
            return Ok(false);
        }
        let topic = joined.sub.topic;
        let room = joined.transcript.room();
        if room.owner.is_some()
            && self
                .management
                .entries
                .get(&topic)
                .is_some_and(|e| !e.visited)
        {
            self.management.reload(room, true).await?;
            return Ok(self.apply_metadata(topic));
        }
        Ok(self
            .lobby
            .as_mut()
            .is_some_and(|p| p.directory.metadata(topic, room, true)))
    }

    async fn refresh_background(&mut self, force_hello: bool) {
        self.reconcile_background(None).await;
        let topics: Vec<_> = self
            .lobby
            .as_ref()
            .into_iter()
            .flat_map(|p| p.background.keys().copied())
            .collect();
        for topic in topics {
            if self
                .refresh_background_room(topic, force_hello)
                .await
                .is_err()
            {
                let lobby = self.lobby.as_mut().expect("veranda");
                lobby.background.remove(&topic);
                lobby
                    .retry_after
                    .insert(topic, time::Instant::now() + REFRESH);
            }
        }
    }

    async fn refresh_background_room(&mut self, topic: TopicId, force_hello: bool) -> Result<()> {
        self.publish_holding(topic).await?;
        let peers = self.peers(topic);
        let Some(r) = self
            .lobby
            .as_mut()
            .and_then(|p| p.background.get_mut(&topic))
        else {
            return Ok(());
        };
        self.prefs.ensure_allowed(&r.transcript.room().id).await?;
        if !r.sub.rx.is_joined() {
            if !peers.is_empty() {
                r.sub.tx.join_peers(peers).await?;
            }
        } else if r.last_hello.elapsed() >= Duration::from_secs(if force_hello { 2 } else { 60 }) {
            r.hello(&self.scope, &self.key, &mut self.sequence, &self.prefs)
                .await?;
        }
        Ok(())
    }

    async fn background_event(&mut self, topic: TopicId, event: Result<Event>) -> Result<bool> {
        let changed = self.refresh_prefs().await?;
        let Some(r) = self.lobby.as_ref().and_then(|p| p.background.get(&topic)) else {
            return Ok(changed);
        };
        let room = r.transcript.room();
        if self.prefs.ensure_allowed(&room.id).await.is_err() {
            self.lobby
                .as_mut()
                .expect("veranda")
                .background
                .remove(&topic);
            return Ok(changed);
        }
        let mut metadata_changed = false;
        if room.owner.is_some() {
            if self.management.reload(room, false).await.is_err() {
                self.lobby
                    .as_mut()
                    .expect("veranda")
                    .background
                    .remove(&topic);
                return Ok(changed);
            }
            metadata_changed = self.apply_metadata(topic);
        }
        let Some(mut joined) = self
            .lobby
            .as_mut()
            .expect("veranda")
            .background
            .remove(&topic)
        else {
            return Ok(changed || metadata_changed);
        };
        if let Ok(event) = event
            && let Ok((_, true)) = self.process_room_event(&mut joined, event, false).await
        {
            let remembered = self.remember_holdings(&joined).await;
            if remembered.is_ok()
                && !self
                    .management
                    .entries
                    .get(&topic)
                    .is_some_and(|entry| entry.room.closed())
            {
                self.lobby
                    .as_mut()
                    .expect("veranda")
                    .background
                    .insert(topic, joined);
            }
            return Ok(changed || metadata_changed || remembered.unwrap_or(false));
        }
        // Reload from disk on the next rotation after a background room fails,
        // rather than serving a transcript that might have missed a withdrawal.
        self.lobby
            .as_mut()
            .expect("veranda")
            .retry_after
            .insert(topic, time::Instant::now() + REFRESH);
        Ok(changed || metadata_changed)
    }

    async fn action(&mut self, action: Action, endpoint: &Endpoint) -> Result<bool> {
        self.refresh_prefs().await?;
        let t = now();
        let mut upload = None;
        let packet = match action {
            Action::Enter(topic) => {
                ensure!(
                    self.lobby.is_some(),
                    tr("Join a veranda first", "縁側ではありません")
                );
                ensure!(!self.prefs.blocked(topic), blocked_message());
                let room = self.known_room(topic)?.clone();
                self.enable_directory_routes(endpoint)?;
                let changed = self.enter(room).await?;
                self.reconcile_background(None).await;
                return Ok(changed);
            }
            Action::Create(name, history) => {
                ensure!(
                    self.lobby.as_ref().is_some_and(|p| p.directory.has_space()),
                    tr("The room directory is full", "部屋の登録上限に達しました")
                );
                self.enable_directory_routes(endpoint)?;
                let (room, key) = self.scope.create_room(&name, history)?;
                let topic = room_topic(&room.id)
                    .with_context(|| tr("Invalid room ID", "部屋IDが不正です"))?;
                self.management
                    .merge(topic, &room, Some(&key))
                    .await?
                    .with_context(|| {
                        tr(
                            "The managed room limit has been reached",
                            "管理する部屋の上限に達しました",
                        )
                    })?;
                self.apply_metadata(topic);
                let changed = self.enter(room).await?;
                self.reconcile_background(None).await;
                return Ok(changed);
            }
            Action::RoomPref(topic, action, value) => {
                let room = self.known_room(topic)?.clone();
                self.prefs.change(&room, &action, value.as_deref()).await?;
                if action == "show"
                    && let Some(lobby) = &mut self.lobby
                    && lobby.directory.room(topic).is_err()
                {
                    lobby.directory.metadata(topic, &room, true);
                }
                self.refresh_prefs().await?;
                self.reconcile_background(Some(topic)).await;
                return Ok(true);
            }
            Action::Moderate(topic, action, value) => {
                self.sync_active().await?;
                let r = self
                    .room
                    .as_mut()
                    .filter(|r| r.sub.topic == topic)
                    .with_context(|| {
                        tr(
                            "Enter the room to change its local rules",
                            "入室中の部屋のローカル設定だけ変更できます",
                        )
                    })?;
                r.transcript.change_rules(&r.scope, &action, &value).await?;
                return Ok(true);
            }
            Action::SetPortableTrip(topic, trip) => {
                self.sync_active().await?;
                let r = self
                    .room
                    .as_ref()
                    .filter(|r| r.sub.topic == topic)
                    .with_context(|| {
                        tr(
                            "Enter the room to change its veranda’s tripcode",
                            "入室中の縁側のトリップだけ変更できます",
                        )
                    })?;
                let key = trip.map(|trip| trip.signing_key(&self.scope));
                storage::set_portable_trip(&r.scope, key.as_ref()).await?;
                return Ok(false);
            }
            Action::Manage(topic, name) => {
                self.sync_active().await?;
                ensure!(
                    self.current() == Some(topic),
                    tr(
                        "Enter the room you want to manage",
                        "管理する部屋に入室してください"
                    )
                );
                let entry = self.management.entries.get(&topic).with_context(|| {
                    tr("This room cannot be managed", "この部屋は管理できません")
                })?;
                let key = entry.key.as_ref().with_context(|| {
                    tr(
                        "Only the room creator can change it",
                        "部屋の作成者だけが変更できます",
                    )
                })?;
                let room = self.scope.revise_room(
                    &entry.room,
                    key,
                    name.as_deref().unwrap_or(&entry.room.name),
                    name.is_none(),
                )?;
                self.prefs.ensure_allowed(&room.id).await?;
                let winner = self
                    .management
                    .merge(topic, &room, None)
                    .await?
                    .with_context(|| {
                        tr(
                            "Could not save room management information",
                            "部屋の管理情報を保存できません",
                        )
                    })?;
                let accepted = winner.room.owner == room.owner;
                self.apply_metadata(topic);
                ensure!(
                    accepted,
                    tr(
                        "The room was changed in another tab",
                        "別のタブで部屋が変更されました"
                    )
                );
                if self.publish_metadata(topic).await.is_err() || self.announce().await.is_err() {
                    self.notice = Some(Notice::MetadataSaved);
                }
                return Ok(true);
            }
            Action::Leave => {
                if self.lobby.is_none() {
                    // A direct invitation starts with only the inviter's room. Upgrade the same
                    // session on demand rather than discarding its live records or signing key.
                    let sub =
                        Subscription::new(&self.gossip, self.scope.lobby_topic(), self.seed, 128)
                            .await?;
                    self.management = Registry::load(&self.scope).await?;
                    let mut directory = self.directory().await;
                    if let Some(r) = &self.room {
                        directory.select(r.sub.topic, r.transcript.room(), seconds())?;
                    }
                    self.lobby = Some(LobbyState {
                        sub,
                        directory,
                        cache: VecDeque::new(),
                        background: BTreeMap::new(),
                        rotation: Rotation::default(),
                        poll_cursor: None,
                        retry_after: BTreeMap::new(),
                    });
                }
                self.enable_directory_routes(endpoint)?;
                let p = self.lobby.as_mut().expect("opened directory");
                if let Some(r) = self.room.take() {
                    let topic = r.sub.topic;
                    p.retire(r);
                    self.reconcile_background(Some(topic)).await;
                    if self
                        .lobby
                        .as_ref()
                        .is_some_and(|p| p.background.contains_key(&topic))
                    {
                        let _ = self.publish_holding(topic).await;
                    }
                    self.notice = None;
                    return Ok(true);
                }
                return Ok(false);
            }
            Action::ReloadHistory => {
                if let Some(r) = self.room.as_mut() {
                    if r.transcript.retained() {
                        r.reload().await?;
                    }
                    return Ok(true);
                }
                return Ok(false);
            }
            Action::Avatar(image) => {
                self.sync_active().await?;
                self.sync_avatar(Some(image)).await?;
                return Ok(true);
            }
            Action::Send {
                text,
                handle,
                trip,
                rich,
            } => {
                self.sync_active().await?;
                let r = self.writable()?;
                r.transcript.expire(t);
                r.transcript.refresh_rules(&r.scope).await?;
                let (rich, bytes) = rich.decode()?;
                upload = bytes;
                let key = if trip {
                    Some(storage::trip_key(&r.scope).await?)
                } else {
                    None
                };
                r.transcript
                    .post_rich(&text, t, handle.as_deref(), key.as_ref(), rich)?
            }
            Action::Retract(id) => {
                self.sync_active().await?;
                self.writable()?.transcript.retract(&id, t)?
            }
        };
        let r = self.room.as_mut().expect("writable room");
        let preview = match (&packet, &upload) {
            (Packet::Item(record), Some(bytes)) => r.transcript.preview(record, bytes),
            _ => None,
        };
        if r.transcript.retained() {
            let Packet::Item(record) = packet else {
                unreachable!()
            };
            let (changed, wire) = r
                .commit(record, t, true, upload.as_deref(), preview.as_deref())
                .await?;
            let cleared = self.notice.take().is_some();
            if let Some(wire) = wire
                && self.broadcast(wire).await.is_err()
            {
                self.notice = Some(Notice::HistorySaved);
                return Ok(true);
            }
            return Ok(changed || cleared);
        }
        if let Some(bytes) = upload {
            let wire = packet.encode()?;
            let Packet::Item(record) = packet else {
                unreachable!()
            };
            let room = r.transcript.room().id.clone();
            let post = record.id(&room);
            let image = record
                .rich_data()
                .and_then(|r| r.image.clone())
                .expect("decoded attachment");
            let changed = r.transcript.apply(record);
            ensure!(
                r.transcript.attachment(&post) == Some(&image),
                "Could not retain image post"
            );
            let key = BlobKey { room, post, image };
            if let Some(preview) = preview {
                self.live_thumbnails.insert(key.clone(), preview);
            }
            self.live_blobs.insert(key, bytes);
            self.broadcast(wire).await?;
            return Ok(changed);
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

    async fn sync_active(&mut self) -> Result<bool> {
        let changed = self.refresh_prefs().await?;
        if let Some(r) = &self.room
            && r.transcript.room().owner.is_some()
        {
            let topic = r.sub.topic;
            self.management.reload(r.transcript.room(), false).await?;
            return Ok(self.apply_metadata(topic) || changed);
        }
        Ok(changed)
    }

    async fn active_image(&mut self, id: &str) -> Result<BlobKey> {
        self.sync_active().await?;
        let r = self.room.as_mut().context(image_missing())?;
        r.refresh_if_stale().await?;
        r.transcript.expire(now());
        let image = r.transcript.image(id).context(image_missing())?.clone();
        Ok(BlobKey {
            room: r.transcript.room().id.clone(),
            post: id.into(),
            image,
        })
    }

    async fn start_image(&mut self, id: &str, kind: Kind) -> Result<ImageStart> {
        let key = self.active_image(id).await?;
        let r = self.room.as_ref().expect("active image");
        let author = &r
            .transcript
            .visible_record(id)
            .context(image_missing())?
            .author;
        if r.transcript.retained() {
            if let Some(bytes) = storage::blob(&r.scope, &key, now(), false, kind).await? {
                return Ok(ImageStart::Cached(image_json(kind, &key, author, &bytes)?));
            }
        } else if let Some(bytes) = self.live_cache(kind).get(&key) {
            return Ok(ImageStart::Cached(image_json(kind, &key, author, bytes)?));
        }
        // Neighbors first, then the directory's room member and history-holder hints.
        let mut candidates: Vec<_> = r.sub.rx.neighbors().collect();
        candidates.extend(self.peers(r.sub.topic));
        Ok(ImageStart::Fetch(key, author.clone(), candidates))
    }

    fn live_cache(&self, kind: Kind) -> &LiveBlobs {
        match kind {
            Kind::Original => &self.live_blobs,
            Kind::Thumbnail => &self.live_thumbnails,
        }
    }

    fn live_cache_mut(&mut self, kind: Kind) -> &mut LiveBlobs {
        match kind {
            Kind::Original => &mut self.live_blobs,
            Kind::Thumbnail => &mut self.live_thumbnails,
        }
    }

    async fn finish_image(&mut self, key: BlobKey, bytes: Vec<u8>, kind: Kind) -> Result<String> {
        ensure!(self.active_image(&key.post).await? == key, image_missing());
        let r = self.room.as_ref().expect("active image");
        let record = r
            .transcript
            .visible_record(&key.post)
            .context(image_missing())?;
        let json = image_json(kind, &key, &record.author, &bytes)?;
        if r.transcript.retained() {
            ensure!(
                storage::cache_blob(&r.scope, &key, record, &bytes, now(), kind).await?,
                image_missing()
            );
        } else {
            self.live_cache_mut(kind).insert(key, bytes);
        }
        Ok(json)
    }

    async fn lookup_blob(&mut self, key: &BlobKey, kind: Kind) -> Result<Option<Vec<u8>>> {
        self.refresh_prefs().await?;
        let Some(topic) = room_topic(&key.room) else {
            return Ok(None);
        };
        if self.prefs.blocked(topic) {
            return Ok(None);
        }
        let room = self
            .known_room(topic)
            .ok()
            .or_else(|| self.management.entries.get(&topic).map(|entry| &entry.room))
            .context("Unknown room")?
            .clone();
        if !self.scope.accepts(&room) {
            return Ok(None);
        }
        if room.owner.is_some() {
            self.management.reload(&room, false).await?;
            self.apply_metadata(topic);
            if self.management.entries[&topic].room.closed() {
                return Ok(None);
            }
        }
        if room.closed() {
            return Ok(None);
        }
        if room.history {
            let scope = self.scope.scope_id().unwrap_or_else(|| "public".into());
            return storage::blob(&scope, key, now(), true, kind).await;
        }
        // Parked live-only transcripts are local display caches, not history providers.
        let Some(r) = self.room.as_mut().filter(|r| r.sub.topic == topic) else {
            return Ok(None);
        };
        r.refresh_if_stale().await?;
        let t = now();
        r.transcript.expire(t);
        if r.transcript.shared_image(&key.post, t) != Some(&key.image) {
            return Ok(None);
        }
        Ok(self.live_cache(kind).get(key).map(<[u8]>::to_vec))
    }

    fn prune_live_blobs(&mut self) {
        let active = self.room.as_ref().map(|r| &r.transcript);
        let parked = self
            .lobby
            .as_ref()
            .into_iter()
            .flat_map(|lobby| lobby.cache.iter());
        let keep = |key: &BlobKey| {
            active.into_iter().chain(parked.clone()).any(|t| {
                !t.retained()
                    && t.room().id == key.room
                    && t.attachment(&key.post) == Some(&key.image)
            })
        };
        self.live_blobs.retain(&keep);
        self.live_thumbnails.retain(keep);
    }

    fn writable(&mut self) -> Result<&mut Joined> {
        let r = self
            .room
            .as_mut()
            .with_context(|| tr("Join a room first", "入室していません"))?;
        ensure!(
            !self.direct || r.sub.rx.is_joined(),
            tr("Not connected to the room", "部屋に接続していません")
        );
        Ok(r)
    }

    async fn lobby_event(&mut self, event: Event) -> Result<bool> {
        let current = self.current();
        let p = self.lobby.as_mut().expect("lobby event requires lobby");
        match event {
            Event::Received(msg) => {
                let t = seconds();
                let Some((peer, topic, mut room, stamp, kind)) =
                    open_notice(&self.scope, &msg.content, t)
                else {
                    return Ok(false);
                };
                if peer == self.key.public() || topic == p.sub.topic {
                    return Ok(false);
                }
                let mut changed = false;
                if room.owner.is_some() {
                    if self.management.unavailable {
                        return Ok(false);
                    }
                    let entry = match self.management.merge(topic, &room, None).await {
                        Ok(Some(entry)) => entry,
                        // Unrelated notices must not end a live session on a storage failure.
                        Ok(None) | Err(_) => return Ok(false),
                    };
                    let correct = entry.room.supersedes(&room);
                    if entry.room.owner != room.owner {
                        room.clone_from(&entry.room);
                    }
                    let closed = entry.room.closed();
                    changed |= self.apply_metadata(topic);
                    if correct
                        && !self.prefs.blocked(topic)
                        && self
                            .last_correction
                            .is_none_or(|last| last.elapsed() >= Duration::from_secs(1))
                        && !self.prefs.blocked_now(&room.id).await.unwrap_or(true)
                    {
                        self.last_correction = Some(time::Instant::now());
                        self.broadcast_metadata(topic).await?;
                    }
                    if closed || kind == NoticeKind::Metadata {
                        return Ok(changed);
                    }
                }
                if kind == NoticeKind::Metadata {
                    return Ok(changed);
                }
                // Fail closed when storage cannot verify whether the room is blocked,
                // without terminating an active live chat.
                if self.prefs.blocked(topic)
                    || self.prefs.blocked_now(&room.id).await.unwrap_or(true)
                {
                    return Ok(changed);
                }
                let p = self.lobby.as_mut().expect("directory");
                let retained = room.history;
                changed |= if kind == NoticeKind::Live {
                    p.directory.observe(topic, room, peer, stamp, t)
                } else {
                    p.directory.hold(topic, room, peer, stamp, t)
                };
                if let Some(r) = &self.room
                    && current == Some(topic)
                    && (!r.sub.rx.is_joined()
                        || (self.public_routes.is_some()
                            && !r.sub.rx.neighbors().any(|id| id == peer)))
                    && p.directory.peers(topic, t).any(|id| id == peer)
                {
                    r.sub.tx.join_peers(vec![peer]).await?;
                }
                if retained
                    && current != Some(topic)
                    && p.directory.peers(topic, t).any(|id| id == peer)
                {
                    if !p.background.contains_key(&topic) {
                        self.reconcile_background(Some(topic)).await;
                    }
                    if let Some(r) = self.lobby.as_ref().and_then(|p| p.background.get(&topic))
                        && !r.sub.rx.neighbors().any(|id| id == peer)
                    {
                        let _ = r.sub.tx.join_peers(vec![peer]).await;
                    }
                }
                Ok(changed)
            }
            Event::NeighborUp(_) => {
                self.announce().await?;
                self.publish_batch().await?;
                let topics: Vec<_> = self
                    .lobby
                    .as_ref()
                    .expect("veranda")
                    .background
                    .keys()
                    .copied()
                    .collect();
                for topic in topics {
                    let _ = self.publish_holding(topic).await;
                }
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
        let mut joined = self.room.take().expect("room event requires room");
        let result = self.process_room_event(&mut joined, event, true).await;
        match result {
            Ok((changed, keep)) => {
                if keep {
                    self.room = Some(joined);
                }
                Ok(changed)
            }
            Err(err) => {
                self.room = Some(joined);
                Err(err)
            }
        }
    }

    async fn process_room_event(
        &mut self,
        r: &mut Joined,
        event: Event,
        foreground: bool,
    ) -> Result<(bool, bool)> {
        match event {
            Event::NeighborUp(_) => {
                r.hello(&self.scope, &self.key, &mut self.sequence, &self.prefs)
                    .await?;
                Ok((true, true))
            }
            Event::NeighborDown(_) => Ok((true, true)),
            Event::Lagged => {
                let topic = r.sub.topic;
                let peers = self.peers(topic);
                r.sub = Subscription::new(
                    &self.gossip,
                    topic,
                    peers,
                    if foreground { 256 } else { 64 },
                )
                .await?;
                Ok((true, true))
            }
            Event::Received(msg) => {
                let Some(packet) = open_room_packet(&self.scope, r.sub.topic, &msg.content) else {
                    return Ok((false, true));
                };
                let packet = match packet {
                    Packet::Profile(update) => {
                        return match r.receive_profile(update).await {
                            Ok(changed) => {
                                if foreground
                                    && changed
                                    && matches!(self.notice, Some(Notice::ProfileSaveFailed))
                                {
                                    self.notice = None;
                                }
                                Ok((changed, true))
                            }
                            Err(_) if self.prefs.blocked_now(&r.transcript.room().id).await? => {
                                self.refresh_prefs().await?;
                                if foreground {
                                    self.notice = Some(Notice::Blocked);
                                }
                                Ok((true, false))
                            }
                            // The failed transaction changed nothing. Keep the room open and
                            // let the next inventory request the still-missing update again.
                            Err(_) if foreground => {
                                self.notice = Some(Notice::ProfileSaveFailed);
                                Ok((true, true))
                            }
                            Err(err) => Err(err),
                        };
                    }
                    other => other,
                };
                let reloaded = if matches!(
                    packet,
                    Packet::Hello | Packet::ProfileOffer(_) | Packet::ProfileNeed(_)
                ) || (r.transcript.retained()
                    && matches!(packet, Packet::Need(_) | Packet::Offer(_)))
                {
                    match r.refresh_if_stale().await {
                        Ok(refreshed) => refreshed,
                        Err(_) => return Ok((true, true)),
                    }
                } else {
                    false
                };
                let t = now();
                let mut changed = r.transcript.expire(t) || reloaded;
                if matches!(packet, Packet::ProfileOffer(_) | Packet::ProfileNeed(_)) {
                    match r.transcript.refresh_profiles(&r.scope).await {
                        Ok(refreshed) => changed |= refreshed,
                        Err(_) => return Ok((changed, true)),
                    }
                }
                let incoming = match packet {
                    Packet::Hello => {
                        let Incoming::Replies(mut replies) =
                            r.transcript.receive(Packet::Hello, t)?
                        else {
                            unreachable!("hello produces replies only")
                        };
                        if r.last_profile_offer
                            .is_none_or(|last| last.elapsed() >= Duration::from_secs(2))
                        {
                            replies.extend(r.profile_offer().await?);
                        }
                        Incoming::Replies(replies)
                    }
                    other => r.transcript.receive(other, t)?,
                };
                match incoming {
                    Incoming::Verified(record) if r.transcript.retained() => {
                        match r.commit(record, t, false, None, None).await {
                            Ok((visible, _)) => Ok((visible || changed, true)),
                            Err(_) if self.prefs.blocked_now(&r.transcript.room().id).await? => {
                                self.refresh_prefs().await?;
                                if foreground {
                                    self.notice = Some(Notice::Blocked);
                                }
                                Ok((true, false))
                            }
                            Err(_) if self.lobby.is_some() => {
                                if foreground {
                                    self.notice = Some(Notice::HistoryFailed);
                                }
                                Ok((true, false))
                            }
                            Err(err) => Err(err),
                        }
                    }
                    Incoming::Verified(record) => {
                        let refreshed = if record.dead() {
                            false
                        } else {
                            match r.transcript.refresh_rules(&r.scope).await {
                                Ok(refreshed) => refreshed,
                                Err(_) => return Ok((changed || !r.snapshot_stale, true)),
                            }
                        };
                        Ok((r.transcript.apply(record) || changed || refreshed, true))
                    }
                    Incoming::Replies(replies) => Ok((
                        r.broadcast_pages(
                            replies,
                            &self.scope,
                            &self.key,
                            &mut self.sequence,
                            &self.prefs,
                        )
                        .await?
                            || changed,
                        true,
                    )),
                }
            }
            _ => Ok((false, true)),
        }
    }

    fn expire_directory(&mut self) -> bool {
        let current = self.current();
        self.lobby.as_mut().is_some_and(|p| {
            p.directory.expire(seconds(), current, |room| {
                p.cache.iter().any(|t| t.room().id == room.id)
            })
        })
    }

    async fn refresh(&mut self, force_hello: bool) -> Result<bool> {
        let mut changed = self.refresh_prefs().await?;
        if self.lobby.is_some() {
            // Storage may fail after connect; live-only rooms must keep working.
            if let Ok(topics) = self.management.refresh().await {
                for topic in topics {
                    changed |= self.apply_metadata(topic);
                }
            }
        }
        changed |= self.expire_directory();
        if let Some(p) = &mut self.lobby {
            for cached in &mut p.cache {
                cached.expire(now());
            }
            if let Some(seed) = self.seed
                && !p.sub.rx.is_joined()
            {
                p.sub.tx.join_peers(vec![seed]).await?;
            }
            self.announce().await?;
            self.publish_batch().await?;
        }
        if let Some(r) = &mut self.room {
            changed |= match r.refresh_if_stale().await {
                Ok(refreshed) => refreshed || r.snapshot_stale,
                Err(_) => !r.snapshot_stale,
            };
            changed |= r.transcript.expire(now());
            if !r.sub.rx.is_joined() {
                let topic = r.sub.topic;
                let peers = self.peers(topic);
                if !peers.is_empty() {
                    self.prefs
                        .ensure_allowed(
                            &self
                                .room
                                .as_ref()
                                .expect("current room")
                                .transcript
                                .room()
                                .id,
                        )
                        .await?;
                    self.room
                        .as_ref()
                        .expect("current room")
                        .sub
                        .tx
                        .join_peers(peers)
                        .await?;
                }
            } else if r.last_hello.elapsed()
                >= Duration::from_secs(if force_hello { 2 } else { 60 })
            {
                self.hello().await?;
            }
        }
        if self.room.is_some() {
            // Another tab may have changed the preference while this room was open.
            changed |= self.sync_avatar(None).await.unwrap_or(false);
        }
        self.refresh_background(force_hello).await;
        if self.room.as_ref().is_some_and(|r| r.transcript.retained())
            || self
                .lobby
                .as_ref()
                .is_some_and(|l| !l.background.is_empty())
        {
            storage::expire_blobs(now()).await?;
        }
        Ok(changed)
    }

    // A block can commit in another tab while we're awaiting gossip or IDB.
    // Treat that rejection as leaving the room, not losing the whole veranda.
    async fn room_result(&mut self, result: Result<bool>) -> Result<bool> {
        if result.is_err()
            && let Some(id) = self.current()
        {
            self.refresh_prefs().await?;
            if self.prefs.blocked(id) {
                return Ok(true);
            }
        }
        result
    }

    pub async fn serve(
        &mut self,
        mut commands: mpsc::Receiver<Command>,
        mut language: tokio::sync::watch::Receiver<bool>,
        callback: &Function,
        endpoint: &Endpoint,
        mut resume: tokio::sync::watch::Receiver<()>,
    ) -> Result<()> {
        let mut tick = time::interval_at(time::Instant::now() + REFRESH, REFRESH);
        tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        let relay_events = endpoint.home_relay_status();
        let public = self.public_routes.is_some();
        let mut public_events = std::pin::pin!(public_lobby::events(
            endpoint,
            self.public_routes.clone(),
            Some(resume.clone())
        ));
        let mut relays = relay_events.stream();
        let mut fetches = FuturesUnordered::<ImageFetch>::new();
        let mut previews = FuturesUnordered::<ImageFetch>::new();
        let mut presence_timer = None;
        loop {
            let next_change = self
                .lobby
                .as_ref()
                .and_then(|p| p.directory.next_presence_change());
            if presence_timer.as_ref().map(|(deadline, _)| *deadline) != next_change {
                presence_timer = next_change.map(|deadline| {
                    let millis = (deadline * 1000).saturating_sub(now().max(0) as u64);
                    let sleep = Box::pin(async move {
                        if millis != 0 {
                            time::sleep(Duration::from_millis(millis)).await;
                        }
                    });
                    (deadline, sleep)
                });
            }
            let advance_presence = async {
                match &mut presence_timer {
                    Some((_, sleep)) => sleep.await,
                    None => pending().await,
                }
            };
            // There is no forwarding task for a room: replacing its subscription drops
            // the old receiver (and any buffered events) before the next poll.
            let changed = tokio::select! {
                _ = self.pref_changes.receiver.changed() => {
                    let changed = self.refresh_prefs().await?;
                    self.reconcile_background(None).await;
                    changed
                },
                _ = language.changed() => true,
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
                Some(statuses) = relays.next() => {
                    let next = live_relay(&statuses);
                    if self.relay.as_ref() == next {
                        false
                    } else {
                        let restored = self.relay.is_none() && next.is_some();
                        self.relay = next.cloned();
                        if restored {
                            let result = self.refresh(true).await;
                            self.room_result(result).await?;
                        }
                        true
                    }
                }
                Some(lookup) = self.lookups.recv() => {
                    let bytes = self.lookup_blob(&lookup.key, lookup.kind).await.ok().flatten();
                    let _ = lookup.reply.send(bytes);
                    false
                }
                Some((key, reply, bytes)) = fetches.next(), if !fetches.is_empty() => {
                    let result = match bytes {
                        Ok(bytes) => self.finish_image(key, bytes, Kind::Original).await,
                        Err(err) => Err(err),
                    };
                    let _ = reply.send(result);
                    false
                }
                Some((key, reply, bytes)) = previews.next(), if !previews.is_empty() => {
                    let result = match bytes {
                        Ok(bytes) => self.finish_image(key, bytes, Kind::Thumbnail).await,
                        Err(err) => Err(err),
                    };
                    let _ = reply.send(result);
                    false
                }
                cmd = commands.recv() => {
                    match cmd {
                        Some(Command::Action(action, reply)) => {
                            let result = self.action(action, endpoint).await;
                            let changed = !matches!(result, Ok(false));
                            if changed && (self.lobby.is_some() || self.room.is_some()) { self.update(callback).await?; }
                            let _ = reply.send(result.map(|_| ()));
                        }
                        Some(Command::Image(id, kind, reply)) => {
                            match self.start_image(&id, kind).await {
                                Ok(ImageStart::Cached(json)) => { let _ = reply.send(Ok(json)); }
                                Ok(ImageStart::Fetch(key, author, candidates))
                                    if kind == Kind::Thumbnail && previews.len() < 2 => {
                                    let endpoint = endpoint.clone();
                                    let scope = self.scope.clone();
                                    previews.push(Box::pin(async move {
                                        let result = blob::fetch_thumbnail(&endpoint, &scope, &key, &author, candidates).await;
                                        (key, reply, result)
                                    }));
                                }
                                Ok(ImageStart::Fetch(key, _, candidates)) if kind == Kind::Original && fetches.len() < 4 => {
                                    let endpoint = endpoint.clone();
                                    let scope = self.scope.clone();
                                    fetches.push(Box::pin(async move {
                                        let result = blob::fetch(&endpoint, &scope, &key, candidates).await;
                                        (key, reply, result)
                                    }));
                                }
                                Ok(ImageStart::Fetch(..)) => {
                                    let _ = reply.send(Err(anyhow::anyhow!(tr("Too many image transfers. Try again.", "画像転送が多すぎます。もう一度お試しください"))));
                                }
                                Err(err) => { let _ = reply.send(Err(err)); }
                            }
                        }
                        None => return Ok(()),
                    }
                    false
                }
                event = LobbyState::next(self.lobby.as_mut()) => match event {
                    (None, event) => self.lobby_event(event?).await?,
                    (Some(topic), event) => self.background_event(topic, event).await?,
                },
                event = Subscription::next(self.room.as_mut().map(|r| &mut r.sub)) => {
                    let event = event?;
                    let changed = self.sync_active().await?;
                    if self.room.is_some() {
                        let result = self.room_event(event).await;
                        self.room_result(result).await? || changed
                    } else { changed }
                }
                _ = advance_presence => {
                    presence_timer = None;
                    self.lobby.as_mut().expect("presence deadline")
                        .directory.advance_presence(seconds())
                }
                _ = tick.tick() => {
                    let result = self.refresh(false).await;
                    self.room_result(result).await?;
                    true
                }
                Ok(()) = resume.changed() => {
                    let result = self.refresh(true).await;
                    self.room_result(result).await?;
                    true
                }
            };
            self.prune_live_blobs();
            if self.lobby.is_none() && self.room.is_none() {
                return Ok(());
            }
            if changed {
                self.update(callback).await?;
            }
        }
    }
}
