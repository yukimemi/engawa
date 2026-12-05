//! Image bytes travel on demand over an independent iroh stream, not through room gossip.
use std::{collections::BTreeSet, time::Duration};

use anyhow::{Result, ensure};
use iroh::{
    Endpoint, EndpointId,
    endpoint::Connection,
    protocol::{AcceptError, ProtocolHandler},
};
use iroh_gossip::TopicId;
use n0_future::time;
use serde::{Deserialize, Serialize};
use tokio::sync::{Semaphore, mpsc, oneshot};

use crate::{
    protocol::{Image, digest, is_hex},
    scope::Scope,
    thumbnail::{MAX_THUMBNAIL_WIRE, Preview},
};

pub(crate) const ALPN: &[u8] = b"engawa/image/v1";
pub(crate) const THUMBNAIL_ALPN: &[u8] = b"engawa/thumbnail/v1";
const REQUEST: Duration = Duration::from_secs(5);
const BODY: Duration = Duration::from_secs(60);
const OVERALL: Duration = Duration::from_secs(90);
const MAX_REQUEST: usize = 1024;
const MAX_CANDIDATES: usize = 8;
const UPLOADS: usize = 4;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Kind {
    Original,
    Thumbnail,
}

impl Kind {
    fn alpn(self) -> &'static [u8] {
        match self {
            Self::Original => ALPN,
            Self::Thumbnail => THUMBNAIL_ALPN,
        }
    }

    fn request_domain(self) -> &'static str {
        match self {
            Self::Original => "engawa/v1/image-request-topic",
            Self::Thumbnail => "engawa/v1/thumbnail-request-topic",
        }
    }

    fn max_wire(self, key: &BlobKey) -> usize {
        match self {
            Self::Original => key.image.size,
            Self::Thumbnail => MAX_THUMBNAIL_WIRE,
        }
    }

    fn body_timeout(self) -> Duration {
        match self {
            Self::Original => BODY,
            Self::Thumbnail => Duration::from_secs(10),
        }
    }

    fn overall_timeout(self) -> Duration {
        match self {
            Self::Original => OVERALL,
            Self::Thumbnail => Duration::from_secs(20),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BlobKey {
    pub room: String,
    pub post: String,
    pub image: Image,
}

impl BlobKey {
    fn valid(&self) -> bool {
        is_hex(&self.room, 64) && is_hex(&self.post, 64) && self.image.valid()
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Request {
    key: BlobKey,
    requester: EndpointId,
    provider: EndpointId,
}

fn request_topic(scope: &Scope, kind: Kind) -> TopicId {
    TopicId::from_bytes(
        *digest(kind.request_domain(), &[scope.lobby_topic().as_bytes()]).as_bytes(),
    )
}

fn seal(scope: &Scope, request: &Request, kind: Kind) -> Result<Vec<u8>> {
    ensure!(request.key.valid(), "Invalid image descriptor");
    scope.seal_room(
        request_topic(scope, kind),
        serde_json::to_vec(request)?,
        request.requester,
        0,
    )
}

fn open(
    scope: &Scope,
    wire: &[u8],
    requester: EndpointId,
    provider: EndpointId,
    kind: Kind,
) -> Option<BlobKey> {
    let plaintext = scope.open_room(request_topic(scope, kind), wire)?;
    let request: Request = serde_json::from_slice(&plaintext).ok()?;
    (request.requester == requester && request.provider == provider && request.key.valid())
        .then_some(request.key)
}

pub(crate) struct Lookup {
    pub key: BlobKey,
    pub kind: Kind,
    pub reply: oneshot::Sender<Option<Vec<u8>>>,
}

#[derive(Debug)]
pub(crate) struct BlobHandler {
    scope: Scope,
    me: EndpointId,
    kind: Kind,
    lookup: mpsc::Sender<Lookup>,
    uploads: Semaphore,
}

impl BlobHandler {
    pub(crate) fn new(scope: Scope, me: EndpointId, lookup: mpsc::Sender<Lookup>) -> Self {
        Self::with_kind(scope, me, lookup, Kind::Original)
    }

    pub(crate) fn thumbnail(scope: Scope, me: EndpointId, lookup: mpsc::Sender<Lookup>) -> Self {
        Self::with_kind(scope, me, lookup, Kind::Thumbnail)
    }

    fn with_kind(scope: Scope, me: EndpointId, lookup: mpsc::Sender<Lookup>, kind: Kind) -> Self {
        Self {
            scope,
            me,
            kind,
            lookup,
            uploads: Semaphore::new(UPLOADS),
        }
    }

    async fn serve(&self, connection: &Connection) -> Result<()> {
        let _permit = self.uploads.try_acquire()?;
        let (mut tx, mut rx) = time::timeout(REQUEST, connection.accept_bi()).await??;
        let wire = time::timeout(REQUEST, rx.read_to_end(MAX_REQUEST)).await??;
        let bytes = if let Some(key) = open(
            &self.scope,
            &wire,
            connection.remote_id(),
            self.me,
            self.kind,
        ) {
            let (reply, result) = oneshot::channel();
            if self
                .lookup
                .try_send(Lookup {
                    key: key.clone(),
                    kind: self.kind,
                    reply,
                })
                .is_ok()
            {
                time::timeout(REQUEST, result)
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .flatten()
                    .filter(|bytes| match self.kind {
                        Kind::Original => key.image.matches(bytes),
                        Kind::Thumbnail => !bytes.is_empty() && bytes.len() <= MAX_THUMBNAIL_WIRE,
                    })
            } else {
                None
            }
        } else {
            None
        };
        time::timeout(self.kind.body_timeout(), async {
            if let Some(bytes) = bytes {
                tx.write_all(&[1]).await?;
                tx.write_all(&bytes).await?;
            } else {
                tx.write_all(&[0]).await?;
            }
            tx.finish()?;
            // `write_all` returns once bytes are buffered, not delivered.
            // Returning drops the connection and discards whatever the
            // peer has not acknowledged yet, so wait for delivery (or the
            // requester closing) within the same body budget. A lost
            // connection here means the requester is done either way.
            let _ = tx.stopped().await;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }
}

impl ProtocolHandler for BlobHandler {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        self.serve(&connection)
            .await
            .map_err(|e| AcceptError::from_boxed(e.into_boxed_dyn_error()))
    }
}

async fn fetch_one(
    endpoint: &Endpoint,
    scope: &Scope,
    key: &BlobKey,
    peer: EndpointId,
    kind: Kind,
) -> Result<Vec<u8>> {
    let wire = seal(
        scope,
        &Request {
            key: key.clone(),
            requester: endpoint.id(),
            provider: peer,
        },
        kind,
    )?;
    let connection = time::timeout(REQUEST, endpoint.connect(peer, kind.alpn())).await??;
    let mut recv = time::timeout(REQUEST, async {
        let (mut send, mut recv) = connection.open_bi().await?;
        send.write_all(&wire).await?;
        send.finish()?;
        let mut status = [0];
        recv.read_exact(&mut status).await?;
        ensure!(status == [1], "Image unavailable");
        Ok::<_, anyhow::Error>(recv)
    })
    .await??;
    let bytes = time::timeout(kind.body_timeout(), recv.read_to_end(kind.max_wire(key))).await??;
    connection.close(0u32.into(), b"");
    Ok(bytes)
}

pub(crate) async fn fetch(
    endpoint: &Endpoint,
    scope: &Scope,
    key: &BlobKey,
    candidates: Vec<EndpointId>,
) -> Result<Vec<u8>> {
    fetch_with(endpoint, scope, key, candidates, Kind::Original, |bytes| {
        key.image.matches(bytes)
    })
    .await
}

pub(crate) async fn fetch_thumbnail(
    endpoint: &Endpoint,
    scope: &Scope,
    key: &BlobKey,
    author: &str,
    candidates: Vec<EndpointId>,
) -> Result<Vec<u8>> {
    fetch_with(endpoint, scope, key, candidates, Kind::Thumbnail, |wire| {
        Preview::verified(wire, key, author).is_some()
    })
    .await
}

async fn fetch_with(
    endpoint: &Endpoint,
    scope: &Scope,
    key: &BlobKey,
    candidates: Vec<EndpointId>,
    kind: Kind,
    verify: impl Fn(&[u8]) -> bool,
) -> Result<Vec<u8>> {
    ensure!(key.valid(), "Invalid image descriptor");
    time::timeout(kind.overall_timeout(), async {
        let mut seen = BTreeSet::new();
        for peer in candidates
            .into_iter()
            .filter(|peer| *peer != endpoint.id() && seen.insert(*peer))
            .take(MAX_CANDIDATES)
        {
            if let Ok(bytes) = fetch_one(endpoint, scope, key, peer, kind).await
                && verify(&bytes)
            {
                return Ok(bytes);
            }
        }
        anyhow::bail!("Image unavailable from known room peers")
    })
    .await
    .map_err(|_| anyhow::anyhow!("Image transfer timed out"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::SecretKey;

    #[test]
    fn image_request_is_bound_to_both_endpoints_and_private_veranda() -> Result<()> {
        let scope = Scope::from_key_hex(&"12".repeat(32))?;
        let other = Scope::from_key_hex(&"34".repeat(32))?;
        let requester = SecretKey::from_bytes(&[1; 32]).public();
        let provider = SecretKey::from_bytes(&[2; 32]).public();
        let stranger = SecretKey::from_bytes(&[3; 32]).public();
        let request = Request {
            key: BlobKey {
                room: "aa".repeat(32),
                post: "bb".repeat(32),
                image: Image {
                    mime: "image/png".into(),
                    hash: "cc".repeat(32),
                    size: 1024,
                },
            },
            requester,
            provider,
        };
        let wire = seal(&scope, &request, Kind::Original)?;
        assert_eq!(
            open(&scope, &wire, requester, provider, Kind::Original),
            Some(request.key.clone())
        );
        assert!(open(&other, &wire, requester, provider, Kind::Original).is_none());
        assert!(open(&Scope::Public, &wire, requester, provider, Kind::Original).is_none());
        assert!(open(&scope, &wire, stranger, provider, Kind::Original).is_none());
        assert!(open(&scope, &wire, requester, stranger, Kind::Original).is_none());
        assert!(open(&scope, &wire, requester, provider, Kind::Thumbnail).is_none());
        let thumbnail = seal(&scope, &request, Kind::Thumbnail)?;
        assert_eq!(
            open(&scope, &thumbnail, requester, provider, Kind::Thumbnail),
            Some(request.key)
        );
        assert!(open(&scope, &thumbnail, requester, provider, Kind::Original).is_none());
        let mut modified = wire;
        modified[0] ^= 1;
        assert!(open(&scope, &modified, requester, provider, Kind::Original).is_none());
        Ok(())
    }
}
