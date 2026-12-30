#[path = "../../src/blob.rs"]
mod blob;
mod directory;
#[path = "../../src/history.rs"]
mod history;
#[path = "../../src/image_metadata.rs"]
mod image_metadata;
mod invite;
#[path = "../../src/lobby_wire.rs"]
mod lobby_wire;
mod management;
#[path = "../../src/moderation.rs"]
mod moderation;
mod preferences;
#[path = "../../src/presence.rs"]
mod presence;
#[path = "../../src/profile.rs"]
mod profile;
#[path = "../../src/protocol.rs"]
mod protocol;
#[path = "../../src/public_lobby.rs"]
mod public_lobby;
#[path = "../../src/reconcile.rs"]
mod reconcile;
#[path = "../../src/rendezvous.rs"]
mod rendezvous;
#[path = "../../src/scope.rs"]
mod scope;
mod session;
mod storage;
#[path = "../../src/sync_rooms.rs"]
mod sync_rooms;
#[path = "../../src/thumbnail.rs"]
mod thumbnail;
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
thread_local! {
    static JAPANESE: watch::Sender<bool> = watch::Sender::new(false);
}

#[wasm_bindgen(js_name = setLanguage)]
pub fn set_language(code: &str) {
    let japanese = code == "ja";
    JAPANESE.with(|lang| {
        lang.send_if_modified(|old| {
            let changed = *old != japanese;
            *old = japanese;
            changed
        })
    });
}

fn japanese() -> bool {
    JAPANESE.with(|lang| *lang.borrow())
}

fn tr(en: &'static str, ja: &'static str) -> &'static str {
    if japanese() { ja } else { en }
}

fn diagnostic(error: &anyhow::Error) -> String {
    match error.downcast_ref::<protocol::Validation>() {
        Some(reason) => reason.text(japanese()).into(),
        None => error.to_string(),
    }
}

fn app_error(error: anyhow::Error) -> JsError {
    JsError::new(&diagnostic(&error))
}

fn now() -> i64 {
    js_sys::Date::now() as i64
}

fn js(err: impl std::fmt::Display) -> JsError {
    JsError::new(&err.to_string())
}

#[wasm_bindgen]
pub async fn history_settings() -> Result<String, JsError> {
    serde_json::to_string(&storage::settings().await.map_err(app_error)?).map_err(js)
}

#[wasm_bindgen]
pub async fn save_history(json: &str) -> Result<(), JsError> {
    storage::configure(
        serde_json::from_str(json)
            .map_err(|_| js(tr("Invalid history settings", "履歴設定が不正です")))?,
    )
    .await
    .map_err(app_error)
}

#[wasm_bindgen]
pub fn valid_handle(handle: &str) -> bool {
    protocol::valid_handle(handle)
}

#[wasm_bindgen]
pub fn generate_portable_trip() -> Result<String, JsError> {
    protocol::PortableTrip::generate()
        .map(|trip| trip.phrase())
        .map_err(|_| {
            js(tr(
                "Could not generate a recovery code",
                "復元コードを生成できませんでした",
            ))
        })
}

#[wasm_bindgen]
pub fn validate_invite(json: &str) -> Result<(), JsError> {
    Invite::parse(json).map(drop).map_err(app_error)
}

#[wasm_bindgen]
pub async fn invite_room_view(json: &str) -> Result<String, JsError> {
    let invite = Invite::parse(json).map_err(app_error)?;
    let scope = &invite.bootstrap.scope;
    let mut prefs = preferences::Preferences::new(scope);
    prefs.refresh(scope).await.map_err(app_error)?;
    let topic = room_topic(&invite.room.id).expect("validated invite");
    #[derive(serde::Serialize)]
    struct View<'a> {
        #[serde(flatten)]
        room: preferences::RoomView<'a>,
        closed: bool,
    }
    let closed = if invite.room.owner.is_some() {
        let registry = management::Registry::load(scope).await.map_err(app_error)?;
        invite.room.closed()
            || registry
                .entries
                .get(&topic)
                .is_some_and(|entry| entry.room.closed())
    } else {
        false
    };
    serde_json::to_string(&View {
        room: prefs.view(topic, &invite.room, 0),
        closed,
    })
    .map_err(js)
}

#[wasm_bindgen]
pub async fn restore_invited_room(json: &str) -> Result<(), JsError> {
    let invite = Invite::parse(json).map_err(app_error)?;
    preferences::Preferences::new(&invite.bootstrap.scope)
        .change(&invite.room, "show", None)
        .await
        .map_err(app_error)
}

