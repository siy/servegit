use crate::db::{insert_audit_tx, insert_event_tx, now_ms};
use crate::error::{AppError, AppResult};
use crate::git::{self, RefUpdate};
use crate::merge::{self, MergeOutcome};
use crate::service::AppState;
use rusqlite::{OptionalExtension, params};
use serde_json::json;
use servegit_core::*;
use std::collections::{BTreeSet, HashSet};

/// What approval needs to know of a PR's content. Kept per head: asked for every waiting PR in every pass of the queue.
/// The branch below may move on meanwhile; then this names too many files and commits, never too few.
pub struct PrFacts {
    pub changed: ChangedFilesSummary,
    pub commits: HashSet<String>,
}
pub type FactsKey = (i64, String, Option<String>, String);

impl AppState {
    pub(crate) async fn pr_facts(&self, repo: &Repo, pr: &PullRequest) -> AppResult<std::sync::Arc<PrFacts>> {
        let head = pr.restacked_oid.as_deref().unwrap_or(&pr.head_oid);
        let key: FactsKey = (pr.id, pr.base_branch.clone(), pr.depends_on_pr.and(pr.parent_base_oid.clone()), head.to_string());
        if let Some(f) = self.pr_facts.lock().expect("pr facts").get(&key) {
            return Ok(f.clone());
        }
        let below = key.2.as_deref();
        let path = self.repo_path(&repo.org, &repo.name);
        let (commits, changed) = tokio::try_join!(
            git::commits_of(&path, &pr.head_oid, &pr.base_branch, below, self.config.git_timeout_secs),
            self.pr_effective_changed_files(repo, pr),
        )?;
        let facts = std::sync::Arc::new(PrFacts { changed, commits });
        let mut all = self.pr_facts.lock().expect("pr facts");
        if all.len() >= 10_000 {
            all.clear();
        }
        all.insert(key, facts.clone());
        Ok(facts)
    }

