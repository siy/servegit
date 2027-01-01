use crate::db::{insert_event_tx, now_ms};
use crate::claims;
use crate::error::{AppError, AppResult};
use crate::service::AppState;
use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::json;
use servegit_core::*;
use std::collections::{BTreeSet, HashMap, HashSet};

impl AppState {
    pub fn create_issue(
        &self,
        actor: &Principal,
        repo: &Repo,
        req: CreateIssueRequest,
    ) -> AppResult<Issue> {
        if req.title.trim().is_empty() || req.title.len() > 256 {
            return Err(AppError::invalid("issue title must be 1..=256 characters"));
        }
        let labels_json = serde_json::to_string(&req.labels)?;
        let dedup_blocked: Vec<i64> = req
            .blocked_by
            .into_iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let blocked_json = serde_json::to_string(&dedup_blocked)?;
        let meta_val = req.meta.unwrap_or_else(|| json!({}));
        let meta_json = serde_json::to_string(&meta_val)?;
        let now = now_ms();

        let issue = self.db.with_immediate_tx(|tx| {
            let next_num: i64 = tx.query_row(
                "SELECT COALESCE(MAX(number), 0) + 1 FROM issues WHERE repo_id = ?1",
                params![repo.id],
                |r| r.get(0),
            )?;
            validate_blocked_by_tx(tx, repo.id, next_num, &dedup_blocked)?;

            tx.execute(
                "INSERT INTO issues
                 (repo_id, number, author_id, title, body, state, labels_json, blocked_by_json,
                  meta_json, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'open', ?6, ?7, ?8, ?9, ?9)",
                params![
                    repo.id,
                    next_num,
                    actor.id,
                    req.title,
                    req.body,
                    labels_json,
                    blocked_json,
                    meta_json,
                    now
                ],
            )?;
            let id = tx.last_insert_rowid();
            insert_event_tx(
                tx,
                Some(repo.id),
                Some(actor.id),
                "issue.created",
                "issue",
                &next_num.to_string(),
                &json!({
                    "number": next_num,
                    "title": req.title,
                    "labels": req.labels,
                    "blocked_by": dedup_blocked,
                }),
            )?;
            Ok(Issue {
                id,
                repo_id: repo.id,
                number: next_num,
                author: actor.name.clone(),
                title: req.title,
                body: req.body,
                state: IssueState::Open,
                labels: req.labels,
                blocked_by: dedup_blocked,
                assignee: None,
                claim_expires_at: None,
                meta: meta_val,
                created_at: now,
                updated_at: now,
                closed_at: None,
            })
        })?;

        self.notify_events();
        Ok(issue)
    }

