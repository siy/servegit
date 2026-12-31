use crate::error::{AppError, AppResult};
use crate::service::AppState;
use serde::{Deserialize, Serialize};
use servegit_core::{ZERO_OID, validate_oid};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::OwnedRwLockReadGuard;

const MAX_HOOK_PAYLOAD_BYTES: u64 = 1024 * 1024; // 1 MiB cap
const HOOK_READ_TIMEOUT_SECS: u64 = 10;

#[derive(Debug, Clone)]
pub struct HookSession {
    pub repo_id: i64,
    pub principal_id: i64,
    pub principal_name: String,
    pub evaluated: bool,
    pub pushed_updates: Vec<HookRefUpdate>,
    /// `AppState.gate`, held from the hook until the push is recorded.
    pub gate: Option<Arc<OwnedRwLockReadGuard<()>>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookRefUpdate {
    pub old_oid: String,
    pub new_oid: String,
    pub ref_name: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct HookRequest {
    token: String,
    updates: Vec<HookRefUpdate>,
    /// Every commit the push brings, the ones below its tips too.
    commits: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct HookResponse {
    allowed: bool,
    #[serde(default)]
    message: Option<String>,
}

#[derive(Clone, Default)]
pub struct HookSessions {
    inner: Arc<Mutex<HashMap<String, HookSession>>>,
}

impl HookSessions {
    pub fn register(&self, token: String, session: HookSession) {
        self.inner
            .lock()
            .expect("hook sessions mutex poisoned")
            .insert(token, session);
    }

    pub fn take(&self, token: &str) -> Option<HookSession> {
        self.inner
            .lock()
            .expect("hook sessions mutex poisoned")
            .remove(token)
    }

    /// Atomically claim single-use evaluation of a hook session.
    pub fn begin_evaluate(&self, token: &str) -> Option<(i64, i64, String)> {
        let mut map = self.inner.lock().expect("hook sessions mutex poisoned");
        let sess = map.get_mut(token)?;
        if sess.evaluated {
            return None;
        }
        sess.evaluated = true;
        Some((sess.repo_id, sess.principal_id, sess.principal_name.clone()))
    }

    pub fn hold_gate(&self, token: &str, guard: OwnedRwLockReadGuard<()>) {
        let mut map = self.inner.lock().expect("hook sessions mutex poisoned");
        if let Some(sess) = map.get_mut(token) {
            sess.gate = Some(Arc::new(guard));
        }
    }

    pub fn record_updates(&self, token: &str, updates: Vec<HookRefUpdate>) {
        let mut map = self.inner.lock().expect("hook sessions mutex poisoned");
        if let Some(sess) = map.get_mut(token) {
            sess.pushed_updates = updates;
        }
    }
}

/// Start the Unix domain socket listener for `pre-receive` hook verification.
pub fn bind_hook_socket(run_dir: &Path, socket_path: &Path) -> AppResult<UnixListener> {
    std::fs::create_dir_all(run_dir)?;
    std::fs::set_permissions(run_dir, std::fs::Permissions::from_mode(0o700))?;
    if socket_path.exists() {
        std::fs::remove_file(socket_path)?;
    }
    let listener = UnixListener::bind(socket_path)?;
    std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

pub async fn serve_hook_socket(listener: UnixListener, state: AppState) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let st = state.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle_hook_connection(stream, st).await {
                        tracing::warn!("hook connection error: {e}");
                    }
                });
            }
            Err(e) => {
                tracing::warn!("transient hook socket accept error: {e}");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

fn verify_peer_uid(stream: &UnixStream) -> AppResult<()> {
    let my_uid = unsafe { libc::geteuid() };
    let fd = stream.as_raw_fd();

    #[cfg(target_os = "macos")]
    {
        let mut peer_uid: libc::uid_t = 0;
        let mut peer_gid: libc::gid_t = 0;
        let rc = unsafe { libc::getpeereid(fd, &mut peer_uid, &mut peer_gid) };
        if rc != 0 || peer_uid != my_uid {
            return Err(AppError::forbidden("hook peer UID mismatch"));
        }
    }

    #[cfg(target_os = "linux")]
    {
        let mut cred = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast(),
                &mut len,
            )
        };
        if rc != 0 || cred.uid != my_uid {
            return Err(AppError::forbidden("hook peer UID mismatch"));
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        compile_error!("verify_peer_uid is only implemented for macOS and Linux");
    }

    Ok(())
}

async fn handle_hook_connection(stream: UnixStream, state: AppState) -> AppResult<()> {
    verify_peer_uid(&stream)?;
    let (reader, mut writer) = stream.into_split();
    let mut limited = BufReader::new(reader.take(MAX_HOOK_PAYLOAD_BYTES));
    let mut line = String::new();
    let n = tokio::time::timeout(
        Duration::from_secs(HOOK_READ_TIMEOUT_SECS),
        limited.read_line(&mut line),
    )
    .await
    .map_err(|_| AppError::invalid("hook read timed out"))??;

    if n == 0 || !line.ends_with('\n') {
        let resp = HookResponse {
            allowed: false,
            message: Some("hook payload empty or exceeds size limit".into()),
        };
        let mut out = serde_json::to_string(&resp)?;
        out.push('\n');
        let _ = writer.write_all(out.as_bytes()).await;
        return Ok(());
    }

    let req: HookRequest = match serde_json::from_str(&line) {
        Ok(r) => r,
        Err(e) => {
            let resp = HookResponse {
                allowed: false,
                message: Some(format!("invalid hook payload: {e}")),
            };
            let mut out = serde_json::to_string(&resp)?;
            out.push('\n');
            writer.write_all(out.as_bytes()).await?;
            return Ok(());
        }
    };

    let guard = state.gate.clone().read_owned().await;
    state.hook_sessions.hold_gate(&req.token, guard);
    let resp = evaluate_pre_receive(&state, &req).await;
    let mut out = serde_json::to_string(&resp)?;
    out.push('\n');
    writer.write_all(out.as_bytes()).await?;
    Ok(())
}

async fn evaluate_pre_receive(state: &AppState, req: &HookRequest) -> HookResponse {
    let Some((repo_id, principal_id, principal_name)) =
        state.hook_sessions.begin_evaluate(&req.token)
    else {
        return HookResponse {
            allowed: false,
            message: Some("invalid, expired, or already-used push session".into()),
        };
    };

    if req.updates.len() > state.config.max_refs_per_push {
        return HookResponse {
            allowed: false,
            message: Some(format!(
                "push updates {} refs, exceeding limit of {}",
                req.updates.len(),
                state.config.max_refs_per_push
            )),
        };
    }

    let repo = match state.get_repo_by_id(repo_id) {
        Ok(r) => r,
        Err(e) => {
            return HookResponse {
                allowed: false,
                message: Some(format!("failed to load repository config: {e}")),
            };
        }
    };

    let own_staging_prefix = format!("refs/staging/{principal_id}/");

    for u in &req.updates {
        if validate_oid(&u.old_oid).is_err() || validate_oid(&u.new_oid).is_err() {
            return HookResponse {
                allowed: false,
                message: Some(format!("invalid OID in ref update for '{}'", u.ref_name)),
            };
        }

        let r = u.ref_name.as_str();
        let r_lower = r.to_ascii_lowercase();

        // Server-owned ref namespaces are 100% read-only over SSH (even for admins).
        if r_lower.starts_with("refs/pull/")
            || r_lower.starts_with("refs/trials/")
            || r_lower.starts_with("refs/merge-queue/")
        {
            return HookResponse {
                allowed: false,
                message: Some(format!(
                    "direct push to server-owned ref '{}' is forbidden",
                    u.ref_name
                )),
            };
        }

        if r_lower.starts_with("refs/staging/") {
            if !r.starts_with(&own_staging_prefix) {
                return HookResponse {
                    allowed: false,
                    message: Some(format!(
                        "staging pushes must be under '{own_staging_prefix}', got '{}'",
                        u.ref_name
                    )),
                };
            }
            continue;
        }

        if let Some(branch) = r.strip_prefix("refs/heads/") {
            if repo.config.is_protected_branch(branch) {
                return HookResponse {
                    allowed: false,
                    message: Some(format!(
                        "direct push to protected branch '{branch}' is forbidden; open a PR and enqueue it"
                    )),
                };
            }
            continue;
        }

        if r.starts_with("refs/tags/") {
            continue;
        }

        return HookResponse {
            allowed: false,
            message: Some(format!(
                "push to unsupported ref namespace '{}' is forbidden",
                u.ref_name
            )),
        };
    }

    if let Err(e) = state.accept_push(&repo, &principal_name, &req.updates, &req.commits).await {
        return HookResponse { allowed: false, message: Some(e.to_string()) };
    }

    state
        .hook_sessions
        .record_updates(&req.token, req.updates.clone());

    HookResponse {
        allowed: true,
        message: None,
    }
}

/// Entrypoint executed by Git as the `pre-receive` hook.
pub fn run_pre_receive_client() -> i32 {
    let Ok(sock_path) = std::env::var("SERVEGIT_HOOK_SOCKET") else {
        eprintln!("servegit pre-receive: missing SERVEGIT_HOOK_SOCKET");
        return 1;
    };
    let Ok(token) = std::env::var("SERVEGIT_HOOK_TOKEN") else {
        eprintln!("servegit pre-receive: missing SERVEGIT_HOOK_TOKEN");
        return 1;
    };
    let max_refs: usize = std::env::var("SERVEGIT_MAX_REFS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(256);

    let mut updates = Vec::new();
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            eprintln!("servegit pre-receive: failed reading stdin");
            return 1;
        };
        if line.trim().is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() != 3 {
            eprintln!("servegit pre-receive: malformed ref update line");
            return 1;
        }
        if updates.len() >= max_refs {
            eprintln!("servegit: push rejected: exceeds limit of {max_refs} refs");
            return 1;
        }
        updates.push(HookRefUpdate {
            old_oid: parts[0].to_string(),
            new_oid: parts[1].to_string(),
            ref_name: parts[2].to_string(),
        });
    }

