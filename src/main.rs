mod blob;
mod cli_peer;
mod config;
mod history;
mod image_metadata;
mod lobby_wire;
mod model;
mod moderation;
mod network;
mod presence;
mod profile;
mod protocol;
mod public_lobby;
mod reconcile;
mod rendezvous;
mod scope;
mod sync_rooms;
mod thumbnail;
mod trip_search;

use std::{
    collections::VecDeque,
    io::{IsTerminal, Read, Write},
    path::PathBuf,
    time::Duration,
};

use anyhow::{Context, Result};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

#[derive(Parser)]
#[command(
    name = "engawa",
    version,
    about = "Engawa — peer-to-peer chat for your editor and browser"
)]
struct Cli {
    /// Read this TOML file or directory instead of the user configuration.
    #[arg(long, global = true, env = "ENGAWA_CONFIG")]
    config: Option<PathBuf>,
    /// Local profile directory. Use separate directories for independent peers.
    #[arg(long, global = true, env = "ENGAWA_DATA_DIR")]
    data_dir: Option<PathBuf>,
    /// Select public explicitly, or require a configured private veranda.
    #[arg(long, global = true, value_enum)]
    veranda: Option<VerandaSelection>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum VerandaSelection {
    Public,
    Private,
}

#[derive(Subcommand)]
enum Command {
    /// Run the foreground session used by rooms/read/send/watch. Ctrl-C stops it.
    Peer,
    #[command(flatten)]
    Chat(cli_peer::Chat),
    /// Open the dashboard in the default browser (also the default command).
    Web,
    /// Manage a friends-only veranda.
    Veranda {
        #[command(subcommand)]
        command: VerandaCommand,
    },
    /// Manage a portable trip identity.
    Trip {
        #[command(subcommand)]
        command: TripCommand,
    },
    /// Install the latest Engawa release without prompting.
    SelfUpdate {
        /// Check for a newer release without installing it.
        #[arg(long)]
        check: bool,
    },
    /// Editor integration: print {url,token} to stdout and stop on stdin EOF.
    Serve {
        #[arg(long, required = true)]
        stdio: bool,
    },
}

#[derive(Subcommand)]
enum VerandaCommand {
    /// Generate a TOML section with a fresh bearer key. Keep it private.
    New {
        name: String,
        /// Create a new config file instead of printing the secret to stdout.
        #[arg(long)]
        out: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum TripCommand {
    /// Generate a recovery code in a new private file. Never prints the code.
    New {
        #[arg(long)]
        out: PathBuf,
    },
    /// Find new local trip identities whose displayed mark contains a substring.
    Find(trip_search::Find),
}

fn write_trip_file(path: &std::path::Path, trip: &protocol::PortableTrip) -> Result<()> {
    let mut phrase = trip.phrase();
    phrase.push('\n');
    config::private_file::write(path, &phrase)
}

enum RequestJob {
    Editor {
        op: String,
        data: Value,
        reply: oneshot::Sender<Result<Value>>,
    },
    Peer {
        op: cli_peer::Operation,
        reply: oneshot::Sender<Result<cli_peer::Reply>>,
    },
    WatchCurrent {
        reply: oneshot::Sender<()>,
    },
}

// Base64 expansion plus bounded room/message metadata.
const MAX_IMAGE_JSON: usize = protocol::MAX_IMAGE_BYTES.div_ceil(3) * 4 + 32 * 1024;

enum ImageReply {
    Editor(oneshot::Sender<Result<Value>>),
    Peer(oneshot::Sender<Result<cli_peer::Reply>>),
}

impl ImageReply {
    fn send(self, result: Result<Value>) {
        match self {
            Self::Editor(reply) => {
                let _ = reply.send(result);
            }
            Self::Peer(reply) => {
                let _ = reply.send(
                    result
                        .map(cli_peer::Reply::one)
                        .map_err(|e| config::Language::En.localize(e)),
                );
            }
        }
    }

    fn is_closed(&self) -> bool {
        match self {
            Self::Editor(reply) => reply.is_closed(),
            Self::Peer(reply) => reply.is_closed(),
        }
    }
}

type ImageTransfer = (blob::BlobKey, ImageReply, Result<Vec<u8>>);

fn queue_image(
    request: Result<model::ImageRequest>,
    reply: ImageReply,
    online: bool,
    fetches: &mpsc::Sender<network::Fetch>,
    transfers: &mut tokio::task::JoinSet<ImageTransfer>,
) {
    let (key, author) = match request {
        Ok(model::ImageRequest::Ready(image)) => {
            reply.send(serde_json::to_value(image).map_err(Into::into));
            return;
        }
        Ok(model::ImageRequest::Fetch(key)) => (key, None),
        Ok(model::ImageRequest::FetchThumbnail(key, author)) => (key, Some(author)),
        Err(error) => {
            reply.send(Err(error));
            return;
        }
    };
    if !online || transfers.len() >= 2 {
        reply.send(Err(anyhow::anyhow!("image transfer unavailable or busy")));
        return;
    }
    let (send, receive) = oneshot::channel();
    if fetches
        .try_send(network::Fetch {
            key: key.clone(),
            author,
            reply: send,
        })
        .is_err()
    {
        reply.send(Err(anyhow::anyhow!("image transfer unavailable or busy")));
        return;
    }
    transfers.spawn(async move {
        let result = receive
            .await
            .context("image transfer stopped")
            .and_then(|result| result);
        (key, reply, result)
    });
}

#[derive(Clone)]
struct Api {
    language: config::Language,
    jobs: mpsc::Sender<RequestJob>,
    authorization: std::sync::Arc<str>,
    image_slots: std::sync::Arc<tokio::sync::Semaphore>,
    thumbnail_slots: std::sync::Arc<tokio::sync::Semaphore>,
}

async fn auth(State(api): State<Api>, request: Request, next: Next) -> Response {
    if request
        .headers()
        .get(header::AUTHORIZATION)
        .map(|h| h.as_bytes())
        != Some(api.authorization.as_bytes())
    {
        return (
            StatusCode::UNAUTHORIZED,
            api.language.text(
                "Local session token required.",
                "ローカルセッションの認証情報が必要です。",
            ),
        )
            .into_response();
    }
    // Bound the large body before the JSON extractor buffers it, without
    // delaying state, room changes or moderation during downloads.
    let slots = match request.uri().path() {
        "/api/send" | "/api/image" | "/api/avatar" => Some(api.image_slots),
        "/api/thumbnail" => Some(api.thumbnail_slots),
        _ => None,
    };
    let _image_slot = if let Some(slots) = slots {
        match slots.try_acquire_owned() {
            Ok(permit) => Some(permit),
            Err(_) => {
                return (
                    StatusCode::TOO_MANY_REQUESTS,
                    "Image transfer unavailable or busy",
                )
                    .into_response();
            }
        }
    } else {
        None
    };
    next.run(request).await
}

async fn no_store(request: Request, next: Next) -> Response {
    let mut res = next.run(request).await;
    let headers = res.headers_mut();
    headers.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    headers.insert(header::REFERRER_POLICY, "no-referrer".parse().unwrap());
    headers.insert(header::CONTENT_SECURITY_POLICY, "default-src 'none'; img-src 'self' blob:; script-src 'self'; style-src 'self' 'unsafe-inline'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'".parse().unwrap());
    res
}

fn dashboard(language: config::Language) -> Html<axum::body::Bytes> {
    let (prefix, body) = include_str!("../site/index.html")
        .split_once("<head>")
        .expect("dashboard has a head");
    let language = language.text("en", "ja");
    Html(
        format!("{prefix}<head>\n  <meta name=\"engawa-native\" content=\"{language}\">{body}")
            .into(),
    )
}

fn browser_launch_failed(
    mut output: impl Write,
    terminal: bool,
    language: config::Language,
    address: &str,
) -> std::io::Result<()> {
    if terminal {
        let hint = language.text(
            "Could not launch the browser. Open this private session URL yourself; do not share it:",
            "ブラウザーを起動できません。このセッション専用の URL を手動で開いてください。共有しないでください：",
        );
        writeln!(output, "{hint} {address}")
    } else {
        writeln!(
            output,
            "{}",
            language.text(
                "Could not launch the browser. Run engawa web in a terminal for the private session URL.",
                "ブラウザーを起動できません。端末で engawa web を実行するとセッション専用の URL を確認できます。",
            )
        )
    }
}

type ApiError = (StatusCode, String);

async fn ask(api: Api, op: String, data: Value) -> Result<Value, ApiError> {
    let (reply, result) = oneshot::channel();
    let stopped = || {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            api.language
                .text(
                    "Local chat worker unavailable.",
                    "ローカルのチャットに接続できません。",
                )
                .to_owned(),
        )
    };
    api.jobs
        .send(RequestJob::Editor { op, data, reply })
        .await
        .map_err(|_| stopped())?;
    result.await.map_err(|_| stopped())?.map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            api.language.localize(e).to_string(),
        )
    })
}