    pub fn list_issues(
        &self,
        repo_id: i64,
        state_filter: Option<IssueState>,
        label_filter: Option<&str>,
        unclaimed_only: bool,
    ) -> AppResult<Vec<Issue>> {
        let now = now_ms();
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT i.id, i.repo_id, i.number, a.name, i.title, i.body, i.state,
                        i.labels_json, i.blocked_by_json, s.name, i.claim_expires_at,
                        i.meta_json, i.created_at, i.updated_at, i.closed_at
                 FROM issues i
                 JOIN principals a ON a.id = i.author_id
                 LEFT JOIN principals s ON s.id = i.assignee_id
                 WHERE i.repo_id = ?1
                   AND (?2 IS NULL OR i.state = ?2)
                 ORDER BY i.number DESC",
            )?;
            let st_s = state_filter.map(|s| s.as_str());
            let rows = stmt.query_map(params![repo_id, st_s], row_to_issue)?;
            let mut out = Vec::new();
            for row in rows {
                let mut issue = row?;
                if let Some(exp) = issue.claim_expires_at {
                    if exp <= now {
                        issue.assignee = None;
                        issue.claim_expires_at = None;
                    }
                }
                if let Some(lbl) = label_filter {
                    if !issue.labels.iter().any(|l| l == lbl) {
                        continue;
                    }
                }
                if unclaimed_only && issue.assignee.is_some() {
                    continue;
                }
                out.push(issue);
            }
            Ok(out)
        })
    }

    pub fn get_issue(&self, repo_id: i64, number: i64) -> AppResult<Issue> {
        let now = now_ms();
        self.db.with_conn(|conn| {
            let row = conn
                .query_row(
                    "SELECT i.id, i.repo_id, i.number, a.name, i.title, i.body, i.state,
                            i.labels_json, i.blocked_by_json, s.name, i.claim_expires_at,
                            i.meta_json, i.created_at, i.updated_at, i.closed_at
                     FROM issues i
                     JOIN principals a ON a.id = i.author_id
                     LEFT JOIN principals s ON s.id = i.assignee_id
                     WHERE i.repo_id = ?1 AND i.number = ?2",
                    params![repo_id, number],
                    row_to_issue,
                )
                .optional()?;
            let mut issue =
                row.ok_or_else(|| AppError::not_found(format!("issue #{number} not found")))?;
            if let Some(exp) = issue.claim_expires_at {
                if exp <= now {
                    issue.assignee = None;
                    issue.claim_expires_at = None;
                }
            }
            Ok(issue)
        })
    }

    pub fn update_issue(
        &self,
        actor: &Principal,
        role: RepoRole,
        repo: &Repo,
        number: i64,
        req: UpdateIssueRequest,
    ) -> AppResult<Issue> {
        let now = now_ms();

        // Atomic read-modify-write inside `BEGIN IMMEDIATE` with author/claimant/admin authz + cycle validation!
        self.db.with_immediate_tx(|tx| {
            let row = tx
                .query_row(
                    "SELECT i.id, i.author_id, i.title, i.body, i.state,
                            i.labels_json, i.blocked_by_json, i.assignee_id, i.claim_expires_at,
                            i.meta_json, i.closed_at
                     FROM issues i
                     WHERE i.repo_id = ?1 AND i.number = ?2",
                    params![repo.id, number],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, String>(5)?,
                            r.get::<_, String>(6)?,
                            r.get::<_, Option<i64>>(7)?,
                            r.get::<_, Option<i64>>(8)?,
                            r.get::<_, String>(9)?,
                            r.get::<_, Option<i64>>(10)?,
                        ))
                    },
                )
                .optional()?;
            let Some((
                issue_id,
                author_id,
                old_title,
                old_body,
                old_state_s,
                old_labels_s,
                old_blocked_s,
                assignee_id,
                claim_exp,
                old_meta_s,
                old_closed_at,
            )) = row
            else {
                return Err(AppError::not_found(format!("issue #{number} not found")));
            };

            let active_claimant = match (assignee_id, claim_exp) {
                (Some(aid), Some(exp)) if exp > now => Some(aid),
                _ => None,
            };
            if actor.id != author_id && active_claimant != Some(actor.id) && !role.is_admin() {
                return Err(AppError::forbidden(
                    "only the issue author, active claimant, or a repo admin may update this issue",
                ));
            }

            let old_state = IssueState::parse(&old_state_s).unwrap_or(IssueState::Open);
            let new_title = req.title.unwrap_or(old_title);
            if new_title.trim().is_empty() || new_title.len() > 256 {
                return Err(AppError::invalid("issue title must be 1..=256 characters"));
            }
            let new_body = req.body.unwrap_or(old_body);
            let new_state = req.state.unwrap_or(old_state);
            let new_labels: Vec<String> = match req.labels {
                Some(l) => l,
                None => serde_json::from_str(&old_labels_s).unwrap_or_default(),
            };
            let new_blocked: Vec<i64> = match req.blocked_by {
                Some(b) => {
                    let dedup: Vec<i64> = b.into_iter().collect::<BTreeSet<_>>().into_iter().collect();
                    validate_blocked_by_tx(tx, repo.id, number, &dedup)?;
                    dedup
                }
                None => serde_json::from_str(&old_blocked_s).unwrap_or_default(),
            };
            let new_meta: serde_json::Value = match req.meta {
                Some(m) => m,
                None => serde_json::from_str(&old_meta_s).unwrap_or_else(|_| json!({})),
            };
            let holder = name_of(tx, active_claimant)?;
            let (closed_at, clear_assignee) = match new_state {
                IssueState::Closed => (Some(old_closed_at.unwrap_or(now)), true),
                IssueState::Open => (None, false),
            };

            if clear_assignee {
                tx.execute(
                    "UPDATE issues
                     SET title = ?1, body = ?2, state = ?3, labels_json = ?4,
                         blocked_by_json = ?5, meta_json = ?6, closed_at = ?7,
                         assignee_id = NULL, claim_expires_at = NULL, claim_tell_at = NULL, updated_at = ?8
                     WHERE id = ?9",
                    params![
                        new_title,
                        new_body,
                        new_state.as_str(),
                        serde_json::to_string(&new_labels)?,
                        serde_json::to_string(&new_blocked)?,
                        serde_json::to_string(&new_meta)?,
                        closed_at,
                        now,
                        issue_id
                    ],
                )?;
            } else {
                tx.execute(
                    "UPDATE issues
                     SET title = ?1, body = ?2, state = ?3, labels_json = ?4,
                         blocked_by_json = ?5, meta_json = ?6, closed_at = ?7, updated_at = ?8
                     WHERE id = ?9",
                    params![
                        new_title,
                        new_body,
                        new_state.as_str(),
                        serde_json::to_string(&new_labels)?,
                        serde_json::to_string(&new_blocked)?,
                        serde_json::to_string(&new_meta)?,
                        closed_at,
                        now,
                        issue_id
                    ],
                )?;
            }

            let ev_type = if new_state == IssueState::Closed && old_state != IssueState::Closed {
                "issue.closed"
            } else {
                "issue.updated"
            };
            insert_event_tx(
                tx,
                Some(repo.id),
                Some(actor.id),
                ev_type,
                "issue",
                &number.to_string(),
                &json!({ "number": number, "state": new_state, "assignee": holder }),
            )?;
            if new_state == IssueState::Closed && old_state != IssueState::Closed {
                emit_unblocked_dependents_tx(tx, repo.id, number)?;
            }
            Ok(())
        })?;

        self.notify_events();
        self.get_issue(repo.id, number)
    }

    /// Optimistic issue claiming with TTL lease (prevents multiple agents racing on the same task).
    pub fn claim_issue(
        &self,
        actor: &Principal,
        repo: &Repo,
        number: i64,
        req: ClaimIssueRequest,
    ) -> AppResult<Issue> {
        if req.ttl_secs == 0 || req.ttl_secs > 86_400 {
            return Err(AppError::invalid("ttl_secs must be 1..=86400"));
        }
        let now = now_ms();
        let expires_at = now.saturating_add((req.ttl_secs as i64).saturating_mul(1000));

        self.db.with_immediate_tx(|tx| {
            let row: Option<(i64, String, String, Option<i64>, Option<i64>)> = tx
                .query_row(
                    "SELECT id, state, blocked_by_json, assignee_id, claim_expires_at
                     FROM issues WHERE repo_id = ?1 AND number = ?2",
                    params![repo.id, number],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional()?;
            let Some((issue_id, state_s, blocked_json, cur_assignee, cur_exp)) = row else {
                return Err(AppError::not_found(format!("issue #{number} not found")));
            };
            if state_s != "open" {
                return Err(AppError::conflict(format!(
                    "cannot claim issue #{number} in state '{state_s}'"
                )));
            }

            let blockers: Vec<i64> = serde_json::from_str(&blocked_json).unwrap_or_default();
            let mut open_blockers = Vec::new();
            for b in blockers {
                let st: Option<String> = tx
                    .query_row(
                        "SELECT state FROM issues WHERE repo_id = ?1 AND number = ?2",
                        params![repo.id, b],
                        |r| r.get(0),
                    )
                    .optional()?;
                if st.as_deref() == Some("open") {
                    open_blockers.push(b);
                }
            }
            if !open_blockers.is_empty() {
                return Err(AppError::with_details(
                    ErrorCode::Conflict,
                    format!("issue #{number} is blocked by open issues {:?}", open_blockers),
                    json!({ "open_blockers": open_blockers }),
                ));
            }

            if let (Some(assignee_id), Some(exp)) = (cur_assignee, cur_exp) {
                if assignee_id != actor.id {
                    let holder: String = tx.query_row("SELECT name FROM principals WHERE id = ?1", [assignee_id], |r| r.get(0))?;
                    if exp > now || claims::kept_by_the_queue(tx, repo.id, number, assignee_id)? {
                        return Err(AppError::with_details(
                            ErrorCode::Conflict,
                            format!("issue #{number} is claimed by '{holder}'"),
                            json!({ "assignee": holder, "claim_expires_at": exp }),
                        ));
                    }
                    claims::end_claim_tx(tx, repo.id, issue_id, number, &holder)?; // no pass has come by yet
                }
            }

            tx.execute(
                "UPDATE issues SET assignee_id = ?1, claim_expires_at = ?2, updated_at = ?3, claim_tell_at = ?5 WHERE id = ?4",
                params![actor.id, expires_at, now, issue_id, claims::tell_at(now, expires_at)],
            )?;
            insert_event_tx(
                tx,
                Some(repo.id),
                Some(actor.id),
                "issue.claimed",
                "issue",
                &number.to_string(),
                &json!({ "number": number, "assignee": actor.name, "claim_expires_at": expires_at }),
            )?;
            Ok(())
        })?;

        self.notify_events();
        self.get_issue(repo.id, number)
    }

    pub fn release_issue(
        &self,
        actor: &Principal,
        role: RepoRole,
        repo: &Repo,
        number: i64,
    ) -> AppResult<Issue> {
        let now = now_ms();
        self.db.with_immediate_tx(|tx| {
            let row: Option<(i64, Option<i64>, Option<i64>)> = tx
                .query_row(
                    "SELECT id, assignee_id, claim_expires_at FROM issues WHERE repo_id = ?1 AND number = ?2",
                    params![repo.id, number],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let Some((issue_id, cur_assignee, cur_exp)) = row else {
                return Err(AppError::not_found(format!("issue #{number} not found")));
            };
            // Expired claims are treated as unclaimed (anyone with write access can clear them).
            if let (Some(aid), Some(exp)) = (cur_assignee, cur_exp) {
                if exp > now && aid != actor.id && !role.is_admin() {
                    return Err(AppError::forbidden(
                        "only the current claimant or a repo admin may release this issue",
                    ));
                }
            }
            let holder = name_of(tx, cur_assignee)?;
            tx.execute(
                "UPDATE issues SET assignee_id = NULL, claim_expires_at = NULL, claim_tell_at = NULL, updated_at = ?1 WHERE id = ?2",
                params![now, issue_id],
            )?;
            insert_event_tx(
                tx,
                Some(repo.id),
                Some(actor.id),
                "issue.released",
                "issue",
                &number.to_string(),
                &json!({ "number": number, "assignee": holder }),
            )?;
            Ok(())
        })?;

        self.notify_events();
        self.get_issue(repo.id, number)
    }

    pub fn add_issue_comment(
        &self,
        actor: &Principal,
        repo: &Repo,
        number: i64,
        req: CreateCommentRequest,
    ) -> AppResult<IssueComment> {
        if req.body.trim().is_empty() {
            return Err(AppError::invalid("comment body must not be empty"));
        }
        let issue = self.get_issue(repo.id, number)?;
        let now = now_ms();
        let comment = self.db.with_immediate_tx(|tx| {
            tx.execute(
                "INSERT INTO issue_comments (issue_id, author_id, body, created_at) VALUES (?1, ?2, ?3, ?4)",
                params![issue.id, actor.id, req.body, now],
            )?;
            let id = tx.last_insert_rowid();
            insert_event_tx(
                tx,
                Some(repo.id),
                Some(actor.id),
                "issue.commented",
                "issue",
                &number.to_string(),
                &json!({ "number": number, "comment_id": id }),
            )?;
            Ok(IssueComment {
                id,
                issue_number: number,
                author: actor.name.clone(),
                body: req.body,
                created_at: now,
            })
        })?;
        self.notify_events();
        Ok(comment)
    }

    pub fn list_issue_comments(&self, repo_id: i64, number: i64) -> AppResult<Vec<IssueComment>> {
        let issue = self.get_issue(repo_id, number)?;
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT c.id, p.name, c.body, c.created_at
                 FROM issue_comments c
                 JOIN principals p ON p.id = c.author_id
                 WHERE c.issue_id = ?1
                 ORDER BY c.id ASC",
            )?;
            let rows = stmt.query_map(params![issue.id], |r| {
                Ok(IssueComment {
                    id: r.get(0)?,
                    issue_number: number,
                    author: r.get(1)?,
                    body: r.get(2)?,
                    created_at: r.get(3)?,
                })
            })?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
    }
}

