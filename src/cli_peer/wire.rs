use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::{broadcast, mpsc, oneshot, watch},
    time::timeout,
};

use super::{
    Operation,
    session::{DEADLINE, IMAGE_DEADLINE},
};
use crate::{MAX_IMAGE_JSON, RequestJob};

// The credential is never transmitted. Authenticate the listener before revealing even
// the target name (a crashed peer's port might have been recycled by a different app).
pub(super) struct Auth([u8; 32]);

impl Auth {
    pub fn new(key: &[u8; 32], context: &[u8; 32]) -> Self {
        Self(*blake3::keyed_hash(key, context).as_bytes())
    }

    fn proof(&self, role: u8, client: &[u8; 32], server: &[u8; 32]) -> blake3::Hash {
        blake3::Hasher::new_keyed(&self.0)
            .update(&[role])
            .update(client)
            .update(server)
            .finalize()
    }

    pub async fn client(&self, stream: &mut TcpStream) -> Result<()> {
        let mut client = [0; 32];
        getrandom::fill(&mut client)?;
        stream.write_all(&client).await?;
        let mut server = [0; 32];
        let mut tag = [0; 32];
        stream.read_exact(&mut server).await?;
        stream.read_exact(&mut tag).await?;
        ensure!(
            self.proof(b'S', &client, &server) == blake3::Hash::from_bytes(tag),
            "CLI peer does not match this session"
        );
        stream
            .write_all(self.proof(b'C', &client, &server).as_bytes())
            .await?;
        Ok(())
    }

    async fn server(&self, stream: &mut TcpStream) -> Result<()> {
        let mut client = [0; 32];
        stream.read_exact(&mut client).await?;
        let mut server = [0; 32];
        getrandom::fill(&mut server)?;
        stream.write_all(&server).await?;
        stream
            .write_all(self.proof(b'S', &client, &server).as_bytes())
            .await?;
        let mut tag = [0; 32];
        stream.read_exact(&mut tag).await?;
        ensure!(
            self.proof(b'C', &client, &server) == blake3::Hash::from_bytes(tag),
            "unauthenticated CLI client"
        );
        Ok(())
    }
}

pub(super) async fn write<T: Serialize>(stream: &mut TcpStream, value: &T) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    stream.write_u32(bytes.len().try_into()?).await?;
    stream.write_all(&bytes).await?;
    Ok(())
}

async fn read<T: DeserializeOwned>(stream: &mut TcpStream, max: usize) -> Result<T> {
    let len = stream.read_u32().await? as usize;
    ensure!(len <= max, "invalid CLI frame length");
    let mut buf = vec![0; len];
    stream.read_exact(&mut buf).await?;
    Ok(serde_json::from_slice(&buf)?)
}

pub(super) async fn response(stream: &mut TcpStream) -> Result<Value> {
    read(stream, MAX_IMAGE_JSON).await
}

// Dropping the policy sender invalidates even events already queued for this watcher.
// Cancel an in-flight write by closing the socket: appending an error to a partial
// length-prefixed frame would make it parse as part of that frame.
async fn write_watched(
    stream: &mut TcpStream,
    current: &mut watch::Receiver<()>,
    jobs: &mpsc::Sender<RequestJob>,
    value: &Value,
) -> Result<()> {
    // Another process can update the profile before the actor's next periodic refresh.
    let refresh = async {
        let (reply, ack) = oneshot::channel();
        jobs.send(RequestJob::WatchCurrent { reply })
            .await
            .map_err(|_| anyhow::anyhow!("peer stopped"))?;
        ack.await.context("peer stopped")
    };
    tokio::select! {
        biased;
        _ = current.changed() => bail!("watch invalidated"),
        refreshed = timeout(DEADLINE, refresh) => refreshed??,
    }
    tokio::select! {
        biased;
        _ = current.changed() => bail!("watch invalidated"),
        written = timeout(DEADLINE, write(stream, value)) => written?,
    }
}

pub(super) async fn serve(
    mut stream: TcpStream,
    auth: Arc<Auth>,
    jobs: mpsc::Sender<RequestJob>,
    slots: Arc<tokio::sync::Semaphore>,
) -> Result<()> {
    timeout(DEADLINE, auth.server(&mut stream)).await??;
    let slot = timeout(DEADLINE, slots.acquire_owned()).await??;
    let op: Operation = timeout(IMAGE_DEADLINE, read(&mut stream, MAX_IMAGE_JSON)).await??;
    let (reply, result) = oneshot::channel();
    jobs.send(RequestJob::Peer { op, reply })
        .await
        .map_err(|_| anyhow::anyhow!("peer stopped"))?;
    let result = result.await.context("peer stopped")?;
    let reply = match result {
        Ok(reply) => reply,
        Err(e) => {
            return timeout(
                DEADLINE,
                write(&mut stream, &json!({"error":e.to_string()})),
            )
            .await?;
        }
    };
    if let Some(mut events) = reply.events {
        write_watched(&mut stream, &mut events.current, &jobs, &reply.value).await?;
        drop(slot);
        let mut byte = [0];
        loop {
            tokio::select! {
                biased;
                _ = events.current.changed() => {
                    timeout(DEADLINE, write(&mut stream, &json!({"error":"room or filters changed; restart watch for a fresh snapshot"}))).await??;
                    break;
                }
                _ = stream.read(&mut byte) => break,
                event = events.messages.recv() => match event {
                    Ok(event) => write_watched(&mut stream, &mut events.current, &jobs, &event).await?,
                    Err(broadcast::error::RecvError::Closed) => break,
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        timeout(DEADLINE, write(&mut stream, &json!({"error":"watch fell behind; restart for a fresh snapshot"}))).await??;
                        break;
                    }
                }
            }
        }
    } else {
        timeout(IMAGE_DEADLINE, write(&mut stream, &reply.value)).await??;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn wrong_context_never_discloses_the_command() -> Result<()> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await?;
            Auth::new(&[1; 32], &[2; 32]).server(&mut stream).await
        });
        let mut client = TcpStream::connect(addr).await?;
        assert!(
            Auth::new(&[1; 32], &[3; 32])
                .client(&mut client)
                .await
                .is_err()
        );
        drop(client);
        assert!(server.await?.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn invalidated_watch_never_writes_a_queued_body() -> Result<()> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let (client, server) = tokio::join!(
            TcpStream::connect(listener.local_addr()?),
            listener.accept(),
        );
        let mut client = client?;
        let (mut stream, _) = server?;
        let (policy, mut current) = watch::channel(());
        let (jobs, mut requests) = mpsc::channel(1);
        let send = async move {
            let queued = json!({"type":"message", "message":{"text":"now hidden"}});
            write_watched(&mut stream, &mut current, &jobs, &queued).await
        };
        let refresh = async {
            let Some(RequestJob::WatchCurrent { reply }) = requests.recv().await else {
                panic!("watch did not refresh the profile before writing");
            };
            drop(policy);
            let _ = reply.send(());
        };
        let (sent, ()) = tokio::join!(send, refresh);
        assert!(sent.is_err());
        assert_eq!(client.read(&mut [0]).await?, 0);
        Ok(())
    }
}
