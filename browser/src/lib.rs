mod directory;
mod invite;
#[path = "../../src/lobby_wire.rs"]
mod lobby_wire;
mod management;
#[path = "../../src/protocol.rs"]
mod protocol;
#[path = "../../src/public_lobby.rs"]
mod public_lobby;
#[path = "../../src/rendezvous.rs"]
mod rendezvous;
#[path = "../../src/scope.rs"]
mod scope;
mod session;
mod storage;
mod transcript;

use std::time::Duration;

use anyhow::{Result, anyhow};
use iroh::protocol::Router;
use iroh_gossip::TopicId;
use js_sys::Function;
use n0_future::time;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::AbortSignal;

use invite::{Bootstrap, Invite};
use lobby_wire::room_topic;
use protocol::is_hex;
use session::{Entry, Session};

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
mod nostr_clock {
    use std::time::Duration;
    use universal_time::{Instant, MonotonicClock, SystemTime, WallClock, define_time_provider};

    struct BrowserClock;

    impl WallClock for BrowserClock {
        fn system_time(&self) -> SystemTime {
            SystemTime::from_unix_duration(Duration::from_millis(js_sys::Date::now() as u64))
        }
    }

    impl MonotonicClock for BrowserClock {
        fn instant(&self) -> Instant {
            let perf = web_sys::window()
                .and_then(|w| w.performance())
                .expect("browser Performance API");
            Instant::from_ticks(Duration::from_secs_f64(perf.now() / 1000.0))
        }
    }

    define_time_provider!(BrowserClock);
}

fn now() -> i64 {
    js_sys::Date::now() as i64
}

fn js(err: impl std::fmt::Display) -> JsError {
    JsError::new(&err.to_string())
}

#[wasm_bindgen]
pub fn valid_handle(handle: &str) -> bool {
    protocol::valid_handle(handle)
}

#[wasm_bindgen]
pub fn validate_invite(json: &str) -> Result<(), JsError> {
    Invite::parse(json).map(drop).map_err(js)
}

#[wasm_bindgen]
pub fn validate_lobby_invite(json: &str) -> Result<(), JsError> {
    Bootstrap::lobby(json).map(drop).map_err(js)
}

#[wasm_bindgen]
pub fn validate_owned_lobby(json: &str, host_seed_hex: &str) -> Result<(), JsError> {
    Bootstrap::owned(json, host_seed_hex).map(drop).map_err(js)
}

#[wasm_bindgen]
pub fn new_veranda(name: &str) -> Result<String, JsError> {
    invite::new_veranda(name).map_err(js)
}

