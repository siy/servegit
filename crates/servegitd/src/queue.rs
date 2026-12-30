use crate::db::{insert_event_tx, now_ms};
use crate::error::{AppError, AppResult};
use crate::git::{self, RefUpdate};
use crate::merge::{self, MergeOutcome};
use crate::service::AppState;
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use servegit_core::*;
use std::collections::{BTreeSet, HashMap, HashSet};

impl AppState {
    // -----------------------------------------------------------------------
    // Flaky Test Registry
    // -----------------------------------------------------------------------

    pub fn upsert_flaky_test(
        &self,
        actor: &Principal,
        repo: &Repo,
        req: CreateFlakyTestRequest,
    ) -> AppResult<FlakyTestEntry> {
        let tn = req.test_name.trim();
        if tn.is_empty() || tn.len() > 256 || tn == "*" || tn == "**" {
            return Err(AppError::invalid(
                "test_name must be 1..=256 characters and cannot be a wildcard-all pattern",
            ));
        }
        const MAX_FLAKY_EXPIRY_SECS: u64 = 30 * 86_400; // 30 days max
        if req.expires_in_secs == 0 || req.expires_in_secs > MAX_FLAKY_EXPIRY_SECS {
            return Err(AppError::invalid(format!(
                "expires_in_secs must be 1..={MAX_FLAKY_EXPIRY_SECS}"
            )));
        }
        let now = now_ms();
        let secs = i64::try_from(req.expires_in_secs).unwrap_or(MAX_FLAKY_EXPIRY_SECS as i64);
        let expires_at = now.saturating_add(secs.saturating_mul(1000));
        let paths_json = serde_json::to_string(&req.associated_paths)?;

        self.db.with_immediate_tx(|tx| {
            tx.execute(
                "INSERT INTO flaky_tests (repo_id, test_name, associated_paths_json, expires_at, hit_count, created_by, created_at)
                 VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6)
                 ON CONFLICT(repo_id, test_name) DO UPDATE SET
                   associated_paths_json = excluded.associated_paths_json,
                   expires_at = excluded.expires_at",
                params![repo.id, tn, paths_json, expires_at, actor.id, now],
            )?;
            let row = tx.query_row(
                "SELECT f.id, f.repo_id, f.test_name, f.associated_paths_json,
                        f.expires_at, f.hit_count, p.name, f.created_at
                 FROM flaky_tests f
                 JOIN principals p ON p.id = f.created_by
                 WHERE f.repo_id = ?1 AND f.test_name = ?2",
                params![repo.id, tn],
                |r| {
                    let pj: String = r.get(3)?;
                    Ok(FlakyTestEntry {
                        id: r.get(0)?,
                        repo_id: r.get(1)?,
                        test_name: r.get(2)?,
                        associated_paths: serde_json::from_str(&pj).unwrap_or_default(),
                        expires_at: r.get(4)?,
                        hit_count: r.get(5)?,
                        created_by: r.get(6)?,
                        created_at: r.get(7)?,
                    })
                },
            )?;
            Ok(row)
        })
    }

    pub fn list_flaky_tests(&self, repo_id: i64) -> AppResult<Vec<FlakyTestEntry>> {
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT f.id, f.repo_id, f.test_name, f.associated_paths_json,
                        f.expires_at, f.hit_count, p.name, f.created_at
                 FROM flaky_tests f
                 JOIN principals p ON p.id = f.created_by
                 WHERE f.repo_id = ?1
                 ORDER BY f.id DESC",
            )?;
            let rows = stmt.query_map(params![repo_id], |r| {
                let pj: String = r.get(3)?;
                Ok(FlakyTestEntry {
                    id: r.get(0)?,
                    repo_id: r.get(1)?,
                    test_name: r.get(2)?,
                    associated_paths: serde_json::from_str(&pj).unwrap_or_default(),
                    expires_at: r.get(4)?,
                    hit_count: r.get(5)?,
                    created_by: r.get(6)?,
                    created_at: r.get(7)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    // -----------------------------------------------------------------------
    // Queue Enqueue / Dequeue / Status
    // -----------------------------------------------------------------------

    pub async fn enqueue_pr(
        &self,
        actor: &Principal,
        role: RepoRole,
        repo: &Repo,
        pr_number: i64,
        req: EnqueuePrRequest,
    ) -> AppResult<QueueEntry> {
        let clamped_priority = if role.is_admin() {
            req.priority
        } else {
            req.priority
                .clamp(-100, repo.config.max_non_admin_trial_priority)
        };
        let branch = {
            let _guard = self.coordinator.lock_repo(repo.id).await;
            let pr = self.get_pr_row(repo.id, pr_number)?;
            if pr.state != PrState::Open {
                return Err(AppError::conflict(format!(
                    "cannot enqueue PR #{pr_number} in state '{:?}'",
                    pr.state
                )));
            }

            let approval_status = self.get_pr_approval_status(repo, pr_number).await?;
            let (initial_state, waiting_reason, action_by) = if !approval_status.satisfied {
                (
                    QueueEntryState::Waiting,
                    Some("approval_required".to_string()),
                    "reviewer".to_string(),
                )
            } else if let Some(parent_num) = pr.depends_on_pr {
                let parent_in_queue = self.is_pr_active_in_queue(repo.id, parent_num)?;
                if !parent_in_queue {
                    (
                        QueueEntryState::Waiting,
                        Some("dependency_not_merged".to_string()),
                        "author".to_string(),
                    )
                } else {
                    (QueueEntryState::Queued, None, "none".to_string())
                }
            } else {
                (QueueEntryState::Queued, None, "none".to_string())
            };

            let now = now_ms();
            let entry_id = self.db.with_immediate_tx(|tx| {
                let res = tx.execute(
                    "INSERT INTO queue_entries
                     (repo_id, branch, pr_id, pr_number, priority, original_enqueued_at,
                      state, waiting_reason, action_required_by, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?6, ?6)",
                    params![
                        repo.id,
                        pr.base_branch,
                        pr.id,
                        pr.number,
                        clamped_priority,
                        now,
                        initial_state.as_str(),
                        waiting_reason,
                        action_by,
                    ],
                );
                if let Err(rusqlite::Error::SqliteFailure(err, _)) = &res {
                    if err.code == rusqlite::ErrorCode::ConstraintViolation {
                        return Err(AppError::conflict(format!(
                            "PR #{pr_number} is already in the merge queue"
                        )));
                    }
                }
                res?;
                let id = tx.last_insert_rowid();
                insert_event_tx(
                    tx,
                    Some(repo.id),
                    Some(actor.id),
                    "queue.enqueued",
                    "pull_request",
                    &pr_number.to_string(),
                    &json!({
                        "pr_number": pr_number,
                        "branch": pr.base_branch,
                        "priority": clamped_priority,
                        "state": initial_state,
                        "waiting_reason": waiting_reason,
                        "action_required_by": action_by,
                    }),
                )?;
                Ok(id)
            })?;
            let _ = entry_id;
            pr.base_branch
        };

        self.notify_events();
        self.advance_queue(repo, &branch).await?;
        self.get_latest_queue_entry_for_pr(repo.id, pr_number)
    }

    pub async fn dequeue_pr(
        &self,
        actor: &Principal,
        role: RepoRole,
        repo: &Repo,
        pr_number: i64,
    ) -> AppResult<QueueEntry> {
        let branch = {
            let _guard = self.coordinator.lock_repo(repo.id).await;
            let pr = self.get_pr_row(repo.id, pr_number)?;
            if pr.author != actor.name && !role.is_admin() {
                return Err(AppError::forbidden(
                    "only the PR author or a repo admin may dequeue this PR",
                ));
            }
            let entry = self.get_active_queue_entry_for_pr(repo.id, pr_number)?;
            if let Some(bid) = entry.batch_id {
                self.invalidate_batch_and_downstream_locked(repo, bid, "pr_dequeued")
                    .await?;
            }
            let now = now_ms();
            self.db.with_immediate_tx(|tx| {
                tx.execute(
                    "UPDATE queue_entries
                     SET state = 'dequeued', batch_id = NULL, waiting_reason = NULL,
                         action_required_by = 'none', updated_at = ?1
                     WHERE id = ?2",
                    params![now, entry.id],
                )?;
                insert_event_tx(
                    tx,
                    Some(repo.id),
                    Some(actor.id),
                    "queue.dequeued",
                    "pull_request",
                    &pr_number.to_string(),
                    &json!({ "pr_number": pr_number, "branch": entry.branch }),
                )?;
                Ok(())
            })?;
            entry.branch
        };

        self.notify_events();
        self.advance_queue(repo, &branch).await?;
        self.get_latest_queue_entry_for_pr(repo.id, pr_number)
    }

    pub fn get_queue_status(&self, repo: &Repo, branch: &str) -> AppResult<QueueStatusResponse> {
        let active_batches = self.list_active_batches(repo.id, branch)?;
        let entries = self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, repo_id, branch, pr_number, priority, original_enqueued_at,
                        state, waiting_reason, action_required_by, eviction_reason,
                        eviction_details_json, batch_id, created_at, updated_at
                 FROM queue_entries
                 WHERE repo_id = ?1 AND branch = ?2
                   AND state IN ('waiting', 'queued', 'in_batch')
                 ORDER BY priority DESC, original_enqueued_at ASC",
            )?;
            let rows = stmt.query_map(params![repo.id, branch], row_to_queue_entry)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })?;
        Ok(QueueStatusResponse {
            branch: branch.to_string(),
            paused: repo.config.queue.paused,
            active_batches,
            entries,
        })
    }

    // -----------------------------------------------------------------------
    // Core Queue State Machine (`advance_queue`)
    // -----------------------------------------------------------------------

    pub async fn advance_queue(&self, repo: &Repo, branch: &str) -> AppResult<()> {
        let fresh_repo = self.get_repo_by_id(repo.id)?;
        if !fresh_repo.config.queue.enabled {
            return Ok(());
        }
        let _guard = self.coordinator.lock_repo(fresh_repo.id).await;
        self.advance_queue_locked(&fresh_repo, branch).await
    }

    pub async fn advance_queue_for_job(&self, job_id: i64) -> AppResult<()> {
        let info: Option<(i64, String)> = self.db.with_conn(|conn| {
            let r = conn
                .query_row(
                    "SELECT repo_id, branch FROM queue_batches WHERE job_id = ?1",
                    params![job_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            Ok(r)
        })?;
        if let Some((repo_id, branch)) = info {
            if let Ok(repo) = self.get_repo_by_id(repo_id) {
                self.advance_queue(&repo, &branch).await?;
            }
        }
        Ok(())
    }

    async fn advance_queue_locked(&self, repo: &Repo, branch: &str) -> AppResult<()> {
        // Loop until steady state (bounded iterations so we never spin).
        for _ in 0..8 {
            let progressed = self.step_queue_once_locked(repo, branch).await?;
            if !progressed {
                break;
            }
        }
        Ok(())
    }

    async fn step_queue_once_locked(&self, repo: &Repo, branch: &str) -> AppResult<bool> {
        let repo_path = self.repo_path(&repo.org, &repo.name);
        let Some(live_main) = git::resolve_ref(
            &repo_path,
            &format!("refs/heads/{branch}"),
            self.config.git_timeout_secs,
        )
        .await?
        else {
            return Ok(false);
        };

        // Step 1: Refresh `waiting` <-> `queued` status for non-batch entries.
        self.refresh_waiting_entries_locked(repo, branch).await?;

        // Step 2: Process active root batch (if any).
        let active_batches = self.list_active_batches(repo.id, branch)?;
        if let Some(root) = active_batches.iter().find(|b| b.parent_batch_id.is_none()) {
            // Detect external advance of target branch -> invalidate entire train preserving positions!
            if root.base_oid != live_main {
                self.invalidate_batch_and_downstream_locked(repo, root.id, "base_branch_moved")
                    .await?;
                return Ok(true);
            }

            if let Some(job_id) = root.job_id {
                let job = self.get_job(job_id)?;
                match job.state {
                    JobState::Passed => {
                        self.handle_root_batch_passed_locked(repo, root).await?;
                        return Ok(true);
                    }
                    JobState::Failed => {
                        self.handle_root_batch_failed_locked(repo, root, &job)
                            .await?;
                        return Ok(true);
                    }
                    JobState::InfraError | JobState::Cancelled => {
                        // Innocent displacement: preserve `original_enqueued_at`!
                        self.invalidate_batch_and_downstream_locked(
                            repo,
                            root.id,
                            job.state.as_str(),
                        )
                        .await?;
                        return Ok(true);
                    }
                    _ => {}
                }
            }
        }

        // Step 3: Fill open speculative batch slots (Group 1 on main, Group 2 on Group 1, ...).
        // Do not speculatively stack Group 2 while Group 1 is mid-provisional-suspect verification.
        if repo.config.queue.paused {
            return Ok(false);
        }
        let active_batches = self.list_active_batches(repo.id, branch)?;
        if active_batches.iter().any(|b| b.provisional_suspect_pr.is_some()) {
            return Ok(false);
        }
        let max_spec = repo.config.queue.max_speculative_batches.max(1) as usize;
        if active_batches.len() >= max_spec {
            return Ok(false);
        }

        let parent_batch = active_batches.last();
        let base_oid = parent_batch
            .map(|b| b.head_oid.clone())
            .unwrap_or(live_main);
        let parent_batch_id = parent_batch.map(|b| b.id);

        let created = self
            .try_build_next_batch_locked(repo, branch, parent_batch_id, &base_oid, None, None)
            .await?;
        Ok(created)
    }

    async fn refresh_waiting_entries_locked(&self, repo: &Repo, branch: &str) -> AppResult<()> {
        let entries = self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, repo_id, branch, pr_number, priority, original_enqueued_at,
                        state, waiting_reason, action_required_by, eviction_reason,
                        eviction_details_json, batch_id, created_at, updated_at
                 FROM queue_entries
                 WHERE repo_id = ?1 AND branch = ?2 AND state IN ('waiting', 'queued')
                 ORDER BY priority DESC, original_enqueued_at ASC",
            )?;
            let rows = stmt.query_map(params![repo.id, branch], row_to_queue_entry)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })?;

        let active_pr_nums: HashSet<i64> = self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT pr_number FROM queue_entries
                 WHERE repo_id = ?1 AND branch = ?2 AND state IN ('waiting', 'queued', 'in_batch')",
            )?;
            let rows = stmt.query_map(params![repo.id, branch], |r| r.get(0))?;
            let mut out = HashSet::new();
            for r in rows {
                out.insert(r?);
            }
            Ok(out)
        })?;

        // Self-healing invariant (C5): only hold `provisional_suspect` entries if an active
        // testing batch is actually verifying a provisional suspect on this branch!
        let has_active_provisional_batch = self
            .list_active_batches(repo.id, branch)?
            .iter()
            .any(|b| b.provisional_suspect_pr.is_some());

        for entry in entries {
            if entry.waiting_reason.as_deref() == Some("provisional_suspect") {
                if has_active_provisional_batch {
                    continue;
                }
                // Self-heal orphaned provisional_suspect entry back to queued!
            }
            // Don't thrash `conflict_with_upstream` until an upstream batch finishes/invalidates (M3).
            if entry.waiting_reason.as_deref() == Some("conflict_with_upstream")
                && !self.list_active_batches(repo.id, branch)?.is_empty()
            {
                continue;
            }
            let Ok(pr) = self.get_pr_row(repo.id, entry.pr_number) else {
                continue;
            };
            if pr.state != PrState::Open {
                self.db.with_immediate_tx(|tx| {
                    tx.execute(
                        "UPDATE queue_entries SET state = 'dequeued', updated_at = ?1 WHERE id = ?2",
                        params![now_ms(), entry.id],
                    )?;
                    Ok(())
                })?;
                continue;
            }

            let app = self.get_pr_approval_status(repo, pr.number).await?;
            let (new_state, new_reason, action_by) = if !app.satisfied {
                (
                    QueueEntryState::Waiting,
                    Some("approval_required".to_string()),
                    "reviewer".to_string(),
                )
            } else if let Some(parent_num) = pr.depends_on_pr {
                if !active_pr_nums.contains(&parent_num) {
                    (
                        QueueEntryState::Waiting,
                        Some("dependency_not_merged".to_string()),
                        "author".to_string(),
                    )
                } else {
                    (QueueEntryState::Queued, None, "none".to_string())
                }
            } else {
                (QueueEntryState::Queued, None, "none".to_string())
            };

            if new_state != entry.state || new_reason != entry.waiting_reason {
                self.db.with_immediate_tx(|tx| {
                    tx.execute(
                        "UPDATE queue_entries
                         SET state = ?1, waiting_reason = ?2, action_required_by = ?3, updated_at = ?4
                         WHERE id = ?5",
                        params![
                            new_state.as_str(),
                            new_reason,
                            action_by,
                            now_ms(),
                            entry.id
                        ],
                    )?;
                    Ok(())
                })?;
            }
        }
        Ok(())
    }

    async fn handle_root_batch_passed_locked(
        &self,
        repo: &Repo,
        root: &QueueBatch,
    ) -> AppResult<()> {
        // If this batch was verifying a provisional suspect drop: NOW finalize eviction of the suspect!
        if let Some(suspect_pr) = root.provisional_suspect_pr {
            self.finalize_provisional_suspect_eviction_locked(repo, &root.branch, suspect_pr)
                .await?;
        }

        let stages = &repo.config.queue.stages;
        let next_stage = (root.stage_index as usize) + 1;
        if next_stage < stages.len() {
            // Advance Stage 1 -> Stage 2 on the EXACT same tested commit/ref!
            let stage_cfg = &stages[next_stage];
            let next_job_id = self
                .spawn_queue_stage_job_locked(repo, root, next_stage as u32, &stage_cfg.profile)
                .await?;
            let now = now_ms();
            self.db.with_immediate_tx(|tx| {
                tx.execute(
                    "UPDATE queue_batches
                     SET stage_index = ?1, job_id = ?2, provisional_suspect_pr = NULL,
                         flaky_retries = 0, updated_at = ?3
                     WHERE id = ?4",
                    params![next_stage as i64, next_job_id, now, root.id],
                )?;
                insert_event_tx(
                    tx,
                    Some(repo.id),
                    None,
                    "queue.stage_advanced",
                    "queue_batch",
                    &root.id.to_string(),
                    &json!({
                        "batch_id": root.id,
                        "stage": stage_cfg.name,
                        "profile": stage_cfg.profile,
                        "job_id": next_job_id,
                    }),
                )?;
                Ok(())
            })?;
            self.notify_events();
            return Ok(());
        }

        // All stages passed!
        // CRITICAL (C3): Re-verify live refs, PR open state, head OIDs, AND approval_rules
        // BEFORE moving `refs/heads/{branch}`!
        self.reconcile_repo_prs_locked(repo, None).await?;
        for spec in &root.pr_specs {
            let pr = match self.get_pr_row(repo.id, spec.number) {
                Ok(p) => p,
                Err(_) => {
                    return self
                        .invalidate_batch_and_downstream_locked(repo, root.id, "pr_missing_before_land")
                        .await;
                }
            };
            let eff_head = pr.restacked_oid.as_deref().unwrap_or(&pr.head_oid);
            let app_ok = self
                .get_pr_approval_status(repo, spec.number)
                .await
                .map(|s| s.satisfied)
                .unwrap_or(false);
            if pr.state != PrState::Open || eff_head != spec.expected_head_oid || !app_ok {
                return self
                    .invalidate_batch_and_downstream_locked(
                        repo,
                        root.id,
                        "pre_land_verification_failed",
                    )
                    .await;
            }
        }

        // Land the EXACT tested commit `root.head_oid` onto `root.branch`!
        let repo_path = self.repo_path(&repo.org, &repo.name);
        let merged_specs: Vec<LandPrSpec> = root
            .pr_specs
            .iter()
            .map(|p| LandPrSpec {
                number: p.number,
                expected_head_oid: p.expected_head_oid.clone(),
            })
            .collect();

        let system_actor_id: i64 = self.db.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT id FROM principals ORDER BY is_admin DESC, id ASC LIMIT 1",
                [],
                |r| r.get(0),
            )?)
        })?;

        // Use crash-safe 2PC `ref_ops` directly (we already hold `lock_repo`).
        let payload_json = serde_json::to_string(&json!({
            "actor_id": system_actor_id,
            "merged_prs": merged_specs,
        }))?;
        let now = now_ms();
        let ref_op_id = self.db.with_immediate_tx(|tx| {
            tx.execute(
                "INSERT INTO ref_ops (repo_id, branch, expected_old_oid, target_oid, domain_payload_json, state, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6)",
                params![
                    repo.id,
                    root.branch,
                    root.base_oid,
                    root.head_oid,
                    payload_json,
                    now
                ],
            )?;
            Ok(tx.last_insert_rowid())
        })?;

        let git_res = git::update_refs_atomic(
            &repo_path,
            &[RefUpdate {
                ref_name: format!("refs/heads/{}", root.branch),
                old_oid: root.base_oid.clone(),
                new_oid: root.head_oid.clone(),
            }],
            self.config.git_timeout_secs,
        )
        .await;

        match git_res {
            Ok(()) => {
                let landed = self.finalize_land_op_committed(ref_op_id)?;
                self.db.with_immediate_tx(|tx| {
                    tx.execute(
                        "UPDATE queue_batches SET state = 'landed', updated_at = ?1 WHERE id = ?2",
                        params![now_ms(), root.id],
                    )?;
                    tx.execute(
                        "UPDATE queue_entries SET state = 'merged', batch_id = NULL, updated_at = ?1
                         WHERE batch_id = ?2 AND state = 'in_batch'",
                        params![now_ms(), root.id],
                    )?;
                    // Promote speculative child batch to root!
                    tx.execute(
                        "UPDATE queue_batches SET parent_batch_id = NULL, updated_at = ?1
                         WHERE parent_batch_id = ?2 AND state = 'testing'",
                        params![now_ms(), root.id],
                    )?;
                    Ok(())
                })?;

                // Restack any remaining open dependent PRs outside this batch onto new main!
                let _ = self
                    .restack_dependents_after_land_locked(repo, &landed.merged_prs, &landed.new_oid)
                    .await;
                // Clean up temporary queue batch ref & restacked refs for merged PRs!
                self.delete_queue_batch_ref_locked(repo, &root.target_ref).await;
                for &mnum in &landed.merged_prs {
                    self.delete_restacked_ref_locked(repo, mnum).await;
                }
                self.notify_events();
                Ok(())
            }
            Err(e) => {
                let _ = self.db.with_immediate_tx(|tx| {
                    tx.execute(
                        "UPDATE ref_ops SET state = 'aborted', error_text = ?1, completed_at = ?2 WHERE id = ?3",
                        params![e.message, now_ms(), ref_op_id],
                    )?;
                    Ok(())
                });
                self.invalidate_batch_and_downstream_locked(repo, root.id, "land_cas_conflict")
                    .await
            }
        }
    }

    async fn handle_root_batch_failed_locked(
        &self,
        repo: &Repo,
        root: &QueueBatch,
        job: &Job,
    ) -> AppResult<()> {
        // 1. Check known flaky tests (only when clean compile + unexpired + no PR touches code under test!).
        if self.try_flaky_retry_locked(repo, root, job).await? {
            return Ok(());
        }

        // 2. If this batch was testing a provisional suspect drop and STILL failed -> suspect was innocent!
        if let Some(suspect_pr) = root.provisional_suspect_pr {
            self.restore_provisional_suspect_locked(repo, &root.branch, suspect_pr)?;
        } else if root.stage_index == 0 && root.pr_specs.len() > 1 {
            // 3. Stage 1 quick compile failure: check for a single suspect to drop PROVISIONALLY!
            if let Some(suspect_pr) = detect_single_compile_suspect(root, job) {
                let mut excluded: HashSet<i64> = HashSet::new();
                excluded.insert(suspect_pr);
                self.collect_dependents_in_batch(repo.id, &root.pr_specs, suspect_pr, &mut excluded)?;

                let remaining_prs: Vec<i64> = root
                    .pr_specs
                    .iter()
                    .map(|p| p.number)
                    .filter(|n| !excluded.contains(n))
                    .collect();

                // CRITICAL (C5): Only enter provisional-drop when remaining_prs is NON-EMPTY!
                if !remaining_prs.is_empty() {
                    self.invalidate_downstream_only_locked(repo, root.id, "upstream_provisional_drop")
                        .await?;
                    self.mark_batch_state_locked(repo, root.id, &root.target_ref, "failed").await?;

                    self.db.with_immediate_tx(|tx| {
                        let now = now_ms();
                        for &pr_num in &excluded {
                            tx.execute(
                                "UPDATE queue_entries
                                 SET state = 'waiting', batch_id = NULL, waiting_reason = 'provisional_suspect',
                                     action_required_by = 'ci', updated_at = ?1
                                 WHERE repo_id = ?2 AND branch = ?3 AND pr_number = ?4 AND state = 'in_batch'",
                                params![now, repo.id, root.branch, pr_num],
                            )?;
                        }
                        for &pr_num in &remaining_prs {
                            tx.execute(
                                "UPDATE queue_entries
                                 SET state = 'queued', batch_id = NULL, waiting_reason = NULL,
                                     action_required_by = 'none', updated_at = ?1
                                 WHERE repo_id = ?2 AND branch = ?3 AND pr_number = ?4 AND state = 'in_batch'",
                                params![now, repo.id, root.branch, pr_num],
                            )?;
                        }
                        insert_event_tx(
                            tx,
                            Some(repo.id),
                            None,
                            "queue.provisional_drop",
                            "pull_request",
                            &suspect_pr.to_string(),
                            &json!({
                                "batch_id": root.id,
                                "suspect_pr": suspect_pr,
                                "remaining_prs": remaining_prs,
                            }),
                        )?;
                        Ok(())
                    })?;

                    let base_oid = root.base_oid.clone();
                    let built = self
                        .try_build_next_batch_locked(
                            repo,
                            &root.branch,
                            None,
                            &base_oid,
                            Some(&remaining_prs),
                            Some(suspect_pr),
                        )
                        .await?;
                    if !built {
                        // Never leave suspects orphaned if verification batch couldn't be built!
                        self.restore_provisional_suspect_locked(repo, &root.branch, suspect_pr)?;
                    }
                    self.notify_events();
                    return Ok(());
                }
            }
        }

        // 4. Standard failure path: invalidate downstream speculative batches preserving their original position!
        self.invalidate_downstream_only_locked(repo, root.id, "upstream_batch_failed")
            .await?;
        self.mark_batch_state_locked(repo, root.id, &root.target_ref, "failed").await?;

        let diagnostics = job
            .result
            .as_ref()
            .and_then(|r| serde_json::to_value(r).ok())
            .unwrap_or_else(|| json!({}));

        if root.pr_specs.len() == 1 {
            // Culprit isolated -> evict this PR (and detach/hold ONLY dependents!).
            let culprit = root.pr_specs[0].number;
            self.evict_pr_locked(
                repo,
                &root.branch,
                culprit,
                "check_failed",
                "author",
                diagnostics,
            )?;
            self.notify_events();
            return Ok(());
        }

        // Bisect: split `root.pr_specs` into left half L and right half R (respecting stack order).
        let mid = root.pr_specs.len() / 2;
        let left_prs: Vec<i64> = root.pr_specs[..mid].iter().map(|p| p.number).collect();
        let all_prs: Vec<i64> = root.pr_specs.iter().map(|p| p.number).collect();

        // Return all PRs in the failed batch to `queued` preserving `original_enqueued_at`!
        self.db.with_immediate_tx(|tx| {
            let now = now_ms();
            for &pr_num in &all_prs {
                tx.execute(
                    "UPDATE queue_entries
                     SET state = 'queued', batch_id = NULL, waiting_reason = NULL,
                         action_required_by = 'none', updated_at = ?1
                     WHERE repo_id = ?2 AND branch = ?3 AND pr_number = ?4 AND state = 'in_batch'",
                    params![now, repo.id, root.branch, pr_num],
                )?;
            }
            insert_event_tx(
                tx,
                Some(repo.id),
                None,
                "queue.bisecting",
                "queue_batch",
                &root.id.to_string(),
                &json!({
                    "failed_batch_id": root.id,
                    "left_prs": left_prs,
                    "right_prs": &all_prs[mid..],
                }),
            )?;
            Ok(())
        })?;

        let base_oid = root.base_oid.clone();
        let _ = self
            .try_build_next_batch_locked(
                repo,
                &root.branch,
                None,
                &base_oid,
                Some(&left_prs),
                None,
            )
            .await?;
        self.notify_events();
        Ok(())
    }

    async fn try_flaky_retry_locked(
        &self,
        repo: &Repo,
        root: &QueueBatch,
        job: &Job,
    ) -> AppResult<bool> {
        if root.flaky_retries >= repo.config.queue.max_flaky_retries {
            return Ok(false);
        }
        let Some(ref res) = job.result else {
            return Ok(false);
        };
        if res.variant_results.is_empty() {
            return Ok(false);
        }
        let mut failed_tests: BTreeSet<String> = BTreeSet::new();
        for vr in &res.variant_results {
            if !vr.compiler_errors.is_empty() || !vr.test_runner_completed {
                return Ok(false);
            }
            for t in &vr.failed_tests {
                failed_tests.insert(t.clone());
            }
        }
        if failed_tests.is_empty() {
            return Ok(false);
        }

        // Collect all files touched by ANY PR in this batch (fail-closed if any PR diff was truncated!).
        let any_truncated = root.pr_specs.iter().any(|p| p.changed_files.truncated);
        let batch_files: Vec<String> = root
            .pr_specs
            .iter()
            .flat_map(|p| {
                p.changed_files.files.iter().flat_map(|f| {
                    let mut v = vec![f.path.clone()];
                    if let Some(ref old) = f.old_path {
                        v.push(old.clone());
                    }
                    v
                })
            })
            .collect();

        let now = now_ms();
        let flaky_entries = self.list_flaky_tests(repo.id)?;
        let mut matched_ids: BTreeSet<i64> = BTreeSet::new();

        for test_name in &failed_tests {
            let matching = flaky_entries.iter().find(|f| {
                if f.expires_at <= now {
                    return false;
                }
                if !(f.test_name == *test_name || glob_match(&f.test_name, test_name)) {
                    return false;
                }
                // CTO rule: NO effect if ANY PR in the batch touches code under test (or diff truncated!).
                let touches_code_under_test = (any_truncated && !f.associated_paths.is_empty())
                    || f.associated_paths
                        .iter()
                        .any(|pat| batch_files.iter().any(|bf| glob_match(pat, bf)));
                !touches_code_under_test
            });
            let Some(entry) = matching else {
                return Ok(false);
            };
            matched_ids.insert(entry.id);
        }

        // All failing tests are valid known flakes -> retry the SAME batch, nobody is evicted!
        let stage_cfg = repo
            .config
            .queue
            .stages
            .get(root.stage_index as usize)
            .cloned()
            .unwrap_or(QueueStageConfig {
                name: "build".into(),
                profile: "full_build".into(),
            });
        let retry_job_id = self
            .spawn_queue_stage_job_locked(repo, root, root.stage_index, &stage_cfg.profile)
            .await?;

        self.db.with_immediate_tx(|tx| {
            for fid in &matched_ids {
                tx.execute(
                    "UPDATE flaky_tests SET hit_count = hit_count + 1 WHERE id = ?1",
                    params![fid],
                )?;
            }
            tx.execute(
                "UPDATE queue_batches
                 SET flaky_retries = flaky_retries + 1, job_id = ?1, updated_at = ?2
                 WHERE id = ?3",
                params![retry_job_id, now, root.id],
            )?;
            insert_event_tx(
                tx,
                Some(repo.id),
                None,
                "queue.flaky_retry",
                "queue_batch",
                &root.id.to_string(),
                &json!({
                    "batch_id": root.id,
                    "failed_tests": failed_tests,
                    "retry_count": root.flaky_retries + 1,
                    "job_id": retry_job_id,
                }),
            )?;
            Ok(())
        })?;

        self.notify_events();
        Ok(true)
    }

    async fn finalize_provisional_suspect_eviction_locked(
        &self,
        repo: &Repo,
        branch: &str,
        suspect_pr: i64,
    ) -> AppResult<()> {
        let now = now_ms();
        let details = json!({ "confirmed_without_suspect": true });
        let details_json = serde_json::to_string(&details)?;
        self.db.with_immediate_tx(|tx| {
            // Only evict if the entry is STILL held as `provisional_suspect` (M5).
            let evicted = tx.execute(
                "UPDATE queue_entries
                 SET state = 'evicted', batch_id = NULL, waiting_reason = NULL,
                     eviction_reason = 'provisional_compile_culprit_confirmed',
                     eviction_details_json = ?1, action_required_by = 'author', updated_at = ?2
                 WHERE repo_id = ?3 AND branch = ?4 AND pr_number = ?5
                   AND state = 'waiting' AND waiting_reason = 'provisional_suspect'",
                params![details_json, now, repo.id, branch, suspect_pr],
            )?;
            if evicted == 1 {
                insert_event_tx(
                    tx,
                    Some(repo.id),
                    None,
                    "queue.evicted",
                    "pull_request",
                    &suspect_pr.to_string(),
                    &json!({
                        "pr_number": suspect_pr,
                        "branch": branch,
                        "reason": "provisional_compile_culprit_confirmed",
                        "action_required_by": "author",
                        "details": details,
                    }),
                )?;
            }
            // Any remaining `provisional_suspect` entries (dependents of suspect) transition to waiting on dependency.
            tx.execute(
                "UPDATE queue_entries
                 SET state = 'waiting', waiting_reason = 'dependency_not_merged',
                     action_required_by = 'author', updated_at = ?1
                 WHERE repo_id = ?2 AND branch = ?3 AND waiting_reason = 'provisional_suspect'",
                params![now, repo.id, branch],
            )?;
            Ok(())
        })
    }

    fn restore_provisional_suspect_locked(
        &self,
        repo: &Repo,
        branch: &str,
        suspect_pr: i64,
    ) -> AppResult<()> {
        self.db.with_immediate_tx(|tx| {
            // Restore suspect & its held dependents back to `queued`, preserving `original_enqueued_at`!
            tx.execute(
                "UPDATE queue_entries
                 SET state = 'queued', waiting_reason = NULL, action_required_by = 'none', updated_at = ?1
                 WHERE repo_id = ?2 AND branch = ?3 AND waiting_reason = 'provisional_suspect'",
                params![now_ms(), repo.id, branch],
            )?;
            insert_event_tx(
                tx,
                Some(repo.id),
                None,
                "queue.provisional_restored",
                "pull_request",
                &suspect_pr.to_string(),
                &json!({ "pr_number": suspect_pr, "reason": "remaining_group_still_failed" }),
            )?;
            Ok(())
        })
    }

    fn evict_pr_locked(
        &self,
        repo: &Repo,
        branch: &str,
        pr_number: i64,
        reason: &str,
        action_by: &str,
        details: Value,
    ) -> AppResult<()> {
        let now = now_ms();
        let details_json = serde_json::to_string(&details)?;
        self.db.with_immediate_tx(|tx| {
            tx.execute(
                "UPDATE queue_entries
                 SET state = 'evicted', batch_id = NULL, waiting_reason = NULL,
                     eviction_reason = ?1, eviction_details_json = ?2,
                     action_required_by = ?3, updated_at = ?4
                 WHERE repo_id = ?5 AND branch = ?6 AND pr_number = ?7
                   AND state IN ('waiting', 'queued', 'in_batch')",
                params![reason, details_json, action_by, now, repo.id, branch, pr_number],
            )?;
            insert_event_tx(
                tx,
                Some(repo.id),
                None,
                "queue.evicted",
                "pull_request",
                &pr_number.to_string(),
                &json!({
                    "pr_number": pr_number,
                    "branch": branch,
                    "reason": reason,
                    "action_required_by": action_by,
                    "details": details,
                }),
            )?;
            Ok(())
        })
    }

    /// Build the next batch (either root on `main` or speculative on top of `parent_batch_id`).
    async fn try_build_next_batch_locked(
        &self,
        repo: &Repo,
        branch: &str,
        parent_batch_id: Option<i64>,
        base_oid: &str,
        explicit_pr_numbers: Option<&[i64]>,
        provisional_suspect_pr: Option<i64>,
    ) -> AppResult<bool> {
        let queued_entries = self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, repo_id, branch, pr_number, priority, original_enqueued_at,
                        state, waiting_reason, action_required_by, eviction_reason,
                        eviction_details_json, batch_id, created_at, updated_at
                 FROM queue_entries
                 WHERE repo_id = ?1 AND branch = ?2 AND state = 'queued'
                 ORDER BY priority DESC, original_enqueued_at ASC",
            )?;
            let rows = stmt.query_map(params![repo.id, branch], row_to_queue_entry)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })?;

        if queued_entries.is_empty() {
            return Ok(false);
        }

        let max_size = repo.config.queue.max_batch_size.max(1) as usize;

        // Build topological order grouping stacks `[A, B, C]` together in order!
        let selected_entries: Vec<QueueEntry> = if let Some(explicit) = explicit_pr_numbers {
            let map: HashMap<i64, QueueEntry> = queued_entries
                .into_iter()
                .map(|e| (e.pr_number, e))
                .collect();
            explicit
                .iter()
                .filter_map(|n| map.get(n).cloned())
                .collect()
        } else {
            self.select_topological_batch(repo.id, &queued_entries, max_size)?
        };

        if selected_entries.is_empty() {
            return Ok(false);
        }

        let repo_path = self.repo_path(&repo.org, &repo.name);
        let mut cur_oid = base_oid.to_string();
        let mut applied_specs: Vec<BatchPrSpec> = Vec::new();
        let mut applied_entry_ids: Vec<i64> = Vec::new();
        let mut failed_parents_in_batch: HashSet<i64> = HashSet::new();

        for entry in selected_entries {
            let pr = self.get_pr_row(repo.id, entry.pr_number)?;
            if let Some(pnum) = pr.depends_on_pr {
                if failed_parents_in_batch.contains(&pnum) {
                    continue;
                }
            }

            let effective_head = pr.restacked_oid.as_deref().unwrap_or(&pr.head_oid);
            let pr_changed = self.pr_effective_changed_files(repo, &pr).await?;

            // Compute merge base (using CTO's virtual stack base `V_tree` when stacked!).
            let merge_base_spec = if pr.depends_on_pr.is_some() {
                if let Some(ref pbase) = pr.parent_base_oid {
                    match merge::compute_stack_virtual_base_tree(
                        &repo_path,
                        pbase,
                        &cur_oid,
                        effective_head,
                        &repo.config.merge_drivers,
                        self.config.git_timeout_secs,
                    )
                    .await?
                    {
                        MergeOutcome::Clean { tree_oid } => Some(tree_oid),
                        MergeOutcome::Conflict { .. } => None,
                    }
                } else {
                    None
                }
            } else {
                git::merge_base(&repo_path, &cur_oid, effective_head, self.config.git_timeout_secs)
                    .await?
            };

            let merge_res = match merge_base_spec {
                Some(ref mb) => {
                    merge::merge_tree_3way(
                        &repo_path,
                        mb,
                        &cur_oid,
                        effective_head,
                        &repo.config.merge_drivers,
                        self.config.git_timeout_secs,
                    )
                    .await?
                }
                None => MergeOutcome::Conflict {
                    files: vec![],
                    message: "no common merge base".into(),
                },
            };

            match merge_res {
                MergeOutcome::Clean { tree_oid } => {
                    let msg = format!("{} (#{})", pr.title, pr.number);
                    let next_commit = match pr.merge_strategy {
                        MergeStrategy::Squash | MergeStrategy::Rebase => {
                            merge::commit_tree(
                                &repo_path,
                                &tree_oid,
                                &[&cur_oid],
                                &msg,
                                &pr.author,
                                &format!("{}@servegit.local", pr.author),
                                self.config.git_timeout_secs,
                            )
                            .await?
                        }
                        MergeStrategy::Merge => {
                            merge::commit_tree(
                                &repo_path,
                                &tree_oid,
                                &[&cur_oid, effective_head],
                                &msg,
                                &pr.author,
                                &format!("{}@servegit.local", pr.author),
                                self.config.git_timeout_secs,
                            )
                            .await?
                        }
                    };
                    cur_oid = next_commit.clone();
                    applied_specs.push(BatchPrSpec {
                        number: pr.number,
                        expected_head_oid: effective_head.to_string(),
                        commit_oid: next_commit,
                        changed_files: pr_changed,
                    });
                    applied_entry_ids.push(entry.id);
                }
                MergeOutcome::Conflict { files, message } => {
                    failed_parents_in_batch.insert(pr.number);
                    // Only evict if conflicting against ACTUAL `main` (root batch, nothing applied yet)!
                    // If conflicting against speculative upstream PRs, defer instead of falsely evicting!
                    if parent_batch_id.is_none() && applied_specs.is_empty() {
                        self.evict_pr_locked(
                            repo,
                            branch,
                            pr.number,
                            "merge_conflict",
                            "author",
                            json!({ "files": files, "message": message }),
                        )?;
                    } else {
                        self.db.with_immediate_tx(|tx| {
                            tx.execute(
                                "UPDATE queue_entries
                                 SET state = 'waiting', waiting_reason = 'conflict_with_upstream',
                                     action_required_by = 'none', updated_at = ?1
                                 WHERE id = ?2",
                                params![now_ms(), entry.id],
                            )?;
                            Ok(())
                        })?;
                    }
                }
            }
        }

        if applied_specs.is_empty() {
            return Ok(false);
        }

        // Persist batch row + pin `refs/merge-queue/<branch>/<batch_id>` + create Stage 0 job!
        let pr_specs_json = serde_json::to_string(&applied_specs)?;
        let now = now_ms();
        let batch_id = self.db.with_immediate_tx(|tx| {
            tx.execute(
                "INSERT INTO queue_batches
                 (repo_id, branch, parent_batch_id, base_oid, head_oid, target_ref,
                  pr_specs_json, stage_index, state, flaky_retries, provisional_suspect_pr,
                  created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, '', ?6, 0, 'building', 0, ?7, ?8, ?8)",
                params![
                    repo.id,
                    branch,
                    parent_batch_id,
                    base_oid,
                    cur_oid,
                    pr_specs_json,
                    provisional_suspect_pr,
                    now
                ],
            )?;
            Ok(tx.last_insert_rowid())
        })?;

        // Flat ref name `refs/merge-queue/batches/{batch_id}` avoids D/F conflicts on slash branches (H5).
        let target_ref = format!("refs/merge-queue/batches/{batch_id}");
        if let Err(e) = git::update_refs_atomic(
            &repo_path,
            &[RefUpdate {
                ref_name: target_ref.clone(),
                old_oid: ZERO_OID.to_string(),
                new_oid: cur_oid.clone(),
            }],
            self.config.git_timeout_secs,
        )
        .await
        {
            let _ = self.db.with_immediate_tx(|tx| {
                tx.execute(
                    "UPDATE queue_batches SET state = 'invalidated', updated_at = ?1 WHERE id = ?2",
                    params![now_ms(), batch_id],
                )?;
                Ok(())
            });
            return Err(e);
        }

        let batch = QueueBatch {
            id: batch_id,
            repo_id: repo.id,
            branch: branch.to_string(),
            parent_batch_id,
            base_oid: base_oid.to_string(),
            head_oid: cur_oid.clone(),
            target_ref: target_ref.clone(),
            pr_specs: applied_specs,
            stage_index: 0,
            job_id: None,
            state: "testing".to_string(),
            flaky_retries: 0,
            provisional_suspect_pr,
            created_at: now,
            updated_at: now,
        };

        let stage0_profile = repo
            .config
            .queue
            .stages
            .first()
            .map(|s| s.profile.as_str())
            .unwrap_or("full_build");
        let job_id = self
            .spawn_queue_stage_job_locked(repo, &batch, 0, stage0_profile)
            .await?;

        self.db.with_immediate_tx(|tx| {
            tx.execute(
                "UPDATE queue_batches SET target_ref = ?1, job_id = ?2, state = 'testing', updated_at = ?3
                 WHERE id = ?4",
                params![target_ref, job_id, now_ms(), batch_id],
            )?;
            for eid in &applied_entry_ids {
                tx.execute(
                    "UPDATE queue_entries
                     SET state = 'in_batch', batch_id = ?1, waiting_reason = NULL,
                         action_required_by = 'ci', updated_at = ?2
                     WHERE id = ?3",
                    params![batch_id, now_ms(), eid],
                )?;
            }
            insert_event_tx(
                tx,
                Some(repo.id),
                None,
                "queue.batch_created",
                "queue_batch",
                &batch_id.to_string(),
                &json!({
                    "batch_id": batch_id,
                    "branch": branch,
                    "parent_batch_id": parent_batch_id,
                    "prs": batch.pr_specs.iter().map(|p| p.number).collect::<Vec<_>>(),
                    "target_ref": target_ref,
                    "head_oid": cur_oid,
                    "job_id": job_id,
                }),
            )?;
            Ok(())
        })?;

        self.notify_events();
        Ok(true)
    }

    async fn spawn_queue_stage_job_locked(
        &self,
        repo: &Repo,
        batch: &QueueBatch,
        stage_index: u32,
        profile: &str,
    ) -> AppResult<i64> {
        let repo_path = self.repo_path(&repo.org, &repo.name);
        let agg_changed = git::changed_files(
            &repo_path,
            &batch.base_oid,
            &batch.head_oid,
            repo.config.changed_files_limit,
            self.config.git_timeout_secs,
        )
        .await?;

        let variant = JobVariant {
            index: 0,
            name: format!("batch-{}-stage-{stage_index}", batch.id),
            commit_oid: batch.head_oid.clone(),
            target_ref: batch.target_ref.clone(),
            expect_fail: vec![],
            changed_files: agg_changed,
        };
        let variants_json = serde_json::to_string(&vec![variant])?;
        let per_pr_changes: Vec<Value> = batch
            .pr_specs
            .iter()
            .map(|p| {
                json!({
                    "pr_number": p.number,
                    "changed_files": p.changed_files,
                })
            })
            .collect();
        let meta_json = serde_json::to_string(&json!({
            "batch_id": batch.id,
            "branch": batch.branch,
            "stage_index": stage_index,
            "per_pr_changed_files": per_pr_changes,
        }))?;

        let now = now_ms();
        let requester_id: i64 = self.db.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT id FROM principals ORDER BY is_admin DESC, id ASC LIMIT 1",
                [],
                |r| r.get(0),
            )?)
        })?;

        let job_id = self.db.with_immediate_tx(|tx| {
            tx.execute(
                "INSERT INTO jobs
                 (repo_id, kind, requested_by, pr_id, priority, profile, base_oid, head_oid,
                  variants_json, supersede_key, state, attempt, max_attempts, meta_json, created_at)
                 VALUES (?1, 'queue_stage', ?2, NULL, 100, ?3, ?4, ?5, ?6, NULL, 'queued', 0, ?7, ?8, ?9)",
                params![
                    repo.id,
                    requester_id,
                    profile,
                    batch.base_oid,
                    batch.head_oid,
                    variants_json,
                    repo.config.default_max_attempts,
                    meta_json,
                    now
                ],
            )?;
            let jid = tx.last_insert_rowid();
            insert_event_tx(
                tx,
                Some(repo.id),
                None,
                "job.created",
                "job",
                &jid.to_string(),
                &json!({
                    "job_id": jid,
                    "kind": "queue_stage",
                    "batch_id": batch.id,
                    "profile": profile,
                }),
            )?;
            Ok(jid)
        })?;
        Ok(job_id)
    }

    /// Select up to `max_size` queued entries, placing stack parents BEFORE their children!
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
            if !valid {
                continue;
            }
            chain.reverse();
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

    async fn invalidate_downstream_only_locked(
        &self,
        repo: &Repo,
        parent_batch_id: i64,
        reason: &str,
    ) -> AppResult<()> {
        let children: Vec<i64> = self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id FROM queue_batches WHERE parent_batch_id = ?1 AND state = 'testing'",
            )?;
            let rows = stmt.query_map(params![parent_batch_id], |r| r.get(0))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })?;
        for cid in children {
            Box::pin(self.invalidate_batch_and_downstream_locked(repo, cid, reason)).await?;
        }
        Ok(())
    }

    /// Public helper called by `service.rs` when an in-batch PR is pushed to or closed (C3).
    pub async fn invalidate_batch_for_pr_locked(
        &self,
        repo: &Repo,
        pr_number: i64,
        reason: &str,
        also_dequeue: bool,
    ) -> AppResult<()> {
        let active: Option<(i64, Option<i64>)> = self.db.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT id, batch_id FROM queue_entries
                     WHERE repo_id = ?1 AND pr_number = ?2 AND state IN ('waiting', 'queued', 'in_batch')",
                    params![repo.id, pr_number],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?)
        })?;
        if let Some((entry_id, batch_id)) = active {
            if let Some(bid) = batch_id {
                self.invalidate_batch_and_downstream_locked(repo, bid, reason)
                    .await?;
            }
            if also_dequeue {
                self.db.with_immediate_tx(|tx| {
                    tx.execute(
                        "UPDATE queue_entries SET state = 'dequeued', batch_id = NULL, updated_at = ?1 WHERE id = ?2",
                        params![now_ms(), entry_id],
                    )?;
                    Ok(())
                })?;
            }
        }
        Ok(())
    }

    async fn delete_queue_batch_ref_locked(&self, repo: &Repo, target_ref: &str) {
        if target_ref.is_empty() {
            return;
        }
        let repo_path = self.repo_path(&repo.org, &repo.name);
        if let Ok(Some(oid)) = git::resolve_ref(&repo_path, target_ref, self.config.git_timeout_secs).await {
            let _ = git::update_refs_atomic(
                &repo_path,
                &[RefUpdate {
                    ref_name: target_ref.to_string(),
                    old_oid: oid,
                    new_oid: ZERO_OID.to_string(),
                }],
                self.config.git_timeout_secs,
            )
            .await;
        }
    }

    async fn invalidate_batch_and_downstream_locked(
        &self,
        repo: &Repo,
        batch_id: i64,
        reason: &str,
    ) -> AppResult<()> {
        self.invalidate_downstream_only_locked(repo, batch_id, reason)
            .await?;

        let now = now_ms();
        let (target_ref, _job_id): (String, Option<i64>) = self.db.with_immediate_tx(|tx| {
            let row: Option<(String, Option<i64>, Option<i64>, String)> = tx
                .query_row(
                    "SELECT target_ref, job_id, provisional_suspect_pr, branch FROM queue_batches WHERE id = ?1",
                    params![batch_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()?;
            let (tref, jid, prov_pr, branch) =
                row.unwrap_or_else(|| (String::new(), None, None, String::new()));

            tx.execute(
                "UPDATE queue_batches SET state = 'invalidated', updated_at = ?1 WHERE id = ?2",
                params![now, batch_id],
            )?;
            // Return PRs in invalidated batch to `queued` preserving `original_enqueued_at`!
            tx.execute(
                "UPDATE queue_entries
                 SET state = 'queued', batch_id = NULL, waiting_reason = NULL,
                     action_required_by = 'none', updated_at = ?1
                 WHERE batch_id = ?2 AND state = 'in_batch'",
                params![now, batch_id],
            )?;
            // If this batch was verifying a provisional suspect, restore held suspects so they NEVER deadlock (C5)!
            if prov_pr.is_some() && !branch.is_empty() {
                tx.execute(
                    "UPDATE queue_entries
                     SET state = 'queued', waiting_reason = NULL, action_required_by = 'none', updated_at = ?1
                     WHERE repo_id = ?2 AND branch = ?3 AND waiting_reason = 'provisional_suspect'",
                    params![now, repo.id, branch],
                )?;
            }
            // Wake any entries that were waiting due to `conflict_with_upstream`.
            tx.execute(
                "UPDATE queue_entries
                 SET state = 'queued', waiting_reason = NULL, action_required_by = 'none', updated_at = ?1
                 WHERE repo_id = ?2 AND waiting_reason = 'conflict_with_upstream'",
                params![now, repo.id],
            )?;
            if let Some(j) = jid {
                tx.execute(
                    "UPDATE jobs SET state = 'cancelled', finished_at = ?1
                     WHERE id = ?2 AND state IN ('queued', 'pending_ref')",
                    params![now, j],
                )?;
                tx.execute(
                    "UPDATE jobs SET state = 'cancelling' WHERE id = ?1 AND state = 'running'",
                    params![j],
                )?;
            }
            insert_event_tx(
                tx,
                Some(repo.id),
                None,
                "queue.batch_invalidated",
                "queue_batch",
                &batch_id.to_string(),
                &json!({ "batch_id": batch_id, "reason": reason }),
            )?;
            Ok((tref, jid))
        })?;
        self.delete_queue_batch_ref_locked(repo, &target_ref).await;
        self.notify_events();
        Ok(())
    }

    async fn mark_batch_state_locked(
        &self,
        repo: &Repo,
        batch_id: i64,
        target_ref: &str,
        state: &str,
    ) -> AppResult<()> {
        self.db.with_immediate_tx(|tx| {
            tx.execute(
                "UPDATE queue_batches SET state = ?1, updated_at = ?2 WHERE id = ?3",
                params![state, now_ms(), batch_id],
            )?;
            Ok(())
        })?;
        if matches!(state, "failed" | "landed" | "invalidated") {
            self.delete_queue_batch_ref_locked(repo, target_ref).await;
        }
        Ok(())
    }

    fn collect_dependents_in_batch(
        &self,
        repo_id: i64,
        specs: &[BatchPrSpec],
        root_pr: i64,
        out: &mut HashSet<i64>,
    ) -> AppResult<()> {
        let mut changed = true;
        while changed {
            changed = false;
            for sp in specs {
                if out.contains(&sp.number) {
                    continue;
                }
                if let Ok(pr) = self.get_pr_row(repo_id, sp.number) {
                    if let Some(dep) = pr.depends_on_pr {
                        if dep == root_pr || out.contains(&dep) {
                            out.insert(sp.number);
                            changed = true;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn list_active_batches(&self, repo_id: i64, branch: &str) -> AppResult<Vec<QueueBatch>> {
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, repo_id, branch, parent_batch_id, base_oid, head_oid, target_ref,
                        pr_specs_json, stage_index, job_id, state, flaky_retries,
                        provisional_suspect_pr, created_at, updated_at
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

    fn is_pr_active_in_queue(&self, repo_id: i64, pr_number: i64) -> AppResult<bool> {
        self.db.with_conn(|conn| {
            let cnt: i64 = conn.query_row(
                "SELECT COUNT(*) FROM queue_entries
                 WHERE repo_id = ?1 AND pr_number = ?2 AND state IN ('waiting', 'queued', 'in_batch')",
                params![repo_id, pr_number],
                |r| r.get(0),
            )?;
            Ok(cnt > 0)
        })
    }

    fn get_active_queue_entry_for_pr(&self, repo_id: i64, pr_number: i64) -> AppResult<QueueEntry> {
        self.db.with_conn(|conn| {
            let row = conn
                .query_row(
                    "SELECT id, repo_id, branch, pr_number, priority, original_enqueued_at,
                            state, waiting_reason, action_required_by, eviction_reason,
                            eviction_details_json, batch_id, created_at, updated_at
                     FROM queue_entries
                     WHERE repo_id = ?1 AND pr_number = ?2 AND state IN ('waiting', 'queued', 'in_batch')",
                    params![repo_id, pr_number],
                    row_to_queue_entry,
                )
                .optional()?;
            row.ok_or_else(|| {
                AppError::not_found(format!("PR #{pr_number} is not currently in the merge queue"))
            })
        })
    }

    fn get_latest_queue_entry_for_pr(&self, repo_id: i64, pr_number: i64) -> AppResult<QueueEntry> {
        self.db.with_conn(|conn| {
            let row = conn
                .query_row(
                    "SELECT id, repo_id, branch, pr_number, priority, original_enqueued_at,
                            state, waiting_reason, action_required_by, eviction_reason,
                            eviction_details_json, batch_id, created_at, updated_at
                     FROM queue_entries
                     WHERE repo_id = ?1 AND pr_number = ?2
                     ORDER BY id DESC LIMIT 1",
                    params![repo_id, pr_number],
                    row_to_queue_entry,
                )
                .optional()?;
            row.ok_or_else(|| {
                AppError::not_found(format!("no queue entry found for PR #{pr_number}"))
            })
        })
    }
}

/// Inspect Stage 1 compiler errors to find a unique suspect PR using path-boundary matching (M1).
/// Only used PROVISIONALLY — never evicts without verification!
fn detect_single_compile_suspect(batch: &QueueBatch, job: &Job) -> Option<i64> {
    let res = job.result.as_ref()?;
    let errors: Vec<&str> = res
        .variant_results
        .iter()
        .flat_map(|v| v.compiler_errors.iter().map(|s| s.as_str()))
        .collect();
    if errors.is_empty() {
        return None;
    }

    let mut matched_prs: BTreeSet<i64> = BTreeSet::new();
    for err_line in &errors {
        for pr in &batch.pr_specs {
            let touches = pr.changed_files.files.iter().any(|f| {
                path_mentioned_on_boundary(err_line, &f.path)
                    || f.old_path
                        .as_deref()
                        .map(|op| path_mentioned_on_boundary(err_line, op))
                        .unwrap_or(false)
            });
            if touches {
                matched_prs.insert(pr.number);
            }
        }
    }

    if matched_prs.len() == 1 {
        matched_prs.into_iter().next()
    } else {
        None
    }
}

fn path_mentioned_on_boundary(line: &str, path: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    let bytes = line.as_bytes();
    let mut from = 0;
    while let Some(rel) = line[from..].find(path) {
        let start = from + rel;
        let end = start + path.len();
        from = end;
        let ok_before = start == 0
            || matches!(
                bytes[start - 1],
                b' ' | b'\t' | b'/' | b'"' | b'\'' | b'(' | b'['
            );
        let ok_after = end == bytes.len()
            || matches!(
                bytes[end],
                b':' | b' ' | b'\t' | b'"' | b'\'' | b')' | b']' | b',' | b'\r' | b'\n'
            );
        if ok_before && ok_after {
            return true;
        }
    }
    false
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
        stage_index: r.get(8)?,
        job_id: r.get(9)?,
        state: r.get(10)?,
        flaky_retries: r.get(11)?,
        provisional_suspect_pr: r.get(12)?,
        created_at: r.get(13)?,
        updated_at: r.get(14)?,
    })
}
