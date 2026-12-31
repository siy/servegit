//! The list of API tokens, the kinds of jobs they may claim, and their withdrawal.
//!
//! A withdrawn token is refused from the next request on. A job it had claimed gets no more heartbeats
//! and no verdict, so it goes back when its lease ends.

use crate::db::{insert_audit_tx, insert_event_tx, now_ms};
use crate::error::{AppError, AppResult};
use crate::service::AppState;
use rusqlite::{Connection, params};
use serde_json::json;
use servegit_core::{ApiToken, JobKind, RevokeTokenRequest};

/// The last use is written at most this often: every write is forced to the disk.
const USE_STEP_MS: i64 = 60_000;

pub(crate) fn note_use(conn: &Connection, token_id: i64, now: i64) -> AppResult<()> {
    conn.prepare_cached(
        "UPDATE api_tokens SET last_used_at = ?1
         WHERE id = ?2 AND (last_used_at IS NULL OR last_used_at <= ?1 - ?3)",
    )?
    .execute(params![now, token_id, USE_STEP_MS])?;
    Ok(())
}

/// A token from before the kinds has the default ones.
pub(crate) fn kinds_of(json: Option<String>) -> AppResult<Vec<JobKind>> {
    Ok(json.map_or(Ok(JobKind::CLAIMED_BY_DEFAULT.to_vec()), |k| serde_json::from_str(&k))?)
}

fn tokens(conn: &Connection) -> AppResult<Vec<ApiToken>> {
    let mut stmt = conn.prepare(
        "SELECT t.id, p.name, t.name, t.scopes_json, t.created_at, t.expires_at, t.revoked_at, t.last_used_at, t.kinds_json
         FROM api_tokens t JOIN principals p ON p.id = t.principal_id
         ORDER BY t.id",
    )?;
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        out.push(ApiToken {
            id: r.get(0)?,
            principal: r.get(1)?,
            name: r.get(2)?,
            scopes: serde_json::from_str(&r.get::<_, String>(3)?)?,
            created_at: r.get(4)?,
            expires_at: r.get(5)?,
            revoked_at: r.get(6)?,
            last_used_at: r.get(7)?,
            kinds: kinds_of(r.get(8)?)?,
        });
    }
    Ok(out)
}

impl AppState {
    pub fn list_api_tokens(&self) -> AppResult<Vec<ApiToken>> {
        self.db.with_conn(tokens)
    }

    /// A second withdrawal changes nothing.
    pub fn revoke_api_token(&self, actor_id: i64, req: &RevokeTokenRequest) -> AppResult<ApiToken> {
        let token = self.db.with_immediate_tx(|tx| {
            let mut found = tokens(tx)?;
            found.retain(|t| match req {
                RevokeTokenRequest::Id(id) => t.id == *id,
                RevokeTokenRequest::Name(name) => t.name == *name && t.revoked_at.is_none(),
            });
            if found.len() > 1 {
                let which: Vec<String> = found.iter().map(|t| format!("{} of {}", t.id, t.principal)).collect();
                return Err(AppError::conflict(format!(
                    "several tokens have this name, give the id: {}",
                    which.join(", ")
                )));
            }
            let mut token = found.pop().ok_or_else(|| AppError::not_found("no such token"))?;
            if token.revoked_at.is_some() {
                return Ok(token);
            }
            token.revoked_at = Some(now_ms());
            tx.execute("UPDATE api_tokens SET revoked_at = ?1 WHERE id = ?2", params![token.revoked_at, token.id])?;
            let what = json!({ "token_id": token.id, "name": token.name, "principal": token.principal });
            let id = token.id.to_string();
            insert_audit_tx(tx, Some(actor_id), "api_token.revoke", "api_token", &id, &what)?;
            insert_event_tx(tx, None, Some(actor_id), "token.revoked", "api_token", &id, &what)?;
            Ok(token)
        })?;
        self.notify_events();
        Ok(token)
    }
}