#[wasm_bindgen]
pub fn validate_lobby_invite(json: &str) -> Result<(), JsError> {
    Bootstrap::lobby(json).map(drop).map_err(app_error)
}

#[wasm_bindgen]
pub fn validate_owned_lobby(json: &str, host_seed_hex: &str) -> Result<(), JsError> {
    Bootstrap::owned(json, host_seed_hex)
        .map(drop)
        .map_err(app_error)
}

#[wasm_bindgen]
pub fn new_veranda(name: &str) -> Result<String, JsError> {
    invite::new_veranda(name).map_err(app_error)
}

#[wasm_bindgen]
pub fn veranda_id(json: &str) -> Result<String, JsError> {
    let bootstrap = Bootstrap::lobby(json).map_err(app_error)?;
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
            return Err(js(tr("Join cancelled", "参加を中止しました")));
        }
        let stop = stop.clone();
        let callback = Closure::wrap(Box::new(move || stop.cancel()) as Box<dyn FnMut()>);
        signal
            .add_event_listener_with_callback("abort", callback.as_ref().unchecked_ref())
            .map_err(|_| {
                js(tr(
                    "Could not register the cancellation listener",
                    "中止通知を登録できません",
                ))
            })?;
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
        rich: protocol::RichInput,
    },
    Avatar(Option<String>),
    Retract(String),
    Enter(TopicId),
    Create(String, bool),
    ReloadHistory,
    Manage(TopicId, Option<String>),
    RoomPref(TopicId, String, Option<String>),
    Moderate(TopicId, String, String),
    SetPortableTrip(TopicId, Option<protocol::PortableTrip>),
    Leave,
}

enum Command {
    Action(Action, oneshot::Sender<Result<()>>),
    Image(String, blob::Kind, oneshot::Sender<Result<String>>),
}

#[wasm_bindgen]
pub struct Guest {
    commands: mpsc::Sender<Command>,
    resume: watch::Sender<()>,
    stop: CancellationToken,
    finished: watch::Receiver<Option<Result<(), String>>>,
}

impl Guest {
    fn enqueue(&self, command: Command) -> Result<(), JsError> {
        if self.stop.is_cancelled() {
            return Err(js(tr("You have already left", "退出済みです")));
        }
        self.commands.try_send(command).map_err(|e| match e {
            mpsc::error::TrySendError::Closed(_) => js(tr("You have already left", "退出済みです")),
            mpsc::error::TrySendError::Full(_) => js(tr(
                "Sending. Please wait a moment.",
                "送信中です。しばらくお待ちください",
            )),
        })
    }

    async fn command(&self, action: Action) -> Result<(), JsError> {
        let (ack, reply) = oneshot::channel();
        self.enqueue(Command::Action(action, ack))?;
        reply
            .await
            .map_err(|_| js(tr("Connection closed", "接続が終了しました")))?
            .map_err(app_error)
    }

    async fn send_post(
        &self,
        text: String,
        handle: Option<String>,
        trip: Option<bool>,
        rich: protocol::RichInput,
    ) -> Result<(), JsError> {
        if text.len() > 1024 {
            return Err(js(tr(
                "Posts must be at most 1,024 bytes",
                "本文は1024バイト以内で入力してください",
            )));
        }
        let trip = trip.unwrap_or(false);
        if handle.as_deref().is_some_and(|name| !valid_handle(name)) || (trip && handle.is_none()) {
            return Err(js(tr(
                "Enter a valid posting name",
                "有効な投稿名を指定してください",
            )));
        }
        self.command(Action::Send {
            text,
            handle,
            trip,
            rich,
        })
        .await
    }

    async fn attachment(&self, id: String, kind: blob::Kind) -> Result<String, JsError> {
        if !is_hex(&id, 64) {
            return Err(js(tr("Invalid post ID", "不正な発言IDです")));
        }
        let (ack, reply) = oneshot::channel();
        self.enqueue(Command::Image(id, kind, ack))?;
        reply
            .await
            .map_err(|_| js(tr("Connection closed", "接続が終了しました")))?
            .map_err(app_error)
    }
}

#[wasm_bindgen]
impl Guest {
    pub async fn enter(&self, id: String) -> Result<(), JsError> {
        let topic = room_topic(&id).ok_or_else(|| js(tr("Invalid room ID", "部屋IDが不正です")))?;
        self.command(Action::Enter(topic)).await
    }

    pub async fn create(&self, name: String, history: bool) -> Result<(), JsError> {
        self.command(Action::Create(name, history)).await
    }

    pub async fn leave_room(&self) -> Result<(), JsError> {
        self.command(Action::Leave).await
    }

