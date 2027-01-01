//! The merge queue. A group of approved PRs becomes one commit per PR on top of each other; only the last commit is built.
//! Green: the branch moves over the whole group. Red: every member's group limit is halved, so the halves are built next
//! (beside each other when two groups may be in flight), until the culprit is alone and leaves the queue. When compiler
//! errors name the file of one PR only, that PR is built alone and the others together: it leaves only if it is red alone,
//! for another PR may have broken what its file uses. A group red only in tests known as unreliable is built again,
//! `max_flaky_retries` times. With several `stages` each green build is followed by that of the next stage; the last counts.
//! What a group is and what its PRs are changes in ONE transaction, always (`close_group_tx`, `finalize_land_op_committed`).

use crate::db::{insert_audit_tx, insert_event_tx, now_ms};
use crate::error::{AppError, AppResult};
use crate::flaky::compile_suspect;
use crate::git::{self, RefUpdate};
use crate::merge::{self, MergeOutcome};
use crate::service::AppState;
use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use servegit_core::*;
use std::collections::{HashMap, HashSet};

const ENTRY: &str = "id, repo_id, branch, pr_number, priority, original_enqueued_at, state, waiting_reason, action_required_by,
    eviction_reason, eviction_details_json, batch_id, created_at, updated_at, group_max";

/// What a red build means for the PRs of the group.
enum Verdict<'a> {
    NoneYet,
    /// Every member's group limit is halved.
    Halve,
    /// This one's next group is itself, the others stay together.
    Alone(i64),
    Leaves(i64, &'a Value),
}

/// The nearest PR below `pr` that is in the row and not approved. `row`: number -> (its parent, is it approved).
fn unapproved_below(row: &HashMap<i64, (Option<i64>, bool)>, pr: &PullRequest) -> Option<i64> {
    let mut seen = HashSet::from([pr.number]);
    let mut next = pr.depends_on_pr;
    while let Some(number) = next.filter(|n| seen.insert(*n)) {
        let (below, approved) = row.get(&number)?;
        if !approved {
            return Some(number);
        }
        next = *below;
    }
    None
}

/// Ends a group: it takes `state`, its PRs and those of every group built on it go back to their places in the row, the
/// builds of all of them are called off.
fn close_group_tx(
    tx: &Transaction<'_>,
    repo_id: i64,
    batch_id: i64,
    state: &str,
    reason: &str,
    verdict: Verdict<'_>,
) -> AppResult<()> {
    let now = now_ms();
    let again = matches!(verdict, Verdict::Halve | Verdict::Alone(_));
    match verdict {
        Verdict::NoneYet => {}
        Verdict::Halve => {
            tx.execute(
                "UPDATE queue_entries SET group_max = (SELECT MAX(1, (COUNT(*) + 1) / 2) FROM queue_entries WHERE batch_id = ?1)
                 WHERE batch_id = ?1",
                params![batch_id],
            )?;
        }
        Verdict::Alone(pr_number) => {
            tx.execute("UPDATE queue_entries SET group_max = 1 WHERE batch_id = ?1 AND pr_number = ?2", params![batch_id, pr_number])?;
        }
        Verdict::Leaves(pr_number, details) => evict_tx(tx, repo_id, pr_number, reason, details)?,
    }
    let mut stmt = tx.prepare(
        "WITH RECURSIVE g(id) AS (SELECT ?1 UNION SELECT b.id FROM queue_batches b JOIN g ON b.parent_batch_id = g.id
                                  WHERE b.state = 'testing')
         SELECT id FROM g",
    )?;
    let ids = stmt.query_map(params![batch_id], |r| r.get::<_, i64>(0))?.collect::<Result<Vec<_>, _>>()?;
    for id in ids {
        let (to, why) = if id == batch_id { (state, reason) } else { ("invalidated", "the group below ended") };
        tx.execute("UPDATE queue_batches SET state = ?1, updated_at = ?2 WHERE id = ?3", params![to, now, id])?;
        tx.execute(
            "UPDATE jobs SET state = CASE state WHEN 'running' THEN 'cancelling' ELSE 'cancelled' END,
                    finished_at = CASE state WHEN 'running' THEN NULL ELSE ?1 END
             WHERE id = (SELECT job_id FROM queue_batches WHERE id = ?2) AND state IN ('pending_ref', 'queued', 'running')",
            params![now, id],
        )?;
        let event = if id == batch_id && again { "queue.bisecting" } else { "queue.batch_invalidated" };
        insert_event_tx(tx, Some(repo_id), None, event, "queue_batch", &id.to_string(),
            &json!({ "batch_id": id, "state": to, "reason": why }))?;
    }
    free_entries_tx(tx, repo_id)?;
    Ok(())
}

/// Every entry whose group is not under test goes back in the row; what waited for a conflict or a fault to go away is
/// tried again.
fn free_entries_tx(tx: &Transaction<'_>, repo_id: i64) -> AppResult<usize> {
    let freed = tx.execute(
        "UPDATE queue_entries SET state = 'queued', batch_id = NULL, waiting_reason = NULL, action_required_by = 'none', updated_at = ?1
         WHERE repo_id = ?2 AND state = 'in_batch'
           AND (batch_id IS NULL OR batch_id NOT IN (SELECT id FROM queue_batches WHERE state = 'testing'))",
        params![now_ms(), repo_id],
    )?;
    wake_conflicts_tx(tx, repo_id)?;
    Ok(freed)
}