    // Asked here and not in the daemon: until this hook says yes, only git's own children see the new objects.
    let mut commits = Vec::new();
    let tips: Vec<&str> = updates.iter().map(|u| u.new_oid.as_str()).filter(|o| *o != ZERO_OID).collect();
    if !tips.is_empty() {
        match std::process::Command::new("git").arg("rev-list").args(&tips).args(["--not", "--all"]).output() {
            Ok(out) if out.status.success() => commits.extend(String::from_utf8_lossy(&out.stdout).lines().map(str::to_string)),
            _ => {
                eprintln!("servegit pre-receive: failed listing the pushed commits");
                return 1;
            }
        }
    }

    let mut stream = match StdUnixStream::connect(&sock_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("servegit pre-receive: failed connecting to daemon: {e}");
            return 1;
        }
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(HOOK_READ_TIMEOUT_SECS)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(HOOK_READ_TIMEOUT_SECS)));

    let req = HookRequest { token, updates, commits };
    let mut payload = match serde_json::to_string(&req) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("servegit pre-receive: serialization error: {e}");
            return 1;
        }
    };
    payload.push('\n');

    if let Err(e) = stream.write_all(payload.as_bytes()) {
        eprintln!("servegit pre-receive: write failed: {e}");
        return 1;
    }

    let mut reader = std::io::BufReader::new(stream);
    let mut resp_line = String::new();
    if let Err(e) = reader.read_line(&mut resp_line) {
        eprintln!("servegit pre-receive: read failed: {e}");
        return 1;
    }

    match serde_json::from_str::<HookResponse>(&resp_line) {
        Ok(resp) if resp.allowed => 0,
        Ok(resp) => {
            eprintln!(
                "servegit: push rejected: {}",
                resp.message.unwrap_or_else(|| "policy violation".into())
            );
            1
        }
        Err(e) => {
            eprintln!("servegit pre-receive: invalid daemon response: {e}");
            1
        }
    }
}
