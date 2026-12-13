use std::{
    fs::{self, File},
    io::{Read, Write},
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::mpsc,
    task::JoinSet,
    time::timeout,
};

use super::{Chat, Operation, display, save_image, wire};
use crate::{RequestJob, config::Identity, protocol::Room, scope::Scope};

const START: &str = "no matching CLI peer; start `engawa peer` in another terminal with the same config, veranda, data-dir and network settings";
pub(super) const DEADLINE: Duration = Duration::from_secs(8);
pub(super) const IMAGE_DEADLINE: Duration = Duration::from_secs(120);

pub(crate) struct Profile {
    directory: PathBuf,
    settings: blake3::Hash,
}

impl Profile {
    pub(crate) fn new(
        dir: &Path,
        scope: &Scope,
        name: Option<&str>,
        identity: Option<&Identity>,
        favorites: &[Room],
        history: crate::history::History,
    ) -> Result<Self> {
        let scope = scope.scope_id().unwrap_or_else(|| "public".into());
        let directory = dir.join("sessions").join(&scope);
        let mut hash = blake3::Hasher::new_derive_key("engawa/cli/session/settings/v1");
        serde_json::to_writer(
            &mut hash,
            &(
                &scope,
                name,
                identity.map(|i| (&i.name, i.profile_trip)),
                favorites,
                history,
            ),
        )?;
        for key in ["ENGAWA_PEER", "ENGAWA_INVITE_RELAY"] {
            match std::env::var_os(key) {
                Some(value) => {
                    let bytes = value.as_encoded_bytes();
                    hash.update(&(bytes.len() as u64).to_be_bytes())
                        .update(bytes);
                }
                None => {
                    hash.update(&u64::MAX.to_be_bytes());
                }
            }
        }
        // A running peer with a stale or different trip file must not sign this CLI's posts.
        if let Some(key) = identity.and_then(|i| i.portable_key.as_ref()) {
            hash.update(key.verifying_key().as_bytes());
        }
        Ok(Self {
            directory,
            settings: hash.finalize(),
        })
    }

    fn context(&self) -> Result<[u8; 32]> {
        let path = self.directory.canonicalize()?;
        Ok(*blake3::keyed_hash(
            self.settings.as_bytes(),
            path.as_os_str().as_encoded_bytes(),
        )
        .as_bytes())
    }

    fn descriptor(&self) -> PathBuf {
        self.directory.join("session")
    }
    fn lock(&self) -> PathBuf {
        self.directory.join("lock")
    }

    pub(crate) async fn listen(self) -> Result<Session> {
        let mut dir = fs::DirBuilder::new();
        dir.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            dir.mode(0o700);
        }
        dir.create(&self.directory)?;
        #[cfg(unix)]
        check_private(&fs::metadata(&self.directory)?)?;
        let owner = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.lock())?;
        owner.try_lock().context(
            "another CLI peer already owns this profile and veranda (or its lock is unavailable)",
        )?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let mut key = [0; 32];
        getrandom::fill(&mut key)?;
        let auth = wire::Auth::new(&key, &self.context()?);
        let mut descriptor = Vec::with_capacity(34);
        descriptor.extend(listener.local_addr()?.port().to_be_bytes());
        descriptor.extend(key);
        #[cfg(windows)]
        let descriptor = dpapi(&descriptor, true)?;
        let mut temp = tempfile::NamedTempFile::new_in(&self.directory)?;
        temp.write_all(&descriptor)?;
        let path = self.descriptor();
        temp.persist(&path)?;
        Ok(Session {
            listener,
            auth: Arc::new(auth),
            descriptor: path,
            _owner: owner,
        })
    }

    async fn connect(&self) -> Result<TcpStream> {
        #[cfg(unix)]
        check_private(&fs::metadata(&self.directory).context(START)?)?;
        let file = File::open(self.descriptor()).context(START)?;
        let meta = file.metadata()?;
        #[cfg(unix)]
        check_private(&meta)?;
        ensure!(
            meta.is_file() && meta.len() <= 16 * 1024,
            "invalid CLI session file"
        );
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        file.take(16 * 1024 + 1).read_to_end(&mut bytes)?;
        #[cfg(windows)]
        let bytes = dpapi(&bytes, false)?;
        ensure!(bytes.len() == 34, "invalid CLI session file");
        let port = u16::from_be_bytes([bytes[0], bytes[1]]);
        ensure!(port != 0, "invalid CLI session port");
        let auth = wire::Auth::new(bytes[2..].try_into()?, &self.context()?);
        // No URL parser, DNS resolver, proxy environment, redirects, or externally supplied host.
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .context(START)?;
        auth.client(&mut stream).await.context(START)?;
        Ok(stream)
    }

    pub(crate) async fn run(self, chat: Chat) -> Result<()> {
        let (op, json, out) = chat.split()?;
        let mut stream = timeout(DEADLINE, self.connect()).await.context(START)??;
        let deadline = if matches!(op, Operation::Image { .. } | Operation::Send { .. }) {
            IMAGE_DEADLINE
        } else {
            DEADLINE
        };
        timeout(deadline, wire::write(&mut stream, &op)).await??;
        let first = timeout(deadline, wire::response(&mut stream))
            .await
            .context("CLI peer did not reply; do not automatically repeat a send")?
            .with_context(|| match &op {
                Operation::Watch { .. } => "watch disconnected; restart watch for a fresh snapshot",
                Operation::Send { rich, .. } if rich.image.is_some() => {
                    "CLI peer did not reply to the image send; restart `engawa peer` after upgrading and check whether the message was posted before retrying"
                }
                _ => "CLI peer did not reply; do not automatically repeat a send",
            })?;
        if let Some(path) = out {
            save_image(&path, first)?;
            writeln!(
                std::io::stdout().lock(),
                "Image saved to {}",
                path.display()
            )?;
            return Ok(());
        }
        display(&op, &first, json)?;
        if matches!(op, Operation::Watch { .. }) {
            loop {
                let value = wire::response(&mut stream)
                    .await
                    .context("watch disconnected; restart watch for a fresh snapshot")?;
                display(&op, &value, json)?;
            }
        }
        Ok(())
    }
}

