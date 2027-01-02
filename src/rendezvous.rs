//! Seed discovery for explicit participation in the default public lobby only.
//! NIP-01 ephemeral events carry a route, never a gossip packet or an invite.

use std::{collections::HashMap, future::pending, time::Duration};

use anyhow::{Context, Result, bail};
use futures_util::{StreamExt, future::join_all};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayUrl, SecretKey, Signature, Watcher};
use n0_future::time::{self, Instant};
use nostr_sdk::prelude::{
    Event, EventBuilder, Filter, FinalizeEvent, Keys, Kind, PublicKey, Relay, RelayLimits,
    RelayMessage, RelayNotification, RelayOptions, RelayUrl as NostrUrl, Tag, Timestamp,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};

const KIND: Kind = Kind::Custom(20978);
#[cfg(not(feature = "rendezvous-test"))]
const TOPIC: &str = "engawa-public-rendezvous-v1";
#[cfg(feature = "rendezvous-test")]
const TOPIC: &str = "engawa-public-rendezvous-test-v1";
const TTL: u64 = 90;
const FUTURE_SKEW: u64 = 10;
const HEARTBEAT: Duration = Duration::from_secs(40);
const IO_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PEERS: usize = 64;

#[derive(Debug)]
pub(crate) enum Update {
    Peer(EndpointAddr),
    /// At least one service both accepted our subscription and acknowledged our presence.
    Available(bool),
}

#[cfg(not(feature = "rendezvous-test"))]
fn relay_urls() -> Vec<NostrUrl> {
    // Independently operated; one working relay is enough to meet. Keep the existing
    // entries when adding more so peers on older releases still share a meeting point.
    [
        "wss://relay.damus.io",
        "wss://nos.lol",
        "wss://relay.primal.net",
        "wss://offchain.pub",
        "wss://yabu.me",
    ]
    .map(|s| NostrUrl::parse(s).expect("fixed Nostr relay URL"))
    .into()
}

#[cfg(feature = "rendezvous-test")]
fn relay_urls() -> Vec<NostrUrl> {
    // A fixture build cannot fall back to public relays, even if misconfigured.
    option_env!("ENGAWA_TEST_NOSTR_RELAY")
        .and_then(|s| url::Url::parse(s).ok())
        .filter(|u| u.scheme() == "ws" && u.host_str() == Some("127.0.0.1"))
        .and_then(|u| NostrUrl::parse(u.as_str()).ok())
        .into_iter()
        .collect()
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Presence<'a> {
    peer: &'a str,
    relay: &'a str,
    proof: &'a str,
}

fn challenge(author: &PublicKey, stamp: u64, relay: &str) -> blake3::Hash {
    // Fixed-width fields precede the final variable-length field. Bind the Nostr author
    // so another publisher cannot reuse a signed endpoint as its own. TOPIC separates fixtures.
    let mut h = blake3::Hasher::new_derive_key(TOPIC);
    h.update(author.as_bytes());
    h.update(&stamp.to_be_bytes());
    h.update(relay.as_bytes());
    h.finalize()
}

fn announcement(key: &SecretKey, signer: &Keys, home: &RelayUrl, stamp: u64) -> Result<Event> {
    let proof = key.sign(challenge(&signer.public_key(), stamp, home.as_str()).as_bytes());
    let content = serde_json::to_string(&Presence {
        peer: &hex::encode(key.public().as_bytes()),
        relay: home.as_str(),
        proof: &hex::encode(proof.to_bytes()),
    })?;
    Ok(EventBuilder::new(KIND, content)
        .tag(Tag::hashtag(TOPIC))
        .custom_created_at(Timestamp::from_secs(stamp))
        .finalize(signer)?)
}

fn decode_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != 2 * N || text.bytes().any(|b| b.is_ascii_uppercase()) {
        return None;
    }
    let mut bytes = [0; N];
    hex::decode_to_slice(text, &mut bytes).ok()?;
    Some(bytes)
}