async fn state(State(api): State<Api>) -> Result<Json<Value>, ApiError> {
    ask(api, "state".into(), Value::Null).await.map(Json)
}

async fn send(State(api): State<Api>, Json(data): Json<Value>) -> Result<StatusCode, ApiError> {
    ask(api, "send".into(), data).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn avatar(State(api): State<Api>, Json(data): Json<Value>) -> Result<StatusCode, ApiError> {
    ask(api, "avatar".into(), data).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn image(State(api): State<Api>, Json(data): Json<Value>) -> Result<Json<Value>, ApiError> {
    ask(api, "image".into(), data).await.map(Json)
}

async fn thumbnail(
    State(api): State<Api>,
    Json(data): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    ask(api, "thumbnail".into(), data).await.map(Json)
}

async fn action(
    State(api): State<Api>,
    Path(op): Path<String>,
    Json(data): Json<Value>,
) -> Result<StatusCode, ApiError> {
    if !matches!(
        op.as_str(),
        "rooms" | "join" | "leave" | "retract" | "rename" | "close" | "moderate" | "room-pref"
    ) {
        return Err((
            StatusCode::NOT_FOUND,
            api.language
                .text("Unknown action.", "不明な操作です。")
                .into(),
        ));
    }
    ask(api, op, data).await?;
    Ok(StatusCode::NO_CONTENT)
}

fn invite_base(value: &str) -> Result<String> {
    let url = url::Url::parse(value).context("invalid invite_base (ENGAWA_INVITE_BASE)")?;
    let loopback = match url.host() {
        Some(url::Host::Domain(host)) => host == "localhost",
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    anyhow::ensure!(
        (url.scheme() == "https" || (url.scheme() == "http" && loopback))
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.port() != Some(0)
            && url.query().is_none()
            && url.fragment().is_none(),
        "invite_base (ENGAWA_INVITE_BASE) requires a clean HTTPS URL (HTTP allowed only on loopback)"
    );
    Ok(url.into())
}

fn enqueue_background(pending: &mut VecDeque<network::Cmd>, batch: Vec<network::Cmd>) {
    use network::Cmd;
    for cmd in batch {
        // A history burst can drop packets, not the subscription change that stops stale presence.
        if matches!(cmd, Cmd::SyncRooms(_)) {
            // A complete newer desired set supersedes queued snapshots. Dropped
            // history pages reconcile again on the next room handshake.
            pending.retain(|old| !matches!(old, Cmd::SyncRooms(_)));
        } else if !matches!(cmd, Cmd::Update(_) | Cmd::Leave) && pending.len() >= 2048 {
            continue;
        }
        pending.push_back(cmd);
    }
}

async fn worker(
    mut model: model::Model,
    invite_base: String,
    mut jobs: mpsc::Receiver<RequestJob>,
    commands: mpsc::Sender<network::Cmd>,
    mut events: mpsc::Receiver<network::Event>,
    mut lookups: mpsc::Receiver<blob::Lookup>,
    fetches: mpsc::Sender<network::Fetch>,
) {
    // Drain replies and incoming events even when a history burst fills both network channels.
    let mut pending = VecDeque::new();
    let mut dispatch = model::DispatchPolicy::default();
    let mut ticks = tokio::time::interval(Duration::from_secs(10));
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // A different process can edit the same profile even while this peer is idle.
    let mut pref_ticks = tokio::time::interval(Duration::from_millis(500));
    pref_ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut online = true;
    let mut failure = None;
    let mut transfers = tokio::task::JoinSet::<ImageTransfer>::new();
    let mut thumbnails = tokio::task::JoinSet::<ImageTransfer>::new();
    loop {
        if model.take_pref_leave() && online {
            pending.push_back(network::Cmd::Leave);
        }
        if let Some(id) = model.cancel_queued_room.take() {
            dispatch.cancel_room(&id, &mut pending);
        }
        tokio::select! {
            Some(blob::Lookup { key, kind, reply }) = lookups.recv() => {
                if !reply.is_closed() {
                    let _ = reply.send(model.share_image(&key, kind).ok().flatten());
                }
            }
            Some(Ok((key, reply, result))) = transfers.join_next(), if !transfers.is_empty() => {
                if !reply.is_closed() {
                    reply.send(result.and_then(|bytes| model.finish_image(&key, &bytes)));
                }
            }
            Some(Ok((key, reply, result))) = thumbnails.join_next(), if !thumbnails.is_empty() => {
                if !reply.is_closed() {
                    reply.send(result.and_then(|bytes| model.finish_thumbnail(&key, &bytes)));
                }
            }
            _ = pref_ticks.tick() => {
                if let Err(error) = model.sync_room_block() {
                    model.close_watches();
                    eprintln!("engawa: could not check current room preference: {error}");
                }
                if online {
                    match model.sync_background_blocks() {
                        Ok((removed, batch)) => {
                            for id in removed {
                                dispatch.cancel_room(&id, &mut pending);
                            }
                            enqueue_background(&mut pending, batch);
                        }
                        Err(error) => eprintln!("engawa: could not check background room preferences: {error}"),
                    }
                }
            }
            permit = commands.reserve(), if online && !pending.is_empty() => match permit {
                Ok(p) => {
                    let mut cmd = pending.pop_front().unwrap();
                    match dispatch.permits(&model, &mut cmd) {
                        Ok(true) => p.send(cmd),
                        Ok(false) => {}
                        Err(error) => eprintln!("engawa: could not check outgoing room policy: {error}"),
                    }
                }
                Err(_) => { online = false; pending.clear(); }
            },
            event = events.recv(), if failure.is_none() => match event {
                Some(event) => if let Ok(batch) = model.event(event) && online {
                    enqueue_background(&mut pending, batch);
                },
                None => {
                    online = false;
                    pending.clear();
                    model.close_watches();
                    failure = Some(model.language.text("P2P disconnected; restart engawa to reconnect.", "P2P 接続が切れました。engawa を再起動してください。"));
                }
            },
            _ = ticks.tick() => if let Ok(batch) = model.tick() && online {
                enqueue_background(&mut pending, batch);
            },
            job = jobs.recv() => {
                let Some(job) = job else { break };
                let (op, data, reply) = match job {
                    RequestJob::Editor { op, data, reply } => (op, data, reply),
                    RequestJob::WatchCurrent { reply } => {
                        if model.sync_policy().is_err() { model.close_watches(); }
                        let _ = reply.send(());
                        continue;
                    }
                    RequestJob::Peer { op, reply } => {
                        if let cli_peer::Operation::Image { room, id } = op {
                            let active = online && !commands.is_closed();
                            if active && pending.len() > 2048 {
                                ImageReply::Peer(reply).send(Err(anyhow::anyhow!("network unavailable or busy")));
                                continue;
                            }
                            let request = if active {
                                model.peer_image_request(&room, &id, &mut pending)
                            } else {
                                model.peer_image_request(&room, &id, &mut VecDeque::new())
                            };
                            queue_image(request, ImageReply::Peer(reply), active, &fetches, &mut transfers);
                            continue;
                        }
                        let prefs = matches!(op, cli_peer::Operation::Rooms { .. } | cli_peer::Operation::RoomPref { .. });
                        let offline = !online || commands.is_closed();
                        let result = if offline && (prefs || matches!(op, cli_peer::Operation::Moderate { .. })) {
                            model.peer_command(op, &mut VecDeque::new())
                        } else if offline || (!prefs && pending.len() > 2048) {
                            Err(anyhow::anyhow!("network unavailable or busy"))
                        } else {
                            model.peer_command(op, &mut pending)
                        };
                        let _ = reply.send(result.map_err(|e| config::Language::En.localize(e)));
                        continue;
                    }
                };
                let result = if op == "state" {
                    model.state().map(|mut state| {
                        let network_online = online && !commands.is_closed();
                        state["invite_base"] = json!(invite_base);
                        state["network_online"] = json!(network_online);
                        if !network_online {
                            state["invite"] = Value::Null;
                            state["lobby_invite"] = Value::Null;
                        }
                        if let Some(error) = failure { state["status"] = json!(error); }
                        state
                    })
                } else if op == "image" {
                    queue_image(model.image_request(&data), ImageReply::Editor(reply), online && !commands.is_closed(), &fetches, &mut transfers);
                    continue;
                } else if op == "thumbnail" {
                    queue_image(model.thumbnail_request(&data), ImageReply::Editor(reply), online && !commands.is_closed(), &fetches, &mut thumbnails);
                    continue;
                } else if op == "avatar" {
                    model.action(&op, data).map(|batch| {
                        if online && !commands.is_closed() { enqueue_background(&mut pending, batch); }
                        Value::Null
                    })
                } else if matches!(op.as_str(), "moderate" | "room-pref") || ((!online || commands.is_closed()) && matches!(op.as_str(), "rename" | "close" | "join" | "leave")) {
                    model.action(&op, data).map(|batch| {
                        if online && !commands.is_closed() { pending.extend(batch); }
                        Value::Null
                    })
                } else if !online || commands.is_closed() || pending.len() > 2048 {
                    Err(anyhow::anyhow!(model.language.text("Network unavailable or busy.", "ネットワークが利用できないか混雑しています。")))
                } else {
                    model.action(&op, data).map(|batch| { pending.extend(batch); Value::Null })
                };
                let _ = reply.send(result);
            }
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    if let Some(Command::Trip {
        command: TripCommand::New { out },
    }) = cli.command
    {
        return write_trip_file(&out, &protocol::PortableTrip::generate()?);
    }
    if let Some(Command::Veranda {
        command: VerandaCommand::New { name, out },
    }) = cli.command
    {
        let snippet = config::Veranda::generate(name)?;
        if let Some(path) = out {
            config::private_file::write(&path, &snippet)?;
            eprintln!("Created private veranda config: {}", path.display());
        } else {
            print!("{snippet}");
        }
        return Ok(());
    }
    // iroh selects its own ring provider. Use aws-lc-rs for the process-wide
    // default so clients such as Nostr and kaishin support post-quantum key exchange.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let update =
        kaishin::KaishinOptions::new("yukimemi", "engawa", "engawa", env!("CARGO_PKG_VERSION"))
            .crate_name(env!("CARGO_PKG_NAME"));
    if let Some(Command::SelfUpdate { check }) = cli.command {
        return kaishin::run_self_update(
            &update,
            kaishin::UpdateOptions::new()
                .yes(true)
                .non_interactive(true)
                .check_only(check),
        )
        .await;
    }
    let mut config = config::Config::load(cli.config.as_deref())?;
    match cli.veranda {
        Some(VerandaSelection::Public) => config.veranda = None,
        Some(VerandaSelection::Private) => anyhow::ensure!(
            config.veranda.is_some(),
            "--veranda private requires a [veranda] configuration; refusing to use public"
        ),
        None => {}
    }
    let (scope, veranda_name) = match config.veranda {
        Some(veranda) => {
            let (scope, name) = veranda.into_scope()?;
            (scope, Some(name))
        }
        None => (scope::Scope::Public, None),
    };
    if let Some(Command::Trip {
        command: TripCommand::Find(find),
    }) = cli.command
    {
        return find.run(&scope, std::io::stdout().lock());
    }
    let invite_base = match std::env::var("ENGAWA_INVITE_BASE") {
        Ok(value) => invite_base(&value)?,
        Err(std::env::VarError::NotPresent) => invite_base(&config.invite_base)?,
        Err(e) => return Err(e).context("invalid ENGAWA_INVITE_BASE"),
    };
    let stdio = matches!(cli.command, Some(Command::Serve { stdio: true }));
    let language = match stdio.then(|| std::env::var_os("ENGAWA_LANGUAGE")).flatten() {
        Some(value) => match value.to_str() {
            Some("en") => config::Language::En,
            Some("ja") => config::Language::Ja,
            _ => anyhow::bail!("ENGAWA_LANGUAGE must be en or ja"),
        },
        None if matches!(cli.command, Some(Command::Peer | Command::Chat(_))) => {
            config::Language::En
        }
        None => config.language,
    };
    let dir = cli
        .data_dir
        .or(config.data_dir)
        .or_else(|| dirs::data_local_dir().map(|p| p.join("engawa")))
        .context("no profile directory; specify --data-dir")?;
    let identity = config.identity.map(|i| i.resolve(&scope)).transpose()?;
    let (dir, session) = if matches!(cli.command, Some(Command::Peer | Command::Chat(_))) {
        let chat_dir = dir.join("cli");
        let profile = cli_peer::Profile::new(
            &chat_dir,
            &scope,
            veranda_name.as_deref(),
            identity.as_ref(),
            &config.favorites,
            config.history,
        )?;
        if let Some(Command::Chat(command)) = cli.command {
            return profile.run(command).await;
        }
        (chat_dir, Some(profile.listen().await?))
    } else {
        (dir, None)
    };
    let model = model::Model::open(
        &dir,
        config.favorites,
        scope.clone(),
        veranda_name,
        identity,
        config.history,
        language,
    )?;
    if session.is_none() && config.auto_update && std::env::var_os("ENGAWA_NO_AUTOUPDATE").is_none()
    {
        kaishin::Checker::new("engawa", update).spawn_auto_update();
    }
    let (jobs, requests) = mpsc::channel(32);
    // Leave backpressure in the model's policy-checked FIFO, not in the transport.
    let (commands, cmd_rx) = mpsc::channel(1);
    let (events, event_rx) = mpsc::channel(64);
    let (lookup, lookup_rx) = mpsc::channel(4);
    // Two original and two preview transfers can progress independently.
    let (fetches, fetch_rx) = mpsc::channel(4);
    let network_task = tokio::spawn(async move {
        if let Err(e) = network::run(cmd_rx, events, scope, language, lookup, fetch_rx).await {
            eprintln!(
                "engawa: network unavailable: {:#}",
                config::Language::En.localize(e)
            );
        }
    });
    let model_task = tokio::spawn(worker(
        model,
        invite_base,
        requests,
        commands,
        event_rx,
        lookup_rx,
        fetches,
    ));
    if let Some(session) = session {
        session.serve(jobs).await?;
        model_task.await?;
        let _ = tokio::time::timeout(Duration::from_secs(2), network_task).await;
        return Ok(());
    }
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    let url = format!("http://{}", listener.local_addr()?);
    let token = uuid::Uuid::new_v4().simple().to_string();
    let api = Api {
        language,
        jobs,
        authorization: format!("Bearer {token}").into(),
        image_slots: std::sync::Arc::new(tokio::sync::Semaphore::new(4)),
        thumbnail_slots: std::sync::Arc::new(tokio::sync::Semaphore::new(2)),
    };
    let dashboard = dashboard(language);
    let mut app = Router::new()
        .route("/api/state", get(state))
        .route(
            "/api/{op}",
            post(action).layer(DefaultBodyLimit::max(32 * 1024)),
        )
        .route(
            "/api/image",
            post(image).layer(DefaultBodyLimit::max(32 * 1024)),
        )
        .route(
            "/api/thumbnail",
            post(thumbnail).layer(DefaultBodyLimit::max(32 * 1024)),
        )
        .route(
            "/api/send",
            post(send).layer(DefaultBodyLimit::max(MAX_IMAGE_JSON)),
        )
        .route(
            "/api/avatar",
            post(avatar).layer(DefaultBodyLimit::max(MAX_IMAGE_JSON)),
        )
        .route_layer(middleware::from_fn_with_state(api.clone(), auth))
        .route("/", get(move || std::future::ready(dashboard.clone())));
    const JAVASCRIPT: &str = "text/javascript; charset=utf-8";
    for (path, content_type, source) in [
        ("/app.js", JAVASCRIPT, include_str!("../site/app.js")),
        (
            "/language.js",
            JAVASCRIPT,
            include_str!("../site/language.js"),
        ),
        ("/native.js", JAVASCRIPT, include_str!("../site/native.js")),
        (
            "/verandas.js",
            JAVASCRIPT,
            include_str!("../site/verandas.js"),
        ),
        (
            "/assets/conversation.css",
            "text/css; charset=utf-8",
            include_str!("../assets/conversation.css"),
        ),
        (
            "/assets/icon.svg",
            "image/svg+xml",
            include_str!("../assets/icon.svg"),
        ),
        (
            "/assets/logo.svg",
            "image/svg+xml",
            include_str!("../assets/logo.svg"),
        ),
    ] {
        app = app.route(
            path,
            get(move || std::future::ready(([(header::CONTENT_TYPE, content_type)], source))),
        );
    }
    let app = app.layer(middleware::from_fn(no_store)).with_state(api);
    let (stop_tx, mut stop_rx) = oneshot::channel();
    if stdio {
        println!("{}", json!({"url": url, "token": token}));
        std::io::stdout().flush()?;
        std::thread::spawn(move || {
            let mut byte = [0u8; 128];
            while let Ok(n) = std::io::stdin().read(&mut byte) {
                if n == 0 {
                    break;
                }
            }
            let _ = stop_tx.send(());
        });
    } else {
        let address = format!("{url}/#token={token}");
        if webbrowser::open(&address).is_err() {
            let stderr = std::io::stderr();
            browser_launch_failed(stderr.lock(), stderr.is_terminal(), language, &address)?;
        }
        eprintln!("Engawa is listening at {url}. Ctrl-C to leave.");
    }
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = &mut stop_rx, if stdio => {} }
        })
        .await?;
    model_task.await?;
    let _ = tokio::time::timeout(Duration::from_secs(2), network_task).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_dashboard_recovery_only_shows_the_token_in_a_terminal() {
        let url = "http://127.0.0.1:1234/#token=private-session";
        for terminal in [false, true] {
            let mut output = Vec::new();
            browser_launch_failed(&mut output, terminal, config::Language::En, url).unwrap();
            let output = String::from_utf8(output).unwrap();
            assert_eq!(output.contains(url), terminal);
            assert_eq!(output.contains("private-session"), terminal);
        }
    }

    #[test]
    fn portable_trip_requires_a_new_private_output_file() -> Result<()> {
        assert!(Cli::try_parse_from(["engawa", "trip", "new"]).is_err());
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("portable.trip");
        let trip = protocol::PortableTrip::generate()?;
        write_trip_file(&path, &trip)?;
        let text = std::fs::read_to_string(&path)?;
        assert!(protocol::PortableTrip::parse(&text).is_ok());
        assert!(write_trip_file(&path, &trip).is_err());
        assert!(std::fs::read_to_string(&path)? == text);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt, symlink};
            assert_eq!(std::fs::metadata(&path)?.permissions().mode() & 0o077, 0);
            let link = tmp.path().join("symlink");
            symlink(&path, &link)?;
            assert!(write_trip_file(&link, &trip).is_err());
            assert_eq!(std::fs::read_to_string(path)?, text);
        }
        Ok(())
    }

    #[test]
    fn dashboard_marks_native_mode_with_the_configured_language() {
        for (language, tag) in [(config::Language::En, "en"), (config::Language::Ja, "ja")] {
            let html = dashboard(language).0;
            let (head, _) = std::str::from_utf8(&html)
                .unwrap()
                .split_once("</head>")
                .unwrap();
            assert!(head.contains(&format!("<meta name=\"engawa-native\" content=\"{tag}\">")));
        }
    }
}
