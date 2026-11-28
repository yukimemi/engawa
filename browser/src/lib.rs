mod invite;
#[path = "../../src/protocol.rs"]
mod protocol;
mod transcript;

use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use futures_lite::StreamExt;
use iroh::{
    Endpoint, EndpointId, RelayMode,
    address_lookup::{AddrFilter, memory::MemoryLookup},
    endpoint::presets,
    protocol::Router,
};
use iroh_gossip::{Event, Gossip, GossipReceiver, GossipSender, JoinOptions, TopicId};
use js_sys::Function;
use n0_future::time;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::AbortSignal;

use invite::Invite;
use protocol::{FRAME, MAX_ROOM_FRAME, Packet, ROOM_TRAILER, is_hex};
use transcript::Transcript;

fn now() -> i64 {
    js_sys::Date::now() as i64
}

fn js(err: impl std::fmt::Display) -> JsError {
    JsError::new(&err.to_string())
}

#[wasm_bindgen]
pub fn validate_invite(json: &str) -> Result<(), JsError> {
    Invite::parse(json).map(drop).map_err(js)
}

// The listener lives exactly as long as the pending join or active gossip session.
struct AbortListener(AbortSignal, Closure<dyn FnMut()>);

impl AbortListener {
    fn new(signal: AbortSignal, stop: &CancellationToken) -> Result<Self, JsError> {
        if signal.aborted() {
            return Err(js("参加を中止しました"));
        }
        let stop = stop.clone();
        let callback = Closure::wrap(Box::new(move || stop.cancel()) as Box<dyn FnMut()>);
        signal
            .add_event_listener_with_callback("abort", callback.as_ref().unchecked_ref())
            .map_err(|_| js("中止通知を登録できません"))?;
        Ok(Self(signal, callback))
    }
}

impl Drop for AbortListener {
    fn drop(&mut self) {
        let _ = self
            .0
            .remove_event_listener_with_callback("abort", self.1.as_ref().unchecked_ref());
    }
}

enum Action {
    Send(String),
    Retract(String),
}

struct Command(Action, oneshot::Sender<Result<()>>);

#[wasm_bindgen]
pub struct Guest {
    commands: mpsc::Sender<Command>,
    stop: CancellationToken,
    finished: watch::Receiver<Option<Result<(), String>>>,
}

impl Guest {
    async fn command(&self, action: Action) -> Result<(), JsError> {
        if self.stop.is_cancelled() {
            return Err(js("退出済みです"));
        }
        let (ack, reply) = oneshot::channel();
        self.commands
            .try_send(Command(action, ack))
            .map_err(|e| match e {
                mpsc::error::TrySendError::Closed(_) => js("退出済みです"),
                mpsc::error::TrySendError::Full(_) => js("送信中です。しばらくお待ちください"),
            })?;
        reply
            .await
            .map_err(|_| js("接続が終了しました"))?
            .map_err(js)
    }
}

#[wasm_bindgen]
impl Guest {
    pub async fn send(&self, text: String) -> Result<(), JsError> {
        if text.len() > 1024 {
            return Err(js("本文は1024バイト以内で入力してください"));
        }
        self.command(Action::Send(text)).await
    }

    pub async fn retract(&self, id: String) -> Result<(), JsError> {
        if !is_hex(&id, 64) {
            return Err(js("不正な発言IDです"));
        }
        self.command(Action::Retract(id)).await
    }