// The SDK verifies the NIP-01 id and Schnorr signature before emitting RelayNotification::Event.
// This second (iroh) signature authenticates possession of the advertised endpoint's key.
fn open_presence(
    event: &Event,
    me: EndpointId,
    homes: &[RelayUrl],
    now: u64,
) -> Option<EndpointAddr> {
    let stamp = event.created_at.as_secs();
    if event.kind != KIND
        || event.tags.len() != 1
        || event.tags[0].as_slice() != ["t", TOPIC]
        || event.content.len() > 512
        || stamp > now.saturating_add(FUTURE_SKEW)
        || now.saturating_sub(stamp) >= TTL
    {
        return None;
    }
    let presence: Presence<'_> = serde_json::from_str(&event.content).ok()?;
    // Never parse or dial a caller-supplied URL: select the actual URL from iroh's own map.
    let home = homes.iter().find(|url| url.as_str() == presence.relay)?;
    let id = EndpointId::from_bytes(&decode_hex(presence.peer)?).ok()?;
    if id == me {
        return None;
    }
    let proof = Signature::from_bytes(&decode_hex(presence.proof)?);
    id.verify(
        challenge(&event.pubkey, stamp, home.as_str()).as_bytes(),
        &proof,
    )
    .ok()?;
    Some(EndpointAddr::new(id).with_relay_url(home.clone()))
}

#[derive(Default)]
struct Seen(HashMap<EndpointId, u64>);

impl Seen {
    fn clear(&mut self) {
        self.0.clear();
    }

    fn admit(&mut self, peer: EndpointId, stamp: u64, now: u64) -> bool {
        // Cross-relay replay suppression. Never evict a still-valid proof to admit a new id.
        if let Some(last) = self.0.get_mut(&peer) {
            if stamp.saturating_sub(*last) < HEARTBEAT.as_secs() / 2 {
                return false;
            }
            *last = stamp;
            return true;
        }
        if self.0.len() == MAX_PEERS {
            self.0.retain(|_, last| now.saturating_sub(*last) < TTL);
            if self.0.len() == MAX_PEERS {
                return false;
            }
        }
        self.0.insert(peer, stamp);
        true
    }
}

enum Report {
    Peer(EndpointAddr, u64),
    Health(usize, bool),
}

struct Session {
    endpoint: Endpoint,
    signer: Keys,
    homes: Vec<RelayUrl>,
    reports: mpsc::Sender<Report>,
}

async fn resumed(resume: &mut Option<watch::Receiver<()>>) {
    if let Some(receiver) = resume
        && receiver.changed().await.is_ok()
    {
        return;
    }
    pending().await
}

impl Session {
    fn publishable_home(&self) -> Option<RelayUrl> {
        self.endpoint
            .home_relay_status()
            .get()
            .iter()
            .find(|s| s.is_connected() && self.homes.contains(s.url()))
            .map(|s| s.url().clone())
    }