    /// Everybody who pushed one of these commits.
    fn pushers_of(&self, repo_id: i64, commits: &HashSet<String>) -> AppResult<HashSet<String>> {
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT p.name FROM pushes u JOIN principals p ON p.id = u.principal_id WHERE u.repo_id = ?1 AND u.oid = ?2")?;
            let mut out = HashSet::new();
            for c in commits {
                for name in stmt.query_map(params![repo_id, c], |r| r.get::<_, String>(0))? {
                    out.insert(name?);
                }
            }
            Ok(out)
        })
    }

    pub fn list_all_repos_public(&self) -> AppResult<Vec<Repo>> {
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT r.id, o.slug, r.name, r.default_branch, r.config_json, r.created_at
                 FROM repos r JOIN orgs o ON o.id = r.org_id",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                ))
            })?;
            let mut out = Vec::new();
            for row in rows {
                let (id, org, name, default_branch, config_json, created_at) = row?;
                let config: RepoConfig = serde_json::from_str(&config_json)?;
                out.push(Repo {
                    id,
                    org,
                    name,
                    default_branch,
                    config,
                    created_at,
                });
            }
            Ok(out)
        })
    }

    pub fn record_pr_head_history(&self, pr_id: i64, head_oid: &str) -> AppResult<()> {
        self.db.with_immediate_tx(|tx| {
            tx.execute(
                "INSERT OR IGNORE INTO pr_head_history (pr_id, head_oid, recorded_at) VALUES (?1, ?2, ?3)",
                params![pr_id, head_oid, now_ms()],
            )?;
            Ok(())
        })
    }

    /// Helper to delete `refs/pull/<n>/restacked` when `restacked_oid` is cleared.
    pub async fn delete_restacked_ref_locked(&self, repo: &Repo, pr_number: i64) {
        let repo_path = self.repo_path(&repo.org, &repo.name);
        let r = format!("refs/pull/{pr_number}/restacked");
        if let Ok(Some(oid)) = git::resolve_ref(&repo_path, &r, self.config.git_timeout_secs).await {
            let _ = git::update_refs_atomic(
                &repo_path,
                &[RefUpdate {
                    ref_name: r,
                    old_oid: oid,
                    new_oid: ZERO_OID.to_string(),
                }],
                self.config.git_timeout_secs,
            )
            .await;
        }
    }

    /// Find the newest commit of parent PR `parent_pr_id` (checking restacked_oid, current head, and
    /// historical pushed heads) that is an ancestor of `child_head_oid`, falling back to `merge-base`.
    pub async fn find_parent_base_oid(
        &self,
        repo: &Repo,
        parent_pr_id: i64,
        child_head_oid: &str,
    ) -> AppResult<Option<String>> {
        let repo_path = self.repo_path(&repo.org, &repo.name);
        let (parent_head, parent_restacked, history): (String, Option<String>, Vec<String>) =
            self.db.with_conn(|conn| {
                let (head, restacked): (String, Option<String>) = conn.query_row(
                    "SELECT head_oid, restacked_oid FROM pull_requests WHERE id = ?1",
                    params![parent_pr_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                let mut stmt = conn.prepare(
                    "SELECT head_oid FROM pr_head_history WHERE pr_id = ?1 ORDER BY id DESC",
                )?;
                let hist: Vec<String> = stmt
                    .query_map(params![parent_pr_id], |r| r.get(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok((head, restacked, hist))
            })?;

        if let Some(ref restacked) = parent_restacked {
            if git::is_ancestor(
                &repo_path,
                restacked,
                child_head_oid,
                self.config.git_timeout_secs,
            )
            .await
            .unwrap_or(false)
            {
                return Ok(Some(restacked.clone()));
            }
        }

        // 1. Direct containment check starting from parent's current head, then newest historical head.
        if git::is_ancestor(
            &repo_path,
            &parent_head,
            child_head_oid,
            self.config.git_timeout_secs,
        )
        .await?
        {
            return Ok(Some(parent_head));
        }

        for hist_oid in &history {
            if hist_oid == &parent_head {
                continue;
            }
            if git::is_ancestor(
                &repo_path,
                hist_oid,
                child_head_oid,
                self.config.git_timeout_secs,
            )
            .await
            .unwrap_or(false)
            {
                return Ok(Some(hist_oid.clone()));
            }
        }

        // 2. Fall back to merge-base(parent_head, child_head) (handles child branched mid-parent).
        git::merge_base(
            &repo_path,
            &parent_head,
            child_head_oid,
            self.config.git_timeout_secs,
        )
        .await
    }

    /// Compute effective changed files for a PR:
    /// - For stacked PRs, diffs `<V_tree>..effective_head` so only the PR's own changes are shown
    ///   even after it merges `main`.
    /// - For unstacked PRs, uses three-dot diff `base_branch...effective_head`.
    pub async fn pr_effective_changed_files(
        &self,
        repo: &Repo,
        pr: &PullRequest,
    ) -> AppResult<ChangedFilesSummary> {
        let repo_path = self.repo_path(&repo.org, &repo.name);
        let effective_head = pr.restacked_oid.as_deref().unwrap_or(&pr.head_oid);
        let live_base = git::resolve_ref(
            &repo_path,
            &format!("refs/heads/{}", pr.base_branch),
            self.config.git_timeout_secs,
        )
        .await?
        .unwrap_or_else(|| pr.base_oid.clone());

        if pr.depends_on_pr.is_some() {
            if let Some(ref parent_base_oid) = pr.parent_base_oid {
                if let MergeOutcome::Clean { tree_oid: v_tree } =
                    merge::compute_stack_virtual_base_tree(
                        &repo_path,
                        parent_base_oid,
                        &live_base,
                        effective_head,
                        &repo.config.merge_drivers,
                        self.config.git_timeout_secs,
                    )
                    .await?
                {
                    return git::changed_files_from_base(
                        &repo_path,
                        &v_tree,
                        effective_head,
                        false,
                        repo.config.changed_files_limit,
                        self.config.git_timeout_secs,
                    )
                    .await;
                }
            }
        }

        git::changed_files(
            &repo_path,
            &live_base,
            effective_head,
            repo.config.changed_files_limit,
            self.config.git_timeout_secs,
        )
        .await
    }

    /// Approve a PR on its exact current effective head commit.
    /// Hard-enforces: no self-approval; server computes trusted base tree from protected main / parent.
    pub async fn approve_pr(
        &self,
        actor: &Principal,
        repo: &Repo,
        pr_number: i64,
        req: ApprovePrRequest,
    ) -> AppResult<PrApproval> {
        let _guard = self.coordinator.lock_repo(repo.id).await;
        let pr = self.get_pr_row(repo.id, pr_number)?;
        if pr.state != PrState::Open {
            return Err(AppError::conflict(format!(
                "cannot approve PR #{pr_number} in state '{:?}'",
                pr.state
            )));
        }
        if pr.author == actor.name {
            return Err(AppError::forbidden(
                "authors cannot approve their own pull request",
            ));
        }

        if self.pushers_of(repo.id, &self.pr_facts(repo, &pr).await?.commits)?.contains(&actor.name) {
            return Err(AppError::forbidden("whoever pushed a commit of a pull request cannot approve it"));
        }

        let effective_head = pr.restacked_oid.as_deref().unwrap_or(&pr.head_oid).to_string();
        if let Some(ref expected) = req.expected_head_oid {
            validate_oid(expected).map_err(AppError::invalid)?;
            if expected != &effective_head {
                return Err(AppError::with_details(
                    ErrorCode::Conflict,
                    format!(
                        "PR #{pr_number} effective head is {effective_head}, expected {expected}"
                    ),
                    json!({ "actual_head_oid": effective_head, "expected_head_oid": expected }),
                ));
            }
        }

        let repo_path = self.repo_path(&repo.org, &repo.name);
        let live_base = git::resolve_ref(
            &repo_path,
            &format!("refs/heads/{}", pr.base_branch),
            self.config.git_timeout_secs,
        )
        .await?
        .ok_or_else(|| {
            AppError::conflict(format!("base branch '{}' does not exist", pr.base_branch))
        })?;

        let (orig_base_oid, orig_base_tree_oid) = if pr.depends_on_pr.is_some() {
            let pbase = pr
                .parent_base_oid
                .clone()
                .ok_or_else(|| AppError::conflict("stacked PR is missing parent_base_oid"))?;
            match merge::compute_stack_virtual_base_tree(
                &repo_path,
                &pbase,
                &live_base,
                &effective_head,
                &repo.config.merge_drivers,
                self.config.git_timeout_secs,
            )
            .await?
            {
                MergeOutcome::Clean { tree_oid } => (pbase, tree_oid),
                MergeOutcome::Conflict { files, message } => {
                    return Err(AppError::with_details(
                        ErrorCode::Conflict,
                        format!("cannot compute clean stack base for approval: {message}"),
                        json!({ "files": files }),
                    ));
                }
            }
        } else {
            let m_in_pr = git::merge_base(
                &repo_path,
                &live_base,
                &effective_head,
                self.config.git_timeout_secs,
            )
            .await?
            .ok_or_else(|| {
                AppError::conflict("PR head has no common ancestor with protected base branch")
            })?;
            let tree = merge::rev_tree(&repo_path, &m_in_pr, self.config.git_timeout_secs).await?;
            (m_in_pr, tree)
        };

        let orig_head_tree_oid =
            merge::rev_tree(&repo_path, &effective_head, self.config.git_timeout_secs).await?;
        let now = now_ms();

        let approval = self.db.with_immediate_tx(|tx| {
            // Supersede any prior active/carried_over approval by the same approver on this PR.
            tx.execute(
                "UPDATE pr_approvals SET state = 'revoked', cancel_reason = 'superseded', updated_at = ?1
                 WHERE pr_id = ?2 AND approver_id = ?3 AND state IN ('active', 'carried_over')",
                params![now, pr.id, actor.id],
            )?;
            tx.execute(
                "INSERT INTO pr_approvals
                 (pr_id, repo_id, approver_id, orig_base_oid, orig_base_tree_oid,
                  orig_head_oid, orig_head_tree_oid, verified_head_oid, state, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'active', ?9, ?9)",
                params![
                    pr.id,
                    repo.id,
                    actor.id,
                    orig_base_oid,
                    orig_base_tree_oid,
                    effective_head,
                    orig_head_tree_oid,
                    effective_head,
                    now
                ],
            )?;
            let id = tx.last_insert_rowid();

            // Clear any old hand-resolution diff now that a fresh approval exists.
            tx.execute(
                "UPDATE pull_requests SET resolution_diff = NULL WHERE id = ?1",
                params![pr.id],
            )?;

            insert_audit_tx(
                tx,
                Some(actor.id),
                "pr.approve",
                "pull_request",
                &format!("{}/{}#{}", repo.org, repo.name, pr_number),
                &json!({
                    "pr_number": pr_number,
                    "orig_base_oid": orig_base_oid,
                    "orig_head_oid": effective_head,
                }),
            )?;
            insert_event_tx(
                tx,
                Some(repo.id),
                Some(actor.id),
                "pr.approved",
                "pull_request",
                &pr_number.to_string(),
                &json!({
                    "number": pr_number,
                    "approver": actor.name,
                    "head_oid": effective_head,
                }),
            )?;

            Ok(PrApproval {
                id,
                pr_number,
                approver: actor.name.clone(),
                orig_base_oid,
                orig_base_tree_oid,
                orig_head_oid: effective_head.clone(),
                orig_head_tree_oid,
                verified_head_oid: effective_head,
                state: ApprovalState::Active,
                cancel_reason: None,
                created_at: now,
                updated_at: now,
            })
        })?;

        self.notify_events();
        Ok(approval)
    }

    /// Re-evaluate all valid (`active`/`carried_over`) approvals on `pr_number` after a push or server restack.
    /// Security invariants (CTO audit #2):
    /// 1. Server chooses `trusted_new_base_tree` exclusively from protected `main` (or an approved parent commit).
    /// 2. Always compares against the ORIGINAL approval (`orig_base_tree_oid`, `orig_head_oid`), never chained.
    /// 3. Merge drivers come strictly from protected `main` (`repo.config.merge_drivers`), never from the PR.
    /// 4. On cancellation after a hand-resolved conflict/edit, computes and stores ONLY the resolution delta.
    pub async fn reevaluate_pr_approvals_locked(
        &self,
        repo: &Repo,
        pr_number: i64,
    ) -> AppResult<()> {
        let pr = self.get_pr_row(repo.id, pr_number)?;
        if pr.state != PrState::Open {
            return Ok(());
        }

        let valid_approvals: Vec<(i64, i64, String, String, String, String, String)> =
            self.db.with_conn(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT a.id, a.approver_id, p.name, a.orig_base_oid, a.orig_base_tree_oid,
                            a.orig_head_oid, a.verified_head_oid
                     FROM pr_approvals a
                     JOIN principals p ON p.id = a.approver_id
                     WHERE a.pr_id = ?1 AND a.state IN ('active', 'carried_over')",
                )?;
                let rows = stmt.query_map(params![pr.id], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                })?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r?);
                }
                Ok(out)
            })?;

        if valid_approvals.is_empty() {
            return Ok(());
        }

        let effective_head = pr.restacked_oid.as_deref().unwrap_or(&pr.head_oid);
        let repo_path = self.repo_path(&repo.org, &repo.name);
        let live_base = git::resolve_ref(
            &repo_path,
            &format!("refs/heads/{}", pr.base_branch),
            self.config.git_timeout_secs,
        )
        .await?
        .unwrap_or_else(|| pr.base_oid.clone());

        let actual_head_tree =
            merge::rev_tree(&repo_path, effective_head, self.config.git_timeout_secs).await?;

        // Check if parent PR (when stacked) is trusted for each approval.
        let parent_pr_id: Option<i64> = self.db.with_conn(|conn| {
            let v: Option<i64> = conn.query_row(
                "SELECT depends_on_pr_id FROM pull_requests WHERE id = ?1",
                params![pr.id],
                |r| r.get(0),
            )?;
            Ok(v)
        })?;

        let mut any_event = false;
        let mut any_cancelled = false;
        let mut captured_resolution_diff: Option<String> = None;

        for (app_id, approver_id, approver_name, orig_base_oid, orig_base_tree_oid, orig_head_oid, verified_head_oid) in
            valid_approvals
        {
            if verified_head_oid == effective_head {
                continue;
            }

            // Server-chosen trusted base ONLY!
            let trusted_new_base_tree: Result<String, String> = if let Some(pid) = parent_pr_id {
                match pr.parent_base_oid.as_deref() {
                    None => Err("stacked PR missing parent_base_oid".into()),
                    Some(cur_pbase) => {
                        // Parent commit is trusted ONLY if unchanged from original approval,
                        // OR an ancestor of protected main, OR fully satisfies approval_rules on parent PR!
                        let is_unchanged = cur_pbase == orig_base_oid;
                        let is_in_main = repo.config.is_protected_branch(&pr.base_branch)
                            && git::is_ancestor(
                                &repo_path,
                                cur_pbase,
                                &live_base,
                                self.config.git_timeout_secs,
                            )
                            .await
                            .unwrap_or(false);
                        let is_approved_parent =
                            self.is_commit_fully_approved_on_pr(repo, pid, cur_pbase).await?;

                        if !(is_unchanged || is_in_main || is_approved_parent) {
                            Err("parent PR base commit does not satisfy approval rules or protected main".into())
                        } else {
                            match merge::compute_stack_virtual_base_tree(
                                &repo_path,
                                cur_pbase,
                                &live_base,
                                effective_head,
                                &repo.config.merge_drivers,
                                self.config.git_timeout_secs,
                            )
                            .await?
                            {
                                MergeOutcome::Clean { tree_oid } => Ok(tree_oid),
                                MergeOutcome::Conflict { message, .. } => {
                                    Err(format!("virtual stack base conflict: {message}"))
                                }
                            }
                        }
                    }
                }
            } else {
                // Unstacked PR: server selects merge-base with `base_branch`.
                // Carry-over onto a NEWER base commit is ONLY permitted when `base_branch` is protected!
                match git::merge_base(
                    &repo_path,
                    &live_base,
                    effective_head,
                    self.config.git_timeout_secs,
                )
                .await?
                {
                    Some(m_in_new) => {
                        if m_in_new != orig_base_oid && !repo.config.is_protected_branch(&pr.base_branch) {
                            Err(format!(
                                "base branch '{}' is not protected; approval cannot carry over onto a new base commit",
                                pr.base_branch
                            ))
                        } else {
                            match merge::rev_tree(&repo_path, &m_in_new, self.config.git_timeout_secs)
                                .await
                            {
                                Ok(t) => Ok(t),
                                Err(e) => Err(e.to_string()),
                            }
                        }
                    }
                    None => Err("no common ancestor with base branch".into()),
                }
            };

            let (carried, reason, delta_diff) = match trusted_new_base_tree {
                Err(why) => (false, Some(why), None),
                Ok(new_base_tree) => {
                    // Always compare against ORIGINAL approval (orig_base_tree_oid, orig_head_oid)!
                    match merge::merge_tree_3way(
                        &repo_path,
                        &orig_base_tree_oid,
                        &new_base_tree,
                        &orig_head_oid,
                        &repo.config.merge_drivers,
                        self.config.git_timeout_secs,
                    )
                    .await?
                    {
                        MergeOutcome::Clean { tree_oid: expected } if expected == actual_head_tree => {
                            (true, None, None)
                        }
                        MergeOutcome::Clean { tree_oid: expected } => {
                            let diff = merge::diff_trees_text(
                                &repo_path,
                                &expected,
                                &actual_head_tree,
                                65_536,
                                self.config.git_timeout_secs,
                            )
                            .await
                            .ok();
                            (
                                false,
                                Some("content changed relative to original approved patch".into()),
                                diff,
                            )
                        }
                        MergeOutcome::Conflict { files, .. } => {
                            // Compute hand-resolution delta: diff mechanical conflicted merge tree vs actual hand-resolved tree!
                            let mb_flag = format!("--merge-base={orig_base_tree_oid}");
                            let raw_conflict = git::run_git_output(
                                Some(&repo_path),
                                &["merge-tree", "--write-tree", "-z", &mb_flag, &new_base_tree, &orig_head_oid],
                                None,
                                self.config.git_timeout_secs,
                            )
                            .await
                            .ok();
                            let delta = if let Some(out) = raw_conflict {
                                let end = out
                                    .stdout
                                    .iter()
                                    .position(|&b| b == 0)
                                    .unwrap_or(out.stdout.len());
                                let conflict_tree =
                                    String::from_utf8_lossy(&out.stdout[..end]).trim().to_string();
                                if validate_oid(&conflict_tree).is_ok() {
                                    merge::diff_trees_text(
                                        &repo_path,
                                        &conflict_tree,
                                        &actual_head_tree,
                                        65_536,
                                        self.config.git_timeout_secs,
                                    )
                                    .await
                                    .ok()
                                } else {
                                    None
                                }
                            } else {
                                None
                            };
                            (
                                false,
                                Some(format!(
                                    "manual conflict resolution required re-review (files: {:?})",
                                    files
                                )),
                                delta,
                            )
                        }
                    }
                }
            };

            if !carried {
                any_cancelled = true;
            }
            if delta_diff.is_some() && captured_resolution_diff.is_none() {
                captured_resolution_diff = delta_diff;
            }

            let now = now_ms();
            self.db.with_immediate_tx(|tx| {
                if carried {
                    tx.execute(
                        "UPDATE pr_approvals
                         SET state = 'carried_over', verified_head_oid = ?1, updated_at = ?2
                         WHERE id = ?3",
                        params![effective_head, now, app_id],
                    )?;
                    insert_audit_tx(
                        tx,
                        Some(approver_id),
                        "pr.approval_carried_over",
                        "pull_request",
                        &format!("{}/{}#{}", repo.org, repo.name, pr_number),
                        &json!({
                            "pr_number": pr_number,
                            "orig_head_oid": orig_head_oid,
                            "verified_head_oid": effective_head,
                        }),
                    )?;
                    insert_event_tx(
                        tx,
                        Some(repo.id),
                        None,
                        "approval.carried_over",
                        "pull_request",
                        &pr_number.to_string(),
                        &json!({
                            "number": pr_number,
                            "approver": approver_name,
                            "orig_head_oid": orig_head_oid,
                            "verified_head_oid": effective_head,
                        }),
                    )?;
                } else {
                    let why = reason
                        .clone()
                        .unwrap_or_else(|| "content changed".to_string());
                    tx.execute(
                        "UPDATE pr_approvals
                         SET state = 'cancelled', cancel_reason = ?1, updated_at = ?2
                         WHERE id = ?3",
                        params![why, now, app_id],
                    )?;
                    insert_audit_tx(
                        tx,
                        Some(approver_id),
                        "pr.approval_cancelled",
                        "pull_request",
                        &format!("{}/{}#{}", repo.org, repo.name, pr_number),
                        &json!({
                            "pr_number": pr_number,
                            "reason": why,
                            "head_oid": effective_head,
                        }),
                    )?;
                    insert_event_tx(
                        tx,
                        Some(repo.id),
                        None,
                        "approval.cancelled",
                        "pull_request",
                        &pr_number.to_string(),
                        &json!({
                            "number": pr_number,
                            "approver": approver_name,
                            "reason": why,
                            "head_oid": effective_head,
                            "action_required_by": "reviewer",
                        }),
                    )?;
                }
                Ok(())
            })?;
            any_event = true;
        }

        if let Some(diff_txt) = captured_resolution_diff {
            self.db.with_immediate_tx(|tx| {
                tx.execute(
                    "UPDATE pull_requests SET resolution_diff = ?1 WHERE id = ?2",
                    params![diff_txt, pr.id],
                )?;
                Ok(())
            })?;
        } else if !any_cancelled {
            // Clear stale resolution diff when all approvals carry over cleanly!
            self.db.with_immediate_tx(|tx| {
                tx.execute(
                    "UPDATE pull_requests SET resolution_diff = NULL WHERE id = ?1",
                    params![pr.id],
                )?;
                Ok(())
            })?;
        }

        if any_event {
            self.notify_events();
        }
        Ok(())
    }

    async fn is_commit_fully_approved_on_pr(
        &self,
        repo: &Repo,
        pr_id: i64,
        commit_oid: &str,
    ) -> AppResult<bool> {
        let parent_num: Option<i64> = self.db.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT number FROM pull_requests WHERE id = ?1",
                    params![pr_id],
                    |r| r.get(0),
                )
                .optional()?)
        })?;
        let Some(pnum) = parent_num else {
            return Ok(false);
        };
        let parent = self.get_pr_row(repo.id, pnum)?;
        let parent_eff = parent.restacked_oid.as_deref().unwrap_or(&parent.head_oid);
        if parent_eff != commit_oid {
            return Ok(false);
        }
        let status = self.get_pr_approval_status(repo, pnum).await?;
        Ok(status.satisfied && !status.valid_approvers.is_empty())
    }

    /// Fail-closed cancellation of active approvals if re-evaluation fails unexpectedly.
    pub fn cancel_all_pr_approvals_fail_closed(&self, repo: &Repo, pr_number: i64, reason: &str) {
        if let Ok(pr) = self.get_pr_row(repo.id, pr_number) {
            let _ = self.db.with_immediate_tx(|tx| {
                tx.execute(
                    "UPDATE pr_approvals SET state = 'cancelled', cancel_reason = ?1, updated_at = ?2
                     WHERE pr_id = ?3 AND state IN ('active', 'carried_over')",
                    params![reason, now_ms(), pr.id],
                )?;
                Ok(())
            });
        }
    }

    /// Evaluate per-path approval rules from `repo.config.approval_rules` (loaded from protected main config).
    /// Fail-closed invariants:
    /// 1. Only counts approvals where `verified_head_oid == effective_head` (prevents stale approval bypass!).
    /// 2. If `changed.truncated == true`, treats ALL configured approval_rules as applicable (prevents truncation bypass!).
    pub async fn get_pr_approval_status(
        &self,
        repo: &Repo,
        pr_number: i64,
    ) -> AppResult<ApprovalStatus> {
        let pr = self.get_pr_row(repo.id, pr_number)?;
        let effective_head = pr.restacked_oid.as_deref().unwrap_or(&pr.head_oid);
        let approvals: Vec<PrApproval> = self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT a.id, p.name, a.orig_base_oid, a.orig_base_tree_oid,
                        a.orig_head_oid, a.orig_head_tree_oid, a.verified_head_oid,
                        a.state, a.cancel_reason, a.created_at, a.updated_at
                 FROM pr_approvals a
                 JOIN principals p ON p.id = a.approver_id
                 WHERE a.pr_id = ?1
                 ORDER BY a.id DESC",
            )?;
            let rows = stmt.query_map(params![pr.id], |r| {
                let st_s: String = r.get(7)?;
                Ok(PrApproval {
                    id: r.get(0)?,
                    pr_number,
                    approver: r.get(1)?,
                    orig_base_oid: r.get(2)?,
                    orig_base_tree_oid: r.get(3)?,
                    orig_head_oid: r.get(4)?,
                    orig_head_tree_oid: r.get(5)?,
                    verified_head_oid: r.get(6)?,
                    state: ApprovalState::parse(&st_s).unwrap_or(ApprovalState::Cancelled),
                    cancel_reason: r.get(8)?,
                    created_at: r.get(9)?,
                    updated_at: r.get(10)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })?;

        let facts = self.pr_facts(repo, &pr).await?;
        let pushers = self.pushers_of(repo.id, &facts.commits)?;
        let valid_approvers: BTreeSet<String> = approvals
            .iter()
            .filter(|a| {
                a.state.is_valid()
                    && a.approver != pr.author
                    && !pushers.contains(&a.approver)
                    && a.verified_head_oid == effective_head
            })
            .map(|a| a.approver.clone())
            .collect();

        let changed = &facts.changed;
        let mut missing_rules = Vec::new();

        // A file no rule speaks of may be approved by nobody; with no rules at all that is every PR. One approval is the least.
        let covered = |path: &str| repo.config.approval_rules.iter().any(|r| glob_match(&r.path_glob, path));
        let open = changed.files.iter().find(|f| !covered(&f.path) || f.old_path.as_deref().is_some_and(|p| !covered(p)));
        // A list that was cut off may hide such a file.
        let hidden = changed.truncated && !repo.config.approval_rules.iter().any(|r| r.path_glob == "**");
        if open.is_some() || hidden || repo.config.approval_rules.is_empty() || valid_approvers.is_empty() {
            missing_rules.push(ApprovalMissingRule {
                path_glob: match open {
                    Some(f) => format!("no rule covers {}", f.path),
                    None if hidden => "too many files to list: only a rule ** covers them".into(),
                    None => "**".into(),
                },
                needed: 1,
                have: valid_approvers.len() as u32,
                missing_approvers: vec![],
            });
        }

        for rule in &repo.config.approval_rules {
            let rule_applies = changed.truncated
                || changed.files.iter().any(|f| {
                    glob_match(&rule.path_glob, &f.path)
                        || f.old_path
                            .as_deref()
                            .map(|op| glob_match(&rule.path_glob, op))
                            .unwrap_or(false)
                });
            if !rule_applies {
                continue;
            }
            let have = valid_approvers.len() as u32;
            let missing_named: Vec<String> = rule
                .required_approvers
                .iter()
                .filter(|req| !valid_approvers.contains(*req))
                .cloned()
                .collect();
            if have < rule.required_count || !missing_named.is_empty() {
                missing_rules.push(ApprovalMissingRule {
                    path_glob: rule.path_glob.clone(),
                    needed: rule.required_count,
                    have,
                    missing_approvers: missing_named,
                });
            }
        }

        Ok(ApprovalStatus {
            pr_number,
            satisfied: missing_rules.is_empty(),
            valid_approvers: valid_approvers.into_iter().collect(),
            missing_rules,
            approvals,
        })
    }

    pub fn get_pr_resolution_diff(
        &self,
        repo: &Repo,
        pr_number: i64,
    ) -> AppResult<ResolutionDiffResponse> {
        let diff: Option<String> = self.db.with_conn(|conn| {
            let row = conn
                .query_row(
                    "SELECT resolution_diff FROM pull_requests WHERE repo_id = ?1 AND number = ?2",
                    params![repo.id, pr_number],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional()?;
            let Some(val) = row else {
                return Err(AppError::not_found(format!("PR #{pr_number} not found")));
            };
            Ok(val)
        })?;
        Ok(ResolutionDiffResponse {
            pr_number,
            has_resolution_delta: diff.as_ref().map(|s| !s.is_empty()).unwrap_or(false),
            diff: diff.unwrap_or_default(),
        })
    }

    /// After parent PR(s) land into `branch` at `new_branch_oid`, automatically restack every open
    /// child PR `B` depending on a landed PR onto `new_branch_oid` using the CTO's virtual-base formula:
    ///   `V_tree = merge-tree(A_in_B, M_in_B)`
    ///   `restacked_tree = merge-tree --merge-base=V_tree <new_branch_oid> <B.head>`
    /// Writes ONLY to `refs/pull/<B>/restacked` (never touches `refs/heads/<B>` or `refs/pull/<B>/head`),
    /// then re-evaluates `B`'s approvals so they survive automatically if content is unchanged!
    pub async fn restack_dependents_after_land_locked(
        &self,
        repo: &Repo,
        landed_pr_numbers: &[i64],
        new_branch_oid: &str,
    ) -> AppResult<()> {
        if landed_pr_numbers.is_empty() {
            return Ok(());
        }
        let repo_path = self.repo_path(&repo.org, &repo.name);

        for &parent_num in landed_pr_numbers {
            let children: Vec<(i64, i64, String, Option<String>)> = self.db.with_conn(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT c.id, c.number, c.head_oid, c.parent_base_oid
                     FROM pull_requests c
                     JOIN pull_requests p ON p.id = c.depends_on_pr_id
                     WHERE c.repo_id = ?1 AND p.number = ?2 AND c.state = 'open'",
                )?;
                let rows = stmt.query_map(params![repo.id, parent_num], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r?);
                }
                Ok(out)
            })?;

            for (child_id, child_num, child_head, parent_base_oid) in children {
                let Some(pbase) = parent_base_oid else {
                    continue;
                };

                let v_res = merge::compute_stack_virtual_base_tree(
                    &repo_path,
                    &pbase,
                    new_branch_oid,
                    &child_head,
                    &repo.config.merge_drivers,
                    self.config.git_timeout_secs,
                )
                .await?;

                let restack_outcome = match v_res {
                    MergeOutcome::Clean { tree_oid: v_tree } => {
                        merge::merge_tree_3way(
                            &repo_path,
                            &v_tree,
                            new_branch_oid,
                            &child_head,
                            &repo.config.merge_drivers,
                            self.config.git_timeout_secs,
                        )
                        .await?
                    }
                    conflict => conflict,
                };

                match restack_outcome {
                    MergeOutcome::Clean { tree_oid } => {
                        let msg = format!(
                            "restack PR #{child_num} onto {} after PR #{parent_num} landed",
                            &new_branch_oid[..8]
                        );
                        let restacked_commit = merge::commit_tree(
                            &repo_path,
                            &tree_oid,
                            &[new_branch_oid],
                            &msg,
                            "servegit",
                            "servegit@local",
                            self.config.git_timeout_secs,
                        )
                        .await?;

                        let restack_ref = format!("refs/pull/{child_num}/restacked");
                        let cur_ref = git::resolve_ref(
                            &repo_path,
                            &restack_ref,
                            self.config.git_timeout_secs,
                        )
                        .await?;
                        git::update_refs_atomic(
                            &repo_path,
                            &[RefUpdate {
                                ref_name: restack_ref.clone(),
                                old_oid: cur_ref.unwrap_or_else(|| ZERO_OID.to_string()),
                                new_oid: restacked_commit.clone(),
                            }],
                            self.config.git_timeout_secs,
                        )
                        .await?;

                        let now = now_ms();
                        self.db.with_immediate_tx(|tx| {
                            tx.execute(
                                "UPDATE pull_requests
                                 SET depends_on_pr_id = NULL, parent_base_oid = NULL,
                                     base_oid = ?1, restacked_oid = ?2, updated_at = ?3
                                 WHERE id = ?4 AND state = 'open'",
                                params![new_branch_oid, restacked_commit, now, child_id],
                            )?;
                            tx.execute(
                                "INSERT OR IGNORE INTO pr_head_history (pr_id, head_oid, recorded_at)
                                 VALUES (?1, ?2, ?3)",
                                params![child_id, restacked_commit, now],
                            )?;
                            insert_event_tx(
                                tx,
                                Some(repo.id),
                                None,
                                "pr.restacked",
                                "pull_request",
                                &child_num.to_string(),
                                &json!({
                                    "number": child_num,
                                    "from_parent_pr": parent_num,
                                    "onto_oid": new_branch_oid,
                                    "restacked_oid": restacked_commit,
                                    "restacked_ref": restack_ref,
                                }),
                            )?;
                            Ok(())
                        })?;

                        // Re-evaluate approvals on the restacked commit -> they survive if content unchanged!
                        self.reevaluate_pr_approvals_locked(repo, child_num).await?;
                        self.notify_events();
                    }
                    MergeOutcome::Conflict { files, message } => {
                        let now = now_ms();
                        self.db.with_immediate_tx(|tx| {
                            tx.execute(
                                "UPDATE pull_requests
                                 SET depends_on_pr_id = NULL, parent_base_oid = NULL,
                                     base_oid = ?1, restacked_oid = NULL, updated_at = ?2
                                 WHERE id = ?3 AND state = 'open'",
                                params![new_branch_oid, now, child_id],
                            )?;
                            insert_event_tx(
                                tx,
                                Some(repo.id),
                                None,
                                "pr.restack_conflict",
                                "pull_request",
                                &child_num.to_string(),
                                &json!({
                                    "number": child_num,
                                    "from_parent_pr": parent_num,
                                    "onto_oid": new_branch_oid,
                                    "files": files,
                                    "message": message,
                                    "action_required_by": "author",
                                }),
                            )?;
                            Ok(())
                        })?;
                        // Cancel approvals fail-closed because child now conflicts with main!
                        self.cancel_all_pr_approvals_fail_closed(
                            repo,
                            child_num,
                            "restack_conflict_after_parent_land",
                        );
                        self.notify_events();
                    }
                }
            }
        }
        Ok(())
    }
}
