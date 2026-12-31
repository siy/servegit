//! `servegitd import`: how a repository gets its first main. The daemon is stopped; afterwards only the queue moves main.

use crate::error::{AppError, AppResult};
use crate::git;
use crate::service::AppState;
use rusqlite::OptionalExtension;
use servegit_core::*;
use std::path::Path;

/// A first fetch of a large repository takes longer than any call of the running server may.
const FETCH_SECS: u64 = 3600;

impl AppState {
    /// Takes branches and tags of the bare repository `source`, and its pull request heads as `refs/archive/pull/*`.
    /// Only where no branch is yet, or where an import was cut off: the file `importing` in the repository says so, for git
    /// creates the refs one after the other. After a kill it is simply called again. With `approvals`, one rule for all paths.
    pub async fn import_repo(&self, org: &str, name: &str, source: &Path, approvals: Option<u32>) -> AppResult<Repo> {
        git::verify_git_version().await?;
        let source = source.canonicalize()?;
        let admin = self.db.with_conn(|c| {
            let admin = c.query_row("SELECT id FROM principals WHERE is_admin = 1 ORDER BY id LIMIT 1", [], |r| r.get(0)).optional()?;
            admin.ok_or_else(|| AppError::conflict("there is no admin yet: run `servegitd init-admin` first"))
        })?;
        let mut repo = match self.get_repo(org, name) {
            Err(e) if e.code == ErrorCode::NotFound => {
                let req = CreateRepoRequest { org: Some(org.into()), name: name.into(), default_branch: None, config: None };
                self.create_repo(admin, req).await?
            }
            found => found?,
        };
        let path = self.repo_path(org, name);
        let importing = path.join("importing");
        if importing.exists() {
            git::reap_stale_locks(&path)?;
        } else if !git::list_refs(&path, "refs/heads/", self.config.git_timeout_secs).await?.is_empty() {
            return Err(AppError::conflict(format!("'{org}/{name}' has branches already; import is only for an empty repository")));
        }
        std::fs::write(&importing, "")?;
        if let Some(required_count) = approvals {
            let rule = PathApprovalRule { path_glob: "**".into(), required_count, required_approvers: Vec::new() };
            let config = RepoConfig { approval_rules: vec![rule], ..repo.config.clone() };
            repo = self.update_repo_config(admin, &repo, config)?;
        }
        let source = source.to_string_lossy();
        for args in [
            vec!["fetch", "--quiet", "--atomic", "--no-tags", "--", &source, "refs/heads/*:refs/heads/*", "refs/tags/*:refs/tags/*",
                 "refs/pull/*:refs/archive/pull/*"],
            vec!["pack-refs", "--all"],
            // Every push asks which commits are new against all refs: with many thousands of refs the graph answers four times faster.
            vec!["commit-graph", "write", "--reachable"],
        ] {
            let out = git::run_git_output(Some(&path), &args, None, FETCH_SECS).await?;
            if !out.status.success() {
                return Err(AppError::git(format!("git {} failed: {}", args[0], String::from_utf8_lossy(&out.stderr).trim())));
            }
        }
        std::fs::remove_file(&importing)?;
        if git::resolve_ref(&path, &format!("refs/heads/{}", repo.default_branch), self.config.git_timeout_secs).await?.is_none() {
            tracing::warn!("the source has no branch '{}'", repo.default_branch);
        }
        Ok(repo)
    }
}