    async fn connected(
        &self,
        index: usize,
        url: &NostrUrl,
        resume: &mut Option<watch::Receiver<()>>,
    ) -> Result<()> {
        let mut limits = RelayLimits::default();
        limits.messages.max_size = Some(2048);
        limits.events.max_num_tags = Some(1);
        // A connection has one owner; the SDK shuts down its socket and all subscriptions
        // on last Relay drop, including when the enclosing session future is cancelled.
        let relay = Relay::builder(url.clone())
            .opts(
                RelayOptions::new()
                    .limits(limits)
                    .notification_channel_size(64)
                    .verify_subscriptions(true)
                    .reconnect(false),
            )
            .build();
        relay.try_connect().timeout(IO_TIMEOUT).await?;
        let mut notices = relay.notifications();
        let sub = relay
            .subscribe(Filter::new().kind(KIND).hashtag(TOPIC).limit(0))
            .await?;
        time::timeout(IO_TIMEOUT, async {
            while let Some(n) = notices.next().await {
                if let RelayNotification::Message { message } = n {
                    match *message {
                        RelayMessage::EndOfStoredEvents(id) if *id == sub => return Ok(()),
                        RelayMessage::Closed {
                            subscription_id, ..
                        } if *subscription_id == sub => {
                            bail!("public discovery subscription rejected");
                        }
                        _ => (),
                    }
                }
            }
            bail!("public discovery subscription ended");
        })
        .await??;
        time::timeout(IO_TIMEOUT, self.endpoint.online()).await?;

        let mut tick = time::interval(HEARTBEAT);
        tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        let mut budget = 0;
        let mut reset_at = Instant::now();
        let mut last_publish: Option<Instant> = None;
        loop {
            tokio::select! {
                _ = async {
                    tokio::select! {
                        _ = tick.tick() => {}
                        _ = resumed(resume) => {}
                    }
                } => {
                    if let Some(last) = last_publish {
                        let elapsed = last.elapsed();
                        let minimum = Duration::from_secs(2);
                        if elapsed < minimum {
                            // Coalesce nearby resumes without losing the prompt announcement.
                            time::sleep(minimum - elapsed).await;
                        }
                    }
                    last_publish = Some(Instant::now());
                    let published = if let Some(home) = self.publishable_home() {
                        let ev = announcement(self.endpoint.secret_key(), &self.signer, &home, Timestamp::now().as_secs())?;
                        relay.send_event(&ev).ok_timeout(IO_TIMEOUT).await.is_ok()
                    } else {
                        false
                    };
                    // Publication can fail independently of the receive subscription.
                    self.reports.send(Report::Health(index, published)).await?;
                }
                msg = notices.next() => match msg.context("public discovery socket closed")? {
                    RelayNotification::Event { subscription_id, event } if subscription_id == sub => {
                        let instant = Instant::now();
                        if instant >= reset_at {
                            reset_at = instant + Duration::from_secs(1);
                            budget = 16;
                        }
                        if budget > 0 {
                            budget -= 1;
                            if let Some(addr) = open_presence(&event, self.endpoint.id(), &self.homes, Timestamp::now().as_secs()) {
                                self.reports.send(Report::Peer(addr, event.created_at.as_secs())).await?;
                            }
                        }
                    }
                    RelayNotification::Message { message } => {
                        if matches!(*message, RelayMessage::Closed { subscription_id, .. } if *subscription_id == sub) {
                            bail!("public discovery subscription closed");
                        }
                    }
                    RelayNotification::RelayStatus { status } if !status.is_connected() => bail!("public discovery socket disconnected"),
                    _ => (),
                }
            }
        }
    }

    async fn follow(&self, index: usize, url: NostrUrl, mut resume: Option<watch::Receiver<()>>) {
        loop {
            let _ = self.connected(index, &url, &mut resume).await;
            if self
                .reports
                .send(Report::Health(index, false))
                .await
                .is_err()
            {
                break;
            }
            // Resume may interrupt a long retry delay, but cannot create a tight reconnect loop.
            time::sleep(Duration::from_secs(2)).await;
            tokio::select! {
                _ = time::sleep(Duration::from_secs(28)) => {}
                _ = resumed(&mut resume) => {}
            }
        }
    }
}

