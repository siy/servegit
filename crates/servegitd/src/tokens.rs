//! The list of API tokens, the kinds of jobs they may claim, their withdrawal, and the end of a principal.
//!
//! A withdrawn token is refused from the next request on. A job it had claimed gets no more heartbeats
//! and no verdict, so it goes back when its lease ends.

use crate::db::{insert_audit_tx, insert_event_tx, now_ms};
use crate::error::{AppError, AppResult};
use crate::service::AppState;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use servegit_core::{ApiToken, JobKind, RevokeTokenRequest};

/// The last use is written at most this often: every write is forced to the disk.
pub(crate) const USE_STEP_MS: i64 = 60_000;

/// A builder that has not used its key for so long is not there. One that runs asks every few seconds, and pauses for five
/// minutes at most after faults of its own.
const BUILDER_GONE_MS: i64 = 10 * 60_000;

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
        "SELECT t.id, p.name, t.name, t.scopes_json, t.created_at, t.expires_at, t.revoked_at, t.last_used_at, t.kinds_json,
                p.disabled_at, p.paused_at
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
            principal_disabled_at: r.get(9)?,
            principal_paused_at: r.get(10)?,
        });
    }
    Ok(out)
}

/// Who would build jobs of one kind of one repository.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Builders {
    /// One that is there has a valid key for them and is not paused.
    There,
    /// None such, but a paused one has a key for them, heard lately or not.
    Paused,
    None,
}

/// A builder's key names `ci:worker`: the key of an admin, which may do everything, is not one of a builder.
pub(crate) fn builders_for(conn: &Connection, repo_id: i64, kind: JobKind) -> AppResult<Builders> {
    let mut stmt = conn.prepare_cached(
        "SELECT t.kinds_json, p.paused_at IS NOT NULL, IFNULL(t.last_used_at > ?2 - ?3, 0)
         FROM api_tokens t
         JOIN principals p ON p.id = t.principal_id
         LEFT JOIN repo_memberships m ON m.principal_id = p.id AND m.repo_id = ?1
         WHERE t.revoked_at IS NULL AND (t.expires_at IS NULL OR t.expires_at > ?2) AND p.disabled_at IS NULL
           AND (p.is_admin = 1 OR m.role IN ('ci_worker', 'admin'))
           AND EXISTS (SELECT 1 FROM json_each(t.scopes_json) WHERE value = 'ci:worker')",
    )?;
    let mut rows = stmt.query(params![repo_id, now_ms(), BUILDER_GONE_MS])?;
    let mut found = Builders::None;
    while let Some(r) = rows.next()? {
        if !kinds_of(r.get(0)?)?.contains(&kind) {
            continue;
        }
        let (paused, heard): (bool, bool) = (r.get(1)?, r.get(2)?);
        if paused {
            found = Builders::Paused;
        } else if heard {
            return Ok(Builders::There);
        }
    }
    Ok(found)
}

pub(crate) fn is_paused(conn: &Connection, principal_id: i64) -> AppResult<bool> {
    let sql = "SELECT paused_at IS NOT NULL FROM principals WHERE id = ?1";
    Ok(conn.prepare_cached(sql)?.query_row([principal_id], |r| r.get(0))?)
}

pub(crate) fn is_disabled(conn: &Connection, principal_id: i64) -> AppResult<bool> {
    let sql = "SELECT disabled_at IS NOT NULL FROM principals WHERE id = ?1";
    Ok(conn.prepare_cached(sql)?.query_row([principal_id], |r| r.get(0))?)
}

