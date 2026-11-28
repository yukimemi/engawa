mod directory;
mod invite;
#[path = "../../src/lobby_wire.rs"]
mod lobby_wire;
#[path = "../../src/protocol.rs"]
mod protocol;
mod session;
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
use protocol::{Room, is_hex};
use session::Session;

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

#[wasm_bindgen]
pub fn validate_lobby_invite(json: &str) -> Result<(), JsError> {
    Bootstrap::lobby(json).map(drop).map_err(js)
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
    Enter(TopicId),
    Create(Room),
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
        let room = Room::new(&name, history).map_err(js)?;
        self.guest.command(Action::Create(room)).await
    }

    pub async fn leave_room(&self) -> Result<(), JsError> {
        self.guest.command(Action::Leave).await
    }

    pub async fn send(&self, text: String) -> Result<(), JsError> {
        self.guest.send(text).await
    }

    pub async fn retract(&self, id: String) -> Result<(), JsError> {
        self.guest.retract(id).await
    }

    pub async fn close(&self) -> Result<(), JsError> {
        self.guest.close().await
    }
}

#[wasm_bindgen]
pub async fn join_lobby(
    json: String,
    on_update: Function,
    signal: Option<AbortSignal>,
) -> Result<Lobby, JsError> {
    let bootstrap = Bootstrap::lobby(&json).map_err(js)?;
    let guest = start(bootstrap, None, on_update, signal).await?;
    Ok(Lobby { guest })
}

#[wasm_bindgen]
pub async fn join(
    json: String,
    on_update: Function,
    signal: Option<AbortSignal>,
) -> Result<Guest, JsError> {
    let invite = Invite::parse(&json).map_err(js)?;
    start(invite.bootstrap, Some(invite.room), on_update, signal).await
}

async fn start(
    bootstrap: Bootstrap,
    room: Option<Room>,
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
    let public = room.is_none();
    let connecting = Session::connect(bootstrap, room, &mut router, &on_update);
    let connected = tokio::select! {
        biased;
        _ = stop.cancelled() => Err(anyhow!("参加を中止しました")),
        result = time::timeout(Duration::from_secs(30), connecting) => {
            result.unwrap_or_else(|_| Err(anyhow!(if public {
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
        let snapshot = if public {
            serde_json::json!({"status": status, "connected": false, "room": null, "rooms": [], "messages": []})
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