/// Validate `blocked_by`: reject self-block, ghost issue IDs, and dependency cycles via DFS.
fn validate_blocked_by_tx(
    tx: &Transaction<'_>,
    repo_id: i64,
    issue_number: i64,
    blockers: &[i64],
) -> AppResult<()> {
    if blockers.is_empty() {
        return Ok(());
    }
    let mut stmt = tx.prepare("SELECT number, blocked_by_json FROM issues WHERE repo_id = ?1")?;
    let mut graph: HashMap<i64, Vec<i64>> = HashMap::new();
    let rows = stmt.query_map(params![repo_id], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (num, bj) = row?;
        graph.insert(num, serde_json::from_str(&bj).unwrap_or_default());
    }
    drop(stmt);

    for &b in blockers {
        if b == issue_number {
            return Err(AppError::invalid("an issue cannot be blocked by itself"));
        }
        if !graph.contains_key(&b) {
            return Err(AppError::invalid(format!(
                "blocked_by issue #{b} does not exist"
            )));
        }
    }

    // DFS from each blocker to ensure `issue_number` is not reachable (no cycle!).
    let mut stack: Vec<i64> = blockers.to_vec();
    let mut visited: HashSet<i64> = HashSet::new();
    while let Some(cur) = stack.pop() {
        if cur == issue_number {
            return Err(AppError::conflict(format!(
                "blocked_by introduces a dependency cycle involving issue #{issue_number}"
            )));
        }
        if !visited.insert(cur) {
            continue;
        }
        if let Some(nexts) = graph.get(&cur) {
            for &n in nexts {
                stack.push(n);
            }
        }
    }
    Ok(())
}

