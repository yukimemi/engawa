use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::{broadcast, mpsc, oneshot},
    time::timeout,
};

use super::{Operation, session::DEADLINE};
use crate::RequestJob;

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
    read(stream, 2 * 1024 * 1024).await
}

pub(super) async fn serve(
    mut stream: TcpStream,
    auth: Arc<Auth>,
    jobs: mpsc::Sender<RequestJob>,
) -> Result<()> {
    let op: Operation = timeout(DEADLINE, async {
        auth.server(&mut stream).await?;
        read(&mut stream, 8192).await
    })
    .await??;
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
    timeout(DEADLINE, write(&mut stream, &reply.value)).await??;
    if let Some(mut events) = reply.events {
        let mut byte = [0];
        loop {
            tokio::select! {
                _ = stream.read(&mut byte) => break,
                event = events.recv() => match event {
                    Ok(event) => timeout(DEADLINE, write(&mut stream, event.as_ref())).await??,
                    Err(broadcast::error::RecvError::Closed) => break,
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        timeout(DEADLINE, write(&mut stream, &json!({"error":"watch fell behind; restart for a fresh snapshot"}))).await??;
                        break;
                    }
                }
            }
        }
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
}
