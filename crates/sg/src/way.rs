//! The server's API through its SSH port, for an address like `ssh://git@HOST:2222`: one port that is encrypted, and the
//! server is known by its key. A port of this machine that only this process listens on takes the requests, and each
//! connection to it becomes a channel of one SSH connection. A program `ssh` would not do: a runner ends every process
//! that is there before and after a build.

use crate::CliErr;
use russh::client::{self, Handle};
use russh::keys::agent::AgentIdentity;
use russh::keys::agent::client::AgentClient;
use russh::keys::{PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate, load_secret_key};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::UnixListener as StdUnixListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Mutex;

/// What servegit takes for a request to reach its API, in the place of a command of git.
const COMMAND: &str = "servegit-api";
const PATIENCE: Duration = Duration::from_secs(15);
/// Placeholder HTTP origin used with `reqwest::ClientBuilder::unix_socket`.
pub const BASE_URL: &str = "http://servegit";

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// Local `0700` directory + `0600` Unix socket forwarding HTTP requests over one SSH connection.
/// Removed when the last handle is dropped.
pub struct WaySocket {
    dir: PathBuf,
    path: PathBuf,
}

impl WaySocket {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for WaySocket {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub fn is_ssh(address: &str) -> bool {
    address.starts_with("ssh://")
}

/// Who asks, and who has to answer.
pub enum Keys {
    /// Of a person: `$SERVEGIT_SSH_KEY`, or what the agent has, or the usual files; the server as in `~/.ssh/known_hosts`.
    Own,
    #[cfg_attr(not(target_os = "linux"), expect(dead_code, reason = "runners are on Linux only"))]
    /// Of a runner: this key, and the server's as in that file if it is there.
    Of { key: PathBuf, known: PathBuf },
}

#[derive(Clone)]
struct Way {
    user: String,
    host: String,
    port: u16,
    keys: Arc<Keys>,
    open: Arc<Mutex<Option<Handle<Server>>>>,
}

/// Create a private `0700` folder short enough for `sun_path` (104 bytes on macOS) and bind a `0600` socket inside it.
fn bind_private_socket() -> std::io::Result<(WaySocket, StdUnixListener)> {
    let tmp = std::env::temp_dir();
    let base = if tmp.as_os_str().len() <= 64 { tmp } else { PathBuf::from("/tmp") };
    let pid = std::process::id();
    loop {
        let seq = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("sg-way-{pid}-{seq}"));
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => {
                let path = dir.join("s");
                let listener = match StdUnixListener::bind(&path) {
                    Ok(l) => l,
                    Err(e) => {
                        let _ = std::fs::remove_dir_all(&dir);
                        return Err(e);
                    }
                };
                if let Err(e) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                    .and_then(|()| listener.set_nonblocking(true))
                {
                    let _ = std::fs::remove_dir_all(&dir);
                    return Err(e);
                }
                return Ok((WaySocket { dir, path }, listener));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Opens the way over a private Unix socket. `now`: an error if the server cannot be reached at this moment.
pub fn open(address: &str, keys: Keys, now: bool) -> Result<Arc<WaySocket>, CliErr> {
    let wrong = || CliErr::usage(format!("{address} is not an address like ssh://git@HOST:2222"));
    let url = reqwest::Url::parse(address).map_err(|_| wrong())?;
    let host = url.host_str().filter(|host| !host.is_empty()).ok_or_else(wrong)?.trim_matches(['[', ']']).to_string();
    if !matches!(url.path(), "" | "/") {
        return Err(wrong());
    }
    let user = if url.username().is_empty() { "git" } else { url.username() };
    let way = Way { user: user.into(), host, port: url.port().unwrap_or(22), keys: Arc::new(keys), open: Arc::default() };
    let failed = |e: std::io::Error| CliErr::generic(format!("the way to {address}: {e}"));
    let (socket, listener) = bind_private_socket().map_err(failed)?;
    let socket = Arc::new(socket);
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(failed)?;
    let (tell, told) = std::sync::mpsc::channel();
    let name = address.to_string();
    // A thread of its own, for a caller with a runtime and for one without.
    std::thread::spawn(move || {
        runtime.block_on(async move {
            if now {
                let _ = tell.send(way.channel().await.map(drop));
            } else {
                let _ = tell.send(Ok(()));
            }
            let Ok(listener) = UnixListener::from_std(listener) else { return };
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    tokio::time::sleep(Duration::from_millis(200)).await; // no file left, say
                    continue;
                };
                let (way, name) = (way.clone(), name.clone());
                tokio::spawn(async move {
                    if let Err(why) = way.carry(stream).await {
                        eprintln!("{name}: {why}");
                    }
                });
            }
        });
    });
    match told.recv() {
        Ok(Ok(())) => Ok(socket),
        Ok(Err(why)) => Err(CliErr::no_answer(format!("{address}: {why}"))),
        Err(_) => Err(CliErr::generic(format!("{address}: the way has ended"))),
    }
}

impl Way {
    async fn carry(&self, mut stream: UnixStream) -> Result<(), String> {
        let mut there = self.channel().await?.into_stream();
        let _ = tokio::io::copy_bidirectional(&mut stream, &mut there).await; // who asked sees it
        Ok(())
    }