/// Parse `Closes #N` / `Fixes #N` / `Resolves #N` (case-insensitive) with strict word boundaries!
/// Rejects `prefix #1`, `disclose #2`, `fixes #12abc`, etc.
pub fn parse_closing_issue_numbers(text: &str) -> Vec<i64> {
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut found = BTreeSet::new();
    let keywords = ["closes", "close", "fixes", "fix", "resolves", "resolve"];
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';

    for kw in keywords {
        let mut search_from = 0;
        while let Some(rel) = lower[search_from..].find(kw) {
            let start = search_from + rel;
            let after_kw = start + kw.len();
            search_from = after_kw;

            // Must have word boundary before keyword.
            if start > 0 && is_word(bytes[start - 1]) {
                continue;
            }
            // Allow optional `:` and one or more ASCII spaces before `#`.
            let mut idx = after_kw;
            if idx < bytes.len() && bytes[idx] == b':' {
                idx += 1;
            }
            let space_start = idx;
            while idx < bytes.len() && bytes[idx] == b' ' {
                idx += 1;
            }
            if idx == space_start || idx >= bytes.len() || bytes[idx] != b'#' {
                continue;
            }
            idx += 1; // skip '#'
            let digit_start = idx;
            while idx < bytes.len() && bytes[idx].is_ascii_digit() {
                idx += 1;
            }
            if idx == digit_start {
                continue;
            }
            // Must have word boundary after digits (rejects `#12abc`).
            if idx < bytes.len() && is_word(bytes[idx]) {
                continue;
            }
            if let Ok(num) = lower[digit_start..idx].parse::<i64>() {
                if num > 0 {
                    found.insert(num);
                }
            }
        }
    }
    found.into_iter().collect()
}

