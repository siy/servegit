//! What a red build says beyond "red": which PR broke the compile, and whether only tests known as unreliable failed.

use crate::db::now_ms;
use crate::error::{AppError, AppResult};
use crate::service::AppState;
use rusqlite::params;
use servegit_core::*;
use std::collections::BTreeSet;

const FLAKY: &str = "SELECT f.id, f.repo_id, f.test_name, f.associated_paths_json, f.expires_at, f.hit_count, p.name, f.created_at
     FROM flaky_tests f JOIN principals p ON p.id = f.created_by WHERE f.repo_id = ?1";

impl AppState {
    pub fn upsert_flaky_test(&self, actor: &Principal, repo: &Repo, req: CreateFlakyTestRequest) -> AppResult<FlakyTestEntry> {
        let name = req.test_name.trim();
        if name.is_empty() || name.len() > 256 || name == "*" || name == "**" {
            return Err(AppError::invalid("test_name must be 1..=256 characters and cannot be a wildcard-all pattern"));
        }
        const MAX_SECS: u64 = 30 * 86_400;
        if req.expires_in_secs == 0 || req.expires_in_secs > MAX_SECS {
            return Err(AppError::invalid(format!("expires_in_secs must be 1..={MAX_SECS}")));
        }
        let now = now_ms();
        let paths = serde_json::to_string(&req.associated_paths)?;
        self.db.with_immediate_tx(|tx| {
            tx.execute(
                "INSERT INTO flaky_tests (repo_id, test_name, associated_paths_json, expires_at, hit_count, created_by, created_at)
                 VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6)
                 ON CONFLICT(repo_id, test_name) DO UPDATE SET
                   associated_paths_json = excluded.associated_paths_json, expires_at = excluded.expires_at",
                params![repo.id, name, paths, now + req.expires_in_secs as i64 * 1000, actor.id, now],
            )?;
            Ok(tx.query_row(&format!("{FLAKY} AND f.test_name = ?2"), params![repo.id, name], row_to_flaky)?)
        })
    }

    pub fn list_flaky_tests(&self, repo_id: i64) -> AppResult<Vec<FlakyTestEntry>> {
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!("{FLAKY} ORDER BY f.id DESC"))?;
            Ok(stmt.query_map(params![repo_id], row_to_flaky)?.collect::<Result<Vec<_>, _>>()?)
        })
    }

    /// The registry entries that excuse this red build, `None` if anything else is wrong with it. An entry excuses
    /// nothing when a PR of the group changes the code it names (or changes too much to tell).
    pub(crate) fn only_flaky_tests_failed(&self, group: &QueueBatch, result: &JobResult) -> AppResult<Option<Vec<i64>>> {
        let clean = result.variant_results.iter().all(|v| v.compiler_errors.is_empty() && v.test_runner_completed);
        let failed: BTreeSet<&String> = result.variant_results.iter().flat_map(|v| &v.failed_tests).collect();
        if !clean || failed.is_empty() {
            return Ok(None);
        }
        let truncated = group.pr_specs.iter().any(|p| p.changed_files.truncated);
        let files: Vec<&String> = group.pr_specs.iter().flat_map(|p| touched(&p.changed_files)).collect();
        let now = now_ms();
        let known = self.list_flaky_tests(group.repo_id)?;
        let mut used = Vec::new();
        for test in failed {
            let entry = known.iter().find(|f| {
                f.expires_at > now
                    && (f.test_name == *test || glob_match(&f.test_name, test))
                    && (f.associated_paths.is_empty() || !truncated)
                    && !f.associated_paths.iter().any(|glob| files.iter().any(|file| glob_match(glob, file)))
            });
            match entry {
                Some(f) => used.push(f.id),
                None => return Ok(None),
            }
        }
        Ok(Some(used))
    }
}

/// The one PR of the group that changes a file a compiler error names. `None`: no such PR, more than one, or not to be told.
pub(crate) fn compile_suspect(group: &QueueBatch, result: &JobResult) -> Option<i64> {
    if group.pr_specs.iter().any(|p| p.changed_files.truncated) {
        return None;
    }
    let errors: Vec<&String> = result.variant_results.iter().flat_map(|v| &v.compiler_errors).collect();
    let mut named = group
        .pr_specs
        .iter()
        .filter(|p| touched(&p.changed_files).any(|file| errors.iter().any(|line| names_path(line, file))))
        .map(|p| p.number);
    let first = named.next();
    if named.next().is_some() { None } else { first }
}

fn touched(files: &ChangedFilesSummary) -> impl Iterator<Item = &String> {
    files.files.iter().flat_map(|f| std::iter::once(&f.path).chain(f.old_path.as_ref()))
}

/// `path` stands in `line` as a whole path or as the end of a longer one, not as a part of another name.
fn names_path(line: &str, path: &str) -> bool {
    !path.is_empty()
        && line.match_indices(path).any(|(at, _)| {
            let before = line[..at].chars().next_back();
            let after = line[at + path.len()..].chars().next();
            before.is_none_or(|c| " \t/\"'([".contains(c)) && after.is_none_or(|c| ": \t\"')],\r\n".contains(c))
        })
}

fn row_to_flaky(r: &rusqlite::Row<'_>) -> rusqlite::Result<FlakyTestEntry> {
    let paths: String = r.get(3)?;
    Ok(FlakyTestEntry {
        id: r.get(0)?,
        repo_id: r.get(1)?,
        test_name: r.get(2)?,
        associated_paths: serde_json::from_str(&paths).unwrap_or_default(),
        expires_at: r.get(4)?,
        hit_count: r.get(5)?,
        created_by: r.get(6)?,
        created_at: r.get(7)?,
    })
}
