use std::collections::VecDeque;

use futures_lite::{Stream, StreamExt, stream};
use iroh::{Endpoint, EndpointId, address_lookup::memory::MemoryLookup};
use tokio::sync::{mpsc, watch};

use crate::rendezvous;

pub(crate) enum Event {
    Peer(EndpointId),
    Available(bool),
}

/// The session polls both the rendezvous client and its updates. Dropping the
/// stream cancels discovery; an invitation-only session never starts a client.
pub(crate) fn events(
    endpoint: &Endpoint,
    routes: Option<MemoryLookup>,
    resume: Option<watch::Receiver<()>>,
) -> impl Stream<Item = Event> + use<> {
    let endpoint = endpoint.clone();
    stream::iter(routes).flat_map(move |routes| {
        let (send, mut recv) = mpsc::channel(16);
        let run = rendezvous::run(endpoint.clone(), send, resume.clone());
        let mut known = VecDeque::new();
        let updates = stream::poll_fn(move |cx| {
            recv.poll_recv(cx).map(|event| {
                event.map(|event| match event {
                    rendezvous::Update::Available(available) => Event::Available(available),
                    rendezvous::Update::Peer(addr) => {
                        let id = addr.id;
                        // Gossip accepts endpoint IDs only. Replace stale relay routes
                        // before joining and bound retained routes on a busy public lobby.
                        if routes.set_endpoint_info(addr).is_none() {
                            if known.len() == 128 {
                                routes.remove_endpoint_info(known.pop_front().expect("full cache"));
                            }
                            known.push_back(id);
                        }
                        Event::Peer(id)
                    }
                })
            })
        });
        stream::once_future(async move {
            run.await;
            Event::Available(false)
        })
        .or(updates)
    })
}

pub(crate) fn status(joined: bool, available: Option<bool>) -> &'static str {
    status_pair(joined, available).1
}

pub(crate) fn status_pair(joined: bool, available: Option<bool>) -> (&'static str, &'static str) {
    match (joined, available) {
        (true, Some(false)) => (
            "Connected to the public veranda. You can chat, but the search for new participants is paused; retrying.",
            "公開の縁側に接続中（会話はできます。新しい参加者の検索は一時停止中、再試行しています）",
        ),
        (true, _) => (
            "Connected to the public veranda.",
            "公開の縁側に接続しました",
        ),
        (false, Some(false)) => (
            "No peers connected. The search for new participants is paused; retrying. You can still join by invitation.",
            "接続中のピアはいません。新しい参加者の検索は一時停止中で、再試行しています（招待で参加できます）",
        ),
        (false, _) => (
            "No peers connected. Waiting for other participants.",
            "接続中のピアはいません。他の参加者を待っています",
        ),
    }
}