/// Dropping the future, closing the endpoint, or dropping the receiver ends all subscriptions.
/// No task, signer or database is shared with the next lobby session.
pub(crate) async fn run(
    endpoint: Endpoint,
    updates: mpsc::Sender<Update>,
    mut resume: Option<watch::Receiver<()>>,
) {
    let urls = relay_urls();
    if urls.is_empty() {
        let _ = updates.send(Update::Available(false)).await;
        return;
    }
    let (reports, mut rx) = mpsc::channel(32);
    let session = Session {
        endpoint,
        signer: Keys::generate(),
        homes: iroh::defaults::prod::default_relay_map().urls(),
        reports,
    };
    let mut health = vec![None; urls.len()];
    let mut last_health = None;
    let mut seen = Seen::default();
    let workers = join_all(
        urls.into_iter()
            .enumerate()
            .map(|(i, url)| session.follow(i, url, resume.clone())),
    );
    tokio::pin!(workers);
    loop {
        let update = tokio::select! {
            _ = updates.closed() => break,
            _ = session.endpoint.closed() => break,
            _ = &mut workers => break,
            _ = resumed(&mut resume) => {
                seen.clear();
                continue;
            }
            Some(report) = rx.recv() => match report {
                Report::Health(i, value) => {
                    health[i] = Some(value);
                    let available = health.contains(&Some(true));
                    if !available && health.contains(&None) || last_health == Some(available) {
                        continue;
                    }
                    last_health = Some(available);
                    Update::Available(available)
                }
                Report::Peer(addr, stamp) => {
                    if !seen.admit(addr.id, stamp, Timestamp::now().as_secs()) {
                        continue;
                    }
                    Update::Peer(addr)
                }
            },
        };
        if updates.send(update).await.is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn independent_signatures_bind_author_timestamp_and_actual_route() {
        let homes: Vec<_> = iroh::defaults::prod::default_relay_map().urls();
        let key = SecretKey::generate();
        let me = SecretKey::generate().public();
        let signer = Keys::generate();
        let ev = announcement(&key, &signer, &homes[0], 1000).unwrap();
        assert!(ev.verify().is_ok());
        assert_eq!(
            open_presence(&ev, me, &homes, 1000),
            Some(EndpointAddr::new(key.public()).with_relay_url(homes[0].clone()))
        );
        assert!(open_presence(&ev, key.public(), &homes, 1000).is_none());
        assert!(open_presence(&ev, me, &homes, 1000 + TTL).is_none());
        assert!(open_presence(&ev, me, &homes, 989).is_none());

        let resign = |s: &Keys, content: String, stamp: u64, tag: &str| {
            EventBuilder::new(KIND, content)
                .tag(Tag::hashtag(tag))
                .custom_created_at(Timestamp::from_secs(stamp))
                .finalize(s)
                .unwrap()
        };
        for attack in [
            resign(&Keys::generate(), ev.content.clone(), 1000, TOPIC),
            resign(&signer, ev.content.clone(), 1001, TOPIC),
            resign(&signer, ev.content.clone(), 1000, "other"),
            resign(
                &signer,
                ev.content.replace(homes[0].as_str(), homes[1].as_str()),
                1000,
                TOPIC,
            ),
            resign(
                &signer,
                ev.content
                    .replace(&key.public().to_string(), &me.to_string()),
                1000,
                TOPIC,
            ),
        ] {
            assert!(attack.verify().is_ok());
            assert!(open_presence(&attack, me, &homes, 1000).is_none());
        }
        let mut forged = ev;
        forged.content.push(' ');
        assert!(forged.verify().is_err());
    }

    #[test]
    fn even_valid_endpoint_proofs_cannot_add_dial_targets_or_metadata() {
        let homes: Vec<_> = iroh::defaults::prod::default_relay_map().urls();
        let key = SecretKey::generate();
        let me = SecretKey::generate().public();
        let signer = Keys::generate();
        for dest in [
            "http://127.0.0.1/",
            "https://example.org/",
            "https://use1-1.relay.n0.iroh.link.:444/",
        ] {
            let ev = announcement(&key, &signer, &dest.parse().unwrap(), 1000).unwrap();
            assert!(open_presence(&ev, me, &homes, 1000).is_none());
        }
        let ev = announcement(&key, &signer, &homes[0], 1000).unwrap();
        let mut data: serde_json::Value = serde_json::from_str(&ev.content).unwrap();
        data["ip"] = "127.0.0.1".into();
        let ev = EventBuilder::new(KIND, data.to_string())
            .tag(Tag::hashtag(TOPIC))
            .custom_created_at(Timestamp::from_secs(1000))
            .finalize(&signer)
            .unwrap();
        assert!(open_presence(&ev, me, &homes, 1000).is_none());
    }

    #[test]
    fn peer_budget_rejects_replays_without_evicting_live_ids() {
        let mut seen = Seen::default();
        let peer = SecretKey::generate().public();
        assert!(seen.admit(peer, 1000, 1000));
        assert!(!seen.admit(peer, 1000, 1001));
        assert!(!seen.admit(peer, 999, 1001));
        for _ in 1..MAX_PEERS {
            assert!(seen.admit(SecretKey::generate().public(), 1000, 1000));
        }
        let extra = SecretKey::generate().public();
        assert!(!seen.admit(extra, 1001, 1001));
        assert!(seen.admit(peer, 1040, 1040));
        assert!(!seen.admit(peer, 1000, 1041));
        assert!(seen.admit(extra, 1090, 1090));
        seen.clear();
        assert!(seen.admit(peer, 1040, 1041));
    }
}
