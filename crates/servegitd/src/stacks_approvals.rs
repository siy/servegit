use crate::db::{insert_audit_tx, insert_event_tx, now_ms};
use crate::error::{AppError, AppResult};
use crate::git::{self, RefUpdate};
use crate::merge::{self, MergeOutcome};
use crate::service::AppState;
use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::json;
use servegit_core::*;
use std::collections::{BTreeSet, HashMap, HashSet};

/// What approval needs to know of a PR's content. Kept per head: asked for every waiting PR in every pass of the queue.
/// The branch below may move on meanwhile; then this names too many files and commits, never too few.
pub struct PrFacts {
    pub changed: ChangedFilesSummary,
    pub commits: HashSet<String>,
}
/// The last one is the setting `changed_files_limit`.
pub type FactsKey = (i64, String, Option<String>, String, u32);

impl PrFacts {
    /// What they hold in memory, reckoned: 16 for what the allocator adds to a string, 600 for the key and the fixed part.
    fn bytes(&self) -> usize {
        let text = |s: &String| s.capacity() + 16;
        let commits = self.commits.capacity() * (size_of::<String>() + 1) + self.commits.iter().map(text).sum::<usize>();
        let files = self.changed.files.capacity() * size_of::<ChangedFile>();
        let names = self.changed.files.iter().map(|f| text(&f.path) + text(&f.status) + f.old_path.as_ref().map_or(0, text));
        600 + commits + files + names.sum::<usize>()
    }
}

/// Emptied as a whole before it would hold more than `most` bytes; what is asked for again is computed again.
/// Bytes and not heads, because one head holds from a few hundred bytes to hundreds of thousands.
pub struct FactsStore {
    pub most: usize,
    pub bytes: usize,
    pub by_head: HashMap<FactsKey, std::sync::Arc<PrFacts>>,
}

impl Default for FactsStore {
    fn default() -> Self {
        Self { most: 100_000_000, bytes: 0, by_head: HashMap::new() }
    }
}

impl FactsStore {
    fn insert(&mut self, key: FactsKey, facts: std::sync::Arc<PrFacts>) {
        let more = facts.bytes();
        if self.bytes + more > self.most {
            self.by_head.clear();
            self.bytes = 0;
        }
        self.bytes += more;
        // Two who asked at once have both computed it.
        if let Some(before) = self.by_head.insert(key, facts) {
            self.bytes -= before.bytes();
        }
    }
}