impl AppState {
    /// All tokens and SSH keys of a principal are void from here on, or valid again.
    /// Its branches and PRs stay. Its approvals count again once it is enabled.
    pub fn set_principal_disabled(&self, actor_id: i64, name: &str, disabled: bool) -> AppResult<Value> {
        let principal = self.get_principal_by_name(name)?;
        let answer = self.db.with_immediate_tx(|tx| {
            if is_disabled(tx, principal.id)? != disabled {
                let at = disabled.then(now_ms);
                tx.execute("UPDATE principals SET disabled_at = ?1 WHERE id = ?2", params![at, principal.id])?;
                let admins = "SELECT COUNT(*) FROM principals WHERE is_admin = 1 AND disabled_at IS NULL";
                if tx.query_row(admins, [], |r| r.get::<_, i64>(0))? == 0 {
                    return Err(AppError::conflict("this is the last admin, nobody could enable it again"));
                }
                let (id, what) = (principal.id.to_string(), json!({ "name": name }));
                let (act, event) = match disabled {
                    true => ("principal.disable", "principal.disabled"),
                    false => ("principal.enable", "principal.enabled"),
                };
                insert_audit_tx(tx, Some(actor_id), act, "principal", &id, &what)?;
                insert_event_tx(tx, None, Some(actor_id), event, "principal", &id, &what)?;
            }
            Ok(json!({ "name": name, "disabled": disabled }))
        })?;
        self.notify_events();
        Ok(answer)
    }

    /// A paused principal is given no new job. Everything else it may do as before, so what it builds ends with its
    /// verdict. Kept here, not on the machine: that holds also for one which does not answer.
    pub fn set_principal_paused(&self, actor_id: i64, name: &str, paused: bool) -> AppResult<Value> {
        let principal = self.get_principal_by_name(name)?;
        let answer = self.db.with_immediate_tx(|tx| {
            if is_paused(tx, principal.id)? != paused {
                let at = paused.then(now_ms);
                tx.execute("UPDATE principals SET paused_at = ?1 WHERE id = ?2", params![at, principal.id])?;
                let (id, what) = (principal.id.to_string(), json!({ "name": name }));
                let (act, event) = match paused {
                    true => ("principal.pause", "principal.paused"),
                    false => ("principal.resume", "principal.resumed"),
                };
                insert_audit_tx(tx, Some(actor_id), act, "principal", &id, &what)?;
                insert_event_tx(tx, None, Some(actor_id), event, "principal", &id, &what)?;
            }
            Ok(json!({ "name": name, "paused": paused }))
        })?;
        self.notify_events();
        Ok(answer)
    }

    /// One SSH key is void from here on; a push over it that has begun still ends. The others of the principal stay.
    pub fn remove_ssh_key(&self, actor_id: i64, name: &str, key: &str) -> AppResult<Value> {
        let principal = self.get_principal_by_name(name)?;
        let answer = self.db.with_immediate_tx(|tx| {
            let mut stmt = tx.prepare("SELECT id, title, fingerprint FROM ssh_keys WHERE principal_id = ?1 ORDER BY id")?;
            let row = |r: &rusqlite::Row| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?));
            let all = stmt.query_map([principal.id], row)?.collect::<Result<Vec<_>, _>>()?;
            let named: Vec<_> = all.iter().filter(|(_, title, fingerprint)| title == key || fingerprint == key).collect();
            let list = |keys: &[&(i64, String, String)]| keys.iter().map(|k| format!("{} ({})", k.1, k.2)).collect::<Vec<_>>().join(", ");
            let (id, title, fingerprint) = match &named[..] {
                [one] => one,
                [] => {
                    let has = list(&all.iter().collect::<Vec<_>>());
                    return Err(AppError::not_found(format!("'{name}' has no such SSH key; it has: {has}")));
                }
                several => {
                    return Err(AppError::conflict(format!("several keys have this title, give the fingerprint: {}", list(several))));
                }
            };
            tx.execute("DELETE FROM ssh_keys WHERE id = ?1", [id])?;
            let what = json!({ "name": name, "title": title, "fingerprint": fingerprint });
            insert_audit_tx(tx, Some(actor_id), "ssh_key.remove", "ssh_key", &id.to_string(), &what)?;
            insert_event_tx(tx, None, Some(actor_id), "principal.key_removed", "principal", &principal.id.to_string(), &what)?;
            Ok(what)
        })?;
        self.notify_events();
        Ok(answer)
    }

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
