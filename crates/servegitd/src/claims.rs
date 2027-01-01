//! Claims of issues, as far as they are more than two columns: who is told when one ends, what keeps one, and which pull
//! request has to respect one. A claim coordinates, it is no lock: a change lands by its approval and its build.

use crate::db::{insert_event_tx, now_ms};
use crate::error::{AppError, AppResult};
use crate::issues::parse_closing_issue_numbers;
use crate::service::AppState;
use rusqlite::{OptionalExtension, Transaction};
use serde_json::json;
use servegit_core::ErrorCode;

/// So much time a claim has at least while the PR of its holder is in the queue, and so still when that PR leaves it.
const KEPT_MS: i64 = 15 * 60_000;

/// The holder is told when a quarter of the time is left, which is after the moment at which a careful one renews.
pub fn tell_at(now: i64, expires_at: i64) -> i64 {
    expires_at - (expires_at - now) / 4
}

/// Is there a PR of the holder in the queue that closes this issue?
pub fn kept_by_the_queue(tx: &Transaction, repo_id: i64, number: i64, holder: i64) -> AppResult<bool> {
    let mut stmt = tx.prepare_cached(
        "SELECT p.title, p.body FROM pull_requests p WHERE p.repo_id = ?1 AND p.author_id = ?2 AND p.state = 'open'
           AND EXISTS (SELECT 1 FROM queue_entries e WHERE e.pr_id = p.id AND e.state IN ('waiting', 'queued', 'in_batch'))",
    )?;
    let texts = stmt.query_map([repo_id, holder], |r| Ok(format!("{}\n{}", r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    for text in texts {
        if parse_closing_issue_numbers(&text?).contains(&number) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The end of a claim that nobody has given back. Its holder learns it from the event.
pub fn end_claim_tx(tx: &Transaction, repo_id: i64, issue_id: i64, number: i64, holder: &str) -> AppResult<()> {
    tx.execute("UPDATE issues SET assignee_id = NULL, claim_expires_at = NULL, claim_tell_at = NULL WHERE id = ?1", [issue_id])?;
    let what = json!({ "number": number, "assignee": holder });
    insert_event_tx(tx, Some(repo_id), None, "issue.claim_expired", "issue", &number.to_string(), &what)?;
    Ok(())
}

/// Refused is a PR that closes an issue on which somebody else works by now. `asks` is who puts it in the queue: the holder
/// may do that with the PR of another one.
pub fn respect_claims_tx(tx: &Transaction, repo_id: i64, pr_number: i64, asks: i64) -> AppResult<()> {
    let (author, text) = tx.query_row(
        "SELECT author_id, title || char(10) || body FROM pull_requests WHERE repo_id = ?1 AND number = ?2",
        [repo_id, pr_number],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
    )?;
    let now = now_ms();
    for number in parse_closing_issue_numbers(&text) {
        let holder = tx
            .query_row(
                "SELECT p.id, p.name, i.claim_expires_at FROM issues i JOIN principals p ON p.id = i.assignee_id
                 WHERE i.repo_id = ?1 AND i.number = ?2 AND i.state = 'open'",
                [repo_id, number],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)),
            )
            .optional()?;
        let Some((id, name, until)) = holder.filter(|(id, _, _)| ![author, asks].contains(id)) else { continue };
        if until > now || kept_by_the_queue(tx, repo_id, number, id)? {
            return Err(AppError::with_details(
                ErrorCode::Conflict,
                format!(
                    "PR #{pr_number} closes issue #{number}, which '{name}' has claimed: two may have done the same work. Talk to them; \
                     when they have released it, this works. An admin can say --despite-claim"
                ),
                json!({ "issue": number, "assignee": name, "claim_expires_at": until }),
            ));
        }
    }
    Ok(())
}

impl AppState {
    /// Looks at the claims whose time has come: kept, told, or ended.
    pub fn look_at_claims(&self) -> AppResult<()> {
        let now = now_ms();
        let told = self.db.with_immediate_tx(|tx| {
            let mut stmt = tx.prepare_cached(
                "SELECT i.id, i.repo_id, i.number, p.id, p.name, i.claim_expires_at, i.claim_tell_at
                 FROM issues i JOIN principals p ON p.id = i.assignee_id
                 WHERE i.state = 'open' AND (i.claim_expires_at < ?1 + ?2 OR i.claim_tell_at <= ?1)",
            )?;
            let row = |r: &rusqlite::Row| {
                let ids: [i64; 4] = [r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?];
                Ok((ids, r.get::<_, String>(4)?, r.get::<_, i64>(5)?, r.get::<_, Option<i64>>(6)?))
            };
            let due = stmt.query_map([now, KEPT_MS], row)?.collect::<Result<Vec<_>, _>>()?;
            let mut told = false;
            for ([id, repo_id, number, holder], name, until, tell) in due {
                if kept_by_the_queue(tx, repo_id, number, holder)? {
                    // No event: nothing has changed for anybody. Twice the time, so that not every pass writes.
                    let until = until.max(now + 2 * KEPT_MS);
                    tx.execute("UPDATE issues SET claim_expires_at = ?1, claim_tell_at = ?2 WHERE id = ?3", [until, until - KEPT_MS / 2, id])?;
                } else if until <= now {
                    end_claim_tx(tx, repo_id, id, number, &name)?;
                    told = true;
                } else if tell.is_some_and(|at| at <= now) {
                    tx.execute("UPDATE issues SET claim_tell_at = NULL WHERE id = ?1", [id])?;
                    let what = json!({ "number": number, "assignee": name, "claim_expires_at": until });
                    insert_event_tx(tx, Some(repo_id), None, "issue.claim_ends_soon", "issue", &number.to_string(), &what)?;
                    told = true;
                }
            }
            Ok(told)
        })?;
        if told {
            self.notify_events();
        }
        Ok(())
    }
}
