//! Once a night: the loose refs into one file, the loose objects and small packs into bigger ones,
//! and the graph of the commits anew.
//!
//! No object is dropped, also none that only a row of the database names. The gate is not taken:
//! git keeps readers and pushes right during a repack, and so they go on.
//!
//! Power cut: git forces the new pack and its index to the disk before it removes what they replace,
//! but not their names in the folder, and it has no setting for that. The file system must keep the
//! order of the two, as one with a single journal (ext4, XFS) does.

use crate::error::{AppError, AppResult};
use crate::git;
use crate::service::AppState;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const HOUR: u64 = 3600;
const DAY: Duration = Duration::from_secs(24 * HOUR);
const TIMEOUT: Duration = Duration::from_secs(2 * HOUR);
/// How long the output of a build can be read.
const KEEP_LOGS: Duration = Duration::from_secs(30 * 24 * HOUR);

/// Every day in the hour `repack_hour_utc`; a server started within it does it at once.
pub async fn run(state: AppState) {
    let mut done = None;
    loop {
        let hours = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() / HOUR);
        if hours % 24 == u64::from(state.config.repack_hour_utc) && done != Some(hours) {
            done = Some(hours);
            if let Err(e) = night(&state).await {
                tracing::warn!("repack failed: {e}");
            }
        }
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
}

async fn night(state: &AppState) -> AppResult<()> {
    let _maintenance = state.maintenance.lock().await;
    remove_old(&state.config.logs_dir(), KEEP_LOGS, |_| true);
    for repo in state.list_all_repos_public()? {
        let path = state.repo_path(&repo.org, &repo.name);
        let name = format!("{}/{}", repo.org, repo.name);
        // What a repack that was cut off left behind.
        remove_old(&path.join("objects/pack"), DAY, |f| f.starts_with("tmp_") || f.starts_with(".tmp-"));
        // The graph, as the import writes it: it keeps the record of a push quick in a repository of many refs.
        for args in [
            &["pack-refs", "--all"][..],
            &["repack", "-q", "-d", "--geometric=2"],
            &["commit-graph", "write", "--reachable"],
        ] {
            if let Err(e) = git_as_group(&path, args).await {
                tracing::warn!(repo = name, "git {} failed: {e}", args[0]);
            }
        }
        tracing::info!(repo = name, "repacked");
    }
    Ok(())
}

fn remove_old(dir: &Path, age: Duration, which: fn(&str) -> bool) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let old = entry.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|e| e > age));
        if old && which(&entry.file_name().to_string_lossy()) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// A repack works for long in processes of its own. When the server stops, all of them are told to
/// end: the next start refuses to begin while a git process works on the repositories.
struct Group(i32);

impl Drop for Group {
    fn drop(&mut self) {
        unsafe { libc::kill(-self.0, libc::SIGTERM) };
    }
}

async fn git_as_group(repo: &Path, args: &[&str]) -> AppResult<()> {
    let mut git = git::git_command();
    git.arg("--git-dir").arg(repo).args(args);
    git.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    let child = git.process_group(0).kill_on_drop(false).spawn()?;
    let group = Group(child.id().expect("not waited for yet") as i32);
    let out = tokio::time::timeout(TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| AppError::git(format!("not done after {TIMEOUT:?}")))??;
    std::mem::forget(group);
    if !out.status.success() {
        return Err(AppError::git(String::from_utf8_lossy(&out.stderr).trim().to_string()));
    }
    Ok(())
}