fn name_of(tx: &Transaction, principal: Option<i64>) -> AppResult<Option<String>> {
    let Some(id) = principal else { return Ok(None) };
    Ok(Some(tx.query_row("SELECT name FROM principals WHERE id = ?1", [id], |r| r.get(0))?))
}

/// Auto-close referenced issues inside `finalize_land_op_committed` and emit `issue.unblocked`
/// for any open issue whose `blocked_by` list now has zero open blockers.
pub fn auto_close_issues_for_pr_tx(
    tx: &Transaction<'_>,
    repo_id: i64,
    actor_id: i64,
    pr_number: i64,
    title: &str,
    body: &str,
) -> AppResult<()> {
    let combined = format!("{title}\n{body}");
    let nums = parse_closing_issue_numbers(&combined);
    let now = now_ms();
    for num in nums {
        let holder = "SELECT assignee_id FROM issues WHERE repo_id = ?1 AND number = ?2 AND claim_expires_at > ?3";
        let holder: Option<i64> = tx.query_row(holder, [repo_id, num, now], |r| r.get(0)).optional()?.flatten();
        let holder = name_of(tx, holder)?;
        let updated = tx.execute(
            "UPDATE issues
             SET state = 'closed', closed_at = ?1, assignee_id = NULL,
                 claim_expires_at = NULL, claim_tell_at = NULL, updated_at = ?1
             WHERE repo_id = ?2 AND number = ?3 AND state = 'open'",
            params![now, repo_id, num],
        )?;
        if updated == 1 {
            insert_event_tx(
                tx,
                Some(repo_id),
                Some(actor_id),
                "issue.closed",
                "issue",
                &num.to_string(),
                &json!({ "number": num, "closed_by_pr": pr_number, "assignee": holder }),
            )?;
            emit_unblocked_dependents_tx(tx, repo_id, num)?;
        }
    }
    Ok(())
}