    pub async fn close(&self) -> Result<(), JsError> {
        self.stop.cancel();
        let mut finished = self.finished.clone();
        let result = finished
            .wait_for(Option::is_some)
            .await
            .map_err(|_| js("終了通知を受信できません"))?;
        result
            .as_ref()
            .expect("waited for shutdown")
            .as_ref()
            .map(|_| ())
            .map_err(js)
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

#[wasm_bindgen]
pub async fn join(
    json: String,
    on_update: Function,
    signal: Option<AbortSignal>,
) -> Result<Guest, JsError> {
    let invite = Invite::parse(&json).map_err(js)?;
    let window = web_sys::window().ok_or_else(|| js("ブラウザーで開いてください"))?;
    if !window.is_secure_context() {
        return Err(js("HTTPSで開いてください"));
    }
    if !window.navigator().on_line() {
        return Err(js("ネットワークに接続していません"));
    }
    let stop = CancellationToken::new();
    let listener = signal.map(|s| AbortListener::new(s, &stop)).transpose()?;
    let mut router = None;
    let connected = tokio::select! {
        biased;
        _ = stop.cancelled() => Err(anyhow!("参加を中止しました")),
        result = time::timeout(Duration::from_secs(30), Session::connect(invite, &mut router, &on_update)) => {
            result.unwrap_or_else(|_| Err(anyhow!("部屋に接続できません。招待元が同じ部屋にいるか確認してください")))
        }
    };
    let mut session = match connected {
        Ok(session) => session,
        Err(err) => {
            if let Some(router) = router {
                router.shutdown().await.map_err(js)?;
            }
            return Err(js(err));
        }
    };
    let router = router.expect("connected session has a router");
    let (commands, input) = mpsc::channel(8);
    let (complete, finished) = watch::channel(None);
    let guest = Guest {
        commands,
        stop: stop.clone(),
        finished,
    };
    spawn_local(async move {
        let serving = tokio::select! {
            biased;
            _ = stop.cancelled() => Ok(()),
            result = session.serve(input, &on_update) => result,
        };
        stop.cancel();
        drop(session);
        drop(listener);
        let result = router
            .shutdown()
            .await
            .map_err(anyhow::Error::from)
            .and(serving);
        let status = result.as_ref().map_or_else(
            |err| format!("接続が終了しました: {err}"),
            |_| "退出しました".into(),
        );
        let snapshot = serde_json::json!({"status": status, "connected": false, "messages": []});
        let _ = notify(&on_update, &snapshot.to_string());
        complete.send_replace(Some(result.map_err(|err| err.to_string())));
    });
    Ok(guest)
}

fn notify(callback: &Function, json: &str) -> Result<()> {
    callback
        .call1(&JsValue::UNDEFINED, &JsValue::from_str(json))
        .map_err(|_| anyhow!("画面を更新できません"))?;
    Ok(())
}

struct Session {
    transcript: Transcript,
    gossip: Gossip,
    tx: GossipSender,
    rx: GossipReceiver,
    topic: TopicId,
    seed: EndpointId,
    endpoint: EndpointId,
    sequence: u64,
}

impl Session {
    fn options(seed: EndpointId) -> JoinOptions {
        JoinOptions::with_bootstrap([seed]).with_subscription_capacity(256)
    }

    async fn connect(
        invite: Invite,
        owner: &mut Option<Router>,
        callback: &Function,
    ) -> Result<Self> {
        let seed = invite.host.id;
        let topic = invite.room.id.parse().context("部屋IDが不正です")?;
        let transcript = Transcript::new(invite.room, now())?;
        // Browser builds of Minimal have neither IP transports nor DNS discovery. The only
        // bootstrap address is the authenticated iroh endpoint at the invited WSS relay.
        let builder = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::custom([invite.relay]))
            .addr_filter(AddrFilter::relay_only())
            .address_lookup(MemoryLookup::from_endpoint_info([invite.host]));
        #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
        let builder = builder.clear_ip_transports();
        let ep = builder.bind().await.context("ピアを起動できません")?;
        let endpoint = ep.id();
        let gossip = Gossip::builder()
            .max_message_size(MAX_ROOM_FRAME + 128)
            .spawn(ep.clone());
        *owner = Some(
            Router::builder(ep.clone())
                .accept(iroh_gossip::ALPN, gossip.clone())
                .spawn(),
        );
        ep.online().await;
        let mut joined = gossip
            .subscribe_with_opts(topic, Self::options(seed))
            .await?;
        joined
            .joined()
            .await
            .context("部屋のピアに接続できません")?;
        let (tx, rx) = joined.split();
        let mut session = Self {
            transcript,
            gossip,
            tx,
            rx,
            topic,
            seed,
            endpoint,
            sequence: 0,
        };
        session.hello().await?;
        session.update(callback)?;
        Ok(session)
    }

    fn update(&self, callback: &Function) -> Result<()> {
        let connected = self.rx.is_joined();
        let status = if connected {
            "部屋に接続しました"
        } else {
            "ピアとの接続が切れました"
        };
        notify(callback, &self.transcript.snapshot(status, connected)?)
    }

    async fn broadcast(&mut self, mut bytes: Vec<u8>) -> Result<()> {
        self.sequence += 1;
        bytes.reserve(ROOM_TRAILER);
        bytes.extend_from_slice(&self.endpoint.as_bytes()[..8]);
        bytes.extend_from_slice(&self.sequence.to_be_bytes());
        self.tx
            .broadcast(bytes.into())
            .await
            .context("送信できません")
    }

    async fn hello(&mut self) -> Result<()> {
        if self.transcript.retained() {
            self.broadcast(Packet::Hello.encode()?).await?;
        }
        Ok(())
    }

    async fn publish(&mut self, action: Action) -> Result<bool> {
        ensure!(self.rx.is_joined(), "部屋に接続していません");
        let now = now();
        let packet = match action {
            Action::Send(text) => self.transcript.post(&text, now)?,
            Action::Retract(id) => self.transcript.retract(&id, now)?,
        };
        self.broadcast(packet.encode()?).await?;
        let Packet::Item(record) = packet else {
            unreachable!()
        };
        Ok(self.transcript.apply(record))
    }

    async fn serve(
        &mut self,
        mut commands: mpsc::Receiver<Command>,
        callback: &Function,
    ) -> Result<()> {
        let period = Duration::from_secs(20);
        let mut tick = time::interval_at(time::Instant::now() + period, period);
        tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        let mut last_hello = time::Instant::now();
        loop {
            let changed = tokio::select! {
                cmd = commands.recv() => {
                    let Some(Command(action, reply)) = cmd else { return Ok(()) };
                    let result = self.publish(action).await;
                    let changed = matches!(result, Ok(true));
                    let _ = reply.send(result.map(|_| ()));
                    changed
                }
                event = self.rx.next() => match event.context("部屋の購読が終了しました")?? {
                    Event::NeighborUp(_) => { self.hello().await?; true }
                    Event::NeighborDown(_) => true,
                    Event::Lagged => {
                        // Lag can hide neighbor changes as well as messages. A fresh subscription
                        // first emits its current neighbors, then we reconcile from that snapshot.
                        (self.tx, self.rx) = self.gossip.subscribe_with_opts(self.topic, Self::options(self.seed)).await?.split();
                        true
                    }
                    Event::Received(msg) => {
                        let wire = &msg.content;
                        if !(ROOM_TRAILER + 1..=FRAME + ROOM_TRAILER).contains(&wire.len()) { continue; }
                        let Ok(packet) = serde_json::from_slice(&wire[..wire.len() - ROOM_TRAILER]) else { continue };
                        let (changed, replies) = self.transcript.receive(packet, now())?;
                        for bytes in replies { self.broadcast(bytes).await?; }
                        changed
                    }
                    _ => false,
                },
                _ = tick.tick() => {
                    if !self.rx.is_joined() {
                        self.tx.join_peers(vec![self.seed]).await?;
                    } else if last_hello.elapsed() >= Duration::from_secs(60) {
                        self.hello().await?;
                        last_hello = time::Instant::now();
                    }
                    self.transcript.expire(now())
                }
            };
            if changed {
                self.update(callback)?;
            }
        }
    }
}

#[cfg(test)]
mod tests;