    pub async fn reload_history(&self) -> Result<(), JsError> {
        self.command(Action::ReloadHistory).await
    }

    /// Coalesce lifecycle notifications instead of queuing commands behind a slow network.
    pub fn resume(&self) {
        self.resume.send_replace(());
    }

    pub async fn send(
        &self,
        text: String,
        handle: Option<String>,
        trip: Option<bool>,
    ) -> Result<(), JsError> {
        self.send_post(text, handle, trip, protocol::RichInput::default())
            .await
    }

    pub async fn send_rich(
        &self,
        text: String,
        handle: Option<String>,
        trip: Option<bool>,
        rich_json: &str,
    ) -> Result<(), JsError> {
        if rich_json.len() > protocol::MAX_IMAGE_BYTES.div_ceil(3) * 4 + protocol::FRAME {
            return Err(js(tr("The post is too large.", "投稿が大きすぎます")));
        }
        let rich = serde_json::from_str(rich_json).map_err(js)?;
        self.send_post(text, handle, trip, rich).await
    }

    pub async fn avatar(&self, upload: Option<String>) -> Result<(), JsError> {
        let image = upload
            .map(|json| {
                if json.len() > protocol::MAX_IMAGE_BYTES.div_ceil(3) * 4 + protocol::FRAME {
                    return Err(app_error(protocol::Validation::Image.into()));
                }
                let upload = serde_json::from_str(&json).map_err(js)?;
                profile::normalize(&upload).map_err(app_error)
            })
            .transpose()?;
        self.command(Action::Avatar(image)).await
    }

    pub async fn image(&self, id: String) -> Result<String, JsError> {
        self.attachment(id, blob::Kind::Original).await
    }

    pub async fn thumbnail(&self, id: String) -> Result<String, JsError> {
        self.attachment(id, blob::Kind::Thumbnail).await
    }

    pub async fn set_portable_trip(
        &self,
        room_id: &str,
        code: Option<String>,
    ) -> Result<(), JsError> {
        let topic =
            room_topic(room_id).ok_or_else(|| js(tr("Invalid room ID", "部屋IDが不正です")))?;
        let trip = code
            .map(|code| protocol::PortableTrip::parse(&code))
            .transpose()
            .map_err(|_| js(tr("Invalid recovery code", "復元コードが正しくありません")))?;
        self.command(Action::SetPortableTrip(topic, trip)).await
    }

    pub async fn retract(&self, id: String) -> Result<(), JsError> {
        if !is_hex(&id, 64) {
            return Err(js(tr("Invalid post ID", "不正な発言IDです")));
        }
        self.command(Action::Retract(id)).await
    }

    pub async fn moderate(
        &self,
        room_id: String,
        action: String,
        value: String,
    ) -> Result<(), JsError> {
        let topic =
            room_topic(&room_id).ok_or_else(|| js(tr("Invalid room ID", "部屋IDが不正です")))?;
        self.command(Action::Moderate(topic, action, value)).await
    }

    pub async fn room_pref(
        &self,
        id: String,
        action: String,
        value: Option<String>,
    ) -> Result<(), JsError> {
        let topic = room_topic(&id).ok_or_else(|| js(tr("Invalid room ID", "部屋IDが不正です")))?;
        self.command(Action::RoomPref(topic, action, value)).await
    }

    pub async fn rename_room(&self, id: String, name: String) -> Result<(), JsError> {
        let topic = room_topic(&id).ok_or_else(|| js(tr("Invalid room ID", "部屋IDが不正です")))?;
        self.command(Action::Manage(topic, Some(name))).await
    }

    pub async fn close_room(&self, id: String) -> Result<(), JsError> {
        let topic = room_topic(&id).ok_or_else(|| js(tr("Invalid room ID", "部屋IDが不正です")))?;
        self.command(Action::Manage(topic, None)).await
    }