pub(crate) fn wake_conflicts_tx(tx: &Transaction<'_>, repo_id: i64) -> AppResult<()> {
    tx.execute(
        "UPDATE queue_entries SET state = 'queued', waiting_reason = NULL, action_required_by = 'none', updated_at = ?1
         WHERE repo_id = ?2 AND state = 'waiting' AND (waiting_reason = 'conflict_with_upstream' OR waiting_reason LIKE 'error: %')",
        params![now_ms(), repo_id],
    )?;
    Ok(())
}

fn evict_tx(tx: &Transaction<'_>, repo_id: i64, pr_number: i64, reason: &str, details: &Value) -> AppResult<()> {
    tx.execute(
        "UPDATE queue_entries
         SET state = 'evicted', batch_id = NULL, waiting_reason = NULL, eviction_reason = ?1, eviction_details_json = ?2,
             action_required_by = 'author', updated_at = ?3
         WHERE repo_id = ?4 AND pr_number = ?5 AND state IN ('waiting', 'queued', 'in_batch')",
        params![reason, details.to_string(), now_ms(), repo_id, pr_number],
    )?;
    insert_event_tx(tx, Some(repo_id), None, "queue.evicted", "pull_request", &pr_number.to_string(),
        &json!({ "pr_number": pr_number, "reason": reason, "details": details }))?;
    Ok(())
}

/// Where a build stands among those of its group; a part of the job's meta.
#[derive(Serialize, Deserialize)]
pub(crate) struct Place {
    /// The stages as they were when the group was put together.
    stages: Vec<QueueStageConfig>,
    stage: usize,
    flaky_retry: u32,
}

impl Place {
    pub(crate) fn of(job: &Job) -> Option<Self> {
        serde_json::from_value(job.meta.clone()).ok()
    }

    pub(crate) fn stage_name(&self) -> Option<&str> {
        self.stages.get(self.stage).map(|s| s.name.as_str())
    }

    /// The last of the stages that are asked for now. Not so when they were changed since the group was put together.
    pub(crate) fn is_last(&self, now: &QueueConfig) -> bool {
        self.stages == now.stages && self.stage + 1 == self.stages.len()
    }

    fn next_stage(self, now: &QueueConfig) -> Option<Self> {
        (self.stages == now.stages && self.stage + 1 < self.stages.len()).then(|| Self { stage: self.stage + 1, flaky_retry: 0, ..self })
    }

    fn once_more(self, now: &QueueConfig) -> Option<Self> {
        (self.flaky_retry < now.max_flaky_retries).then(|| Self { flaky_retry: self.flaky_retry + 1, ..self })
    }
}

fn job_created_tx(tx: &Transaction<'_>, repo: &Repo, job_id: i64, batch_id: i64, profile: &str) -> AppResult<()> {
    insert_event_tx(tx, Some(repo.id), None, "job.created", "job", &job_id.to_string(),
        &json!({ "job_id": job_id, "kind": "queue_stage", "batch_id": batch_id, "profile": profile }))?;
    Ok(())
}