fn emit_unblocked_dependents_tx(
    tx: &Transaction<'_>,
    repo_id: i64,
    closed_issue_num: i64,
) -> AppResult<()> {
    let mut stmt = tx.prepare(
        "SELECT number, blocked_by_json FROM issues WHERE repo_id = ?1 AND state = 'open'",
    )?;
    let open_issues: Vec<(i64, String)> = stmt
        .query_map(params![repo_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    drop(stmt);

    for (num, blocked_json) in open_issues {
        let blockers: Vec<i64> = serde_json::from_str(&blocked_json).unwrap_or_default();
        if !blockers.contains(&closed_issue_num) {
            continue;
        }
        let mut any_open = false;
        for b in &blockers {
            let st: Option<String> = tx
                .query_row(
                    "SELECT state FROM issues WHERE repo_id = ?1 AND number = ?2",
                    params![repo_id, b],
                    |r| r.get(0),
                )
                .optional()?;
            if st.as_deref() == Some("open") {
                any_open = true;
                break;
            }
        }
        if !any_open {
            insert_event_tx(
                tx,
                Some(repo_id),
                None,
                "issue.unblocked",
                "issue",
                &num.to_string(),
                &json!({ "number": num, "unblocked_by": closed_issue_num }),
            )?;
        }
    }
    Ok(())
}

fn row_to_issue(r: &rusqlite::Row<'_>) -> rusqlite::Result<Issue> {
    let st_s: String = r.get(6)?;
    let labels_s: String = r.get(7)?;
    let blocked_s: String = r.get(8)?;
    let meta_s: String = r.get(11)?;
    Ok(Issue {
        id: r.get(0)?,
        repo_id: r.get(1)?,
        number: r.get(2)?,
        author: r.get(3)?,
        title: r.get(4)?,
        body: r.get(5)?,
        state: IssueState::parse(&st_s).unwrap_or(IssueState::Open),
        labels: serde_json::from_str(&labels_s).unwrap_or_default(),
        blocked_by: serde_json::from_str(&blocked_s).unwrap_or_default(),
        assignee: r.get(9)?,
        claim_expires_at: r.get(10)?,
        meta: serde_json::from_str(&meta_s).unwrap_or_else(|_| json!({})),
        created_at: r.get(12)?,
        updated_at: r.get(13)?,
        closed_at: r.get(14)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_closing_issue_references_with_word_boundaries() {
        assert_eq!(
            parse_closing_issue_numbers(
                "Fix auth bug\n\nCloses #12, fixes: #45, Resolves #12, prefix #99, disclose #88, fix #77abc"
            ),
            vec![12, 45]
        );
    }
}