    /// A new channel; over a new connection, if the old one has ended.
    async fn channel(&self) -> Result<russh::Channel<client::Msg>, String> {
        let mut open = self.open.lock().await;
        if let Some(handle) = open.as_ref().filter(|handle| !handle.is_closed()) {
            if let Ok(channel) = ask(handle).await {
                return Ok(channel);
            }
        }
        *open = None;
        let connected = tokio::time::timeout(PATIENCE, self.connect()).await;
        let handle = connected.map_err(|_| format!("no answer for {} s", PATIENCE.as_secs()))??;
        let channel = ask(&handle).await?;
        *open = Some(handle);
        Ok(channel)
    }

    async fn connect(&self) -> Result<Handle<Server>, String> {
        let mut config = client::Config::default();
        (config.keepalive_interval, config.nodelay) = (Some(PATIENCE), true);
        let server = Server { host: self.host.clone(), port: self.port, keys: self.keys.clone() };
        let connected = client::connect(Arc::new(config), (self.host.as_str(), self.port), server).await;
        let mut handle = connected.map_err(|Fault(why)| why)?;
        let refused = format!("the server takes none of the SSH keys of {}", if let Keys::Of { .. } = &*self.keys { "this runner" } else { "yours" });
        let hash = handle.best_supported_rsa_hash().await.ok().flatten().flatten();
        let files = match &*self.keys {
            Keys::Of { key, .. } => vec![key.clone()],
            Keys::Own => match std::env::var_os("SERVEGIT_SSH_KEY") {
                Some(key) => vec![key.into()],
                None => {
                    if let Ok(mut agent) = AgentClient::connect_env().await {
                        for identity in agent.request_identities().await.unwrap_or_default() {
                            let AgentIdentity::PublicKey { key, .. } = identity else { continue };
                            let answer = handle.authenticate_publickey_with(&self.user, key, hash, &mut agent).await;
                            if answer.is_ok_and(|answer| answer.success()) {
                                return Ok(handle);
                            }
                        }
                    }
                    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".ssh");
                    ["id_ed25519", "id_ecdsa", "id_rsa"].map(|name| home.join(name)).into_iter().filter(|key| key.exists()).collect()
                }
            },
        };
        let mut why = Vec::new();
        for file in files {
            match load_secret_key(&file, None) {
                Err(e) => why.push(format!("{}: {e}", file.display())),
                Ok(key) => {
                    let key = PrivateKeyWithHashAlg::new(Arc::new(key), hash);
                    match handle.authenticate_publickey(&self.user, key).await {
                        Ok(answer) if answer.success() => return Ok(handle),
                        Ok(_) => {}
                        Err(e) => return Err(e.to_string()),
                    }
                }
            }
        }
        why.insert(0, refused);
        Err(why.join("; "))
    }
}

async fn ask(handle: &Handle<Server>) -> Result<russh::Channel<client::Msg>, String> {
    let channel = handle.channel_open_session().await.map_err(|e| e.to_string())?;
    channel.exec(false, COMMAND).await.map_err(|e| e.to_string())?;
    Ok(channel)
}

/// The other side, until it has shown that it is the right one.
struct Server {
    host: String,
    port: u16,
    keys: Arc<Keys>,
}

#[derive(Debug)]
struct Fault(String);

impl From<russh::Error> for Fault {
    fn from(e: russh::Error) -> Self {
        Fault(e.to_string())
    }
}

impl client::Handler for Server {
    type Error = Fault;

    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> Result<bool, Fault> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = key else { return Err(Fault("the server shows a certificate, not a key".into())) };
        if let Keys::Of { known, .. } = &*self.keys {
            if known.exists() {
                return is_in(known, key).map(|()| true);
            }
        }
        match russh::keys::check_known_hosts(&self.host, self.port, key) {
            Ok(true) => Ok(true),
            Ok(false) => Err(Fault(format!(
                "this server is not in ~/.ssh/known_hosts. Its key is {}; if that is right: ssh-keyscan -p {} {} >> ~/.ssh/known_hosts",
                key.fingerprint(Default::default()), self.port, self.host
            ))),
            Err(e) => Err(Fault(format!("the server has another key than in ~/.ssh/known_hosts: {e}"))),
        }
    }
}

/// The file of `sg runner add`: a name of our own, and the key.
fn is_in(known: &Path, key: &PublicKey) -> Result<(), Fault> {
    let text = std::fs::read_to_string(known).map_err(|e| Fault(format!("{}: {e}", known.display())))?;
    let right = |line: &str| line.split_once(' ').and_then(|(_, known)| PublicKey::from_openssh(known).ok()).is_some_and(|known| known.key_data() == key.key_data());
    match text.lines().any(right) {
        true => Ok(()),
        false => Err(Fault(format!("Host key verification failed: the server has another key than in {}", known.display()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn private_socket_has_0700_dir_0600_sock_and_cleans_up_on_drop() {
        let (sock, _listener) = bind_private_socket().unwrap();
        let dir = sock.dir.clone();
        let path = sock.path().to_path_buf();
        assert_eq!(std::fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);
        assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        drop(_listener);
        drop(sock);
        assert!(!dir.exists());
    }
}
