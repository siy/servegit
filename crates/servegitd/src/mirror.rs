//! A second server that has the same branches and tags, for the day this one is gone.
//!
//! One task for each line of `mirrors`. It takes no lock and nobody waits for it: a second server
//! that is slow or away holds nothing up.
//!
//! A server restored from a backup pushes nothing until an admin removes the file `restored`: the
//! mirror may have what landed after the backup.

use crate::config::MirrorAddress;
use crate::error::{AppError, AppResult};
use crate::git;
use crate::service::AppState;
use std::path::Path;
use std::time::Duration;

/// After a failure, and at the latest without any event.
const AGAIN: Duration = Duration::from_secs(30);
/// Events come in bursts; one push takes them all.
const BURST: Duration = Duration::from_secs(1);
/// The first push may carry the whole repository.
const PUSH_TIMEOUT_SECS: u64 = 3600;

/// A second server that went silent ends the push within a minute, and nothing asks a terminal.
const SSH: &str = "core.sshCommand=ssh -o BatchMode=yes -o ConnectTimeout=15 -o ServerAliveInterval=15";

pub async fn run(state: AppState, repo: String, address: MirrorAddress) {
    let path = state.config.repos_dir().join(format!("{repo}.git"));
    let mut there: Option<Vec<(String, String)>> = None;
    let mut failing = false;
    let restored = state.config.restored_path();
    if restored.exists() {
        tracing::warn!(
            repo,
            "nothing is pushed to the mirror: this server comes from a backup, and the mirror may be newer. \
             Take from there what is missing here, then delete the file {}",
            restored.display()
        );
    }
    while restored.exists() {
        tokio::time::sleep(AGAIN).await;
    }
    loop {
        // From here on an event is kept, also one that comes during the push.
        let event = state.events_notify.notified();
        tokio::pin!(event);
        event.as_mut().enable();

        match bring(&path, &address, there.as_ref(), state.config.git_timeout_secs).await {
            Ok(refs) => {
                if failing || there.is_none() {
                    tracing::info!(repo, "the mirror has the same branches and tags");
                }
                (there, failing) = (Some(refs), false);
                let _ = tokio::time::timeout(AGAIN, event).await;
                tokio::time::sleep(BURST).await;
            }
            Err(why) => {
                if !failing {
                    tracing::warn!(repo, "the mirror is behind, tried again every {}s: {why}", AGAIN.as_secs());
                }
                failing = true;
                tokio::time::sleep(AGAIN).await;
            }
        }
    }
}

/// Make the branches and tags there the ones here, unless they are already. Returns them as they
/// were before the push: what changed during it is seen as a difference the next time.
async fn bring(
    path: &Path,
    address: &MirrorAddress,
    there: Option<&Vec<(String, String)>>,
    secs: u64,
) -> AppResult<Vec<(String, String)>> {
    let mut here = git::list_refs(path, "refs/heads/", secs).await?;
    // Without any branch here something is wrong here, and the mirror is what is left.
    if here.is_empty() {
        return Ok(here);
    }
    here.extend(git::list_refs(path, "refs/tags/", secs).await?);
    if there == Some(&here) {
        return Ok(here);
    }
    let push = [
        "-c", SSH, "-c", "http.lowSpeedLimit=1", "-c", "http.lowSpeedTime=60",
        "push", "--quiet", "--force", "--prune", "--", &address.0,
        "refs/heads/*:refs/heads/*", "refs/tags/*:refs/tags/*",
    ];
    let out = git::run_git_output(Some(path), &push, None, PUSH_TIMEOUT_SECS).await?;
    if !out.status.success() {
        // What git says is left out: it may hold the address, and the address a password.
        return Err(AppError::git(format!("git push: {}; run it by hand to see why", out.status)));
    }
    Ok(here)
}