#[cfg(unix)]
fn check_private(meta: &fs::Metadata) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    ensure!(
        meta.uid() == rustix::process::geteuid().as_raw() && meta.mode() & 0o077 == 0,
        "CLI session files must be private to the current user"
    );
    Ok(())
}

// Protect the descriptor even in a custom/shared Windows data directory.
#[cfg(windows)]
fn dpapi(bytes: &[u8], protect: bool) -> Result<Vec<u8>> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
        },
    };
    let input = CRYPT_INTEGER_BLOB {
        cbData: bytes.len().try_into()?,
        pbData: bytes.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: null_mut(),
    };
    // SAFETY: input references `bytes` for this synchronous call. On success DPAPI
    // owns a cbData-byte allocation which must be copied before releasing it with LocalFree.
    let ok = unsafe {
        if protect {
            CryptProtectData(
                &input,
                null(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &input,
                null_mut(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        }
    };
    ensure!(
        ok != 0,
        "could not access the current Windows user's CLI session credential"
    );
    let result = if output.cbData == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) }.to_vec()
    };
    unsafe {
        LocalFree(output.pbData.cast());
    }
    Ok(result)
}

pub(crate) struct Session {
    listener: TcpListener,
    auth: Arc<wire::Auth>,
    descriptor: PathBuf,
    _owner: File,
}

impl Drop for Session {
    fn drop(&mut self) {
        // Still hold the owner lock: never remove a successor's descriptor.
        let _ = fs::remove_file(&self.descriptor);
    }
}

impl Session {
    pub(crate) async fn serve(self, jobs: mpsc::Sender<RequestJob>) -> Result<()> {
        eprintln!("CLI peer ready. Ctrl-C to stop.");
        let mut clients = JoinSet::new();
        let slots = Arc::new(tokio::sync::Semaphore::new(4));
        let stop = tokio::signal::ctrl_c();
        tokio::pin!(stop);
        loop {
            tokio::select! {
                r = &mut stop => { r?; break; }
                _ = clients.join_next(), if !clients.is_empty() => {}
                result = self.listener.accept() => {
                    let (stream, _) = result?;
                    if clients.len() < 64 {
                        clients.spawn(wire::serve(stream, self.auth.clone(), jobs.clone(), slots.clone()));
                    }
                }
            }
        }
        clients.shutdown().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portable_trip_binds_the_cli_to_the_matching_peer() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let settings = |portable: Option<&crate::protocol::PortableTrip>| {
            let identity = Identity {
                name: "fixture".into(),
                profile_trip: portable.is_none(),
                portable_key: portable.map(|t| t.signing_key(&Scope::Public)),
            };
            Profile::new(
                tmp.path(),
                &Scope::Public,
                None,
                Some(&identity),
                &[],
                crate::history::History::default(),
            )
            .map(|p| p.settings)
        };
        let one = crate::protocol::PortableTrip::generate()?;
        let two = crate::protocol::PortableTrip::generate()?;
        assert_eq!(settings(Some(&one))?, settings(Some(&one))?);
        assert_ne!(settings(Some(&one))?, settings(Some(&two))?);
        assert_ne!(settings(Some(&one))?, settings(None)?);
        Ok(())
    }

    #[tokio::test]
    async fn ownership_survives_stale_descriptors_but_not_process_exit() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let profile = || {
            Profile::new(
                tmp.path(),
                &Scope::Public,
                None,
                None,
                &[],
                crate::history::History::default(),
            )
        };
        let session = profile()?.listen().await?;
        assert!(profile()?.listen().await.is_err());
        let descriptor = profile()?.descriptor();
        let old = fs::read(&descriptor)?;
        drop(session);
        assert!(!descriptor.try_exists()?);
        // Simulate a hard-killed owner which could not unlink its credential.
        let mut stale = tempfile::NamedTempFile::new_in(profile()?.directory)?;
        stale.write_all(&old)?;
        stale.persist(&descriptor)?;
        let _next = profile()?.listen().await?;
        assert_ne!(fs::read(descriptor)?, old);
        Ok(())
    }
}
