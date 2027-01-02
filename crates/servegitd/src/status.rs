//! The whole pipeline of one repository in one answer. It reads, and changes nothing.
//!
//! Each part takes the connection of the database for itself and gives it back, as the parts of `sg queue status` do, so
//! that nobody waits long for it. A change in between can show in one part and not yet in another.

use crate::tokens::Builders;
use crate::db::{now_ms, Db};
use crate::error::AppResult;
use crate::git;
use crate::queue::Place;
use crate::service::AppState;
use rusqlite::{params, Connection};
use servegit_core::status::*;
use servegit_core::{JobKind, JobResult, Repo};
use serde_json::Value;

/// The use of a key is written down at most once a minute.
const HEARD_STEP_MS: i64 = 60_000;

fn secs(since: i64, now: i64) -> u64 {
    (now - since).max(0) as u64 / 1000
}

impl AppState {
    pub async fn repo_status(&self, repo: &Repo, admin: bool) -> AppResult<RepoStatus> {
        let path = self.repo_path(&repo.org, &repo.name);
        let head = git::resolve_ref(&path, &format!("refs/heads/{}", repo.default_branch), self.config.git_timeout_secs).await?;
        read(&self.db, repo, admin, head)
    }
}

fn read(db: &Db, repo: &Repo, admin: bool, head: Option<String>) -> AppResult<RepoStatus> {
    let now = now_ms();
    let queue = &repo.config.queue;
    let mut needs = Vec::new();
    let mut waiting = Waiting::default();
    db.with_conn(|conn| {
        let in_queue: i64 = conn.query_row(
            "SELECT COUNT(*) FROM queue_entries WHERE repo_id = ?1 AND state IN ('waiting', 'queued', 'in_batch')",
            [repo.id],
            |r| r.get(0),
        )?;
        if queue.paused {
            needs.push(Need::QueuePaused);
        }
        if !queue.enabled && in_queue > 0 {
            needs.push(Need::QueueOff);
        }

        // Jobs which wait: the queue's own count only against the builders, the others are told as well.
        let mut stmt = conn.prepare(
            "SELECT kind, COUNT(*), MIN(created_at) FROM jobs WHERE repo_id = ?1 AND state = 'queued' GROUP BY kind ORDER BY kind",
        )?;
        let kinds: Vec<(String, u32, i64)> =
            stmt.query_map([repo.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_, _>>()?;
        for (kind, count, since) in kinds {
            let count = u64::from(count);
            let builds: JobKind = serde_json::from_value(Value::String(kind))?;
            let longest_secs = secs(since, now);
            if builds != JobKind::QueueStage {
                waiting.count += count;
                waiting.longest_secs = waiting.longest_secs.max(longest_secs);
            }
            let there = crate::tokens::builders_for(conn, repo.id, builds)?;
            if there != Builders::There {
                let paused = there == Builders::Paused;
                needs.push(Need::NoBuilder { builds, waiting: Waiting { count, longest_secs }, paused });
            }
        }
        Ok(())
    })?;

    let builders = match admin {
        true => Some(db.with_conn(|conn| builders(conn, repo, now, &mut needs))?),
        false => None,
    };

    let mut groups = Vec::new();
    db.with_conn(|conn| {
        let mut stmt = conn.prepare(
            "SELECT b.branch, b.pr_specs_json, b.created_at, j.id, j.state, j.worker_id, j.meta_json, j.result_json,
                    j.attempt, j.max_attempts
             FROM queue_batches b JOIN jobs j ON j.id = b.job_id
             WHERE b.repo_id = ?1 AND b.state = 'testing' ORDER BY b.id",
        )?;
        let mut rows = stmt.query([repo.id])?;
        while let Some(r) = rows.next()? {
            let specs: Vec<servegit_core::BatchPrSpec> = serde_json::from_str(&r.get::<_, String>(1)?)?;
            let prs: Vec<i64> = specs.iter().map(|s| s.number).collect();
            let (job, state): (i64, String) = (r.get(3)?, r.get(4)?);
            let meta: Value = serde_json::from_str(&r.get::<_, String>(6)?)?;
            let stage = stage_of(meta);
            let result: Option<String> = r.get(7)?;
            let error = result.and_then(|s| serde_json::from_str::<JobResult>(&s).ok()).and_then(|r| r.first_error);
            if let Some(error) = error.filter(|_| state == "queued" || state == "running") {
                needs.push(Need::LostBuild { job, prs: prs.clone(), error, attempts: r.get(8)?, max_attempts: r.get(9)? });
            }
            let builder = if state == "running" { r.get(5)? } else { None };
            groups.push(GroupStatus { branch: r.get(0)?, prs, job, stage, secs: secs(r.get(2)?, now), builder });
        }
        Ok(())
    })?;

    let behind = db.with_conn(|conn| {
        for by in ["reviewer", "author", "admin"] {
            let mut stmt = conn.prepare_cached(
                "SELECT e.pr_number, p.name, e.updated_at
                 FROM queue_entries e JOIN pull_requests pr ON pr.id = e.pr_id JOIN principals p ON p.id = pr.author_id
                 WHERE e.repo_id = ?1 AND e.state = 'waiting' AND e.action_required_by = ?2
                 ORDER BY e.updated_at, e.pr_number",
            )?;
            let prs: Vec<WaitingPr> = stmt
                .query_map(params![repo.id, by], |r| Ok(WaitingPr { number: r.get(0)?, author: r.get(1)?, secs: secs(r.get(2)?, now) }))?
                .collect::<Result<_, _>>()?;
            if !prs.is_empty() {
                needs.push(Need::Waits { by: by.into(), prs });
            }
        }

        let behind = conn.query_row(
            "SELECT COUNT(*), MIN(original_enqueued_at) FROM queue_entries WHERE repo_id = ?1 AND state IN ('waiting', 'queued')",
            [repo.id],
            |r| Ok(Waiting { count: r.get::<_, u32>(0)?.into(), longest_secs: r.get::<_, Option<i64>>(1)?.map_or(0, |since| secs(since, now)) }),
        )?;
        Ok(behind)
    })?;

    let (landed, landed_in_a_day) = db.with_conn(|conn| {
        let (landed, landed_in_a_day): (Option<i64>, u32) = conn.query_row(
            "SELECT MAX(merged_at), COUNT(CASE WHEN merged_at > ?3 THEN 1 END)
             FROM pull_requests WHERE repo_id = ?1 AND state = 'merged' AND base_branch = ?2",
            params![repo.id, repo.default_branch, now - 86_400_000],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok((landed, landed_in_a_day))
    })?;

    let mut running = Vec::new();
    db.with_conn(|conn| {
        let mut stmt = conn.prepare(
            "SELECT j.id, j.kind, p.head_branch, j.head_oid, j.started_at, j.worker_id
             FROM jobs j LEFT JOIN pull_requests p ON p.id = j.pr_id
             WHERE j.repo_id = ?1 AND j.state IN ('running', 'cancelling') AND j.kind != 'queue_stage'
             ORDER BY j.started_at, j.id",
        )?;
        let mut rows = stmt.query([repo.id])?;
        while let Some(r) = rows.next()? {
            let kind: String = r.get(1)?;
            let branch: Option<String> = r.get(2)?;
            let oid: String = r.get(3)?;
            running.push(RunningBuild {
                job: r.get(0)?,
                builds: serde_json::from_value(Value::String(kind))?,
                what: branch.unwrap_or_else(|| oid.chars().take(8).collect()),
                secs: r.get::<_, Option<i64>>(4)?.map_or(0, |since| secs(since, now)),
                builder: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
            });
        }
        Ok(())
    })?;

    Ok(RepoStatus {
        branch: repo.default_branch.clone(),
        needs,
        head,
        landed_secs_ago: landed.map(|at| secs(at, now)),
        landed_in_a_day: landed_in_a_day.into(),
        groups,
        behind,
        running,
        waiting,
        builders,
    })
}

fn stage_of(meta: Value) -> String {
    let job_meta: Option<Place> = serde_json::from_value(meta).ok();
    job_meta.as_ref().and_then(Place::stage_name).unwrap_or("?").to_string()
}

/// The builders which serve this repository, as `sg server list` and `tokens::builders_for` know them:
/// whoever has a valid key carrying `ci:worker`. Adds to `needs` those which have not asked for anything for longer than a lease.
fn builders(conn: &Connection, repo: &Repo, now: i64, needs: &mut Vec<Need>) -> AppResult<Vec<BuilderStatus>> {
    let mut stmt = conn.prepare(
        "SELECT p.name, MAX(t.last_used_at), MIN(t.created_at), p.paused_at IS NOT NULL
         FROM api_tokens t
         JOIN principals p ON p.id = t.principal_id
         LEFT JOIN repo_memberships m ON m.principal_id = p.id AND m.repo_id = ?1
         WHERE t.revoked_at IS NULL AND (t.expires_at IS NULL OR t.expires_at > ?2) AND p.disabled_at IS NULL
           AND EXISTS (SELECT 1 FROM json_each(t.scopes_json) WHERE value = 'ci:worker')
           AND (p.is_admin = 1 OR m.role IN ('ci_worker', 'admin'))
         GROUP BY p.id ORDER BY p.name",
    )?;
    let found: Vec<(String, Option<i64>, i64, bool)> =
        stmt.query_map(params![repo.id, now], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<Result<_, _>>()?;
    let mut stmt = conn.prepare("SELECT worker_id FROM jobs WHERE state IN ('running', 'cancelling') AND worker_id IS NOT NULL")?;
    let at_work: Vec<String> = stmt.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
    let silent_after = (repo.config.lease_timeout_secs as i64).saturating_mul(1000) + HEARD_STEP_MS;
    Ok(found
        .into_iter()
        .map(|(name, heard, created, paused)| {
            let busy = at_work.iter().any(|w| *w == name || is_place_of(w, &name));
            if !paused && now - heard.unwrap_or(created) > silent_after {
                needs.push(Need::SilentBuilder { name: name.clone(), heard_secs_ago: heard.map(|at| secs(at, now)) });
            }
            BuilderStatus { name, busy, paused, heard_secs_ago: heard.map(|at| secs(at, now)) }
        })
        .collect())
}

/// `sg server add` calls the places of a builder `<name>-1`, `<name>-2`, ...
fn is_place_of(place: &str, name: &str) -> bool {
    place.strip_prefix(name).and_then(|rest| rest.strip_prefix('-')).is_some_and(|number| number.parse::<u16>().is_ok())
}
