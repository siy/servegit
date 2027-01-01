pub mod api;
pub mod backup;
pub mod claims;
pub mod config;
pub mod db;
pub mod error;
pub mod flaky;
pub mod gate;
pub mod git;
pub mod hook;
pub mod import;
pub mod issues;
pub mod merge;
pub mod mirror;
pub mod queue;
pub mod repack;
pub mod service;
pub mod ssh;
pub mod stacks_approvals;
pub mod status;
pub mod tokens;

use crate::config::ServerConfig;
use crate::db::Db;
use crate::error::{AppError, AppResult};
use crate::git::InstanceLock;
use crate::service::AppState;
use servegit_core::ErrorCode;
use std::net::SocketAddr;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

const STOP_WAIT: Duration = Duration::from_secs(15);

pub struct RunningServer {
    pub http_addr: SocketAddr,
    pub ssh_addr: SocketAddr,
    pub state: AppState,
    _instance_lock: InstanceLock,
    tasks: Vec<JoinHandle<()>>,
}

impl RunningServer {
    /// Take no new work, wait for the running work, end. What does not end within `STOP_WAIT`
    /// is cut off; the next start recovers it as after a crash.
    pub async fn shutdown(self) {
        let idle = tokio::time::timeout(STOP_WAIT, self.state.gate.write()).await;
        if idle.is_err() {
            tracing::warn!("work still running after {STOP_WAIT:?}, stopping without it");
        }
        // Never opened again: a request that waited must not begin while the process ends.
        std::mem::forget(idle);
        for t in self.tasks {
            t.abort();
        }
    }
}

/// The first step of everything that works in a data folder: it is there, it belongs to the user of this
/// process, and nobody else can look into it. What root writes there, a server of another user cannot save.
pub fn own_data_dir(dir: &Path) -> AppResult<()> {
    let about = |e: std::io::Error| AppError::internal(format!("data folder {}: {e}", dir.display()));
    std::fs::create_dir_all(dir).map_err(about)?;
    let (owner, me) = (std::fs::metadata(dir).map_err(about)?.uid(), unsafe { libc::geteuid() });
    if owner != me {
        let dir = dir.display();
        return Err(AppError::forbidden(format!("data folder {dir} belongs to user {owner}, this is user {me}: run it as {owner}")));
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).map_err(about)
}

/// How long a start waits for the server before it to be gone.
const LOCK_WAIT: Duration = Duration::from_secs(10);

/// A killed server holds its lock until the kernel is done with it, and whoever restarts it does not wait for that.
async fn wait_for_instance_lock(path: &Path) -> AppResult<InstanceLock> {
    let start = Instant::now();
    loop {
        match git::acquire_instance_lock(path) {
            Err(e) if e.code == ErrorCode::Conflict && start.elapsed() < LOCK_WAIT => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            end => return end,
        }
    }
}

/// Boot the full servegitd server (HTTP + SSH + hook socket + periodic reconciler).
/// Usable both from `main.rs` and directly from integration tests on ephemeral ports.
pub async fn start_server(config: ServerConfig) -> AppResult<RunningServer> {
    let ver = git::verify_git_version().await?;
    tracing::info!(git_major = ver.0, git_minor = ver.1, "verified Git version");

    own_data_dir(&config.data_dir)?;
    let instance_lock = wait_for_instance_lock(&config.pid_lock_path()).await?;
    backup::remove_leftover(&config.backup_tmp_dir())?;
    git::ensure_pre_receive_symlink(&config.hooks_dir(), config.hook_binary.as_deref())?;

    let db = Db::open(&config.db_path(), &config.default_org)?;
    let state = AppState::new(config.clone(), db);

    // Crash recovery BEFORE binding public listeners.
    state.startup_recovery().await?;

    let hook_listener = hook::bind_hook_socket(&config.run_dir(), &config.hook_socket_path())?;
    let http_listener = TcpListener::bind(&config.http_addr).await?;
    let http_addr = http_listener.local_addr()?;
    let _ = state.http_at.set(http_addr);
    let ssh_listener = TcpListener::bind(&config.ssh_addr).await?;
    let ssh_addr = ssh_listener.local_addr()?;

    let hook_state = state.clone();
    let hook_task = tokio::spawn(async move {
        hook::serve_hook_socket(hook_listener, hook_state).await;
    });

    let router = api::router(state.clone());
    let http_task = tokio::spawn(async move {
        if let Err(e) = axum::serve(http_listener, router).await {
            tracing::error!("HTTP server exited with error: {e}");
        }
    });

    let ssh_state = state.clone();
    let ssh_task = tokio::spawn(async move {
        if let Err(e) = ssh::run_ssh_server(ssh_listener, ssh_state).await {
            tracing::error!("SSH server exited with error: {e}");
        }
    });

    let queue_state = state.clone();
    let queue_task = tokio::spawn(async move {
        loop {
            queue_state.queue_wake.notified().await;
            let _gate = queue_state.gate.read().await;
            if let Err(e) = queue_state.advance_all_queues().await {
                tracing::warn!("queue pass failed: {e}");
            }
        }
    });

    let rec_state = state.clone();
    let rec_interval = config.reconcile_interval_secs.max(1);
    let rec_task = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(rec_interval));
        ticker.tick().await;
        loop {
            ticker.tick().await;
            let _gate = rec_state.gate.read().await;
            if let Err(e) = rec_state.run_reconcile_pass().await {
                tracing::warn!("periodic reconcile pass failed: {e}");
            }
        }
    });

    let mut tasks = vec![hook_task, http_task, ssh_task, rec_task, queue_task];
    tasks.push(tokio::spawn(repack::run(state.clone())));
    for (repo, address) in config.mirrors {
        tasks.push(tokio::spawn(mirror::run(state.clone(), repo, address)));
    }

    tracing::info!(%http_addr, %ssh_addr, "servegitd listening");
    Ok(RunningServer {
        http_addr,
        ssh_addr,
        state,
        _instance_lock: instance_lock,
        tasks,
    })
}
