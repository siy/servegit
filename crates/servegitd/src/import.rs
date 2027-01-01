//! `servegitd import`: how a repository gets its first main. The daemon is stopped; afterwards only the queue moves main.

use crate::db::insert_audit_tx;
use crate::error::{AppError, AppResult};
use crate::git;
use crate::service::AppState;
use rusqlite::{OptionalExtension, params};
use serde_json::json;
use servegit_core::*;
use std::path::Path;

/// A first fetch of a large repository takes longer than any call of the running server may.
const FETCH_SECS: u64 = 3600;

async fn git_ok(repo: Option<&Path>, args: &[&str]) -> AppResult<String> {
    let out = git::run_git_output(repo, args, None, FETCH_SECS).await?;
    if !out.status.success() {
        return Err(AppError::git(format!("git {} failed: {}", args[0], String::from_utf8_lossy(&out.stderr).trim())));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

impl AppState {
    /// Takes branches and tags of the bare repository `source`, and its pull request heads as `refs/archive/pull/*`.
    /// Only where no branch is yet, or where an import was cut off: the file `importing` in the repository says so, for git
    /// creates the refs one after the other. After a kill it is simply called again. With `approvals`, one rule for all paths.
    pub async fn import_repo(
        &self, org: &str, name: &str, source: &Path, approvals: Option<u32>, default_branch: Option<String>,
    ) -> AppResult<Repo> {
        git::verify_git_version().await?;
        let source = source.canonicalize()?;
        let default_branch = self.default_branch_of(&source, default_branch).await?;
        let admin = self.db.with_conn(|c| {
            let admin = c.query_row("SELECT id FROM principals WHERE is_admin = 1 ORDER BY id LIMIT 1", [], |r| r.get(0)).optional()?;
            admin.ok_or_else(|| AppError::conflict("there is no admin yet: run `servegitd init-admin` first"))
        })?;
        let mut repo = match self.get_repo(org, name) {
            Err(e) if e.code == ErrorCode::NotFound => {
                let req = CreateRepoRequest { org: Some(org.into()), name: name.into(), default_branch: Some(default_branch.clone()), config: None };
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
            let rule = PathApprovalRule { path_glob: "**".into(), required_count, required_approvers: Vec::new(), hand_edits_allowed: Vec::new() };
            let config = RepoConfig { approval_rules: vec![rule], ..repo.config.clone() };
            repo = self.update_repo_config(admin, &repo, config)?;
        }
        if repo.default_branch != default_branch {
            self.set_default_branch(admin, &repo, &default_branch).await?;
            repo.default_branch = default_branch;
        }
        let source = source.to_string_lossy();
        for args in [
            vec!["fetch", "--quiet", "--atomic", "--no-tags", "--", &source, "refs/heads/*:refs/heads/*", "refs/tags/*:refs/tags/*",
                 "refs/pull/*:refs/archive/pull/*"],
            vec!["pack-refs", "--all"],
            // Every push asks which commits are new against all refs: with many thousands of refs the graph answers four times faster.
            vec!["commit-graph", "write", "--reachable"],
        ] {
            git_ok(Some(&path), &args).await?;
        }
        std::fs::remove_file(&importing)?;
        Ok(repo)
    }

    /// `named`, or else what the HEAD of the source names; a branch that is there in any case.
    async fn default_branch_of(&self, source: &Path, named: Option<String>) -> AppResult<String> {
        let source = source.to_string_lossy();
        let refs = git_ok(None, &["ls-remote", "--symref", "--", &source]).await?;
        let head = || refs.lines().find_map(|l| l.strip_prefix("ref: refs/heads/")?.strip_suffix("\tHEAD"));
        let Some(branch) = named.as_deref().or_else(head) else {
            return Err(AppError::invalid("the HEAD of the source names no branch of it: say which one is the default, with --default-branch <name>"));
        };
        if !refs.lines().any(|l| l.split_once("\trefs/heads/").is_some_and(|(_, b)| b == branch)) {
            return Err(AppError::invalid(format!("the source has no branch '{branch}': name another one with --default-branch <name>")));
        }
        Ok(branch.to_string())
    }

    /// For a repository that was created before its content came.
    async fn set_default_branch(&self, admin: i64, repo: &Repo, branch: &str) -> AppResult<()> {
        validate_branch_name(branch).map_err(AppError::invalid)?;
        let head = format!("refs/heads/{branch}");
        git_ok(Some(&self.repo_path(&repo.org, &repo.name)), &["symbolic-ref", "HEAD", &head]).await?;
        self.db.with_immediate_tx(|tx| {
            tx.execute("UPDATE repos SET default_branch = ?1 WHERE id = ?2", params![branch, repo.id])?;
            insert_audit_tx(tx, Some(admin), "repo.default_branch", "repo", &format!("{}/{}", repo.org, repo.name), &json!({ "default_branch": branch }))
        })
    }
}