impl AppState {
    pub async fn pr_facts(&self, repo: &Repo, pr: &PullRequest) -> AppResult<std::sync::Arc<PrFacts>> {
        let head = pr.restacked_oid.as_deref().unwrap_or(&pr.head_oid);
        // Commits up to `parent_base_oid` are the parent's, also after it landed, for as long as the PR is what the restack made of it.
        let below = if pr.depends_on_pr.is_some() || pr.restacked_oid.is_some() { pr.parent_base_oid.clone() } else { None };
        let key: FactsKey = (pr.id, pr.base_branch.clone(), below, head.to_string(), repo.config.changed_files_limit);
        if let Some(f) = self.pr_facts.lock().expect("pr facts").by_head.get(&key) {
            return Ok(f.clone());
        }
        let below = key.2.as_deref();
        let path = self.repo_path(&repo.org, &repo.name);
        let (commits, changed) = tokio::try_join!(
            git::commits_of(&path, &pr.head_oid, &pr.base_branch, below, self.config.git_timeout_secs),
            self.pr_effective_changed_files(repo, pr),
        )?;
        let facts = std::sync::Arc::new(PrFacts { changed, commits });
        self.pr_facts.lock().expect("pr facts").insert(key, facts.clone());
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
                // The child may hold a newer commit of the parent that never was a head by itself.
                let shared = git::merge_base(&repo_path, &parent_head, child_head_oid, self.config.git_timeout_secs).await?;
                if let Some(shared) = shared {
                    if git::is_ancestor(&repo_path, hist_oid, &shared, self.config.git_timeout_secs).await? {
                        return Ok(Some(shared));
                    }
                }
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

    /// Moves the base of an open stacked pull request up to the newest commit of its parent that its head contains:
    /// a head pushed before the server knew the parent's has an older one. Never down: commits that a parent has
    /// dropped since would then land with the child, approved by nobody.
    pub(crate) async fn advance_stack_base_locked(&self, repo: &Repo, pr_number: i64) -> AppResult<()> {
        let pr = self.get_pr_row(repo.id, pr_number)?;
        let (PrState::Open, Some(parent_num), Some(old)) = (pr.state, pr.depends_on_pr, pr.parent_base_oid.as_deref()) else {
            return Ok(());
        };
        let parent = self.get_pr_row(repo.id, parent_num)?;
        let Some(new) = self.find_parent_base_oid(repo, parent.id, &pr.head_oid).await? else { return Ok(()) };
        let repo_path = self.repo_path(&repo.org, &repo.name);
        if new == old || !git::is_ancestor(&repo_path, old, &new, self.config.git_timeout_secs).await? {
            return Ok(());
        }
        self.db.with_immediate_tx(|tx| {
            tx.execute("UPDATE pull_requests SET parent_base_oid = ?1, updated_at = ?2 WHERE id = ?3", params![new, now_ms(), pr.id])?;
            insert_event_tx(tx, Some(repo.id), None, "pr.updated", "pull_request", &pr.number.to_string(),
                &json!({ "number": pr.number, "old_head_oid": pr.head_oid, "head_oid": pr.head_oid, "parent_base_oid": new }))?;
            Ok(())
        })?;
        self.take_out_locked(repo, pr.number, "parent_base_updated", false)
    }

    /// What a PR needs to stand on PR `parent_num`: the parent's id, and the newest commit of the parent which its head
    /// has. `child`: its number, if it is there already.
    pub(crate) async fn stand_on(
        &self,
        repo: &Repo,
        parent_num: i64,
        base_branch: &str,
        head_branch: &str,
        head_oid: &str,
        child: Option<i64>,
    ) -> AppResult<(i64, String)> {
        if child == Some(parent_num) {
            return Err(AppError::invalid(format!("PR #{parent_num} cannot stand on itself")));
        }
        let parent = self.get_pr_row(repo.id, parent_num)?;
        if parent.state != PrState::Open {
            return Err(AppError::conflict(format!("parent PR #{parent_num} is '{:?}', expected 'open'", parent.state)));
        }
        if parent.base_branch != base_branch {
            return Err(AppError::invalid(format!(
                "parent PR #{parent_num} targets '{}', not '{base_branch}'",
                parent.base_branch
            )));
        }
        // The stack is limited to 20 below a PR; whoever stands on the child comes with it.
        let mut depth = 0usize;
        if let Some(child) = child {
            let open = self.list_prs(repo.id, Some(PrState::Open), None, None)?;
            let below: std::collections::HashMap<i64, Option<i64>> = open.iter().map(|p| (p.number, p.depends_on_pr)).collect();
            depth = open
                .iter()
                .filter_map(|p| {
                    std::iter::successors(p.depends_on_pr, |n| below.get(n).copied().flatten()).take(21).position(|n| n == child)
                })
                .map(|i| i + 1)
                .max()
                .unwrap_or(0);
        }
        let mut cursor = Some(parent_num);
        while let Some(n) = cursor {
            if child == Some(n) {
                return Err(AppError::invalid(format!("PR #{parent_num} stands on PR #{n} already: a stack has no circle")));
            }
            depth += 1;
            if depth > 20 {
                return Err(AppError::invalid("PR stack depth exceeds limit of 20"));
            }
            cursor = self.get_pr_row(repo.id, n).ok().and_then(|p| p.depends_on_pr);
        }
        let pbase = self.find_parent_base_oid(repo, parent.id, head_oid).await?.ok_or_else(|| {
            AppError::invalid(format!("branch '{head_branch}' shares no common commit with parent PR #{parent_num}"))
        })?;
        Ok((parent.id, pbase))
    }

    /// The heads of `parents` have moved: the bases of their open children may be older than what these now show.
    pub(crate) async fn advance_children_locked(&self, repo: &Repo, parents: &[i64]) -> AppResult<()> {
        if parents.is_empty() {
            return Ok(());
        }
        for child in self.list_prs(repo.id, Some(PrState::Open), None, None)? {
            if child.depends_on_pr.is_some_and(|p| parents.contains(&p)) {
                if let Err(e) = self.advance_stack_base_locked(repo, child.number).await {
                    tracing::warn!(pr = child.number, "stack base not advanced: {e}");
                }
            }
        }
        Ok(())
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
        self.advance_stack_base_locked(repo, pr_number).await?;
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
                hand_edited_paths: Vec::new(),
                not_counting_for: Vec::new(),
            })
        })?;

        self.notify_events();
        Ok(approval)
    }

    /// Re-evaluate all valid (`active`/`carried_over`) approvals on `pr_number` after a push or server restack.
    /// Security invariants:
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

        let limit = repo.config.changed_files_limit as usize;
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
            if verified_head_oid.strip_prefix(HAND).unwrap_or(&verified_head_oid) == effective_head {
                continue;
            }
            // Empty since it was put on another PR or taken off one (`update_pr`).
            let moved = verified_head_oid.is_empty();

            // Server-chosen trusted base ONLY!
            let trusted_new_base_tree: Result<String, String> = if let Some(pid) = parent_pr_id {
                match pr.parent_base_oid.as_deref() {
                    None => Err("stacked PR missing parent_base_oid".into()),
                    Some(cur_pbase) => {
                        // Parent commit is trusted ONLY if unchanged from original approval,
                        // OR an ancestor of protected main, OR fully satisfies approval_rules on parent PR!
                        let is_unchanged = cur_pbase == orig_base_oid;
                        let is_in_main = repo.is_protected_branch(&pr.base_branch)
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
                        if m_in_new != orig_base_oid && !repo.is_protected_branch(&pr.base_branch) {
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

            // `hand_edited`: nothing when the approval ends, else the files changed by hand, none for a clean carry-over.
            let (hand_edited, reason, delta_diff) = match trusted_new_base_tree {
                Err(why) => (None, Some(why), None),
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
                            // On another base the own change must not have become smaller either: taken back from the
                            // new base to the old one, it is what was approved.
                            let smaller = moved && {
                                let approved = merge::rev_tree(&repo_path, &orig_head_oid, self.config.git_timeout_secs).await?;
                                let back = merge::merge_tree_3way(
                                    &repo_path,
                                    &new_base_tree,
                                    &orig_base_tree_oid,
                                    effective_head,
                                    &repo.config.merge_drivers,
                                    self.config.git_timeout_secs,
                                )
                                .await?;
                                !matches!(back, MergeOutcome::Clean { tree_oid } if tree_oid == approved)
                            };
                            if smaller {
                                (None, Some("the pull request's own change is another one on its new base".into()), None)
                            } else {
                                (Some(Vec::new()), None, None)
                            }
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
                            let edited = merge::edited_paths(&repo_path, &expected, &actual_head_tree, limit, self.config.git_timeout_secs)
                                .await
                                .ok()
                                .flatten()
                                .filter(|paths| !paths.is_empty());
                            (
                                edited,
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
                            let mut edited = None;
                            let delta = if let Some(out) = raw_conflict {
                                let end = out
                                    .stdout
                                    .iter()
                                    .position(|&b| b == 0)
                                    .unwrap_or(out.stdout.len());
                                let conflict_tree =
                                    String::from_utf8_lossy(&out.stdout[..end]).trim().to_string();
                                if validate_oid(&conflict_tree).is_ok() {
                                    edited = self.edited_after_conflict(&repo_path, &conflict_tree, &actual_head_tree, &files, limit).await;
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
                                edited,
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

            // On another base an approval is kept only without edits: the test for a smaller change cannot be made over them.
            let mut hand_edited = hand_edited.filter(|paths| !moved || paths.is_empty());
            let mut not_counting_for = Vec::new();
            if let Some(paths) = hand_edited.as_ref().filter(|paths| !paths.is_empty()) {
                let changed = &self.pr_facts(repo, &pr).await?.changed;
                let (counting, not): (Vec<_>, Vec<_>) = (repo.config.approval_rules.iter())
                    .filter(|rule| applies(rule, changed))
                    .partition(|rule| rule.counts(&approver_name, paths));
                not_counting_for = not.iter().map(|rule| rule.path_glob.clone()).collect();
                if counting.is_empty() {
                    hand_edited = None;
                }
            }
            if hand_edited.is_none() {
                any_cancelled = true;
            }
            if delta_diff.is_some() && captured_resolution_diff.is_none() {
                captured_resolution_diff = delta_diff;
            }

            let now = now_ms();
            self.db.with_immediate_tx(|tx| {
                if let Some(paths) = &hand_edited {
                    // The mark keeps an older server, which knows nothing of rules here, from counting the approval: to it
                    // this is another head.
                    let (verified, stored) = if paths.is_empty() {
                        (effective_head.to_string(), None)
                    } else {
                        (format!("{HAND}{effective_head}"), Some(json!(paths).to_string()))
                    };
                    tx.execute(
                        "UPDATE pr_approvals
                         SET state = 'carried_over', verified_head_oid = ?1, updated_at = ?2, hand_edits_json = ?4
                         WHERE id = ?3",
                        params![verified, now, app_id, stored],
                    )?;
                    let mut told = json!({
                        "number": pr_number,
                        "approver": approver_name,
                        "orig_head_oid": orig_head_oid,
                        "verified_head_oid": effective_head,
                    });
                    if !paths.is_empty() {
                        told["hand_edited_paths"] = json!(paths);
                        told["not_counting_for"] = json!(not_counting_for);
                        if !not_counting_for.is_empty() {
                            told["action_required_by"] = json!("reviewer");
                        }
                    }
                    insert_audit_tx(
                        tx,
                        Some(approver_id),
                        "pr.approval_carried_over",
                        "pull_request",
                        &format!("{}/{}#{}", repo.org, repo.name, pr_number),
                        &told,
                    )?;
                    insert_event_tx(
                        tx,
                        Some(repo.id),
                        None,
                        "approval.carried_over",
                        "pull_request",
                        &pr_number.to_string(),
                        &told,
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
                    "UPDATE pull_requests SET resolution_diff = NULL WHERE id = ?1
                     AND NOT EXISTS (SELECT 1 FROM pr_approvals WHERE pr_id = ?1 AND state = 'carried_over'
                                     AND verified_head_oid LIKE 'hand:%')",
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

    /// What was changed by hand in the resolution of a conflict: what differs from the merge with its marks, and every file in
    /// conflict, also one left as git put it, for nobody has seen that. `None` when this cannot be told.
    async fn edited_after_conflict(
        &self,
        repo_path: &std::path::Path,
        conflict_tree: &str,
        head_tree: &str,
        conflicted: &[String],
        limit: usize,
    ) -> Option<Vec<String>> {
        let timeout = self.config.git_timeout_secs;
        // A name that is not UTF-8 arrives with this character in it.
        if conflicted.is_empty() || conflicted.iter().any(|p| p.contains('\u{FFFD}')) {
            return None;
        }
        if !merge::only_files(repo_path, head_tree, conflicted, timeout).await.ok()? {
            return None;
        }
        let mut paths: BTreeSet<String> = merge::edited_paths(repo_path, conflict_tree, head_tree, limit, timeout).await.ok()??.into_iter().collect();
        paths.extend(conflicted.iter().cloned());
        (paths.len() <= limit).then(|| paths.into_iter().collect())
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
            let _ = self.db.with_immediate_tx(|tx| cancel_approvals_tx(tx, pr.id, reason));
        }
    }

    /// A PR gets a new head in one step, and its approvals follow in a second one with work of git in between. After a crash
    /// between them the approvals are still those of the old head: the second step is done now.
    pub(crate) async fn carry_over_cut_off_approvals(&self) -> AppResult<()> {
        let behind: Vec<(i64, i64)> = self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT DISTINCT p.repo_id, p.number FROM pull_requests p JOIN pr_approvals a ON a.pr_id = p.id
                 WHERE p.state = 'open' AND a.state IN ('active', 'carried_over')
                   AND a.verified_head_oid NOT IN (COALESCE(p.restacked_oid, p.head_oid), 'hand:' || COALESCE(p.restacked_oid, p.head_oid))",
            )?;
            Ok(stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?)
        })?;
        for (repo_id, number) in behind {
            let repo = self.get_repo_by_id(repo_id)?;
            let _guard = self.coordinator.lock_repo(repo_id).await;
            if let Err(e) = self.reevaluate_pr_approvals_locked(&repo, number).await {
                tracing::warn!(pr = number, "approval re-evaluation failed: {e}");
                self.cancel_all_pr_approvals_fail_closed(&repo, number, "reevaluation_error");
            }
        }
        Ok(())
    }

    fn may_approve(&self, repo_id: i64, name: &str) -> AppResult<bool> {
        let principal = self.get_principal_by_name(name)?;
        Ok(self.effective_repo_role(&principal, repo_id)?.is_some_and(RepoRole::can_write))
    }

    /// Evaluate per-path approval rules from `repo.config.approval_rules` (loaded from protected main config).
    /// Fail-closed invariants:
    /// 1. Only counts approvals where `verified_head_oid == effective_head` (prevents stale approval bypass!).
    /// 2. Only counts approvals of principals who are enabled and may write to the repository now.
    /// 3. If `changed.truncated == true`, treats ALL configured approval_rules as applicable (prevents truncation bypass!).
    pub async fn get_pr_approval_status(
        &self,
        repo: &Repo,
        pr_number: i64,
    ) -> AppResult<ApprovalStatus> {
        let pr = self.get_pr_row(repo.id, pr_number)?;
        let effective_head = pr.restacked_oid.as_deref().unwrap_or(&pr.head_oid);
        let mut approvals: Vec<PrApproval> = self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT a.id, p.name, a.orig_base_oid, a.orig_base_tree_oid,
                        a.orig_head_oid, a.orig_head_tree_oid, a.verified_head_oid,
                        a.state, a.cancel_reason, a.created_at, a.updated_at, a.hand_edits_json
                 FROM pr_approvals a
                 JOIN principals p ON p.id = a.approver_id
                 WHERE a.pr_id = ?1
                 ORDER BY a.id DESC",
            )?;
            let rows = stmt.query_map(params![pr.id], |r| {
                let st_s: String = r.get(7)?;
                let mut verified_head_oid: String = r.get(6)?;
                let mut hand_edited_paths = Vec::new();
                if let Some(head) = verified_head_oid.strip_prefix(HAND) {
                    let stored: Option<String> = r.get(11)?;
                    match stored.and_then(|s| serde_json::from_str(&s).ok()) {
                        Some(paths) => (hand_edited_paths, verified_head_oid) = (paths, head.to_string()),
                        // Which files, is not known: the approval is of no head.
                        None => verified_head_oid = String::new(),
                    }
                }
                Ok(PrApproval {
                    id: r.get(0)?,
                    pr_number,
                    approver: r.get(1)?,
                    orig_base_oid: r.get(2)?,
                    orig_base_tree_oid: r.get(3)?,
                    orig_head_oid: r.get(4)?,
                    orig_head_tree_oid: r.get(5)?,
                    verified_head_oid,
                    hand_edited_paths,
                    not_counting_for: Vec::new(),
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
        let changed = &facts.changed;
        let applying: Vec<_> = repo.config.approval_rules.iter().filter(|rule| applies(rule, changed)).collect();
        for a in approvals.iter_mut().filter(|a| a.state.is_valid()) {
            a.not_counting_for = (applying.iter())
                .filter(|rule| !rule.counts(&a.approver, &a.hand_edited_paths))
                .map(|rule| rule.path_glob.clone())
                .collect();
        }
        let mut current = Vec::new();
        for a in &approvals {
            if a.state.is_valid()
                && a.approver != pr.author
                && !pushers.contains(&a.approver)
                && a.verified_head_oid == effective_head
                && self.may_approve(repo.id, &a.approver)?
            {
                current.push(a);
            }
        }
        let valid_approvers: BTreeSet<String> = (current.iter())
            .filter(|a| a.hand_edited_paths.is_empty() || applying.iter().any(|rule| rule.counts(&a.approver, &a.hand_edited_paths)))
            .map(|a| a.approver.clone())
            .collect();

        let mut missing_rules = Vec::new();

        // A file no rule speaks of may be approved by nobody; with no rules at all that is every PR. One approval is the least.
        let covered = |path: &str| repo.config.approval_rules.iter().any(|r| glob_match(&r.path_glob, path));
        let open = changed.files.iter().find(|f| !covered(&f.path) || f.old_path.as_deref().is_some_and(|p| !covered(p)));
        // A list that was cut off may hide such a file.
        let hidden = changed.truncated && !repo.config.approval_rules.iter().any(|r| r.path_glob == "**");
        let least = |path_glob| ApprovalMissingRule {
            path_glob,
            needed: 1,
            have: valid_approvers.len() as u32,
            missing_approvers: vec![],
        };
        if let Some(f) = open {
            missing_rules.push(least(format!("no rule covers {}", f.path)));
        } else if hidden {
            missing_rules.push(least("too many files to list: only a rule ** covers them".into()));
        } else if repo.config.approval_rules.is_empty() {
            missing_rules.push(least("**".into()));
        }

        for rule in &applying {
            let counting: BTreeSet<&String> = (current.iter())
                .filter(|a| rule.counts(&a.approver, &a.hand_edited_paths))
                .map(|a| &a.approver)
                .collect();
            let have = counting.len() as u32;
            let missing_named: Vec<String> = rule
                .required_approvers
                .iter()
                .filter(|req| !counting.contains(req))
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

        if missing_rules.is_empty() && valid_approvers.is_empty() {
            missing_rules.push(least("**".into()));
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

    /// Every open PR whose parent is merged moves onto the branch as it is now, unless a group holds it: that group was
    /// built with the parent below, and lands or frees it. A PR that git cannot move is tried again by the next pass.
    pub(crate) async fn restack_children_of_merged_locked(&self, repo: &Repo, branch: &str, onto: &str) -> AppResult<()> {
        let children: Vec<(i64, i64)> = self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT c.number, p.number FROM pull_requests c JOIN pull_requests p ON p.id = c.depends_on_pr_id
                 WHERE c.repo_id = ?1 AND c.base_branch = ?2 AND c.state = 'open' AND p.state = 'merged'
                   AND NOT EXISTS (SELECT 1 FROM queue_entries e WHERE e.pr_id = c.id AND e.state = 'in_batch')
                 ORDER BY c.number",
            )?;
            Ok(stmt.query_map(params![repo.id, branch], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?)
        })?;
        for (child, parent) in children {
            if let Err(e) = self.restack_child_locked(repo, child, parent, onto).await {
                tracing::warn!(pr = child, "moving it onto '{branch}' failed: {e}");
            }
        }
        Ok(())
    }

    /// The child's own change on top of `onto`:
    ///   `V_tree = merge-tree(parent_in_child, onto)`
    ///   `restacked_tree = merge-tree --merge-base=V_tree <onto> <child.head>`
    /// Writes ONLY to `refs/pull/<child>/restacked`, never to the author's branch or `refs/pull/<child>/head`. Approvals
    /// survive if the content is unchanged.
    async fn restack_child_locked(&self, repo: &Repo, child: i64, parent: i64, onto: &str) -> AppResult<()> {
        let path = self.repo_path(&repo.org, &repo.name);
        let secs = self.config.git_timeout_secs;
        let drivers = &repo.config.merge_drivers;
        let pr = self.get_pr_row(repo.id, child)?;
        let virtual_base = match &pr.parent_base_oid {
            Some(below) => merge::compute_stack_virtual_base_tree(&path, below, onto, &pr.head_oid, drivers, secs).await?,
            None => MergeOutcome::Conflict { files: vec![], message: "where the parent ends in this PR is not known".into() },
        };
        let outcome = match virtual_base {
            MergeOutcome::Clean { tree_oid } => merge::merge_tree_3way(&path, &tree_oid, onto, &pr.head_oid, drivers, secs).await?,
            conflict => conflict,
        };
        match outcome {
            MergeOutcome::Clean { tree_oid } => {
                let commits = &self.pr_facts(repo, &pr).await?.commits;
                let msg = format!("restack PR #{child} onto {} after PR #{parent} landed", &onto[..8]);
                let restacked = merge::commit_tree(&path, &tree_oid, &[onto], &msg, "servegit", "servegit@local", secs).await?;
                let ref_name = format!("refs/pull/{child}/restacked");
                let old_oid = git::resolve_ref(&path, &ref_name, secs).await?.unwrap_or_else(|| ZERO_OID.to_string());
                git::update_refs_atomic(&path, &[RefUpdate { ref_name: ref_name.clone(), old_oid, new_oid: restacked.clone() }], secs).await?;
                self.db.with_immediate_tx(|tx| {
                    let now = now_ms();
                    tx.execute(
                        "UPDATE pull_requests
                         SET depends_on_pr_id = NULL, base_oid = ?1, restacked_oid = ?2, updated_at = ?3
                         WHERE id = ?4 AND state = 'open'",
                        params![onto, restacked, now, pr.id],
                    )?;
                    tx.execute(
                        "INSERT OR IGNORE INTO pr_head_history (pr_id, head_oid, recorded_at) VALUES (?1, ?2, ?3)",
                        params![pr.id, restacked, now],
                    )?;
                    // The commit is the work of whoever opened the PR and pushed its commits.
                    tx.execute(
                        "INSERT OR IGNORE INTO pushes (repo_id, oid, principal_id) SELECT ?1, ?2, id FROM principals WHERE name = ?3",
                        params![repo.id, restacked, pr.author],
                    )?;
                    for oid in commits {
                        tx.execute(
                            "INSERT OR IGNORE INTO pushes (repo_id, oid, principal_id)
                             SELECT repo_id, ?1, principal_id FROM pushes WHERE repo_id = ?2 AND oid = ?3",
                            params![restacked, repo.id, oid],
                        )?;
                    }
                    insert_event_tx(tx, Some(repo.id), None, "pr.restacked", "pull_request", &child.to_string(),
                        &json!({ "number": child, "from_parent_pr": parent, "onto_oid": onto, "restacked_oid": restacked, "restacked_ref": ref_name }))?;
                    Ok(())
                })?;
                if let Err(e) = self.reevaluate_pr_approvals_locked(repo, child).await {
                    tracing::warn!(pr = child, "approval re-evaluation failed: {e}");
                    self.cancel_all_pr_approvals_fail_closed(repo, child, "reevaluation_error");
                }
            }
            MergeOutcome::Conflict { files, message } => {
                self.db.with_immediate_tx(|tx| {
                    tx.execute(
                        "UPDATE pull_requests
                         SET depends_on_pr_id = NULL, parent_base_oid = NULL, base_oid = ?1, restacked_oid = NULL, updated_at = ?2
                         WHERE id = ?3 AND state = 'open'",
                        params![onto, now_ms(), pr.id],
                    )?;
                    insert_event_tx(tx, Some(repo.id), None, "pr.restack_conflict", "pull_request", &child.to_string(),
                        &json!({ "number": child, "from_parent_pr": parent, "onto_oid": onto, "files": files, "message": message,
                                 "action_required_by": "author" }))?;
                    cancel_approvals_tx(tx, pr.id, "restack_conflict_after_parent_land")
                })?;
            }
        }
        self.notify_events();
        Ok(())
    }
}

/// Before the head in `verified_head_oid` of an approval which was kept although files were edited by hand.
const HAND: &str = "hand:";

/// Does the rule speak of a file of this list? A list that was cut off may hide one for every rule.
fn applies(rule: &PathApprovalRule, changed: &ChangedFilesSummary) -> bool {
    changed.truncated
        || changed.files.iter().any(|f| {
            glob_match(&rule.path_glob, &f.path) || f.old_path.as_deref().is_some_and(|op| glob_match(&rule.path_glob, op))
        })
}

fn cancel_approvals_tx(tx: &Transaction<'_>, pr_id: i64, reason: &str) -> AppResult<()> {
    tx.execute(
        "UPDATE pr_approvals SET state = 'cancelled', cancel_reason = ?1, updated_at = ?2
         WHERE pr_id = ?3 AND state IN ('active', 'carried_over')",
        params![reason, now_ms(), pr_id],
    )?;
    Ok(())
}