    pub async fn close(&self) -> Result<(), JsError> {
        self.stop.cancel();
        let mut finished = self.finished.clone();
        let result = finished.wait_for(Option::is_some).await.map_err(|_| {
            js(tr(
                "Could not receive the shutdown notification",
                "終了通知を受信できません",
            ))
        })?;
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
pub async fn join_public(
    on_update: Function,
    signal: Option<AbortSignal>,
) -> Result<Guest, JsError> {
    start(Entry::Public, on_update, signal).await
}

#[wasm_bindgen]
pub async fn join_lobby(
    json: String,
    on_update: Function,
    signal: Option<AbortSignal>,
) -> Result<Guest, JsError> {
    let bootstrap = Bootstrap::lobby(&json).map_err(app_error)?;
    start(Entry::JoinLobby(bootstrap), on_update, signal).await
}

#[wasm_bindgen]
pub async fn host_lobby(
    json: String,
    host_seed_hex: String,
    on_update: Function,
    signal: Option<AbortSignal>,
) -> Result<Guest, JsError> {
    let (bootstrap, key) = Bootstrap::owned(&json, &host_seed_hex).map_err(app_error)?;
    start(Entry::HostLobby(bootstrap, key), on_update, signal).await
}

#[wasm_bindgen]
pub async fn join(
    json: String,
    on_update: Function,
    signal: Option<AbortSignal>,
) -> Result<Guest, JsError> {
    let invite = Invite::parse(&json).map_err(app_error)?;
    start(Entry::Room(invite), on_update, signal).await
}

async fn start(
    entry: Entry,
    on_update: Function,
    signal: Option<AbortSignal>,
) -> Result<Guest, JsError> {
    let window = web_sys::window().ok_or_else(|| {
        js(tr(
            "Open this page in a browser",
            "ブラウザーで開いてください",
        ))
    })?;
    if !window.is_secure_context() {
        return Err(js(tr(
            "Open this page using HTTPS",
            "HTTPSで開いてください",
        )));
    }
    if !window.navigator().on_line() {
        return Err(js(tr("You are offline", "ネットワークに接続していません")));
    }
    let stop = CancellationToken::new();
    let listener = signal.map(|s| AbortListener::new(s, &stop)).transpose()?;
    let mut router: Option<Router> = None;
    let lobby = !matches!(entry, Entry::Room(_));
    let hosting = matches!(entry, Entry::HostLobby(..) | Entry::Public);
    let language = JAPANESE.with(|lang| lang.subscribe());
    let connecting = Session::connect(entry, &mut router, &on_update);
    let connected = tokio::select! {
        biased;
        _ = stop.cancelled() => Err(anyhow!(tr("Join cancelled", "参加を中止しました"))),
        result = time::timeout(Duration::from_secs(30), connecting) => {
            result.unwrap_or_else(|_| Err(anyhow!(if hosting {
                tr("Could not reach the invitation relay. Check your network connection.", "招待用リレーに接続できません。ネットワークを確認してください")
            } else if lobby {
                tr("Could not reach the veranda. Check that the inviter is online.", "縁側に接続できません。招待元がオンラインか確認してください")
            } else {
                tr("Could not reach the room. Check that the inviter is still in the room.", "部屋に接続できません。招待元が同じ部屋にいるか確認してください")
            })))
        }
    };
    let mut session = match connected {
        Ok(session) => session,
        Err(err) => {
            if let Some(router) = router {
                router.shutdown().await.map_err(js)?;
            }
            return Err(app_error(err));
        }
    };
    let router = router.expect("connected session has a router");
    let (commands, input) = mpsc::channel(8);
    let (resume, resumed) = watch::channel(());
    let (complete, finished) = watch::channel(None);
    let guest = Guest {
        commands,
        resume,
        stop: stop.clone(),
        finished,
    };
    spawn_local(async move {
        let serving = tokio::select! {
            biased;
            _ = stop.cancelled() => Ok(()),
            result = session.serve(input, language, &on_update, router.endpoint(), resumed) => result,
        };
        stop.cancel();
        drop(session);
        drop(listener);
        let shutdown = router.shutdown().await.map_err(anyhow::Error::from);
        let retryable = serving.is_err() && shutdown.is_ok();
        let status_result = shutdown.as_ref().and(serving.as_ref());
        let status = status_result.map_or_else(
            |err| {
                format!(
                    "{}: {}",
                    tr("Connection closed", "接続が終了しました"),
                    diagnostic(err)
                )
            },
            |_| tr("You have left", "退出しました").into(),
        );
        let snapshot = serde_json::json!({"status": status, "closed": true, "retryable": retryable, "connected": false, "ready": false, "publicInvite": null, "room": null, "currentRoom": null, "rooms": [], "hiddenRooms": [], "messages": []});
        let _ = notify(&on_update, &snapshot.to_string());
        // A serving error does not mean the endpoint failed to shut down. Retain the
        // host lock only if shutdown itself could not be confirmed.
        complete.send_replace(Some(shutdown.map_err(|err| diagnostic(&err))));
    });
    Ok(guest)
}

fn notify(callback: &Function, json: &str) -> Result<()> {
    callback
        .call1(&JsValue::UNDEFINED, &JsValue::from_str(json))
        .map_err(|_| anyhow!(tr("Could not update the screen", "画面を更新できません")))?;
    Ok(())
}

#[cfg(test)]
mod tests;