impl AppState {
    /// Puts a PR in the row. A PR that is in it already stays where it is and is no error.
    pub async fn enqueue_pr(&self, actor: &Principal, role: RepoRole, repo: &Repo, pr_number: i64, req: EnqueuePrRequest) -> AppResult<QueueEntry> {
        let priority = if role.is_admin() {
            req.priority
        } else {
            req.priority.clamp(-100, repo.config.max_non_admin_trial_priority)
        };
        let pr = self.get_pr_row(repo.id, pr_number)?;
        if pr.state != PrState::Open {
            return Err(AppError::conflict(format!("cannot enqueue PR #{pr_number} in state '{:?}'", pr.state)));
        }
        if !repo.is_protected_branch(&pr.base_branch) {
            return Err(AppError::conflict(format!("PR #{pr_number} is for '{}', which has no queue", pr.base_branch)));
        }
        if req.despite_claim && !role.is_admin() {
            return Err(AppError::forbidden("only an admin may put a PR in the queue despite the claim of somebody else"));
        }
        // `waiting` until the next pass looks at approval and parent: nothing here depends on how many others wait.
        self.db.with_immediate_tx(|tx| {
            let now = now_ms();
            let new = tx.execute(
                "INSERT INTO queue_entries (repo_id, branch, pr_id, pr_number, priority, original_enqueued_at, state, waiting_reason,
                                            action_required_by, created_at, updated_at)
                 SELECT ?1, base_branch, id, number, ?2, ?3, 'waiting', 'new', 'none', ?3, ?3 FROM pull_requests
                 WHERE repo_id = ?1 AND number = ?4 AND state = 'open'
                   AND NOT EXISTS (SELECT 1 FROM queue_entries e WHERE e.pr_id = pull_requests.id AND e.state IN ('waiting', 'queued', 'in_batch'))",
                params![repo.id, priority, now, pr_number],
            )?;
            if new == 1 {
                if !req.despite_claim {
                    crate::claims::respect_claims_tx(tx, repo.id, pr_number, actor.id)?;
                }
                insert_event_tx(tx, Some(repo.id), Some(actor.id), "queue.enqueued", "pull_request", &pr_number.to_string(),
                    &json!({ "pr_number": pr_number, "branch": pr.base_branch, "priority": priority }))?;
            }
            Ok(())
        })?;
        self.wake_queue();
        self.get_latest_queue_entry_for_pr(repo.id, pr_number)
    }

    pub async fn dequeue_pr(&self, actor: &Principal, role: RepoRole, repo: &Repo, pr_number: i64) -> AppResult<QueueEntry> {
        let _guard = self.coordinator.lock_repo(repo.id).await;
        let pr = self.get_pr_row(repo.id, pr_number)?;
        if pr.author != actor.name && !role.is_admin() {
            return Err(AppError::forbidden("only the PR author or a repo admin may dequeue this PR"));
        }
        self.take_out_locked(repo, pr_number, "pr_dequeued", true)?;
        self.get_latest_queue_entry_for_pr(repo.id, pr_number)
    }

    /// The PR changed or goes away: its group ends; `leave`: it also leaves the queue. All of it in one transaction.
    pub(crate) fn take_out_locked(&self, repo: &Repo, pr_number: i64, reason: &str, leave: bool) -> AppResult<()> {
        self.db.with_immediate_tx(|tx| {
            let entry: Option<(i64, Option<i64>)> = tx
                .query_row(
                    "SELECT id, batch_id FROM queue_entries
                     WHERE repo_id = ?1 AND pr_number = ?2 AND state IN ('waiting', 'queued', 'in_batch')",
                    params![repo.id, pr_number],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((id, group)) = entry else { return Ok(()) };
            if leave {
                tx.execute(
                    "UPDATE queue_entries SET state = 'dequeued', batch_id = NULL, waiting_reason = NULL, action_required_by = 'none',
                            updated_at = ?1 WHERE id = ?2",
                    params![now_ms(), id],
                )?;
                insert_event_tx(tx, Some(repo.id), None, "queue.dequeued", "pull_request", &pr_number.to_string(),
                    &json!({ "pr_number": pr_number, "reason": reason }))?;
            } else {
                tx.execute("UPDATE queue_entries SET group_max = NULL WHERE id = ?1", params![id])?;
            }
            if let Some(group) = group {
                close_group_tx(tx, repo.id, group, "invalidated", reason, Verdict::NoneYet)?;
            }
            Ok(())
        })?;
        self.wake_queue();
        Ok(())
    }

    /// Only this one setting, so nobody has to send the others back as they were.
    pub fn pause_queue(&self, actor_id: i64, repo: &Repo, paused: bool) -> AppResult<Repo> {
        self.db.with_immediate_tx(|tx| {
            let now: String = tx.query_row("SELECT config_json FROM repos WHERE id = ?1", params![repo.id], |r| r.get(0))?;
            let mut config: RepoConfig = serde_json::from_str(&now)?;
            if std::mem::replace(&mut config.queue.paused, paused) == paused {
                return Ok(());
            }
            tx.execute("UPDATE repos SET config_json = ?1 WHERE id = ?2", params![serde_json::to_string(&config)?, repo.id])?;
            let what = if paused { "queue.paused" } else { "queue.resumed" };
            insert_event_tx(tx, Some(repo.id), Some(actor_id), what, "repo", &format!("{}/{}", repo.org, repo.name), &json!({}))?;
            insert_audit_tx(tx, Some(actor_id), what, "repo", &format!("{}/{}", repo.org, repo.name), &json!({}))
        })?;
        self.notify_events();
        self.wake_queue();
        self.get_repo_by_id(repo.id)
    }

    pub fn get_queue_status(&self, repo: &Repo, branch: &str) -> AppResult<QueueStatusResponse> {
        Ok(QueueStatusResponse {
            branch: branch.to_string(),
            paused: repo.config.queue.paused,
            enabled: repo.config.queue.enabled,
            active_batches: self.list_active_batches(repo.id, branch)?,
            entries: self.entries(repo.id, branch, "'waiting', 'queued', 'in_batch'")?,
        })
    }

    fn entries(&self, repo_id: i64, branch: &str, states: &str) -> AppResult<Vec<QueueEntry>> {
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {ENTRY} FROM queue_entries WHERE repo_id = ?1 AND branch = ?2 AND state IN ({states})
                 ORDER BY priority DESC, original_enqueued_at ASC, id ASC"
            ))?;
            Ok(stmt.query_map(params![repo_id, branch], row_to_queue_entry)?.collect::<Result<Vec<_>, _>>()?)
        })
    }

    /// Asks the queue's own task for a pass; the caller does not wait for it.
    pub fn wake_queue(&self) {
        self.queue_wake.notify_one();
    }

    /// One pass over the queue of a branch, until nothing more can be done now.
    pub async fn advance_queue(&self, repo: &Repo, branch: &str) -> AppResult<()> {
        let _guard = self.coordinator.lock_repo(repo.id).await;
        let repo = self.get_repo_by_id(repo.id)?;
        if !repo.config.queue.enabled {
            return Ok(());
        }
        self.reconcile_pending_ref_ops_for_repo_locked(&repo).await?;
        let healed = self.db.with_immediate_tx(|tx| free_entries_tx(tx, repo.id))?;
        if healed > 0 {
            tracing::warn!(healed, "entries of a dead group went back in the row");
        }
        while self.step_locked(&repo, branch).await? {}
        self.drop_dead_group_refs_locked(&repo).await
    }

    /// One change at most. Every `true` ends a group, lands one or starts one, so the loop above ends.
    async fn step_locked(&self, repo: &Repo, branch: &str) -> AppResult<bool> {
        let path = self.repo_path(&repo.org, &repo.name);
        let Some(live) = git::resolve_ref(&path, &format!("refs/heads/{branch}"), self.config.git_timeout_secs).await? else {
            return Ok(false);
        };
        let groups = self.list_active_batches(repo.id, branch)?;
        for group in &groups {
            let job = group.job_id.map(|id| self.get_job(id)).transpose()?.filter(|j| j.state == JobState::Passed);
            if let Some(next) = job.and_then(|j| Place::of(&j)?.next_stage(&repo.config.queue)) {
                self.next_job(repo, group, &next, "queue.stage_advanced", &[])?;
                return Ok(true);
            }
        }
        if let Some(root) = groups.iter().find(|b| b.parent_batch_id.is_none()) {
            if root.base_oid != live {
                self.close_group(repo, root.id, "invalidated", "the branch moved", Verdict::NoneYet)?;
                return Ok(true);
            }
            let job = root.job_id.map(|id| self.get_job(id)).transpose()?;
            match job.as_ref().map(|j| j.state) {
                Some(JobState::Passed) => return self.land_group_locked(repo, root).await,
                Some(JobState::Failed) => return self.red_group(repo, root, job),
                None | Some(JobState::InfraError | JobState::Cancelled) => {
                    self.close_group(repo, root.id, "invalidated", "the build gave no verdict", Verdict::NoneYet)?;
                    return Ok(true);
                }
                _ => {}
            }
        }
        // A red group on top of another one makes room at once, for smaller ones. Not if it is a single PR: the fault may be that
        // of the group below, and only on the branch itself a red build puts somebody out.
        for group in groups.iter().filter(|b| b.parent_batch_id.is_some()) {
            let job = group.job_id.map(|id| self.get_job(id)).transpose()?.filter(|j| j.state == JobState::Failed);
            if job.is_some() && self.red_group(repo, group, job)? {
                return Ok(true);
            }
        }
        self.restack_children_of_merged_locked(repo, branch, &live).await?;
        if repo.config.queue.paused || groups.len() >= repo.config.queue.max_speculative_batches.max(1) as usize {
            return Ok(false);
        }
        self.refresh_waiting_locked(repo, branch).await?;
        let base = groups.last().map_or(live, |b| b.head_oid.clone());
        self.start_group_locked(repo, branch, groups.last().map(|b| b.id), &base).await
    }

    /// What a red build does to its group: another build, smaller groups, or the end for its only PR. `false`: nothing yet.
    fn red_group(&self, repo: &Repo, group: &QueueBatch, job: Option<Job>) -> AppResult<bool> {
        let again = job.as_ref().and_then(|j| Place::of(j)?.once_more(&repo.config.queue));
        let result = job.and_then(|j| j.result);
        if let (Some(again), Some(r)) = (again, &result) {
            if let Some(excused) = self.only_flaky_tests_failed(group, r)? {
                self.next_job(repo, group, &again, "queue.flaky_retry", &excused)?;
                return Ok(true);
            }
        }
        let suspect = result.as_ref().and_then(|r| compile_suspect(group, r));
        let mut details = result.and_then(|r| serde_json::to_value(r).ok()).unwrap_or_else(|| json!({}));
        details["job_id"] = group.job_id.into();
        let verdict = match (&group.pr_specs[..], suspect) {
            ([_], _) if group.parent_batch_id.is_some() => return Ok(false),
            ([only], _) => Verdict::Leaves(only.number, &details),
            (_, Some(named)) => Verdict::Alone(named),
            _ => Verdict::Halve,
        };
        self.close_group(repo, group.id, "failed", "check_failed", verdict)?;
        Ok(true)
    }

    /// The commit of the group gets another build, at `place`; from now on that one is the group's.
    fn next_job(&self, repo: &Repo, group: &QueueBatch, place: &Place, event: &str, excused: &[i64]) -> AppResult<()> {
        let stage = &place.stages[place.stage];
        self.db.with_immediate_tx(|tx| {
            let now = now_ms();
            tx.execute(
                "INSERT INTO jobs (repo_id, kind, requested_by, pr_id, priority, profile, base_oid, head_oid, variants_json, supersede_key,
                                   state, attempt, max_attempts, meta_json, created_at)
                 SELECT repo_id, kind, requested_by, pr_id, priority, ?1, base_oid, head_oid, variants_json, supersede_key,
                        'queued', 0, max_attempts, json_patch(meta_json, ?2), ?3
                 FROM jobs WHERE id = ?4",
                params![stage.profile, serde_json::to_string(place)?, now, group.job_id],
            )?;
            let job_id = tx.last_insert_rowid();
            tx.execute("UPDATE queue_batches SET job_id = ?1, updated_at = ?2 WHERE id = ?3", params![job_id, now, group.id])?;
            for id in excused {
                tx.execute("UPDATE flaky_tests SET hit_count = hit_count + 1 WHERE id = ?1", params![id])?;
            }
            job_created_tx(tx, repo, job_id, group.id, &stage.profile)?;
            insert_event_tx(tx, Some(repo.id), None, event, "queue_batch", &group.id.to_string(),
                &json!({ "batch_id": group.id, "job_id": job_id, "stage": stage.name, "profile": stage.profile, "retry": place.flaky_retry }))?;
            Ok(())
        })?;
        self.notify_events();
        Ok(())
    }

    fn close_group(&self, repo: &Repo, id: i64, state: &str, reason: &str, verdict: Verdict<'_>) -> AppResult<()> {
        self.db.with_immediate_tx(|tx| close_group_tx(tx, repo.id, id, state, reason, verdict))?;
        self.notify_events();
        Ok(())
    }

    /// `waiting` or `queued`, for every entry that is in no group: approved at its content, and everything below it in the queue
    /// and approved too. All approvals are looked up first: a parent may stand behind its child in the row.
    async fn refresh_waiting_locked(&self, repo: &Repo, branch: &str) -> AppResult<()> {
        let all = self.entries(repo.id, branch, "'waiting', 'queued', 'in_batch'")?;
        let there: HashSet<i64> = all.iter().map(|e| e.pr_number).collect();
        let mut seen: Vec<(&QueueEntry, PullRequest, bool)> = Vec::new();
        for e in all.iter().filter(|e| e.state != QueueEntryState::InBatch) {
            if e.waiting_reason.as_deref().is_some_and(|why| why == "conflict_with_upstream" || why.starts_with("error: ")) {
                continue; // tried again by the next pass, and when a group ends or lands
            }
            let pr = self.get_pr_row(repo.id, e.pr_number)?;
            match self.get_pr_approval_status(repo, pr.number).await {
                Ok(status) => seen.push((e, pr, status.satisfied)),
                Err(fault) => self.set_aside(e, &fault)?,
            }
        }
        let below: HashMap<i64, (Option<i64>, bool)> = seen.iter().map(|(_, pr, approved)| (pr.number, (pr.depends_on_pr, *approved))).collect();
        for (e, pr, approved) in &seen {
            let unapproved = unapproved_below(&below, pr);
            let (state, why, by) = if pr.state != PrState::Open || pr.base_branch != branch {
                ("dequeued", None, "none")
            } else if !approved {
                ("waiting", Some("approval_required".to_string()), "reviewer")
            } else if pr.depends_on_pr.is_some_and(|p| !there.contains(&p)) {
                ("waiting", Some("dependency_not_merged".to_string()), "author")
            } else if let Some(parent) = unapproved {
                ("waiting", Some(format!("waits for approval of #{parent}")), "reviewer")
            } else {
                ("queued", None, "none")
            };
            if state != e.state.as_str() || why != e.waiting_reason {
                self.db.with_immediate_tx(|tx| {
                    tx.execute(
                        "UPDATE queue_entries SET state = ?1, waiting_reason = ?2, action_required_by = ?3, updated_at = ?4 WHERE id = ?5",
                        params![state, why, by, now_ms(), e.id],
                    )?;
                    Ok(())
                })?;
            }
        }
        Ok(())
    }

    /// What git or the database cannot do for one PR is that PR's matter: it waits and says why, the others go on.
    fn set_aside(&self, e: &QueueEntry, fault: &AppError) -> AppResult<()> {
        tracing::warn!(pr = e.pr_number, "set aside in the queue: {fault}");
        self.db.with_immediate_tx(|tx| {
            tx.execute(
                "UPDATE queue_entries SET state = 'waiting', waiting_reason = ?1, action_required_by = 'admin', updated_at = ?2 WHERE id = ?3",
                params![format!("error: {}", self.without_paths(fault)), now_ms(), e.id],
            )?;
            Ok(())
        })
    }

    /// The message of an error for everybody: where the server keeps its files is not in it.
    pub(crate) fn without_paths(&self, e: &AppError) -> String {
        let dir = &self.config.data_dir;
        let real = dir.canonicalize().unwrap_or_else(|_| dir.clone());
        e.message.replace(&*real.to_string_lossy(), "").replace(&*dir.to_string_lossy(), "").chars().take(500).collect()
    }

    /// Moves the branch to the group's commit, if the gate says yes: intent, compare-and-swap, completion.
    /// False: git could not move it, and this pass is over; the next one comes in its time and tries again.
    async fn land_group_locked(&self, repo: &Repo, root: &QueueBatch) -> AppResult<bool> {
        self.reconcile_repo_prs_locked(repo, None).await?;
        if !self.list_active_batches(repo.id, &root.branch)?.iter().any(|b| b.id == root.id) {
            return Ok(true); // a head had moved: that ended the group
        }
        if let Some(why) = self.may_become_main(repo, root).await? {
            self.close_group(repo, root.id, "invalidated", &why, Verdict::NoneYet)?;
            return Ok(true);
        }
        let merged: Vec<LandPrSpec> = root
            .pr_specs
            .iter()
            .map(|p| LandPrSpec { number: p.number, expected_head_oid: p.expected_head_oid.clone(), commit_oid: p.commit_oid.clone() })
            .collect();
        let op = self.db.with_immediate_tx(|tx| {
            tx.execute(
                "INSERT INTO ref_ops (repo_id, branch, expected_old_oid, target_oid, domain_payload_json, state, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6)",
                params![repo.id, root.branch, root.base_oid, root.head_oid, json!({ "batch_id": root.id, "merged_prs": merged }).to_string(), now_ms()],
            )?;
            Ok(tx.last_insert_rowid())
        })?;
        let moved = git::update_refs_atomic(
            &self.repo_path(&repo.org, &repo.name),
            &[RefUpdate { ref_name: format!("refs/heads/{}", root.branch), old_oid: root.base_oid.clone(), new_oid: root.head_oid.clone() }],
            self.config.git_timeout_secs,
        )
        .await;
        if let Err(e) = moved {
            // Whether the ref moved is read from the ref, not from the error.
            tracing::warn!("moving '{}' failed: {e}", root.branch);
            self.reconcile_pending_ref_ops_for_repo_locked(repo).await?;
            return Ok(!self.list_active_batches(repo.id, &root.branch)?.iter().any(|b| b.id == root.id));
        }
        let landed = self.finalize_land_op_committed(op)?;
        self.after_land_locked(repo, &landed).await;
        Ok(true)
    }

    /// The PR's change on top of `onto`, as a tree.
    async fn merge_onto(&self, repo: &Repo, pr: &PullRequest, onto: &str) -> AppResult<MergeOutcome> {
        let path = self.repo_path(&repo.org, &repo.name);
        let secs = self.config.git_timeout_secs;
        let head = pr.restacked_oid.as_deref().unwrap_or(&pr.head_oid);
        let drivers = &repo.config.merge_drivers;
        let base = match (&pr.depends_on_pr, &pr.parent_base_oid) {
            (Some(_), Some(below)) => match merge::compute_stack_virtual_base_tree(&path, below, onto, head, drivers, secs).await? {
                MergeOutcome::Clean { tree_oid } => Some(tree_oid),
                conflict => return Ok(conflict),
            },
            (Some(_), None) => None,
            _ => git::merge_base(&path, onto, head, secs).await?,
        };
        match base {
            Some(base) => merge::merge_tree_3way(&path, &base, onto, head, drivers, secs).await,
            None => Ok(MergeOutcome::Conflict { files: vec![], message: "no common merge base".into() }),
        }
    }

    /// The PR as one commit on top of `head`; or the files and the message of its conflict there.
    async fn commit_onto(&self, repo: &Repo, pr: &PullRequest, head: &str) -> AppResult<Result<BatchPrSpec, (Vec<String>, String)>> {
        let tree_oid = match self.merge_onto(repo, pr, head).await? {
            MergeOutcome::Clean { tree_oid } => tree_oid,
            MergeOutcome::Conflict { files, message } => return Ok(Err((files, message))),
        };
        let pr_head = pr.restacked_oid.as_deref().unwrap_or(&pr.head_oid);
        let parents = match pr.merge_strategy {
            MergeStrategy::Merge => vec![head, pr_head],
            _ => vec![head],
        };
        let commit_oid = merge::commit_tree(&self.repo_path(&repo.org, &repo.name), &tree_oid, &parents, &format!("{} (#{})", pr.title, pr.number),
            &pr.author, &format!("{}@servegit.local", pr.author), self.config.git_timeout_secs).await?;
        let changed_files = self.pr_facts(repo, pr).await?.changed.clone();
        Ok(Ok(BatchPrSpec { number: pr.number, expected_head_oid: pr_head.to_string(), commit_oid, changed_files }))
    }

    /// Puts the next group together and starts its build. False: nothing in the row fits now.
    async fn start_group_locked(&self, repo: &Repo, branch: &str, parent: Option<i64>, base: &str) -> AppResult<bool> {
        let queued = self.entries(repo.id, branch, "'queued'")?;
        let chosen = self.select_topological_batch(repo.id, &queued, repo.config.queue.max_batch_size.max(1) as usize)?;
        let path = self.repo_path(&repo.org, &repo.name);
        let secs = self.config.git_timeout_secs;
        let mut head = base.to_string();
        let mut specs: Vec<BatchPrSpec> = Vec::new();
        let mut entry_ids: Vec<i64> = Vec::new();
        let mut left_out: HashSet<i64> = HashSet::new();
        for e in chosen {
            let pr = self.get_pr_row(repo.id, e.pr_number)?;
            if pr.depends_on_pr.is_some_and(|p| left_out.contains(&p)) {
                left_out.insert(pr.number);
                continue;
            }
            match self.commit_onto(repo, &pr, &head).await {
                Err(fault) => {
                    left_out.insert(pr.number);
                    self.set_aside(&e, &fault)?;
                }
                Ok(Ok(spec)) => {
                    head = spec.commit_oid.clone();
                    specs.push(spec);
                    entry_ids.push(e.id);
                }
                Ok(Err((files, message))) => {
                    left_out.insert(pr.number);
                    // A conflict with the branch itself is the author's; one with the groups in flight may go away.
                    let live = git::resolve_ref(&path, &format!("refs/heads/{branch}"), secs).await?.unwrap_or_default();
                    let own = head == live || (pr.depends_on_pr.is_none() && matches!(self.merge_onto(repo, &pr, &live).await, Ok(MergeOutcome::Conflict { .. })));
                    self.db.with_immediate_tx(|tx| {
                        if own {
                            return evict_tx(tx, repo.id, pr.number, "merge_conflict", &json!({ "files": files, "message": message }));
                        }
                        tx.execute(
                            "UPDATE queue_entries SET state = 'waiting', waiting_reason = 'conflict_with_upstream', updated_at = ?1 WHERE id = ?2",
                            params![now_ms(), e.id],
                        )?;
                        Ok(())
                    })?;
                }
            }
        }
        if specs.is_empty() {
            return Ok(!left_out.is_empty());
        }

        let tree = merge::rev_tree(&path, &head, secs).await?;
        if let Some(red) = self.red_before(repo, branch, &tree, &entry_ids)? {
            let prs: Vec<i64> = specs.iter().map(|s| s.number).collect();
            self.db.with_immediate_tx(|tx| {
                for id in &entry_ids {
                    tx.execute("UPDATE queue_entries SET group_max = ?1 WHERE id = ?2", params![prs.len().div_ceil(2) as i64, id])?;
                }
                insert_event_tx(tx, Some(repo.id), None, "queue.bisecting", "queue_batch", &red.to_string(),
                    &json!({ "batch_id": red, "state": "failed", "reason": "the same content was red in this group", "prs": prs }))?;
                Ok(())
            })?;
            self.notify_events();
            return Ok(true);
        }

        // The ref keeps the commit alive; without a live group it is dropped by the next pass.
        // The same PRs put together again within one second are the same commit, and its ref is there already.
        let target_ref = format!("refs/merge-queue/{head}");
        if git::resolve_ref(&path, &target_ref, secs).await?.is_none() {
            git::update_refs_atomic(&path, &[RefUpdate { ref_name: target_ref.clone(), old_oid: ZERO_OID.into(), new_oid: head.clone() }], secs).await?;
        }
        let variant = JobVariant {
            index: 0,
            name: "group".into(),
            commit_oid: head.clone(),
            target_ref: target_ref.clone(),
            expect_fail: vec![],
            changed_files: git::changed_files(&path, base, &head, repo.config.changed_files_limit, secs).await?,
        };
        let place = Place { stages: repo.config.queue.stages.clone(), stage: 0, flaky_retry: 0 };
        let profile = &place.stages.first().ok_or_else(|| AppError::invalid("the queue has no stage"))?.profile;
        let mut meta = serde_json::to_value(&place)?;
        meta["branch"] = json!(branch);
        meta["prs"] = json!(specs.iter().map(|s| s.number).collect::<Vec<_>>());
        self.db.with_immediate_tx(|tx| {
            let now = now_ms();
            tx.execute(
                "INSERT INTO jobs (repo_id, kind, requested_by, pr_id, priority, profile, base_oid, head_oid, variants_json, supersede_key,
                                   state, attempt, max_attempts, meta_json, created_at)
                 VALUES (?1, 'queue_stage', (SELECT id FROM principals ORDER BY is_admin DESC, id LIMIT 1), NULL, 100, ?2, ?3, ?4, ?5, NULL,
                         'queued', 0, ?6, ?7, ?8)",
                params![repo.id, profile, base, head, serde_json::to_string(&[&variant])?, repo.config.default_max_attempts,
                        meta.to_string(), now],
            )?;
            let job_id = tx.last_insert_rowid();
            tx.execute(
                "INSERT INTO queue_batches (repo_id, branch, parent_batch_id, base_oid, head_oid, target_ref, pr_specs_json, job_id, state, created_at, updated_at, tree_oid)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'testing', ?9, ?9, ?10)",
                params![repo.id, branch, parent, base, head, target_ref, serde_json::to_string(&specs)?, job_id, now, tree],
            )?;
            let batch_id = tx.last_insert_rowid();
            for id in &entry_ids {
                tx.execute(
                    "UPDATE queue_entries SET state = 'in_batch', batch_id = ?1, waiting_reason = NULL, action_required_by = 'ci', updated_at = ?2 WHERE id = ?3",
                    params![batch_id, now, id],
                )?;
            }
            job_created_tx(tx, repo, job_id, batch_id, profile)?;
            insert_event_tx(tx, Some(repo.id), None, "queue.batch_created", "queue_batch", &batch_id.to_string(),
                &json!({ "batch_id": batch_id, "branch": branch, "parent_batch_id": parent, "prs": specs.iter().map(|s| s.number).collect::<Vec<_>>(),
                         "target_ref": target_ref, "head_oid": head, "job_id": job_id }))?;
            Ok(())
        })?;
        self.notify_events();
        Ok(true)
    }

    /// The group that had the same content and was red. When the first half of a red group has landed, the other half on top of it
    /// is that content again: it is halved without a build. Never so for a single PR: it is built before it leaves the queue, for a
    /// test may have been unsteady. Only since all of them are in the row, so that `enqueue` starts from the beginning, and only
    /// with the stages of today.
    fn red_before(&self, repo: &Repo, branch: &str, tree: &str, entry_ids: &[i64]) -> AppResult<Option<i64>> {
        if entry_ids.len() < 2 {
            return Ok(None);
        }
        let red: Option<(i64, Option<i64>)> = self.db.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT id, job_id FROM queue_batches
                     WHERE repo_id = ?1 AND branch = ?2 AND state = 'failed' AND tree_oid = ?3
                       AND created_at >= (SELECT MAX(created_at) FROM queue_entries WHERE id IN (SELECT value FROM json_each(?4)))
                     ORDER BY id DESC LIMIT 1",
                    params![repo.id, branch, tree, serde_json::to_string(entry_ids)?],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?)
        })?;
        let Some((id, Some(job))) = red else { return Ok(None) };
        Ok(Place::of(&self.get_job(job)?).is_some_and(|p| p.stages == repo.config.queue.stages).then_some(id))
    }

    async fn drop_dead_group_refs_locked(&self, repo: &Repo) -> AppResult<()> {
        let path = self.repo_path(&repo.org, &repo.name);
        let live: HashSet<String> = self.db.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT target_ref FROM queue_batches WHERE repo_id = ?1 AND state = 'testing'")?;
            Ok(stmt.query_map(params![repo.id], |r| r.get(0))?.collect::<Result<_, _>>()?)
        })?;
        let dead: Vec<RefUpdate> = git::list_refs(&path, "refs/merge-queue/", self.config.git_timeout_secs)
            .await?
            .into_iter()
            .filter(|(name, _)| !live.contains(name))
            .map(|(ref_name, old_oid)| RefUpdate { ref_name, old_oid, new_oid: ZERO_OID.into() })
            .collect();
        if dead.is_empty() { Ok(()) } else { git::update_refs_atomic(&path, &dead, self.config.git_timeout_secs).await }
    }

    fn select_topological_batch(
        &self,
        repo_id: i64,
        entries: &[QueueEntry],
        max_size: usize,
    ) -> AppResult<Vec<QueueEntry>> {
        let by_pr: HashMap<i64, QueueEntry> =
            entries.iter().map(|e| (e.pr_number, e.clone())).collect();
        let mut parent_of: HashMap<i64, Option<i64>> = HashMap::new();
        for e in entries {
            let p = self
                .get_pr_row(repo_id, e.pr_number)
                .ok()
                .and_then(|pr| pr.depends_on_pr);
            parent_of.insert(e.pr_number, p);
        }

        let in_upstream_batch: HashSet<i64> = self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT pr_number FROM queue_entries WHERE repo_id = ?1 AND branch = ?2 AND state = 'in_batch'",
            )?;
            let branch = entries.first().map(|e| e.branch.as_str()).unwrap_or("");
            let rows = stmt.query_map(params![repo_id, branch], |r| r.get(0))?;
            let mut s = HashSet::new();
            for r in rows {
                s.insert(r?);
            }
            Ok(s)
        })?;

        let mut selected = Vec::new();
        let mut picked: HashSet<i64> = HashSet::new();

        let mut max_size = max_size;
        for entry in entries {
            if selected.len() >= max_size {
                break;
            }
            let mut chain = Vec::new();
            let mut visited = HashSet::new();
            let mut cur = Some(entry.pr_number);
            let mut valid = true;
            while let Some(num) = cur {
                if !visited.insert(num) {
                    valid = false; // Cycle guard!
                    break;
                }
                if picked.contains(&num) || in_upstream_batch.contains(&num) {
                    break;
                }
                if !by_pr.contains_key(&num) {
                    valid = false;
                    break;
                }
                chain.push(num);
                cur = parent_of.get(&num).copied().flatten();
            }
            // A member of a red group brings its own, smaller, limit along, also when only its child asks for it.
            let own = chain.iter().filter_map(|n| by_pr[n].group_max).map(|m| m.max(1) as usize).fold(max_size, usize::min);
            if !valid || (!selected.is_empty() && own <= selected.len()) {
                continue;
            }
            chain.reverse();
            max_size = own;
            if selected.len() + chain.len() > max_size && !selected.is_empty() {
                continue;
            }
            for num in chain {
                if selected.len() < max_size && picked.insert(num) {
                    if let Some(e) = by_pr.get(&num) {
                        selected.push(e.clone());
                    }
                }
            }
        }
        Ok(selected)
    }

    fn list_active_batches(&self, repo_id: i64, branch: &str) -> AppResult<Vec<QueueBatch>> {
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, repo_id, branch, parent_batch_id, base_oid, head_oid, target_ref,
                        pr_specs_json, job_id, state, created_at, updated_at
                 FROM queue_batches
                 WHERE repo_id = ?1 AND branch = ?2 AND state = 'testing'
                 ORDER BY id ASC",
            )?;
            let rows = stmt.query_map(params![repo_id, branch], row_to_queue_batch)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
    }

    pub(crate) fn get_latest_queue_entry_for_pr(&self, repo_id: i64, pr_number: i64) -> AppResult<QueueEntry> {
        let queue = self.get_repo_by_id(repo_id)?.config.queue;
        self.db.with_conn(|conn| {
            let row = conn
                .query_row(
                    "SELECT id, repo_id, branch, pr_number, priority, original_enqueued_at,
                            state, waiting_reason, action_required_by, eviction_reason,
                            eviction_details_json, batch_id, created_at, updated_at, group_max
                     FROM queue_entries
                     WHERE repo_id = ?1 AND pr_number = ?2
                     ORDER BY id DESC LIMIT 1",
                    params![repo_id, pr_number],
                    row_to_queue_entry,
                )
                .optional()?;
            let mut entry = row.ok_or_else(|| {
                AppError::not_found(format!("no queue entry found for PR #{pr_number}"))
            })?;
            // What is under test goes on to its end while the queue is paused.
            entry.held = match entry.state {
                QueueEntryState::Merged | QueueEntryState::Evicted | QueueEntryState::Dequeued => None,
                _ if !queue.enabled => Some("disabled".into()),
                QueueEntryState::Waiting | QueueEntryState::Queued if queue.paused => Some("paused".into()),
                _ => None,
            };
            if entry.held.is_none() && waits_for_a_build(&entry) {
                let builders = crate::tokens::builders_for(conn, repo_id, JobKind::QueueStage)?;
                entry.no_builder = builders != crate::tokens::Builders::There;
                entry.builders_paused = builders == crate::tokens::Builders::Paused;
            }
            Ok(entry)
        })
    }
}


