use crate::db::random_hex;
use crate::error::{AppError, AppResult};
use crate::git;
use crate::hook::{HookSession, HookSessions};
use crate::service::AppState;
use rand::RngCore;
use russh::keys::ssh_key::private::Ed25519Keypair;
use russh::keys::{PrivateKey, ssh_key};
use russh::server::{
    Auth, ChannelOpenHandle, Handler, Msg, PublicKeyOffer, Server, Session, VerifiedPublicKey,
};
use russh::{Channel, ChannelId};
use servegit_core::parse_repo_slug;
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};

const SSH_GIT_TIMEOUT_SECS: u64 = 600;
const SSH_API_IDLE_TIMEOUT_SECS: u64 = 600;
const MAX_CHANNELS_PER_SESSION: usize = 64;
const MAX_CHANNEL_QUEUE_CHUNKS: usize = 2048;
const MAX_CHANNEL_QUEUE_BYTES: usize = 32 * 1024 * 1024;
/// In the place of a command of git: this channel is a connection to the API. Who asks there, its token says as always.
const API_COMMAND: &[u8] = b"servegit-api";

pub fn load_or_create_host_key(path: &Path) -> AppResult<PrivateKey> {
    if path.exists() {
        let pem = std::fs::read_to_string(path)?;
        let key = PrivateKey::from_openssh(&pem)
            .map_err(|e| AppError::internal(format!("failed loading SSH host key: {e}")))?;
        return Ok(key);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut seed = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut seed);
    let key = PrivateKey::from(Ed25519Keypair::from_seed(&seed));
    let encoded = key
        .to_openssh(ssh_key::LineEnding::LF)
        .map_err(|e| AppError::internal(format!("failed encoding SSH host key: {e}")))?;
    // Atomic 0o600 creation (no world-readable TOCTOU window).
    let mut f = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(encoded.as_bytes())?;
    Ok(key)
}

pub async fn run_ssh_server(listener: TcpListener, state: AppState) -> AppResult<()> {
    let host_key = load_or_create_host_key(&state.config.ssh_host_key_path())?;
    let mut config = russh::server::Config::default();
    config.inactivity_timeout = Some(Duration::from_secs(300));
    config.auth_rejection_time = Duration::from_millis(200);
    config.auth_rejection_time_initial = Some(Duration::from_millis(0));
    config.keys = vec![host_key];

    let mut server = SshServer { state };
    server
        .run_on_socket(Arc::new(config), &listener)
        .await
        .map_err(|e| AppError::internal(format!("SSH server error: {e}")))
}

#[derive(Clone)]
struct SshServer {
    state: AppState,
}

impl Server for SshServer {
    type Handler = SshSessionHandler;

    fn new_client(&mut self, _peer_addr: Option<std::net::SocketAddr>) -> Self::Handler {
        SshSessionHandler {
            state: self.state.clone(),
            key: None,
            git_protocols: HashMap::new(),
            channels: HashMap::new(),
        }
    }
}

struct ActiveChannel {
    stdin_tx: Option<mpsc::Sender<Vec<u8>>>,
    queued_bytes: Arc<AtomicUsize>,
    cancel_tx: Option<oneshot::Sender<()>>,
}

struct SshSessionHandler {
    state: AppState,
    /// Type and blob of the key that opened the connection. Whose it is, if anybody's, is asked before each command.
    key: Option<(String, String)>,
    git_protocols: HashMap<ChannelId, String>,
    channels: HashMap<ChannelId, ActiveChannel>,
}

impl Drop for SshSessionHandler {
    fn drop(&mut self) {
        for (_, mut ch) in self.channels.drain() {
            if let Some(cancel) = ch.cancel_tx.take() {
                let _ = cancel.send(());
            }
        }
    }
}

struct HookTokenGuard {
    sessions: HookSessions,
    token: Option<String>,
}