#[wasm_bindgen]
pub fn veranda_id(json: &str) -> Result<String, JsError> {
    let bootstrap = Bootstrap::lobby(json).map_err(js)?;
    Ok(bootstrap
        .scope
        .scope_id()
        .unwrap_or_else(|| "public".into()))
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
    Send {
        text: String,
        handle: Option<String>,
        trip: bool,
    },
    Retract(String),
    Enter(TopicId),
    Create(String, bool),
    Manage(TopicId, Option<String>),
    Leave,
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
    pub async fn send(
        &self,
        text: String,
        handle: Option<String>,
        trip: Option<bool>,
    ) -> Result<(), JsError> {
        if text.len() > 1024 {
            return Err(js("本文は1024バイト以内で入力してください"));
        }
        let trip = trip.unwrap_or(false);
        if handle.as_deref().is_some_and(|name| !valid_handle(name)) || (trip && handle.is_none()) {
            return Err(js("有効な投稿名を指定してください"));
        }
        self.command(Action::Send { text, handle, trip }).await
    }

    pub async fn retract(&self, id: String) -> Result<(), JsError> {
        if !is_hex(&id, 64) {
            return Err(js("不正な発言IDです"));
        }
        self.command(Action::Retract(id)).await
    }

    pub async fn rename_room(&self, id: String, name: String) -> Result<(), JsError> {
        let topic = room_topic(&id).ok_or_else(|| js("部屋IDが不正です"))?;
        self.command(Action::Manage(topic, Some(name))).await
    }

    pub async fn close_room(&self, id: String) -> Result<(), JsError> {
        let topic = room_topic(&id).ok_or_else(|| js("部屋IDが不正です"))?;
        self.command(Action::Manage(topic, None)).await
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
pub struct Lobby {
    guest: Guest,
}

#[wasm_bindgen]
impl Lobby {
    pub async fn enter(&self, id: String) -> Result<(), JsError> {
        let topic = room_topic(&id).ok_or_else(|| js("部屋IDが不正です"))?;
        self.guest.command(Action::Enter(topic)).await
    }

    pub async fn create(&self, name: String, history: bool) -> Result<(), JsError> {
        self.guest.command(Action::Create(name, history)).await
    }

    pub async fn leave_room(&self) -> Result<(), JsError> {
        self.guest.command(Action::Leave).await
    }

    pub async fn rename_room(&self, id: String, name: String) -> Result<(), JsError> {
        self.guest.rename_room(id, name).await
    }

    pub async fn close_room(&self, id: String) -> Result<(), JsError> {
        self.guest.close_room(id).await
    }

    pub async fn send(
        &self,
        text: String,
        handle: Option<String>,
        trip: Option<bool>,
    ) -> Result<(), JsError> {
        self.guest.send(text, handle, trip).await
    }

    pub async fn retract(&self, id: String) -> Result<(), JsError> {
        self.guest.retract(id).await
    }

    pub async fn close(&self) -> Result<(), JsError> {
        self.guest.close().await
    }
}

#[wasm_bindgen]
pub async fn join_public(
    on_update: Function,
    signal: Option<AbortSignal>,
) -> Result<Lobby, JsError> {
    let guest = start(Entry::Public, on_update, signal).await?;
    Ok(Lobby { guest })
}

#[wasm_bindgen]
pub async fn join_lobby(
    json: String,
    on_update: Function,
    signal: Option<AbortSignal>,
) -> Result<Lobby, JsError> {
    let bootstrap = Bootstrap::lobby(&json).map_err(js)?;
    let guest = start(Entry::JoinLobby(bootstrap), on_update, signal).await?;
    Ok(Lobby { guest })
}

#[wasm_bindgen]
pub async fn host_lobby(
    json: String,
    host_seed_hex: String,
    on_update: Function,
    signal: Option<AbortSignal>,
) -> Result<Lobby, JsError> {
    let (bootstrap, key) = Bootstrap::owned(&json, &host_seed_hex).map_err(js)?;
    let guest = start(Entry::HostLobby(bootstrap, key), on_update, signal).await?;
    Ok(Lobby { guest })
}

#[wasm_bindgen]
pub async fn join(
    json: String,
    on_update: Function,
    signal: Option<AbortSignal>,
) -> Result<Guest, JsError> {
    let invite = Invite::parse(&json).map_err(js)?;
    start(Entry::Room(invite), on_update, signal).await
}

async fn start(
    entry: Entry,
    on_update: Function,
    signal: Option<AbortSignal>,
) -> Result<Guest, JsError> {
    let window = web_sys::window().ok_or_else(|| js("ブラウザーで開いてください"))?;
    if !window.is_secure_context() {
        return Err(js("HTTPSで開いてください"));
    }
    if !window.navigator().on_line() {
        return Err(js("ネットワークに接続していません"));
    }
    let stop = CancellationToken::new();
    let listener = signal.map(|s| AbortListener::new(s, &stop)).transpose()?;
    let mut router: Option<Router> = None;
    let lobby = !matches!(entry, Entry::Room(_));
    let hosting = matches!(entry, Entry::HostLobby(..) | Entry::Public);
    let connecting = Session::connect(entry, &mut router, &on_update);
    let connected = tokio::select! {
        biased;
        _ = stop.cancelled() => Err(anyhow!("参加を中止しました")),
        result = time::timeout(Duration::from_secs(30), connecting) => {
            result.unwrap_or_else(|_| Err(anyhow!(if hosting {
                "招待用リレーに接続できません。ネットワークを確認してください"
            } else if lobby {
                "ロビーに接続できません。招待元がオンラインか確認してください"
            } else {
                "部屋に接続できません。招待元が同じ部屋にいるか確認してください"
            })))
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
            result = session.serve(input, &on_update, router.endpoint()) => result,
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
        let snapshot = if lobby {
            serde_json::json!({"status": status, "connected": false, "ready": false, "publicInvite": null, "room": null, "rooms": [], "messages": []})
        } else {
            serde_json::json!({"status": status, "connected": false, "messages": []})
        };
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

#[cfg(test)]
mod tests;