/// Whether nothing but a build can bring the entry on: its own, or the one of a group that it conflicts with. The other
/// reasons to wait do not count: `new` waits for the next pass, a missing approval (its own or its parent's), a parent
/// outside the queue and `error: ...` for a person.
fn waits_for_a_build(entry: &QueueEntry) -> bool {
    match entry.state {
        QueueEntryState::Queued | QueueEntryState::InBatch => true,
        QueueEntryState::Waiting => entry.waiting_reason.as_deref() == Some("conflict_with_upstream"),
        _ => false,
    }
}

fn row_to_queue_entry(r: &rusqlite::Row<'_>) -> rusqlite::Result<QueueEntry> {
    let st_s: String = r.get(6)?;
    let det_s: Option<String> = r.get(10)?;
    Ok(QueueEntry {
        id: r.get(0)?,
        repo_id: r.get(1)?,
        branch: r.get(2)?,
        pr_number: r.get(3)?,
        priority: r.get(4)?,
        original_enqueued_at: r.get(5)?,
        state: QueueEntryState::parse(&st_s).unwrap_or(QueueEntryState::Waiting),
        waiting_reason: r.get(7)?,
        action_required_by: r.get(8)?,
        eviction_reason: r.get(9)?,
        eviction_details: det_s.and_then(|s| serde_json::from_str(&s).ok()),
        batch_id: r.get(11)?,
        created_at: r.get(12)?,
        updated_at: r.get(13)?,
        group_max: r.get(14)?,
        no_builder: false,
        builders_paused: false,
        held: None,
    })
}

fn row_to_queue_batch(r: &rusqlite::Row<'_>) -> rusqlite::Result<QueueBatch> {
    let specs_s: String = r.get(7)?;
    Ok(QueueBatch {
        id: r.get(0)?,
        repo_id: r.get(1)?,
        branch: r.get(2)?,
        parent_batch_id: r.get(3)?,
        base_oid: r.get(4)?,
        head_oid: r.get(5)?,
        target_ref: r.get(6)?,
        pr_specs: serde_json::from_str(&specs_s).unwrap_or_default(),
        job_id: r.get(8)?,
        state: r.get(9)?,
        created_at: r.get(10)?,
        updated_at: r.get(11)?,
    })
}