impl HookTokenGuard {
    fn take(&mut self) -> Option<HookSession> {
        self.token.take().and_then(|t| self.sessions.take(&t))
    }
}

impl Drop for HookTokenGuard {
    fn drop(&mut self) {
        if let Some(t) = self.token.take() {
            let _ = self.sessions.take(&t);
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum GitCommand {
    UploadPack { org: String, repo: String },
    ReceivePack { org: String, repo: String },
}

fn parse_git_exec_command(raw: &str) -> Result<GitCommand, String> {
    let trimmed = raw.trim();
    let (cmd, rest) = trimmed
        .split_once(' ')
        .ok_or_else(|| "invalid git command".to_string())?;
    let arg = rest.trim();

    let quoted = arg.len() >= 2 && ['\'', '"'].iter().any(|q| arg.starts_with(*q) && arg.ends_with(*q));
    let unquoted = if quoted { &arg[1..arg.len() - 1] } else { arg };

    if unquoted
        .bytes()
        .any(|b| b <= 0x20 || matches!(b, b'\'' | b'"' | b';' | b'|' | b'&' | b'$' | b'`' | b'\\'))
    {
        return Err("forbidden character in repository path".into());
    }

    let cleaned = unquoted.trim_start_matches('/');
    let (org, repo) = parse_repo_slug(cleaned)?;

    match cmd {
        "git-upload-pack" => Ok(GitCommand::UploadPack { org, repo }),
        "git-receive-pack" => Ok(GitCommand::ReceivePack { org, repo }),
        _ => Err(format!("unsupported SSH command '{cmd}'")),
    }
}

fn extract_key_type_and_blob(key: &russh::keys::PublicKey) -> Option<(String, String)> {
    let s = key.to_openssh().ok()?;
    let mut parts = s.split_whitespace();
    let ktype = parts.next()?.to_string();
    let kblob = parts.next()?.to_string();
    Some((ktype, kblob))
}

fn reject_exec(session: &mut Session, channel: ChannelId, msg: &str) {
    let _ = session.channel_success(channel);
    let _ = session.extended_data(channel, 1, format!("servegit: {msg}\n"));
    let _ = session.exit_status_request(channel, 1);
    let _ = session.eof(channel);
    let _ = session.close(channel);
}

impl Handler for SshSessionHandler {
    type Error = russh::Error;

    async fn auth_publickey_offered(
        &mut self,
        _user: &str,
        offer: PublicKeyOffer<'_>,
    ) -> Result<Auth, Self::Error> {
        let Some((ktype, kblob)) = extract_key_type_and_blob(offer.public_key) else {
            return Ok(Auth::reject());
        };
        match self.state.authenticate_ssh_key(&ktype, &kblob) {
            Ok(Some(_)) => Ok(Auth::Accept),
            _ => Ok(Auth::reject()),
        }
    }

    async fn auth_publickey(
        &mut self,
        _user: &str,
        verified: VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        let Some((ktype, kblob)) = extract_key_type_and_blob(verified.public_key) else {
            return Ok(Auth::reject());
        };
        match self.state.authenticate_ssh_key(&ktype, &kblob) {
            Ok(Some(_)) => {
                self.key = Some((ktype, kblob));
                Ok(Auth::Accept)
            }
            _ => Ok(Auth::reject()),
        }
    }

    async fn channel_open_session(
        &mut self,
        _channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        // An unanswered request is refused when `reply` is dropped.
        if self.key.is_some() && self.channels.len() < MAX_CHANNELS_PER_SESSION {
            reply.accept().await;
        }
        Ok(())
    }

    async fn env_request(
        &mut self,
        channel: ChannelId,
        variable_name: &str,
        variable_value: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if variable_name == "GIT_PROTOCOL"
            && matches!(variable_value, "version=0" | "version=1" | "version=2")
        {
            self.git_protocols
                .insert(channel, variable_value.to_string());
            let _ = session.channel_success(channel);
        } else {
            let _ = session.channel_failure(channel);
        }
        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        // Non-blocking bounded send prevents full-duplex deadlock on the russh session loop while capping RAM.
        let overflowed = if let Some(ch) = self.channels.get(&channel) {
            if let Some(tx) = &ch.stdin_tx {
                let prev = ch.queued_bytes.fetch_add(data.len(), Ordering::Relaxed);
                if prev.saturating_add(data.len()) > MAX_CHANNEL_QUEUE_BYTES || tx.try_send(data.to_vec()).is_err() {
                    ch.queued_bytes.fetch_sub(data.len(), Ordering::Relaxed);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        };
        if overflowed {
            if let Some(mut ch) = self.channels.remove(&channel) {
                if let Some(cancel) = ch.cancel_tx.take() {
                    let _ = cancel.send(());
                }
            }
            let _ = session.close(channel);
        }
        Ok(())
    }

    async fn channel_eof(
        &mut self,
        channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        // Drop stdin sender so child git process sees EOF, while keeping cancel_tx alive until close.
        if let Some(ch) = self.channels.get_mut(&channel) {
            ch.stdin_tx = None;
        }
        Ok(())
    }

    async fn channel_close(
        &mut self,
        channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.git_protocols.remove(&channel);
        if let Some(mut ch) = self.channels.remove(&channel) {
            if let Some(cancel) = ch.cancel_tx.take() {
                let _ = cancel.send(());
            }
        }
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if self.key.is_none() || self.channels.contains_key(&channel) || self.channels.len() >= MAX_CHANNELS_PER_SESSION {
            let _ = session.channel_failure(channel);
            return Ok(());
        }
        let asked = self.key.as_ref().map(|(kind, blob)| self.state.authenticate_ssh_key(kind, blob));
        let Some(Ok(Some(principal))) = asked else {
            reject_exec(session, channel, "this SSH key is not valid any more");
            return Ok(());
        };

        if data == API_COMMAND {
            return self.connect_api(channel, session).await;
        }
        let raw_cmd = String::from_utf8_lossy(data);
        let git_cmd = match parse_git_exec_command(&raw_cmd) {
            Ok(c) => c,
            Err(msg) => {
                reject_exec(session, channel, &msg);
                return Ok(());
            }
        };

        let (org, repo_name, is_receive) = match &git_cmd {
            GitCommand::UploadPack { org, repo } => (org.clone(), repo.clone(), false),
            GitCommand::ReceivePack { org, repo } => (org.clone(), repo.clone(), true),
        };

        let repo = match self.state.get_repo(&org, &repo_name) {
            Ok(r) => r,
            Err(e) => {
                reject_exec(session, channel, &e.to_string());
                return Ok(());
            }
        };

        let role = match self.state.effective_repo_role(&principal, repo.id) {
            Ok(Some(r)) => r,
            _ => {
                reject_exec(session, channel, "permission denied");
                return Ok(());
            }
        };

        let authorized = if is_receive {
            role.can_write()
        } else {
            role.can_read()
        };
        if !authorized {
            reject_exec(session, channel, "insufficient repository role");
            return Ok(());
        }

        let repo_path = self.state.repo_path(&repo.org, &repo.name);
        let mut cmd = git::git_command();
        if let Some(proto) = self.git_protocols.remove(&channel) {
            cmd.env("GIT_PROTOCOL", proto);
        }

        let mut hook_guard = if is_receive {
            let tok = random_hex(32);
            self.state.hook_sessions.register(
                tok.clone(),
                HookSession {
                    repo_id: repo.id,
                    principal_id: principal.id,
                    principal_name: principal.name.clone(),
                    evaluated: false,
                    pushed_updates: Vec::new(),
                    gate: None,
                },
            );
            cmd.env("SERVEGIT_HOOK_SOCKET", self.state.config.hook_socket_path());
            cmd.env("SERVEGIT_HOOK_TOKEN", &tok);
            cmd.env(
                "SERVEGIT_MAX_REFS",
                self.state.config.max_refs_per_push.to_string(),
            );
            cmd.args([
                "-c",
                &format!("core.hooksPath={}", self.state.config.hooks_dir().display()),
                "-c",
                "gc.auto=0",
                "-c",
                "receive.autogc=false",
                "-c",
                "maintenance.auto=false",
                "-c",
                "fetch.writeCommitGraph=false",
                "-c",
                "transfer.fsckObjects=true",
                "-c",
                &format!("receive.maxInputSize={}", self.state.config.max_push_bytes),
                "receive-pack",
            ])
            .arg(&repo_path);
            Some(HookTokenGuard {
                sessions: self.state.hook_sessions.clone(),
                token: Some(tok),
            })
        } else {
            // Only ci_worker/admin may fetch hidden trial/staging refs by SHA-1/ref-in-want.
            if role.can_work_ci() || role.is_admin() {
                cmd.args([
                    "-c",
                    "uploadpack.allowRefInWant=true",
                    "-c",
                    "uploadpack.allowTipSHA1InWant=true",
                    "-c",
                    "uploadpack.allowReachableSHA1InWant=true",
                ]);
            } else {
                cmd.args([
                    "-c",
                    "uploadpack.hideRefs=refs/trials/",
                    "-c",
                    "uploadpack.hideRefs=refs/staging/",
                    "-c",
                    &format!("uploadpack.hideRefs=!refs/staging/{}/", principal.id),
                ]);
            }
            cmd.arg("upload-pack").arg(&repo_path);
            None
        };

        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                drop(hook_guard);
                reject_exec(session, channel, &format!("failed spawning git: {e}"));
                return Ok(());
            }
        };

        let _ = session.channel_success(channel);

        let (stdin_tx, mut stdin_rx) = mpsc::channel::<Vec<u8>>(MAX_CHANNEL_QUEUE_CHUNKS);
        let queued_bytes = Arc::new(AtomicUsize::new(0));
        let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();
        self.channels.insert(
            channel,
            ActiveChannel {
                stdin_tx: Some(stdin_tx),
                queued_bytes: queued_bytes.clone(),
                cancel_tx: Some(cancel_tx),
            },
        );

        let mut child_stdin = child.stdin.take();
        let mut child_stdout = child.stdout.take();
        let mut child_stderr = child.stderr.take();
        let handle = session.handle();
        let state = self.state.clone();

        tokio::spawn(async move {
            let stdin_task = tokio::spawn(async move {
                if let Some(mut sin) = child_stdin.take() {
                    while let Some(chunk) = stdin_rx.recv().await {
                        queued_bytes.fetch_sub(chunk.len(), Ordering::Relaxed);
                        if sin.write_all(&chunk).await.is_err() {
                            break;
                        }
                    }
                    let _ = sin.shutdown().await;
                }
            });

            let h_out = handle.clone();
            let stdout_task = tokio::spawn(async move {
                if let Some(mut sout) = child_stdout.take() {
                    let mut buf = [0u8; 16 * 1024];
                    loop {
                        match sout.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if h_out.data(channel, buf[..n].to_vec()).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                }
            });

            let h_err = handle.clone();
            let stderr_task = tokio::spawn(async move {
                if let Some(mut serr) = child_stderr.take() {
                    let mut buf = [0u8; 8 * 1024];
                    loop {
                        match serr.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if h_err
                                    .extended_data(channel, 1, buf[..n].to_vec())
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        }
                    }
                }
            });

            let wait_res = tokio::select! {
                st = child.wait() => Some(st),
                _ = &mut cancel_rx => {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    None
                }
                _ = tokio::time::sleep(Duration::from_secs(SSH_GIT_TIMEOUT_SECS)) => {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    None
                }
            };

            let _ = stdout_task.await;
            let _ = stderr_task.await;
            stdin_task.abort();

            let exit_code = wait_res
                .and_then(|r| r.ok())
                .and_then(|s| s.code())
                .map(|c| c as u32)
                .unwrap_or(1);

            if let Some(ref mut guard) = hook_guard {
                let sess = guard.take();
                if let Some(s) = sess {
                    if !s.pushed_updates.is_empty() {
                        // Even if client disconnected after refs updated, reconcile live refs!
                        if exit_code == 0 {
                            let _ = state.record_push_event(repo.id, principal.id, &s.pushed_updates);
                        }
                        if let Err(e) = state.reconcile_repo_prs(&repo, Some(principal.id)).await {
                            tracing::warn!("post-push PR reconcile failed: {e}");
                        }
                    }
                }
            }

            let _ = handle.exit_status_request(channel, exit_code).await;
            let _ = handle.eof(channel).await;
            let _ = handle.close(channel).await;
        });

        Ok(())
    }
}

impl SshSessionHandler {
    async fn connect_api(&mut self, channel: ChannelId, session: &mut Session) -> Result<(), russh::Error> {
        let Some(mut at) = self.state.http_at.get().copied() else {
            reject_exec(session, channel, "the API does not listen yet");
            return Ok(());
        };
        if at.ip().is_unspecified() {
            at.set_ip(if at.is_ipv4() { std::net::Ipv4Addr::LOCALHOST.into() } else { std::net::Ipv6Addr::LOCALHOST.into() });
        }
        let (mut from, mut to) = match tokio::net::TcpStream::connect(at).await {
            Ok(stream) => stream.into_split(),
            Err(e) => {
                reject_exec(session, channel, &format!("the API: {e}"));
                return Ok(());
            }
        };
        let _ = session.channel_success(channel);
        let (stdin_tx, mut stdin_rx) = mpsc::channel::<Vec<u8>>(MAX_CHANNEL_QUEUE_CHUNKS);
        let queued_bytes = Arc::new(AtomicUsize::new(0));
        let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();
        self.channels.insert(
            channel,
            ActiveChannel {
                stdin_tx: Some(stdin_tx),
                queued_bytes: queued_bytes.clone(),
                cancel_tx: Some(cancel_tx),
            },
        );
        let handle = session.handle();
        tokio::spawn(async move {
            let asks = tokio::spawn(async move {
                while let Some(chunk) = stdin_rx.recv().await {
                    queued_bytes.fetch_sub(chunk.len(), Ordering::Relaxed);
                    if to.write_all(&chunk).await.is_err() {
                        break;
                    }
                }
                let _ = to.shutdown().await;
            });
            let mut buf = vec![0u8; 16 * 1024];
            loop {
                let read = tokio::select! {
                    read = from.read(&mut buf) => read,
                    _ = &mut cancel_rx => break,
                    _ = tokio::time::sleep(Duration::from_secs(SSH_API_IDLE_TIMEOUT_SECS)) => break,
                };
                match read {
                    Ok(n) if n > 0 && handle.data(channel, buf[..n].to_vec()).await.is_ok() => {}
                    _ => break,
                }
            }
            asks.abort();
            let _ = handle.eof(channel).await;
            let _ = handle.close(channel).await;
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_git_ssh_commands_and_rejects_injection() {
        assert_eq!(
            parse_git_exec_command("git-upload-pack '/default/my-repo.git'"),
            Ok(GitCommand::UploadPack {
                org: "default".into(),
                repo: "my-repo".into()
            })
        );
        assert_eq!(
            parse_git_exec_command("git-receive-pack 'acme/app'"),
            Ok(GitCommand::ReceivePack {
                org: "acme".into(),
                repo: "app".into()
            })
        );
        assert!(parse_git_exec_command("git-upload-pack 'default/repo; id'").is_err());
        assert!(parse_git_exec_command("sh -c id").is_err());
        assert!(parse_git_exec_command("git-receive-pack '../etc/passwd'").is_err());
        assert!(parse_git_exec_command("git-upload-pack '-flag/repo'").is_err());
    }
}
