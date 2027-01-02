use crate::config::ServerConfig;
use crate::tokens::Builders;
use crate::db::{Db, insert_audit_tx, insert_event_tx, now_ms, random_hex, sha256_hex};
use crate::error::{AppError, AppResult};
use crate::git::{self, RefUpdate, RepoCoordinator};
use crate::hook::HookSessions;
use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use servegit_core::*;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{Notify, RwLock};

#[derive(Clone)]
pub struct AuthContext {
    pub principal: Principal,
    pub scopes: Vec<TokenScope>,
    pub kinds: Vec<JobKind>,
}

impl AuthContext {
    pub fn has_scope(&self, needed: TokenScope) -> bool {
        self.scopes.iter().any(|s| s.implies(needed))
    }

    pub fn require_scope(&self, needed: TokenScope) -> AppResult<()> {
        if self.has_scope(needed) {
            Ok(())
        } else {
            Err(AppError::forbidden(format!(
                "token missing required scope '{}'",
                needed.as_str()
            )))
        }
    }

    pub fn require_admin(&self) -> AppResult<()> {
        if self.principal.is_admin && self.has_scope(TokenScope::Admin) {
            Ok(())
        } else {
            Err(AppError::forbidden("admin privilege and admin token scope required"))
        }
    }
}

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<ServerConfig>,
    pub db: Db,
    pub coordinator: RepoCoordinator,
    pub hook_sessions: HookSessions,
    pub events_notify: Arc<Notify>,
    /// Whatever changes refs or rows holds this for reading, taken once at its outermost point.
    /// Stopping and the snapshot of a backup hold it for writing: then nothing is half done.
    pub gate: Arc<RwLock<()>>,
    /// Backup and repack, one at a time. Taken before the gate.
    pub maintenance: Arc<tokio::sync::Mutex<()>>,
    /// Wakes the queue's own task (lib.rs).
    pub queue_wake: Arc<Notify>,
    /// Where the API listens, for those who come to it by SSH.
    pub http_at: Arc<std::sync::OnceLock<std::net::SocketAddr>>,
    pub pr_facts: Arc<std::sync::Mutex<crate::stacks_approvals::FactsStore>>,
}

fn write_job_log(path: &Path, log: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(path.parent().expect("a log lies in a folder"))?;
    std::fs::write(path, log)
}

#[derive(Debug, Serialize, Deserialize)]
struct LandDomainPayload {
    batch_id: i64,
    merged_prs: Vec<LandPrSpec>,
}

impl AppState {
    pub fn new(config: ServerConfig, db: Db) -> Self {
        Self {
            config: Arc::new(config),
            db,
            coordinator: RepoCoordinator::new(),
            hook_sessions: HookSessions::default(),
            events_notify: Arc::new(Notify::new()),
            gate: Arc::new(RwLock::new(())),
            maintenance: Arc::default(),
            queue_wake: Arc::new(Notify::new()),
            http_at: Arc::default(),
            pr_facts: Arc::default(),
        }
    }

    pub fn notify_events(&self) {
        self.events_notify.notify_waiters();
    }

    pub fn repo_path(&self, org: &str, name: &str) -> PathBuf {
        self.config.repo_path(org, name)
    }

    // -----------------------------------------------------------------------
    // Auth & Principals
    // -----------------------------------------------------------------------

    pub fn authenticate_token(&self, raw_token: &str) -> AppResult<AuthContext> {
        let hash = sha256_hex(raw_token.as_bytes());
        let now = now_ms();
        let (auth, note_token_id) = self.db.with_conn(|conn| {
            let row = conn
                .query_row(
                    "SELECT p.id, p.name, p.kind, p.is_admin, p.created_at,
                            t.scopes_json, t.expires_at, t.revoked_at, t.id, t.kinds_json, p.disabled_at, t.last_used_at
                     FROM api_tokens t
                     JOIN principals p ON p.id = t.principal_id
                     WHERE t.token_hash = ?1",
                    params![hash],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, i64>(3)? != 0,
                            r.get::<_, i64>(4)?,
                            r.get::<_, String>(5)?,
                            r.get::<_, Option<i64>>(6)?,
                            r.get::<_, Option<i64>>(7)?,
                            r.get::<_, i64>(8)?,
                            r.get::<_, Option<String>>(9)?,
                            r.get::<_, Option<i64>>(10)?,
                            r.get::<_, Option<i64>>(11)?,
                        ))
                    },
                )
                .optional()?;

            let Some((
                id,
                name,
                kind_s,
                is_admin,
                created_at,
                scopes_json,
                expires_at,
                revoked_at,
                token_id,
                kinds_json,
                disabled_at,
                last_used_at,
            )) = row
            else {
                return Err(AppError::unauthenticated("invalid bearer token"));
            };

            if revoked_at.is_some() {
                return Err(AppError::unauthenticated("token has been revoked"));
            }
            if disabled_at.is_some() {
                return Err(AppError::unauthenticated(format!("principal '{name}' is disabled")));
            }
            if let Some(exp) = expires_at {
                if exp <= now {
                    return Err(AppError::unauthenticated("token has expired"));
                }
            }

            let kind = PrincipalKind::parse(&kind_s)
                .ok_or_else(|| AppError::internal("corrupt principal kind"))?;
            let scopes: Vec<TokenScope> = serde_json::from_str(&scopes_json)?;
            let needs_note = last_used_at.is_none_or(|t| t <= now - crate::tokens::USE_STEP_MS);
            Ok((
                AuthContext {
                    principal: Principal {
                        id,
                        name,
                        kind,
                        is_admin,
                        created_at,
                    },
                    scopes,
                    kinds: crate::tokens::kinds_of(kinds_json)?,
                },
                needs_note.then_some(token_id),
            ))
        })?;
        if let Some(token_id) = note_token_id {
            self.db.with_immediate_tx(|tx| crate::tokens::note_use(tx, token_id, now))?;
        }
        Ok(auth)
    }

    pub fn authenticate_ssh_key(&self, key_type: &str, key_blob: &str) -> AppResult<Option<Principal>> {
        self.db.with_conn(|conn| {
            let row = conn
                .query_row(
                    "SELECT p.id, p.name, p.kind, p.is_admin, p.created_at
                     FROM ssh_keys k
                     JOIN principals p ON p.id = k.principal_id
                     WHERE k.key_type = ?1 AND k.key_blob = ?2 AND p.disabled_at IS NULL",
                    params![key_type, key_blob],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, i64>(3)? != 0,
                            r.get::<_, i64>(4)?,
                        ))
                    },
                )
                .optional()?;

            match row {
                Some((id, name, kind_s, is_admin, created_at)) => {
                    let kind = PrincipalKind::parse(&kind_s)
                        .ok_or_else(|| AppError::internal("corrupt principal kind"))?;
                    Ok(Some(Principal {
                        id,
                        name,
                        kind,
                        is_admin,
                        created_at,
                    }))
                }
                None => Ok(None),
            }
        })
    }

    /// Asked by every SSH command and before a push is taken, so a disabled principal's open connection is void too.
    pub fn effective_repo_role(&self, principal: &Principal, repo_id: i64) -> AppResult<Option<RepoRole>> {
        if self.db.with_conn(|conn| crate::tokens::is_disabled(conn, principal.id))? {
            return Ok(None);
        }
        if principal.is_admin {
            return Ok(Some(RepoRole::Admin));
        }
        self.db.with_conn(|conn| {
            let role: Option<String> = conn
                .query_row(
                    "SELECT role FROM repo_memberships WHERE repo_id = ?1 AND principal_id = ?2",
                    params![repo_id, principal.id],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(role.and_then(|s| RepoRole::parse(&s)))
        })
    }

    pub fn require_repo_access(
        &self,
        auth: &AuthContext,
        repo_id: i64,
        needed_scope: TokenScope,
        check_role: fn(RepoRole) -> bool,
    ) -> AppResult<RepoRole> {
        auth.require_scope(needed_scope)?;
        let Some(role) = self.effective_repo_role(&auth.principal, repo_id)? else {
            return Err(AppError::forbidden("no access to repository"));
        };
        if !check_role(role) {
            return Err(AppError::forbidden("insufficient repository role"));
        }
        Ok(role)
    }

    pub fn create_principal(
        &self,
        actor_id: Option<i64>,
        req: CreatePrincipalRequest,
    ) -> AppResult<Principal> {
        validate_slug(&req.name).map_err(AppError::invalid)?;
        let now = now_ms();
        self.db.with_immediate_tx(|tx| {
            let res = tx.execute(
                "INSERT INTO principals (name, kind, is_admin, created_at) VALUES (?1, ?2, ?3, ?4)",
                params![req.name, req.kind.as_str(), i64::from(req.is_admin), now],
            );
            if let Err(rusqlite::Error::SqliteFailure(err, _)) = &res {
                if err.code == rusqlite::ErrorCode::ConstraintViolation {
                    return Err(AppError::conflict(format!(
                        "principal '{}' already exists",
                        req.name
                    )));
                }
            }
            res?;
            let id = tx.last_insert_rowid();
            insert_audit_tx(
                tx,
                actor_id,
                "principal.create",
                "principal",
                &id.to_string(),
                &json!({ "name": req.name, "kind": req.kind, "is_admin": req.is_admin }),
            )?;
            Ok(Principal {
                id,
                name: req.name,
                kind: req.kind,
                is_admin: req.is_admin,
                created_at: now,
            })
        })
    }

    pub fn get_principal_by_name(&self, name: &str) -> AppResult<Principal> {
        self.db.with_conn(|conn| {
            let row = conn
                .query_row(
                    "SELECT id, name, kind, is_admin, created_at FROM principals WHERE name = ?1",
                    params![name],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, i64>(3)? != 0,
                            r.get::<_, i64>(4)?,
                        ))
                    },
                )
                .optional()?;
            let Some((id, name, kind_s, is_admin, created_at)) = row else {
                return Err(AppError::not_found(format!("principal '{name}' not found")));
            };
            Ok(Principal {
                id,
                name,
                kind: PrincipalKind::parse(&kind_s).unwrap_or(PrincipalKind::User),
                is_admin,
                created_at,
            })
        })
    }

    pub fn add_ssh_key(
        &self,
        actor_id: Option<i64>,
        principal_name: &str,
        req: AddSshKeyRequest,
    ) -> AppResult<SshKey> {
        if req.title.trim().is_empty() || req.title.len() > 128 {
            return Err(AppError::invalid("title must be 1..=128 characters"));
        }
        let parsed = russh::keys::PublicKey::from_openssh(req.public_key.trim())
            .map_err(|e| AppError::invalid(format!("invalid OpenSSH public key: {e}")))?;
        let canonical = parsed
            .to_openssh()
            .map_err(|e| AppError::invalid(format!("failed serializing public key: {e}")))?;
        let mut parts = canonical.split_whitespace();
        let key_type = parts
            .next()
            .ok_or_else(|| AppError::invalid("missing key type"))?
            .to_string();
        let key_blob = parts
            .next()
            .ok_or_else(|| AppError::invalid("missing key blob"))?
            .to_string();
        let fingerprint = parsed.fingerprint(russh::keys::HashAlg::Sha256).to_string();

        let target = self.get_principal_by_name(principal_name)?;
        let now = now_ms();
        self.db.with_immediate_tx(|tx| {
            let res = tx.execute(
                "INSERT INTO ssh_keys (principal_id, title, key_type, key_blob, fingerprint, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![target.id, req.title, key_type, key_blob, fingerprint, now],
            );
            if let Err(rusqlite::Error::SqliteFailure(err, _)) = &res {
                if err.code == rusqlite::ErrorCode::ConstraintViolation {
                    return Err(AppError::conflict("SSH key is already registered"));
                }
            }
            res?;
            let id = tx.last_insert_rowid();
            insert_audit_tx(
                tx,
                actor_id,
                "ssh_key.add",
                "ssh_key",
                &id.to_string(),
                &json!({ "principal": target.name, "fingerprint": fingerprint }),
            )?;
            Ok(SshKey {
                id,
                principal_id: target.id,
                title: req.title,
                key_type,
                fingerprint,
                created_at: now,
            })
        })
    }

    pub fn create_api_token(
        &self,
        actor_id: Option<i64>,
        principal_name: &str,
        req: CreateTokenRequest,
    ) -> AppResult<CreatedToken> {
        if req.name.trim().is_empty() || req.name.len() > 128 {
            return Err(AppError::invalid("token name must be 1..=128 characters"));
        }
        if req.scopes.is_empty() {
            return Err(AppError::invalid("at least one scope is required"));
        }
        let target = self.get_principal_by_name(principal_name)?;
        let raw_token = format!("sg_{}", random_hex(32));
        let token_hash = sha256_hex(raw_token.as_bytes());
        let scopes_json = serde_json::to_string(&req.scopes)?;
        let kinds = req.kinds.unwrap_or(JobKind::CLAIMED_BY_DEFAULT.to_vec());
        let kinds_json = serde_json::to_string(&kinds)?;
        let now = now_ms();
        let expires_at = match req.expires_in_secs {
            Some(0) => return Err(AppError::invalid("expires_in_secs must be >= 1")),
            Some(s) => {
                let secs = i64::try_from(s).unwrap_or(i64::MAX / 1000);
                Some(now.saturating_add(secs.saturating_mul(1000)))
            }
            None => None,
        };

        self.db.with_immediate_tx(|tx| {
            tx.execute(
                "INSERT INTO api_tokens (principal_id, name, token_hash, scopes_json, expires_at, created_at, kinds_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![target.id, req.name, token_hash, scopes_json, expires_at, now, kinds_json],
            )?;
            let id = tx.last_insert_rowid();
            insert_audit_tx(
                tx,
                actor_id,
                "api_token.create",
                "api_token",
                &id.to_string(),
                &json!({ "principal": target.name, "name": req.name, "scopes": req.scopes, "kinds": kinds }),
            )?;
            Ok(CreatedToken {
                id,
                name: req.name,
                token: raw_token,
                scopes: req.scopes,
                kinds,
                expires_at,
                created_at: now,
            })
        })
    }

    // -----------------------------------------------------------------------
    // Repositories & Memberships
    // -----------------------------------------------------------------------

    pub async fn create_repo(
        &self,
        actor_id: i64,
        req: CreateRepoRequest,
    ) -> AppResult<Repo> {
        let org = req
            .org
            .unwrap_or_else(|| self.config.default_org.clone());
        validate_slug(&org).map_err(AppError::invalid)?;
        validate_slug(&req.name).map_err(AppError::invalid)?;
        let default_branch = req.default_branch.unwrap_or_else(|| "main".to_string());
        validate_branch_name(&default_branch).map_err(AppError::invalid)?;
        let config = req.config.unwrap_or_default();
        validate_repo_config(&config)?;

        let repo_path = self.repo_path(&org, &req.name);
        if repo_path.exists() || self.get_repo(&org, &req.name).is_ok() {
            return Err(AppError::conflict(format!(
                "repository '{org}/{}' already exists",
                req.name
            )));
        }

        // Initialize the bare repo into a sibling temp path first and move into place before
        // inserting into SQLite so no concurrent reader/reconciler ever sees a half-initialized repo.
        let parent_dir = repo_path
            .parent()
            .ok_or_else(|| AppError::internal("invalid repository path"))?;
        std::fs::create_dir_all(parent_dir)?;
        let tmp_path = parent_dir.join(format!(".{}.git.init.{}", req.name, random_hex(8)));
        git::init_bare_repo(
            &tmp_path,
            &default_branch,
            self.config.max_push_bytes,
            self.config.git_timeout_secs,
        )
        .await?;
        if let Err(e) = std::fs::rename(&tmp_path, &repo_path) {
            let _ = std::fs::remove_dir_all(&tmp_path);
            if repo_path.exists() {
                return Err(AppError::conflict(format!(
                    "repository '{org}/{}' already exists on disk",
                    req.name
                )));
            }
            return Err(e.into());
        }

        let now = now_ms();
        let config_json = serde_json::to_string(&config)?;
        let db_res = self.db.with_immediate_tx(|tx| {
            tx.execute(
                "INSERT OR IGNORE INTO orgs (slug, created_at) VALUES (?1, ?2)",
                params![org, now],
            )?;
            let org_id: i64 = tx.query_row(
                "SELECT id FROM orgs WHERE slug = ?1",
                params![org],
                |r| r.get(0),
            )?;
            let res = tx.execute(
                "INSERT INTO repos (org_id, name, default_branch, config_json, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![org_id, req.name, default_branch, config_json, now],
            );
            if let Err(rusqlite::Error::SqliteFailure(err, _)) = &res {
                if err.code == rusqlite::ErrorCode::ConstraintViolation {
                    return Err(AppError::conflict(format!(
                        "repository '{org}/{}' already exists",
                        req.name
                    )));
                }
            }
            res?;
            let id = tx.last_insert_rowid();
            insert_audit_tx(
                tx,
                Some(actor_id),
                "repo.create",
                "repo",
                &format!("{org}/{}", req.name),
                &json!({ "default_branch": default_branch }),
            )?;
            Ok(Repo {
                id,
                org: org.clone(),
                name: req.name.clone(),
                default_branch: default_branch.clone(),
                config: config.clone(),
                created_at: now,
            })
        });

        match db_res {
            Ok(repo) => Ok(repo),
            Err(e) => {
                let _ = std::fs::remove_dir_all(&repo_path);
                Err(e)
            }
        }
    }

    pub fn get_repo(&self, org: &str, name: &str) -> AppResult<Repo> {
        self.db.with_conn(|conn| {
            let row = conn
                .query_row(
                    "SELECT r.id, o.slug, r.name, r.default_branch, r.config_json, r.created_at
                     FROM repos r JOIN orgs o ON o.id = r.org_id
                     WHERE o.slug = ?1 AND r.name = ?2",
                    params![org, name],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, i64>(5)?,
                        ))
                    },
                )
                .optional()?;
            let Some((id, org, name, default_branch, config_json, created_at)) = row else {
                return Err(AppError::not_found(format!(
                    "repository '{org}/{name}' not found"
                )));
            };
            let config: RepoConfig = serde_json::from_str(&config_json)?;
            Ok(Repo {
                id,
                org,
                name,
                default_branch,
                config,
                created_at,
            })
        })
    }

    pub fn get_repo_by_id(&self, repo_id: i64) -> AppResult<Repo> {
        self.db.with_conn(|conn| {
            let row = conn
                .query_row(
                    "SELECT r.id, o.slug, r.name, r.default_branch, r.config_json, r.created_at
                     FROM repos r JOIN orgs o ON o.id = r.org_id
                     WHERE r.id = ?1",
                    params![repo_id],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, i64>(5)?,
                        ))
                    },
                )
                .optional()?;
            let Some((id, org, name, default_branch, config_json, created_at)) = row else {
                return Err(AppError::not_found("repository not found"));
            };
            let config: RepoConfig = serde_json::from_str(&config_json)?;
            Ok(Repo {
                id,
                org,
                name,
                default_branch,
                config,
                created_at,
            })
        })
    }

    pub fn update_repo_config(
        &self,
        actor_id: i64,
        repo: &Repo,
        config: RepoConfig,
    ) -> AppResult<Repo> {
        validate_repo_config(&config)?;
        let config_json = serde_json::to_string(&config)?;
        self.db.with_immediate_tx(|tx| {
            tx.execute(
                "UPDATE repos SET config_json = ?1 WHERE id = ?2",
                params![config_json, repo.id],
            )?;
            insert_audit_tx(
                tx,
                Some(actor_id),
                "repo.config_update",
                "repo",
                &format!("{}/{}", repo.org, repo.name),
                &serde_json::to_value(&config)?,
            )?;
            Ok(())
        })?;
        self.get_repo_by_id(repo.id)
    }

    /// Merge a partial JSON object into the repository's current configuration (RFC 7396 merge patch),
    /// preserving any omitted fields while still accepting a full `RepoConfig`.
    pub fn patch_repo_config(
        &self,
        actor_id: i64,
        repo: &Repo,
        patch: Value,
    ) -> AppResult<Repo> {
        if !patch.is_object() {
            return Err(AppError::invalid("config patch must be a JSON object"));
        }
        self.db.with_immediate_tx(|tx| {
            let current_json: String = tx.query_row(
                "SELECT config_json FROM repos WHERE id = ?1",
                params![repo.id],
                |r| r.get(0),
            )?;
            let current: RepoConfig = serde_json::from_str(&current_json)?;
            let mut merged = serde_json::to_value(&current)?;
            merge_json_patch(&mut merged, patch);
            let config: RepoConfig = serde_json::from_value(merged)
                .map_err(|e| AppError::invalid(format!("invalid repo config: {e}")))?;
            validate_repo_config(&config)?;
            let config_json = serde_json::to_string(&config)?;
            tx.execute(
                "UPDATE repos SET config_json = ?1 WHERE id = ?2",
                params![config_json, repo.id],
            )?;
            insert_audit_tx(
                tx,
                Some(actor_id),
                "repo.config_update",
                "repo",
                &format!("{}/{}", repo.org, repo.name),
                &serde_json::to_value(&config)?,
            )?;
            Ok(())
        })?;
        self.get_repo_by_id(repo.id)
    }

    pub fn set_repo_member(
        &self,
        actor_id: i64,
        repo: &Repo,
        principal_name: &str,
        role: RepoRole,
    ) -> AppResult<()> {
        let target = self.get_principal_by_name(principal_name)?;
        self.db.with_immediate_tx(|tx| {
            tx.execute(
                "INSERT INTO repo_memberships (repo_id, principal_id, role)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(repo_id, principal_id) DO UPDATE SET role = excluded.role",
                params![repo.id, target.id, role.as_str()],
            )?;
            insert_audit_tx(
                tx,
                Some(actor_id),
                "repo.member_set",
                "repo",
                &format!("{}/{}", repo.org, repo.name),
                &json!({ "principal": target.name, "role": role }),
            )?;
            Ok(())
        })
    }

    pub fn remove_repo_member(&self, actor_id: i64, repo: &Repo, name: &str) -> AppResult<()> {
        let target = self.get_principal_by_name(name)?;
        self.db.with_immediate_tx(|tx| {
            let sql = "DELETE FROM repo_memberships WHERE repo_id = ?1 AND principal_id = ?2";
            if tx.execute(sql, params![repo.id, target.id])? == 0 {
                return Err(AppError::not_found(format!("'{name}' is no member of '{}/{}'", repo.org, repo.name)));
            }
            let (slug, what) = (format!("{}/{}", repo.org, repo.name), json!({ "principal": name }));
            insert_audit_tx(tx, Some(actor_id), "repo.member_remove", "repo", &slug, &what)?;
            insert_event_tx(tx, Some(repo.id), Some(actor_id), "repo.member_removed", "repo", &slug, &what)
        })?;
        self.notify_events();
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Pull Requests
    // -----------------------------------------------------------------------

    pub async fn create_pr(
        &self,
        actor: &Principal,
        repo: &Repo,
        req: CreatePullRequest,
    ) -> AppResult<PullRequest> {
        validate_title(&req.title)?;
        let base_branch = req
            .base_branch
            .unwrap_or_else(|| repo.default_branch.clone());
        validate_branch_name(&req.head_branch).map_err(AppError::invalid)?;
        validate_branch_name(&base_branch).map_err(AppError::invalid)?;
        if req.head_branch == base_branch {
            return Err(AppError::invalid("head_branch and base_branch must differ"));
        }
        if req.merge_strategy == MergeStrategy::Rebase {
            return Err(AppError::invalid(
                "merge_strategy 'rebase' is not supported; use 'squash' or 'merge'",
            ));
        }

        let _guard = self.coordinator.lock_repo(repo.id).await;
        let repo_path = self.repo_path(&repo.org, &repo.name);
        let head_ref = format!("refs/heads/{}", req.head_branch);
        let base_ref = format!("refs/heads/{base_branch}");
        let head_oid = git::resolve_ref(&repo_path, &head_ref, self.config.git_timeout_secs)
            .await?
            .ok_or_else(|| {
                AppError::invalid(format!("head branch '{}' does not exist", req.head_branch))
            })?;
        let base_oid = git::resolve_ref(&repo_path, &base_ref, self.config.git_timeout_secs)
            .await?
            .ok_or_else(|| {
                AppError::invalid(format!("base branch '{base_branch}' does not exist"))
            })?;

        let meta_val = req.meta.unwrap_or_else(|| json!({}));
        let meta_json = serde_json::to_string(&meta_val)?;
        let now = now_ms();

        // Validate optional stack dependency (`depends_on_pr`).
        let (depends_on_id, parent_base_oid) = if let Some(parent_num) = req.depends_on_pr {
            let (id, pbase) = self.stand_on(repo, parent_num, &base_branch, &req.head_branch, &head_oid, None).await?;
            (Some(id), Some(pbase))
        } else {
            (None, None)
        };

        let pr = self.db.with_immediate_tx(|tx| {
            let next_num: i64 = tx.query_row(
                "SELECT COALESCE(MAX(number), 0) + 1 FROM pull_requests WHERE repo_id = ?1",
                params![repo.id],
                |r| r.get(0),
            )?;
            let res = tx.execute(
                "INSERT INTO pull_requests
                 (repo_id, number, author_id, title, body, state, base_branch, head_branch,
                  base_oid, head_oid, merge_strategy, depends_on_pr_id, parent_base_oid,
                  meta_json, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'open', ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?14)",
                params![
                    repo.id,
                    next_num,
                    actor.id,
                    req.title,
                    req.body,
                    base_branch,
                    req.head_branch,
                    base_oid,
                    head_oid,
                    req.merge_strategy.as_str(),
                    depends_on_id,
                    parent_base_oid,
                    meta_json,
                    now
                ],
            );
            if let Err(rusqlite::Error::SqliteFailure(err, _)) = &res {
                if err.code == rusqlite::ErrorCode::ConstraintViolation {
                    return Err(AppError::conflict(format!(
                        "an open PR already exists for '{}' -> '{base_branch}'",
                        req.head_branch
                    )));
                }
            }
            res?;
            let id = tx.last_insert_rowid();
            tx.execute(
                "INSERT OR IGNORE INTO pr_head_history (pr_id, head_oid, recorded_at) VALUES (?1, ?2, ?3)",
                params![id, head_oid, now],
            )?;
            insert_event_tx(
                tx,
                Some(repo.id),
                Some(actor.id),
                "pr.created",
                "pull_request",
                &next_num.to_string(),
                &json!({
                    "number": next_num,
                    "head_branch": req.head_branch,
                    "base_branch": base_branch,
                    "head_oid": head_oid,
                    "base_oid": base_oid,
                    "depends_on_pr": req.depends_on_pr,
                    "parent_base_oid": parent_base_oid,
                }),
            )?;
            Ok(PullRequest {
                id,
                repo_id: repo.id,
                number: next_num,
                author: actor.name.clone(),
                title: req.title,
                body: req.body,
                state: PrState::Open,
                base_branch,
                head_branch: req.head_branch,
                base_oid,
                head_oid,
                merge_strategy: req.merge_strategy,
                depends_on_pr: req.depends_on_pr,
                parent_base_oid,
                restacked_oid: None,
                merged_commit_oid: None,
                merged_at: None,
                closed_at: None,
                meta: meta_val,
                created_at: now,
                updated_at: now,
                changed_files: None,
            })
        })?;

        // Pin `refs/pull/<n>/head` (derived state; reconciler also heals if crashed here).
        let pr_ref = format!("refs/pull/{}/head", pr.number);
        let cur = git::resolve_ref(&repo_path, &pr_ref, self.config.git_timeout_secs).await?;
        git::update_refs_atomic(
            &repo_path,
            &[RefUpdate {
                ref_name: pr_ref,
                old_oid: cur.unwrap_or_else(|| ZERO_OID.to_string()),
                new_oid: pr.head_oid.clone(),
            }],
            self.config.git_timeout_secs,
        )
        .await?;

        self.notify_events();
        Ok(pr)
    }

    pub fn list_prs(
        &self,
        repo_id: i64,
        state_filter: Option<PrState>,
        head_branch: Option<&str>,
        base_branch: Option<&str>,
    ) -> AppResult<Vec<PullRequest>> {
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT pr.id, pr.repo_id, pr.number, p.name, pr.title, pr.body, pr.state,
                        pr.base_branch, pr.head_branch, pr.base_oid, pr.head_oid,
                        pr.merge_strategy, parent.number, pr.parent_base_oid, pr.restacked_oid,
                        pr.merged_commit_oid, pr.merged_at, pr.closed_at,
                        pr.meta_json, pr.created_at, pr.updated_at
                 FROM pull_requests pr
                 JOIN principals p ON p.id = pr.author_id
                 LEFT JOIN pull_requests parent ON parent.id = pr.depends_on_pr_id
                 WHERE pr.repo_id = ?1
                   AND (?2 IS NULL OR pr.state = ?2)
                   AND (?3 IS NULL OR pr.head_branch = ?3)
                   AND (?4 IS NULL OR pr.base_branch = ?4)
                 ORDER BY pr.number DESC",
            )?;
            let state_s = state_filter.map(|s| s.as_str());
            let rows = stmt.query_map(params![repo_id, state_s, head_branch, base_branch], row_to_pr)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    pub async fn get_pr(&self, repo: &Repo, number: i64) -> AppResult<PullRequest> {
        let mut pr = self.get_pr_row(repo.id, number)?;
        if let Ok(cf) = self.pr_effective_changed_files(repo, &pr).await {
            pr.changed_files = Some(cf);
        }
        Ok(pr)
    }

    pub fn get_pr_row(&self, repo_id: i64, number: i64) -> AppResult<PullRequest> {
        self.db.with_conn(|conn| {
            let pr = conn
                .query_row(
                    "SELECT pr.id, pr.repo_id, pr.number, p.name, pr.title, pr.body, pr.state,
                            pr.base_branch, pr.head_branch, pr.base_oid, pr.head_oid,
                            pr.merge_strategy, parent.number, pr.parent_base_oid, pr.restacked_oid,
                            pr.merged_commit_oid, pr.merged_at, pr.closed_at,
                            pr.meta_json, pr.created_at, pr.updated_at
                     FROM pull_requests pr
                     JOIN principals p ON p.id = pr.author_id
                     LEFT JOIN pull_requests parent ON parent.id = pr.depends_on_pr_id
                     WHERE pr.repo_id = ?1 AND pr.number = ?2",
                    params![repo_id, number],
                    row_to_pr,
                )
                .optional()?;
            pr.ok_or_else(|| AppError::not_found(format!("PR #{number} not found")))
        })
    }

    pub async fn update_pr(
        &self,
        actor: &Principal,
        role: RepoRole,
        repo: &Repo,
        number: i64,
        req: UpdatePullRequest,
    ) -> AppResult<PullRequest> {
        let _guard = self.coordinator.lock_repo(repo.id).await;
        let existing = self.get_pr_row(repo.id, number)?;
        if existing.author != actor.name && !role.is_admin() {
            return Err(AppError::forbidden(
                "only the PR author or a repo admin may update this PR",
            ));
        }

        if req.merge_strategy == Some(MergeStrategy::Rebase) {
            return Err(AppError::invalid(
                "merge_strategy 'rebase' is not supported; use 'squash' or 'merge'",
            ));
        }

        if let Some(target_state) = req.state {
            if target_state == PrState::Merged {
                return Err(AppError::invalid(
                    "PRs can only be merged via atomic `branch land`",
                ));
            }
            if existing.state == PrState::Merged {
                return Err(AppError::conflict("cannot modify state of a merged PR"));
            }
        }

        let repo_path = self.repo_path(&repo.org, &repo.name);
        let mut new_head_oid = existing.head_oid.clone();
        let mut new_parent_base = existing.parent_base_oid.clone();
        let reopening = req.state == Some(PrState::Open) && existing.state == PrState::Closed;
        let closing = req.state == Some(PrState::Closed) && existing.state == PrState::Open;
        if reopening {
            if let Some(live) = git::resolve_ref(
                &repo_path,
                &format!("refs/heads/{}", existing.head_branch),
                self.config.git_timeout_secs,
            )
            .await?
            {
                new_head_oid = live;
            }
            if let Some(parent_num) = existing.depends_on_pr {
                if let Ok(parent_pr) = self.get_pr_row(repo.id, parent_num) {
                    new_parent_base = self
                        .find_parent_base_oid(repo, parent_pr.id, &new_head_oid)
                        .await
                        .ok()
                        .flatten()
                        .or(new_parent_base);
                }
            }
        }
        if (reopening || closing) && existing.depends_on_pr.is_none() {
            new_parent_base = None;
        }
        // On another PR, or off one: `Some` only if this changes anything.
        let moved_to = req.depends_on_pr.filter(|to| *to != existing.depends_on_pr);
        let mut new_parent_id = None;
        if let Some(to) = moved_to {
            if existing.state != PrState::Open || req.state.is_some() {
                return Err(AppError::conflict("only an open PR can be put on another one or taken off it"));
            }
            new_parent_base = None;
            if let Some(parent_num) = to {
                let (id, pbase) = self
                    .stand_on(repo, parent_num, &existing.base_branch, &existing.head_branch, &existing.head_oid, Some(number))
                    .await?;
                new_parent_id = Some(id);
                new_parent_base = Some(pbase);
            }
        }

        if let Some(title) = &req.title {
            validate_title(title)?;
        }
        let new_title = req.title.unwrap_or(existing.title);
        let new_body = req.body.unwrap_or(existing.body);
        let new_state = req.state.unwrap_or(existing.state);
        let new_strategy = req.merge_strategy.unwrap_or(existing.merge_strategy);
        let new_meta = req.meta.unwrap_or(existing.meta);
        let new_meta_json = serde_json::to_string(&new_meta)?;
        let now = now_ms();
        let closed_at = match new_state {
            PrState::Closed => Some(existing.closed_at.unwrap_or(now)),
            PrState::Open => None,
            PrState::Merged => existing.closed_at,
        };

        self.db.with_immediate_tx(|tx| {
            let res = tx.execute(
                "UPDATE pull_requests
                 SET title = ?1, body = ?2, state = ?3, merge_strategy = ?4,
                     head_oid = ?5, parent_base_oid = ?6,
                     restacked_oid = CASE WHEN ?11 = 1 THEN NULL ELSE restacked_oid END,
                     meta_json = ?7, closed_at = ?8, updated_at = ?9,
                     depends_on_pr_id = CASE WHEN ?13 = 1 THEN ?14 ELSE depends_on_pr_id END
                 WHERE repo_id = ?10 AND number = ?12",
                params![
                    new_title,
                    new_body,
                    new_state.as_str(),
                    new_strategy.as_str(),
                    new_head_oid,
                    new_parent_base,
                    new_meta_json,
                    closed_at,
                    now,
                    repo.id,
                    i64::from(reopening || closing || moved_to.is_some()),
                    number,
                    i64::from(moved_to.is_some()),
                    new_parent_id
                ],
            );
            if let Err(rusqlite::Error::SqliteFailure(err, _)) = &res {
                if err.code == rusqlite::ErrorCode::ConstraintViolation {
                    return Err(AppError::conflict(
                        "another open PR already exists for this head/base branch pair",
                    ));
                }
            }
            res?;
            if reopening {
                tx.execute(
                    "INSERT OR IGNORE INTO pr_head_history (pr_id, head_oid, recorded_at) VALUES (?1, ?2, ?3)",
                    params![existing.id, new_head_oid, now],
                )?;
            }
            insert_event_tx(
                tx,
                Some(repo.id),
                Some(actor.id),
                "pr.updated",
                "pull_request",
                &number.to_string(),
                &json!({ "number": number, "state": new_state, "head_oid": new_head_oid,
                         "depends_on_pr": moved_to.unwrap_or(existing.depends_on_pr), "parent_base_oid": new_parent_base }),
            )?;
            if moved_to.is_some() {
                // No approval holds before the own change is compared again; `""` also says how: see the comparison.
                tx.execute(
                    "UPDATE pr_approvals SET verified_head_oid = '' WHERE pr_id = ?1 AND state IN ('active', 'carried_over')",
                    params![existing.id],
                )?;
            }
            Ok(())
        })?;

        if reopening || closing || moved_to.is_some() {
            self.delete_restacked_ref_locked(repo, number).await;
        }
        if closing {
            // Invalidate any active queue batch containing this closed PR and dequeue it (C3)!
            self.take_out_locked(repo, number, "pr_closed", true)?;
        }
        if moved_to.is_some() {
            self.take_out_locked(repo, number, "depends_on_changed", false)?;
            if let Err(e) = self.reevaluate_pr_approvals_locked(repo, number).await {
                tracing::warn!(pr = number, "approval re-evaluation failed: {e}");
                self.cancel_all_pr_approvals_fail_closed(repo, number, "depends_on_verification_error");
            }
        }
        if reopening {
            // CRITICAL (C1): Re-evaluate approvals on reopen (closes Close -> Push -> Reopen bypass!).
            if let Err(e) = self.reevaluate_pr_approvals_locked(repo, number).await {
                tracing::warn!(pr = number, "reopen approval re-evaluation failed: {e}");
                self.cancel_all_pr_approvals_fail_closed(repo, number, "reopen_verification_error");
            }
            self.advance_children_locked(repo, &[number]).await?;
        }

        if new_state == PrState::Open {
            let pr_ref = format!("refs/pull/{number}/head");
            let cur = git::resolve_ref(&repo_path, &pr_ref, self.config.git_timeout_secs).await?;
            if cur.as_deref() != Some(new_head_oid.as_str()) {
                let _ = git::update_refs_atomic(
                    &repo_path,
                    &[RefUpdate {
                        ref_name: pr_ref,
                        old_oid: cur.unwrap_or_else(|| ZERO_OID.to_string()),
                        new_oid: new_head_oid,
                    }],
                    self.config.git_timeout_secs,
                )
                .await;
            }
        }

        self.notify_events();
        self.get_pr(repo, number).await
    }

    /// Reconcile open PRs for `repo` against live Git `refs/heads/<head_branch>` and `refs/pull/<n>/head`.
    /// Must be called under `RepoCoordinator` (or acquires it itself).
    pub async fn reconcile_repo_prs(&self, repo: &Repo, actor_id: Option<i64>) -> AppResult<usize> {
        let _guard = self.coordinator.lock_repo(repo.id).await;
        self.reconcile_repo_prs_locked(repo, actor_id).await
    }

    pub(crate) async fn reconcile_repo_prs_locked(
        &self,
        repo: &Repo,
        actor_id: Option<i64>,
    ) -> AppResult<usize> {
        let mut open_prs = self.list_prs(repo.id, Some(PrState::Open), None, None)?;
        // A parent before its children, so that its new head is stored when their bases are computed.
        let below: std::collections::HashMap<i64, Option<i64>> = open_prs.iter().map(|p| (p.number, p.depends_on_pr)).collect();
        open_prs.sort_by_key(|pr| std::iter::successors(pr.depends_on_pr, |n| below.get(n).copied().flatten()).take(21).count());
        if open_prs.is_empty() {
            return Ok(0);
        }
        let repo_path = self.repo_path(&repo.org, &repo.name);
        let head_refs: std::collections::HashMap<String, String> =
            git::list_refs(&repo_path, "refs/heads/", self.config.git_timeout_secs)
                .await?
                .into_iter()
                .collect();
        let pull_refs: std::collections::HashMap<String, String> =
            git::list_refs(&repo_path, "refs/pull/", self.config.git_timeout_secs)
                .await?
                .into_iter()
                .collect();

        let mut synced = 0usize;
        let mut moved = Vec::new();
        for pr in open_prs {
            let branch_ref = format!("refs/heads/{}", pr.head_branch);
            let pr_ref = format!("refs/pull/{}/head", pr.number);
            let pr_ref_oid = pull_refs.get(&pr_ref);

            let Some(live_oid) = head_refs.get(&branch_ref) else {
                // Branch deleted while PR open: still heal missing `refs/pull/<n>/head` from pr.head_oid.
                if pr_ref_oid.is_none() {
                    let _ = git::update_refs_atomic(
                        &repo_path,
                        &[RefUpdate {
                            ref_name: pr_ref,
                            old_oid: ZERO_OID.to_string(),
                            new_oid: pr.head_oid.clone(),
                        }],
                        self.config.git_timeout_secs,
                    )
                    .await;
                }
                continue;
            };

            let needs_ref_sync = pr_ref_oid.map(|s| s.as_str()) != Some(live_oid.as_str());
            let needs_db_sync = pr.head_oid != *live_oid;

            if needs_ref_sync {
                if let Err(e) = git::update_refs_atomic(
                    &repo_path,
                    &[RefUpdate {
                        ref_name: pr_ref,
                        old_oid: pr_ref_oid
                            .cloned()
                            .unwrap_or_else(|| ZERO_OID.to_string()),
                        new_oid: live_oid.clone(),
                    }],
                    self.config.git_timeout_secs,
                )
                .await
                {
                    tracing::warn!(pr = pr.number, "failed syncing PR ref: {e}");
                    continue;
                }
            }

            if needs_db_sync {
                let now = now_ms();
                let old_oid = pr.head_oid.clone();
                // For stacked PRs, recompute `parent_base_oid` on every push.
                let new_parent_base = if let Some(parent_num) = pr.depends_on_pr {
                    if let Ok(parent_pr) = self.get_pr_row(repo.id, parent_num) {
                        self.find_parent_base_oid(repo, parent_pr.id, live_oid)
                            .await
                            .ok()
                            .flatten()
                            .or_else(|| pr.parent_base_oid.clone())
                    } else {
                        pr.parent_base_oid.clone()
                    }
                } else {
                    None // also for a restacked PR: with a new head all its commits count again
                };

                self.db.with_immediate_tx(|tx| {
                    tx.execute(
                        "UPDATE pull_requests
                         SET head_oid = ?1, parent_base_oid = ?2, restacked_oid = NULL, updated_at = ?3
                         WHERE id = ?4 AND state = 'open'",
                        params![live_oid, new_parent_base, now, pr.id],
                    )?;
                    tx.execute(
                        "INSERT OR IGNORE INTO pr_head_history (pr_id, head_oid, recorded_at) VALUES (?1, ?2, ?3)",
                        params![pr.id, live_oid, now],
                    )?;
                    insert_event_tx(
                        tx,
                        Some(repo.id),
                        actor_id,
                        "pr.updated",
                        "pull_request",
                        &pr.number.to_string(),
                        &json!({
                            "number": pr.number,
                            "old_head_oid": old_oid,
                            "head_oid": live_oid,
                            "parent_base_oid": new_parent_base,
                        }),
                    )?;
                    Ok(())
                })?;

                // Clean up stale server-restacked ref when author pushes directly (H4).
                self.delete_restacked_ref_locked(repo, pr.number).await;

                // Invalidate any active queue batch containing this updated PR (C3)!
                self.take_out_locked(repo, pr.number, "pr_head_updated", false)?;

                // Re-evaluate content-tied approvals whenever PR head changes (fail-closed on error, C1)!
                if let Err(e) = self.reevaluate_pr_approvals_locked(repo, pr.number).await {
                    tracing::warn!(pr = pr.number, "approval re-evaluation failed: {e}");
                    self.cancel_all_pr_approvals_fail_closed(repo, pr.number, "reevaluation_error");
                }
                synced += 1;
                moved.push(pr.number);
            }
        }
        // Only now: a child pushed together with its parent may have been looked at first.
        self.advance_children_locked(repo, &moved).await?;

        if synced > 0 {
            self.notify_events();
        }
        Ok(synced)
    }

    // -----------------------------------------------------------------------
    // Atomic Branch Land (2PC ref_ops)
    // -----------------------------------------------------------------------

    /// Idempotent completion of a committed `ref_ops` row (used both on normal land and crash recovery).
    pub fn finalize_land_op_committed(&self, ref_op_id: i64) -> AppResult<LandBranchResponse> {
        self.db.with_immediate_tx(|tx| {
            let (repo_id, branch, expected_old_oid, target_oid, payload_json, state): (
                i64,
                String,
                String,
                String,
                String,
                String,
            ) = tx.query_row(
                "SELECT repo_id, branch, expected_old_oid, target_oid, domain_payload_json, state
                 FROM ref_ops WHERE id = ?1",
                params![ref_op_id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )?;

            let payload: LandDomainPayload = serde_json::from_str(&payload_json)?;
            let actor_id: i64 = tx.query_row("SELECT id FROM principals ORDER BY is_admin DESC, id LIMIT 1", [], |r| r.get(0))?;
            let merged_nums: Vec<i64> = payload.merged_prs.iter().map(|p| p.number).collect();
            let resp = LandBranchResponse {
                branch: branch.clone(),
                old_oid: expected_old_oid.clone(),
                new_oid: target_oid.clone(),
                merged_prs: merged_nums.clone(),
                ref_op_id,
            };

            if state == "committed" {
                return Ok(resp);
            }
            if state != "pending" {
                return Err(AppError::conflict(format!(
                    "cannot commit ref_op #{ref_op_id} in state '{state}'"
                )));
            }

            let now = now_ms();
            let op_updated = tx.execute(
                "UPDATE ref_ops SET state = 'committed', completed_at = ?1 WHERE id = ?2 AND state = 'pending'",
                params![now, ref_op_id],
            )?;
            if op_updated != 1 {
                return Err(AppError::conflict(format!(
                    "ref_op #{ref_op_id} is no longer pending"
                )));
            }

            for spec in &payload.merged_prs {
                let pr_updated = tx.execute(
                    "UPDATE pull_requests
                     SET state = 'merged', merged_commit_oid = ?1, merged_by = ?2,
                         merged_at = ?3, updated_at = ?3
                     WHERE repo_id = ?4 AND number = ?5 AND state = 'open'",
                    params![spec.commit_oid, actor_id, now, repo_id, spec.number],
                )?;
                if pr_updated == 1 {
                    insert_event_tx(
                        tx,
                        Some(repo_id),
                        Some(actor_id),
                        "pr.merged",
                        "pull_request",
                        &spec.number.to_string(),
                        &json!({
                            "number": spec.number,
                            "branch": branch,
                            "head_oid": spec.expected_head_oid,
                            "merged_commit_oid": spec.commit_oid,
                            "ref_op_id": ref_op_id,
                        }),
                    )?;
                    let (title, body): (String, String) = tx.query_row(
                        "SELECT title, body FROM pull_requests WHERE repo_id = ?1 AND number = ?2",
                        params![repo_id, spec.number],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )?;
                    crate::issues::auto_close_issues_for_pr_tx(tx, repo_id, actor_id, spec.number, &title, &body)?;
                }
            }

            insert_event_tx(
                tx,
                Some(repo_id),
                Some(actor_id),
                "branch.landed",
                "branch",
                &branch,
                &json!({
                    "branch": branch,
                    "old_oid": expected_old_oid,
                    "new_oid": target_oid,
                    "merged_prs": merged_nums,
                    "ref_op_id": ref_op_id,
                }),
            )?;

            // The group, its entries and the group built on it, in the same transaction as the PRs.
            tx.execute("UPDATE queue_batches SET state = 'landed', updated_at = ?1 WHERE id = ?2", params![now, payload.batch_id])?;
            tx.execute(
                "UPDATE queue_entries SET state = 'merged', batch_id = NULL, action_required_by = 'none', updated_at = ?1
                 WHERE batch_id = ?2 AND state = 'in_batch'",
                params![now, payload.batch_id],
            )?;
            tx.execute(
                "UPDATE queue_batches SET parent_batch_id = NULL, updated_at = ?1 WHERE parent_batch_id = ?2 AND state = 'testing'",
                params![now, payload.batch_id],
            )?;
            crate::queue::wake_conflicts_tx(tx, repo_id)?;

            Ok(resp)
        })
    }

    /// The refs of what landed go. PRs that stood on a merged one are moved by the queue's pass.
    pub(crate) async fn after_land_locked(&self, repo: &Repo, landed: &LandBranchResponse) {
        for &n in &landed.merged_prs {
            self.delete_restacked_ref_locked(repo, n).await;
        }
        self.notify_events();
    }

    /// Reconcile any `ref_ops` stuck in `pending` state (crash or runtime Tx 2 failure).
    pub async fn reconcile_pending_ref_ops(&self) -> AppResult<usize> {
        let repo_ids: Vec<i64> = self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT DISTINCT repo_id FROM ref_ops WHERE state = 'pending' ORDER BY repo_id ASC",
            )?;
            let rows = stmt.query_map([], |r| r.get(0))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })?;

        let mut handled = 0usize;
        for repo_id in repo_ids {
            let Ok(repo) = self.get_repo_by_id(repo_id) else {
                continue;
            };
            let _guard = self.coordinator.lock_repo(repo_id).await;
            handled += self.reconcile_pending_ref_ops_for_repo_locked(&repo).await?;
        }
        Ok(handled)
    }

    pub(crate) async fn reconcile_pending_ref_ops_for_repo_locked(&self, repo: &Repo) -> AppResult<usize> {
        // Re-query pending rows strictly inside `lock_repo` so aborted/committed ops are never resurrected.
        let pending: Vec<(i64, String, String, String)> = self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, branch, expected_old_oid, target_oid
                 FROM ref_ops WHERE repo_id = ?1 AND state = 'pending' ORDER BY id ASC",
            )?;
            let rows = stmt.query_map(params![repo.id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })?;

        let mut handled = 0usize;
        let repo_path = self.repo_path(&repo.org, &repo.name);
        for (op_id, branch, expected_old_oid, target_oid) in pending {
            let live = git::resolve_ref(
                &repo_path,
                &format!("refs/heads/{branch}"),
                self.config.git_timeout_secs,
            )
            .await?
            .unwrap_or_else(|| ZERO_OID.to_string());

            if live == target_oid {
                let landed = self.finalize_land_op_committed(op_id)?;
                self.after_land_locked(repo, &landed).await;
            } else if live == expected_old_oid {
                self.db.with_immediate_tx(|tx| {
                    tx.execute(
                        "UPDATE ref_ops SET state = 'aborted', error_text = 'reconciled: ref unchanged', completed_at = ?1
                         WHERE id = ?2 AND state = 'pending'",
                        params![now_ms(), op_id],
                    )?;
                    Ok(())
                })?;
            } else {
                tracing::error!(
                    op_id,
                    branch,
                    live,
                    expected_old_oid,
                    target_oid,
                    "ref_ops anomaly: live ref matches neither old nor target OID"
                );
                self.db.with_immediate_tx(|tx| {
                    tx.execute(
                        "UPDATE ref_ops SET state = 'aborted', error_text = ?1, completed_at = ?2
                         WHERE id = ?3 AND state = 'pending'",
                        params![format!("reconciled anomaly: live ref is {live}"), now_ms(), op_id],
                    )?;
                    Ok(())
                })?;
            }
            handled += 1;
        }
        Ok(handled)
    }

    // -----------------------------------------------------------------------
    // Unified Build Jobs (Trials & Worker Protocol)
    // -----------------------------------------------------------------------

    pub async fn create_trial(
        &self,
        actor: &Principal,
        role: RepoRole,
        repo: &Repo,
        req: CreateTrialRequest,
    ) -> AppResult<Job> {
        if req.profile.trim().is_empty() || req.profile.len() > 64 {
            return Err(AppError::invalid("profile must be 1..=64 characters"));
        }

        // Enforce mutually exclusive single-variant vs multi-variant input.
        let variant_inputs: Vec<TrialVariantInput> = match (req.commit_oid, req.variants) {
            (Some(_), Some(_)) => {
                return Err(AppError::invalid(
                    "specify either commit_oid or variants, not both",
                ));
            }
            (None, None) => {
                return Err(AppError::invalid(
                    "must specify either commit_oid or variants",
                ));
            }
            (Some(commit_oid), None) => vec![TrialVariantInput {
                name: "default".to_string(),
                commit_oid,
                expect_fail: req.expect_fail,
            }],
            (None, Some(variants)) => {
                if !req.expect_fail.is_empty() {
                    return Err(AppError::invalid(
                        "top-level expect_fail cannot be combined with variants; set expect_fail per variant",
                    ));
                }
                variants
            }
        };

        if variant_inputs.is_empty()
            || variant_inputs.len() > repo.config.max_variants_per_trial as usize
        {
            return Err(AppError::invalid(format!(
                "variants count must be 1..={}",
                repo.config.max_variants_per_trial
            )));
        }

        let mut seen_names = HashSet::new();
        for v in &variant_inputs {
            if v.name.trim().is_empty() || v.name.len() > 64 {
                return Err(AppError::invalid("variant name must be 1..=64 characters"));
            }
            if !seen_names.insert(v.name.as_str()) {
                return Err(AppError::invalid(format!(
                    "duplicate variant name '{}'",
                    v.name
                )));
            }
            validate_oid(&v.commit_oid).map_err(AppError::invalid)?;
        }

        let priority = if role.is_admin() {
            req.priority
        } else {
            req.priority.clamp(-100, repo.config.max_non_admin_trial_priority)
        };

        let base_ref_name = req
            .base_ref
            .unwrap_or_else(|| repo.default_branch.clone());
        let repo_path = self.repo_path(&repo.org, &repo.name);
        let base_oid = if validate_oid(&base_ref_name).is_ok() {
            git::resolve_commit(&repo_path, &base_ref_name, self.config.git_timeout_secs).await?
        } else {
            validate_branch_name(&base_ref_name).map_err(AppError::invalid)?;
            git::resolve_ref(
                &repo_path,
                &format!("refs/heads/{base_ref_name}"),
                self.config.git_timeout_secs,
            )
            .await?
            .ok_or_else(|| {
                AppError::invalid(format!("base_ref '{base_ref_name}' does not exist"))
            })?
        };

        // Validate every variant commit exists as a Git commit & compute changed_files.
        let mut computed_changes = Vec::with_capacity(variant_inputs.len());
        for v in &variant_inputs {
            git::resolve_commit(&repo_path, &v.commit_oid, self.config.git_timeout_secs).await?;
            let cf = git::changed_files(
                &repo_path,
                &base_oid,
                &v.commit_oid,
                repo.config.changed_files_limit,
                self.config.git_timeout_secs,
            )
            .await?;
            computed_changes.push(cf);
        }

        let head_oid = variant_inputs[0].commit_oid.clone();
        let meta_val = req.meta.unwrap_or_else(|| json!({}));
        let meta_json = serde_json::to_string(&meta_val)?;
        let now = now_ms();

        // Step 1: Reserve job row as `pending_ref` inside BEGIN IMMEDIATE (enforcing per-agent quota + supersede).
        let job_id = self.db.with_immediate_tx(|tx| {
            // Supersede prior queued/pending_ref/running trials with same key for this agent.
            // Note: queued/pending_ref -> cancelled immediately; running -> cancelling (STILL counts until stopped!).
            if let Some(ref skey) = req.supersede_key {
                let mut q_stmt = tx.prepare(
                    "SELECT id FROM jobs
                     WHERE repo_id = ?1 AND requested_by = ?2 AND supersede_key = ?3
                       AND state IN ('queued', 'pending_ref')",
                )?;
                let cancelled_ids: Vec<i64> = q_stmt
                    .query_map(params![repo.id, actor.id, skey], |r| r.get(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                drop(q_stmt);

                for cid in cancelled_ids {
                    tx.execute(
                        "UPDATE jobs SET state = 'cancelled', finished_at = ?1 WHERE id = ?2",
                        params![now, cid],
                    )?;
                    insert_event_tx(
                        tx,
                        Some(repo.id),
                        Some(actor.id),
                        "job.finished",
                        "job",
                        &cid.to_string(),
                        &json!({ "job_id": cid, "state": "cancelled", "reason": "superseded" }),
                    )?;
                }

                let mut r_stmt = tx.prepare(
                    "SELECT id FROM jobs
                     WHERE repo_id = ?1 AND requested_by = ?2 AND supersede_key = ?3 AND state = 'running'",
                )?;
                let cancelling_ids: Vec<i64> = r_stmt
                    .query_map(params![repo.id, actor.id, skey], |r| r.get(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                drop(r_stmt);

                for cid in cancelling_ids {
                    tx.execute(
                        "UPDATE jobs SET state = 'cancelling' WHERE id = ?1",
                        params![cid],
                    )?;
                    insert_event_tx(
                        tx,
                        Some(repo.id),
                        Some(actor.id),
                        "job.cancel_requested",
                        "job",
                        &cid.to_string(),
                        &json!({ "job_id": cid, "reason": "superseded" }),
                    )?;
                }
            }

            let active_count: u32 = tx.query_row(
                "SELECT COUNT(*) FROM jobs
                 WHERE repo_id = ?1 AND kind = 'trial' AND requested_by = ?2
                   AND state IN ('pending_ref', 'queued', 'running', 'cancelling')",
                params![repo.id, actor.id],
                |r| r.get(0),
            )?;
            if active_count >= repo.config.max_active_trials_per_agent {
                return Err(AppError::quota(format!(
                    "agent '{}' has {active_count} active trials (limit {})",
                    actor.name, repo.config.max_active_trials_per_agent
                )));
            }

            tx.execute(
                "INSERT INTO jobs
                 (repo_id, kind, requested_by, pr_id, priority, profile, base_oid, head_oid,
                  variants_json, supersede_key, state, attempt, max_attempts, meta_json, created_at)
                 VALUES (?1, 'trial', ?2, NULL, ?3, ?4, ?5, ?6, '[]', ?7, 'pending_ref', 0, ?8, ?9, ?10)",
                params![
                    repo.id,
                    actor.id,
                    priority,
                    req.profile,
                    base_oid,
                    head_oid,
                    req.supersede_key,
                    repo.config.default_max_attempts,
                    meta_json,
                    now
                ],
            )?;
            Ok(tx.last_insert_rowid())
        })?;

        // Step 2: Pin `refs/trials/<job_id>/v<idx>` atomically under RepoCoordinator.
        let mut variants = Vec::with_capacity(variant_inputs.len());
        let mut ref_updates = Vec::with_capacity(variant_inputs.len());
        for ((idx, v), cf) in variant_inputs
            .into_iter()
            .enumerate()
            .zip(computed_changes)
        {
            let target_ref = format!("refs/trials/{job_id}/v{idx}");
            ref_updates.push(RefUpdate {
                ref_name: target_ref.clone(),
                old_oid: ZERO_OID.to_string(),
                new_oid: v.commit_oid.clone(),
            });
            variants.push(JobVariant {
                index: idx,
                name: v.name,
                commit_oid: v.commit_oid,
                target_ref,
                expect_fail: v.expect_fail,
                changed_files: cf,
            });
        }

        let pin_res = {
            let _guard = self.coordinator.lock_repo(repo.id).await;
            git::update_refs_atomic(&repo_path, &ref_updates, self.config.git_timeout_secs).await
        };

        if let Err(e) = pin_res {
            let _ = self.db.with_immediate_tx(|tx| {
                tx.execute(
                    "UPDATE jobs SET state = 'cancelled', finished_at = ?1 WHERE id = ?2",
                    params![now_ms(), job_id],
                )?;
                Ok(())
            });
            return Err(e);
        }

        // Step 3: Transition `pending_ref -> queued` and emit `job.created` only if still `pending_ref`.
        let variants_json = serde_json::to_string(&variants)?;
        let transitioned = self.db.with_immediate_tx(|tx| {
            let updated = tx.execute(
                "UPDATE jobs SET state = 'queued', variants_json = ?1 WHERE id = ?2 AND state = 'pending_ref'",
                params![variants_json, job_id],
            )?;
            if updated == 1 {
                insert_event_tx(
                    tx,
                    Some(repo.id),
                    Some(actor.id),
                    "job.created",
                    "job",
                    &job_id.to_string(),
                    &json!({
                        "job_id": job_id,
                        "kind": "trial",
                        "profile": req.profile,
                        "priority": priority,
                        "variant_count": variants.len(),
                    }),
                )?;
            }
            Ok(updated == 1)
        })?;

        if !transitioned {
            // Job was cancelled/superseded while refs were being pinned; clean up pinned refs.
            let _ = self.cleanup_trial_refs(repo, job_id).await;
            return Err(AppError::conflict("trial was cancelled during creation"));
        }

        self.notify_events();
        self.get_job(job_id)
    }

    pub fn get_job(&self, job_id: i64) -> AppResult<Job> {
        self.db.with_conn(|conn| {
            let job = conn
                .query_row(
                    "SELECT j.id, j.repo_id, o.slug || '/' || r.name, j.kind, p.name, j.pr_id,
                            j.priority, j.profile, j.base_oid, j.head_oid, j.variants_json,
                            j.supersede_key, j.state, j.worker_id, j.lease_expires_at,
                            j.attempt, j.max_attempts, j.result_json, j.meta_json,
                            j.created_at, j.started_at, j.finished_at
                     FROM jobs j
                     JOIN repos r ON r.id = j.repo_id
                     JOIN orgs o ON o.id = r.org_id
                     JOIN principals p ON p.id = j.requested_by
                     WHERE j.id = ?1",
                    params![job_id],
                    row_to_job,
                )
                .optional()?;
            let mut job = job.ok_or_else(|| AppError::not_found(format!("job #{job_id} not found")))?;
            if job.state == JobState::Queued {
                let builders = crate::tokens::builders_for(conn, job.repo_id, job.kind)?;
                job.no_builder = builders != Builders::There;
                job.builders_paused = builders == Builders::Paused;
            }
            Ok(job)
        })
    }

    pub fn list_jobs(
        &self,
        repo_id: i64,
        kind: Option<JobKind>,
        state: Option<JobState>,
        commit: Option<&str>,
        limit: u32,
    ) -> AppResult<Vec<Job>> {
        let cap = limit.clamp(1, 200) as i64;
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT j.id, j.repo_id, o.slug || '/' || r.name, j.kind, p.name, j.pr_id,
                        j.priority, j.profile, j.base_oid, j.head_oid, j.variants_json,
                        j.supersede_key, j.state, j.worker_id, j.lease_expires_at,
                        j.attempt, j.max_attempts, j.result_json, j.meta_json,
                        j.created_at, j.started_at, j.finished_at
                 FROM jobs j
                 JOIN repos r ON r.id = j.repo_id
                 JOIN orgs o ON o.id = r.org_id
                 JOIN principals p ON p.id = j.requested_by
                 WHERE j.repo_id = ?1
                   AND (?2 IS NULL OR j.kind = ?2)
                   AND (?3 IS NULL OR j.state = ?3)
                   AND (?5 IS NULL OR substr(j.head_oid, 1, length(?5)) = ?5)
                 ORDER BY j.id DESC
                 LIMIT ?4",
            )?;
            let kind_s = kind.map(|k| k.as_str());
            let state_s = state.map(|s| s.as_str());
            let rows = stmt.query_map(params![repo_id, kind_s, state_s, cap, commit], row_to_job)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    pub fn cancel_job(&self, actor: &Principal, role: RepoRole, job_id: i64) -> AppResult<Job> {
        let job = self.get_job(job_id)?;
        if job.requested_by != actor.name && !role.is_admin() {
            return Err(AppError::forbidden(
                "only the job requester or a repo admin may cancel this job",
            ));
        }

        let now = now_ms();
        self.db.with_immediate_tx(|tx| {
            let cur_state: String = tx.query_row(
                "SELECT state FROM jobs WHERE id = ?1",
                params![job_id],
                |r| r.get(0),
            )?;
            match cur_state.as_str() {
                "queued" | "pending_ref" => {
                    tx.execute(
                        "UPDATE jobs SET state = 'cancelled', finished_at = ?1 WHERE id = ?2",
                        params![now, job_id],
                    )?;
                    insert_event_tx(
                        tx,
                        Some(job.repo_id),
                        Some(actor.id),
                        "job.finished",
                        "job",
                        &job_id.to_string(),
                        &json!({ "job_id": job_id, "state": "cancelled" }),
                    )?;
                }
                "running" => {
                    tx.execute(
                        "UPDATE jobs SET state = 'cancelling' WHERE id = ?1",
                        params![job_id],
                    )?;
                    insert_event_tx(
                        tx,
                        Some(job.repo_id),
                        Some(actor.id),
                        "job.cancel_requested",
                        "job",
                        &job_id.to_string(),
                        &json!({ "job_id": job_id }),
                    )?;
                }
                "cancelling" | "cancelled" => {}
                other => {
                    return Err(AppError::conflict(format!(
                        "cannot cancel job in terminal state '{other}'"
                    )));
                }
            }
            Ok(())
        })?;

        self.notify_events();
        self.get_job(job_id)
    }

    pub fn claim_job(
        &self,
        auth: &AuthContext,
        req: ClaimJobRequest,
    ) -> AppResult<Option<ClaimedJob>> {
        auth.require_scope(TokenScope::CiWorker)?;
        if req.worker_id.trim().is_empty() || req.worker_id.len() > 128 {
            return Err(AppError::invalid("worker_id must be 1..=128 characters"));
        }

        let target_repo_id = if let Some(ref slug) = req.repo {
            let (org, name) = parse_repo_slug(slug).map_err(AppError::invalid)?;
            let repo = self.get_repo(&org, &name)?;
            self.require_repo_access(auth, repo.id, TokenScope::CiWorker, RepoRole::can_work_ci)?;
            Some(repo.id)
        } else {
            None
        };

        // What the caller asks for can only narrow what its token allows.
        let allowed_kinds: HashSet<&str> = auth
            .kinds
            .iter()
            .filter(|k| req.kinds.as_ref().is_none_or(|asked| asked.contains(k)))
            .map(|k| k.as_str())
            .collect();
        let allowed_profiles: Option<HashSet<String>> = req
            .profiles
            .as_ref()
            .map(|ps| ps.iter().cloned().collect());

        let now = now_ms();
        let lease_token = random_hex(32);

        let claimed_id: Option<(i64, i64)> = self.db.with_immediate_tx(|tx| {
            // Filter kind/profile in SQL and paginate so saturated trial repos never starve later jobs.
            let mut offset: i64 = 0;
            // Asked here, so that nothing is claimed after the answer to the pause.
            if crate::tokens::is_paused(tx, auth.principal.id)? {
                return Ok(None);
            }
            loop {
                let mut stmt = tx.prepare(
                    "SELECT j.id, j.repo_id, j.kind, j.profile, r.config_json
                     FROM jobs j
                     JOIN repos r ON r.id = j.repo_id
                     LEFT JOIN repo_memberships m
                       ON m.repo_id = j.repo_id AND m.principal_id = ?1
                     WHERE j.state = 'queued'
                       AND (?2 IS NULL OR j.repo_id = ?2)
                       AND (?3 = 1 OR m.role IN ('ci_worker', 'admin'))
                     ORDER BY
                       CASE j.kind WHEN 'queue_stage' THEN 0 WHEN 'pr_check' THEN 1 ELSE 2 END ASC,
                       j.priority DESC,
                       j.created_at ASC,
                       j.id ASC
                     LIMIT 64 OFFSET ?4",
                )?;

                let candidates: Vec<(i64, i64, String, String, String)> = stmt
                    .query_map(
                        params![
                            auth.principal.id,
                            target_repo_id,
                            i64::from(auth.principal.is_admin),
                            offset
                        ],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                    )?
                    .collect::<Result<Vec<_>, _>>()?;
                drop(stmt);

                if candidates.is_empty() {
                    return Ok(None);
                }
                let batch_len = candidates.len();

                for (job_id, repo_id, kind_s, profile, config_json) in candidates {
                    if !allowed_kinds.contains(kind_s.as_str()) {
                        continue;
                    }
                    if let Some(ref ps) = allowed_profiles {
                        if !ps.contains(&profile) {
                            continue;
                        }
                    }
                    let cfg: RepoConfig = serde_json::from_str(&config_json)?;

                    // Reserved queue capacity: trials may never exceed `max_concurrent_trials`
                    // (counting BOTH `running` and `cancelling` so supersede spam cannot bypass).
                    if kind_s == "trial" {
                        let active_trials: u32 = tx.query_row(
                            "SELECT COUNT(*) FROM jobs
                             WHERE repo_id = ?1 AND kind = 'trial' AND state IN ('running', 'cancelling')",
                            params![repo_id],
                            |r| r.get(0),
                        )?;
                        if active_trials >= cfg.max_concurrent_trials {
                            continue;
                        }
                    }

                    let lease_expires_at =
                        now.saturating_add((cfg.lease_timeout_secs as i64).saturating_mul(1000));
                    let updated = tx.execute(
                        "UPDATE jobs
                         SET state = 'running', worker_id = ?1, lease_token = ?2,
                             lease_expires_at = ?3, attempt = attempt + 1,
                             started_at = COALESCE(started_at, ?4)
                         WHERE id = ?5 AND state = 'queued'",
                        params![req.worker_id, lease_token, lease_expires_at, now, job_id],
                    )?;
                    if updated == 1 {
                        insert_event_tx(
                            tx,
                            Some(repo_id),
                            Some(auth.principal.id),
                            "job.claimed",
                            "job",
                            &job_id.to_string(),
                            &json!({
                                "job_id": job_id,
                                "worker_id": req.worker_id,
                                "lease_expires_at": lease_expires_at,
                            }),
                        )?;
                        return Ok(Some((job_id, lease_expires_at)));
                    }
                }

                if batch_len < 64 {
                    return Ok(None);
                }
                offset += 64;
            }
        })?;

        match claimed_id {
            Some((job_id, lease_expires_at)) => {
                self.notify_events();
                let job = self.get_job(job_id)?;
                Ok(Some(ClaimedJob {
                    job,
                    lease_token,
                    lease_expires_at,
                }))
            }
            None => Ok(None),
        }
    }

    pub fn heartbeat_job(
        &self,
        auth: &AuthContext,
        job_id: i64,
        req: HeartbeatRequest,
    ) -> AppResult<HeartbeatResponse> {
        auth.require_scope(TokenScope::CiWorker)?;
        let job = self.get_job(job_id)?;
        self.require_repo_access(auth, job.repo_id, TokenScope::CiWorker, RepoRole::can_work_ci)?;
        let repo = self.get_repo_by_id(job.repo_id)?;
        let now = now_ms();
        let new_expiry = now.saturating_add((repo.config.lease_timeout_secs as i64).saturating_mul(1000));

        self.db.with_immediate_tx(|tx| {
            let row: Option<(String,)> = tx
                .query_row(
                    "SELECT state FROM jobs
                     WHERE id = ?1 AND worker_id = ?2 AND lease_token = ?3
                       AND state IN ('running', 'cancelling')",
                    params![job_id, req.worker_id, req.lease_token],
                    |r| Ok((r.get(0)?,)),
                )
                .optional()?;
            let Some((state_s,)) = row else {
                return Err(AppError::conflict(
                    "invalid lease_token, worker_id, or job is no longer running",
                ));
            };
            tx.execute(
                "UPDATE jobs SET lease_expires_at = ?1 WHERE id = ?2",
                params![new_expiry, job_id],
            )?;
            Ok(HeartbeatResponse {
                cancelled: state_s == "cancelling",
                lease_expires_at: new_expiry,
            })
        })
    }

    /// A verdict counts only for the commit and tree the job asked for.
    async fn check_built(&self, job: &Job, req: &ReportJobRequest) -> AppResult<()> {
        let repo = self.get_repo_by_id(job.repo_id)?;
        let repo_path = self.repo_path(&repo.org, &repo.name);
        for rep in &req.variant_results {
            let Some(v) = job.variants.iter().find(|v| v.index == rep.index) else {
                continue;
            };
            if rep.infra_error {
                continue; // no word about any commit; maybe there was none to be had
            }
            let tree =
                crate::merge::rev_tree(&repo_path, &v.commit_oid, self.config.git_timeout_secs).await?;
            if rep.commit_oid != v.commit_oid || rep.tree_oid != tree {
                return Err(AppError::invalid(format!(
                    "the verdict is about commit {} with tree {}, the job asked for {} with {tree}",
                    rep.commit_oid, rep.tree_oid, v.commit_oid
                )));
            }
        }
        Ok(())
    }

    pub async fn report_job(
        &self,
        auth: &AuthContext,
        job_id: i64,
        req: ReportJobRequest,
    ) -> AppResult<Job> {
        auth.require_scope(TokenScope::CiWorker)?;
        let job = self.get_job(job_id)?;
        self.require_repo_access(auth, job.repo_id, TokenScope::CiWorker, RepoRole::can_work_ci)?;
        self.check_built(&job, &req).await?;
        let max_faults = self.get_repo_by_id(job.repo_id)?.config.max_runner_faults;
        let now = now_ms();

        self.db.with_immediate_tx(|tx| {
            let row: Option<(String, u32, u32)> = tx
                .query_row(
                    "SELECT state, attempt, max_attempts FROM jobs
                     WHERE id = ?1 AND worker_id = ?2 AND lease_token = ?3
                       AND state IN ('running', 'cancelling')",
                    params![job_id, req.worker_id, req.lease_token],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let Some((state_s, attempt, max_attempts)) = row else {
                return Err(AppError::conflict(
                    "invalid lease_token, worker_id, or job is not actively leased",
                ));
            };

            if state_s == "cancelling" || req.outcome == WorkerOutcome::Cancelled {
                tx.execute(
                    "UPDATE jobs
                     SET state = 'cancelled', worker_id = NULL, lease_token = NULL,
                         lease_expires_at = NULL, finished_at = ?1
                     WHERE id = ?2",
                    params![now, job_id],
                )?;
                insert_event_tx(
                    tx,
                    Some(job.repo_id),
                    Some(auth.principal.id),
                    "job.finished",
                    "job",
                    &job_id.to_string(),
                    &json!({ "job_id": job_id, "state": "cancelled" }),
                )?;
                return Ok(());
            }

            // Evaluate variants authoritatively.
            let mut evaluated = Vec::with_capacity(job.variants.len());
            let mut any_infra = req.outcome == WorkerOutcome::InfraError;

            if req.outcome == WorkerOutcome::Completed {
                if req.variant_results.len() != job.variants.len() {
                    return Err(AppError::invalid(format!(
                        "expected {} variant_results, got {}",
                        job.variants.len(),
                        req.variant_results.len()
                    )));
                }
                for v in &job.variants {
                    let rep = req
                        .variant_results
                        .iter()
                        .find(|r| r.index == v.index)
                        .ok_or_else(|| {
                            AppError::invalid(format!("missing report for variant index {}", v.index))
                        })?;
                    let ev = evaluate_variant(v, rep);
                    if ev.infra_error {
                        any_infra = true;
                    }
                    evaluated.push(ev);
                }
            } else if !req.variant_results.is_empty() {
                // Preserve any partial diagnostics supplied alongside InfraError.
                for rep in &req.variant_results {
                    if let Some(v) = job.variants.iter().find(|v| v.index == rep.index) {
                        evaluated.push(evaluate_variant(v, rep));
                    }
                }
            }

            let first_error = req
                .first_error
                .clone()
                .or_else(|| evaluated.iter().find_map(|e| e.first_error.clone()))
                .or_else(|| evaluated.iter().find_map(|e| e.failure_reason.clone()));
            let result_obj = JobResult {
                summary: req.summary.clone(),
                first_error: first_error.clone(),
                variant_results: evaluated,
            };
            let result_json = serde_json::to_string(&result_obj)?;

            if any_infra {
                return no_verdict_tx(
                    tx,
                    (job.repo_id, job_id, Some(auth.principal.id)),
                    (attempt, max_attempts),
                    (req.outcome == WorkerOutcome::InfraError).then_some(max_faults),
                    "infra_error",
                    result_obj,
                );
            }

            let all_passed = !result_obj.variant_results.is_empty()
                && result_obj.variant_results.iter().all(|v| v.passed);
            let final_state = if all_passed { "passed" } else { "failed" };

            tx.execute(
                "UPDATE jobs
                 SET state = ?1, worker_id = NULL, lease_token = NULL,
                     lease_expires_at = NULL, result_json = ?2, finished_at = ?3
                 WHERE id = ?4",
                params![final_state, result_json, now, job_id],
            )?;
            insert_event_tx(
                tx,
                Some(job.repo_id),
                Some(auth.principal.id),
                "job.finished",
                "job",
                &job_id.to_string(),
                &json!({
                    "job_id": job_id,
                    "state": final_state,
                    "first_error": first_error,
                }),
            )?;
            Ok(())
        })?;

        if let Some(log) = &req.log {
            let path = self.config.job_log_path(job_id);
            if let Err(e) = write_job_log(&path, log) {
                tracing::warn!(job_id, "job log not kept: {e}");
            }
        }
        self.notify_events();
        self.get_job(job_id)
    }

    // -----------------------------------------------------------------------
    // Events (SQLite tailing with strict repo authz)
    // -----------------------------------------------------------------------

    /// The number of the newest event of the server. One that was deleted with its repository counts too.
    pub(crate) fn newest_event(&self) -> AppResult<i64> {
        self.db.with_conn(|conn| {
            let seq = conn.query_row("SELECT seq FROM sqlite_sequence WHERE name = 'events'", [], |r| r.get(0)).optional()?;
            Ok(seq.unwrap_or(0))
        })
    }

    pub(crate) fn event_time(&self, seq: i64) -> AppResult<Option<i64>> {
        self.db.with_conn(|conn| {
            Ok(conn.query_row("SELECT created_at FROM events WHERE seq = ?1", [seq], |r| r.get(0)).optional()?)
        })
    }

    pub fn list_events(
        &self,
        auth: &AuthContext,
        since: i64,
        repo_id_filter: Option<i64>,
        limit: u32,
    ) -> AppResult<Vec<Event>> {
        let cap = limit.clamp(1, 500) as i64;
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT e.seq, e.repo_id,
                        CASE WHEN r.id IS NOT NULL THEN o.slug || '/' || r.name ELSE NULL END,
                        p.name, e.event_type, e.entity_type, e.entity_id, e.payload_json, e.created_at
                 FROM events e
                 LEFT JOIN repos r ON r.id = e.repo_id
                 LEFT JOIN orgs o ON o.id = r.org_id
                 LEFT JOIN principals p ON p.id = e.actor_id
                 LEFT JOIN repo_memberships m ON m.repo_id = e.repo_id AND m.principal_id = ?1
                 WHERE e.seq > ?2
                   AND (?3 IS NULL OR e.repo_id = ?3)
                   AND (?4 = 1 OR (e.repo_id IS NOT NULL AND m.principal_id IS NOT NULL))
                 ORDER BY e.seq ASC
                 LIMIT ?5",
            )?;
            let rows = stmt.query_map(
                params![
                    auth.principal.id,
                    since,
                    repo_id_filter,
                    i64::from(auth.principal.is_admin),
                    cap
                ],
                |r| {
                    let payload_str: String = r.get(7)?;
                    let payload: Value =
                        serde_json::from_str(&payload_str).unwrap_or(Value::Null);
                    Ok(Event {
                        seq: r.get(0)?,
                        repo_id: r.get(1)?,
                        repo: r.get(2)?,
                        actor: r.get(3)?,
                        event_type: r.get(4)?,
                        entity_type: r.get(5)?,
                        entity_id: r.get(6)?,
                        payload,
                        created_at: r.get(8)?,
                    })
                },
            )?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    // -----------------------------------------------------------------------
    // Startup Recovery & Periodic Reconciler
    // -----------------------------------------------------------------------

    pub async fn startup_recovery(&self) -> AppResult<()> {
        let removed_locks = git::reap_stale_locks(&self.config.repos_dir())?;
        if removed_locks > 0 {
            tracing::warn!(removed_locks, "reaped stale git lock files at startup");
        }
        for repo in self.list_all_repos()? {
            // A repository that cannot be cleaned is no reason to keep the others away from their users.
            match git::remove_leftover_objects(&self.repo_path(&repo.org, &repo.name)) {
                Ok(0) => {}
                Ok(removed) => tracing::warn!(repo = repo.name, removed, "removed what killed git processes left"),
                Err(e) => tracing::warn!(repo = repo.name, "leftovers of killed git processes stay: {e}"),
            }
            let path = self.repo_path(&repo.org, &repo.name);
            if let Err(e) = git::configure_bare_repo(&path, self.config.max_push_bytes, self.config.git_timeout_secs).await {
                tracing::warn!("the git settings of the repository '{}/{}' cannot be written: {e}", repo.org, repo.name);
            }
        }

        // CRITICAL: Reconcile pending `ref_ops` BEFORE closing leftover `in_progress` idempotency keys
        // so crash-recovered `branch land` ops preserve their cached idempotency replay!
        self.reconcile_pending_ref_ops().await?;

        // A call is done in one transaction and answered in another. Whether one that has no answer was done,
        // nobody knows, so its key does not do it again.
        let unknown = AppError::conflict(
            "the server ended before it answered this call, so it may have been done. Look whether what it makes or \
             changes is there; if not, repeat it with a new Idempotency-Key",
        );
        let body = serde_json::to_string(&unknown.envelope())?;
        self.db.with_immediate_tx(|tx| {
            tx.execute(
                "UPDATE idempotency_keys SET state = 'completed', status_code = ?1, response_body = ?2 WHERE state = 'in_progress'",
                params![unknown.code.http_status(), body],
            )?;
            Ok(())
        })?;

        // Abort any jobs stuck in `pending_ref` from a crash during trial ref creation.
        self.reap_pending_ref_jobs(0).await?;

        self.carry_over_cut_off_approvals().await?;

        self.run_reconcile_pass().await
    }

    async fn reap_pending_ref_jobs(&self, min_age_ms: i64) -> AppResult<()> {
        let cutoff = now_ms().saturating_sub(min_age_ms);
        let orphan_jobs: Vec<(i64, i64)> = self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, repo_id FROM jobs WHERE state = 'pending_ref' AND created_at <= ?1",
            )?;
            let rows = stmt.query_map(params![cutoff], |r| Ok((r.get(0)?, r.get(1)?)))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })?;
        for (job_id, repo_id) in orphan_jobs {
            if let Ok(repo) = self.get_repo_by_id(repo_id) {
                let _ = self.cleanup_trial_refs(&repo, job_id).await;
            }
            let _ = self.db.with_immediate_tx(|tx| {
                tx.execute(
                    "UPDATE jobs SET state = 'cancelled', finished_at = ?1
                     WHERE id = ?2 AND state = 'pending_ref'",
                    params![now_ms(), job_id],
                )?;
                Ok(())
            });
        }
        Ok(())
    }

    pub async fn advance_all_queues(&self) -> AppResult<()> {
        for repo in self.list_all_repos()? {
            for branch in repo.protected_branches() {
                if let Err(e) = self.advance_queue(&repo, branch).await {
                    tracing::warn!(repo = format!("{}/{}", repo.org, repo.name), branch, "queue pass failed: {e}");
                }
            }
        }
        Ok(())
    }

    pub async fn run_reconcile_pass(&self) -> AppResult<()> {
        // 1. Reconcile any pending `ref_ops`.
        self.reconcile_pending_ref_ops().await?;

        // 2. Reap aged `pending_ref` jobs (guards against disconnected HTTP clients leaking quota).
        let stale_ms = (self.config.git_timeout_secs as i64)
            .saturating_mul(2)
            .saturating_mul(1000)
            .max(120_000);
        let _ = self.reap_pending_ref_jobs(stale_ms).await;

        // 3. Expire timed-out job leases.
        let expired_events = self.expire_job_leases()?;
        if expired_events > 0 {
            self.notify_events();
        }

        self.look_at_claims()?;

        // 4. Reconcile open PRs & advance merge queues across all repos & prune old finished trial refs.
        let repos = self.list_all_repos()?;
        for repo in repos {
            if let Err(e) = self.reconcile_repo_prs(&repo, None).await {
                tracing::warn!(repo = format!("{}/{}", repo.org, repo.name), "PR reconcile error: {e}");
            }
            if let Err(e) = self.prune_expired_trial_refs(&repo).await {
                tracing::warn!(repo = format!("{}/{}", repo.org, repo.name), "trial ref prune error: {e}");
            }
        }

        self.advance_all_queues().await?;

        // 5. Prune expired idempotency keys.
        let _ = self.db.with_immediate_tx(|tx| {
            tx.execute(
                "DELETE FROM idempotency_keys WHERE expires_at < ?1",
                params![now_ms()],
            )?;
            Ok(())
        });

        Ok(())
    }

    fn list_all_repos(&self) -> AppResult<Vec<Repo>> {
        self.list_all_repos_public()
    }

    pub fn expire_job_leases(&self) -> AppResult<usize> {
        let now = now_ms();
        self.db.with_immediate_tx(|tx| {
            let mut stmt = tx.prepare(
                "SELECT id, repo_id, state, attempt, max_attempts FROM jobs
                 WHERE state IN ('running', 'cancelling') AND lease_expires_at < ?1",
            )?;
            let expired: Vec<(i64, i64, String, u32, u32)> = stmt
                .query_map(params![now], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            drop(stmt);

            let count = expired.len();
            for (job_id, repo_id, state_s, attempt, max_attempts) in expired {
                if state_s == "cancelling" {
                    tx.execute(
                        "UPDATE jobs SET state = 'cancelled', worker_id = NULL, lease_token = NULL,
                                         lease_expires_at = NULL, finished_at = ?1
                         WHERE id = ?2",
                        params![now, job_id],
                    )?;
                    insert_event_tx(
                        tx,
                        Some(repo_id),
                        None,
                        "job.finished",
                        "job",
                        &job_id.to_string(),
                        &json!({ "job_id": job_id, "state": "cancelled", "reason": "lease_expired" }),
                    )?;
                } else {
                    let result = JobResult {
                        summary: None,
                        first_error: Some("the runner was lost".to_string()),
                        variant_results: Vec::new(),
                    };
                    no_verdict_tx(
                        tx,
                        (repo_id, job_id, None),
                        (attempt, max_attempts),
                        None, // the build may have taken its machine down
                        "lease_expired",
                        result,
                    )?;
                }
            }
            Ok(count)
        })
    }

    async fn cleanup_trial_refs(&self, repo: &Repo, job_id: i64) -> AppResult<()> {
        let _guard = self.coordinator.lock_repo(repo.id).await;
        let repo_path = self.repo_path(&repo.org, &repo.name);
        let prefix = format!("refs/trials/{job_id}/");
        let refs = git::list_refs(&repo_path, &prefix, self.config.git_timeout_secs).await?;
        if refs.is_empty() {
            return Ok(());
        }
        let deletes: Vec<RefUpdate> = refs
            .into_iter()
            .map(|(ref_name, old_oid)| RefUpdate {
                ref_name,
                old_oid,
                new_oid: ZERO_OID.to_string(),
            })
            .collect();
        git::update_refs_atomic(&repo_path, &deletes, self.config.git_timeout_secs).await
    }

    async fn prune_expired_trial_refs(&self, repo: &Repo) -> AppResult<()> {
        let cutoff = now_ms()
            .saturating_sub((repo.config.trial_ref_retention_secs as i64).saturating_mul(1000));
        let job_ids: Vec<i64> = self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id FROM jobs
                 WHERE repo_id = ?1 AND kind = 'trial'
                   AND state IN ('passed', 'failed', 'infra_error', 'cancelled')
                   AND refs_cleaned_at IS NULL
                   AND finished_at IS NOT NULL AND finished_at < ?2
                 LIMIT 100",
            )?;
            let rows = stmt.query_map(params![repo.id, cutoff], |r| r.get(0))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })?;

        for job_id in job_ids {
            self.cleanup_trial_refs(repo, job_id).await?;
            self.db.with_immediate_tx(|tx| {
                tx.execute(
                    "UPDATE jobs SET refs_cleaned_at = ?1 WHERE id = ?2",
                    params![now_ms(), job_id],
                )?;
                Ok(())
            })?;
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Idempotency Helpers
    // -----------------------------------------------------------------------

    pub fn begin_idempotency(
        &self,
        principal_id: i64,
        key: &str,
        method: &str,
        path_with_query: &str,
        request_hash: &str,
    ) -> AppResult<IdempotencyCheck> {
        if key.is_empty() || key.len() > 128 {
            return Err(AppError::invalid("Idempotency-Key must be 1..=128 characters"));
        }
        let now = now_ms();
        let expires_at =
            now.saturating_add((self.config.idempotency_ttl_secs as i64).saturating_mul(1000));

        self.db.with_immediate_tx(|tx| {
            let existing: Option<(String, String, String, String, Option<i64>, Option<String>, i64)> = tx
                .query_row(
                    "SELECT method, path_with_query, request_hash, state, status_code, response_body, expires_at
                     FROM idempotency_keys
                     WHERE principal_id = ?1 AND key = ?2",
                    params![principal_id, key],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                        ))
                    },
                )
                .optional()?;

            if let Some((m, p, h, st, status, body, exp)) = existing {
                if exp > now {
                    if m != method || p != path_with_query || h != request_hash {
                        return Err(AppError::new(
                            ErrorCode::IdempotencyKeyConflict,
                            "Idempotency-Key was already used with a different request",
                        ));
                    }
                    if st == "in_progress" {
                        return Err(AppError::new(
                            ErrorCode::IdempotencyInProgress,
                            "a request with this Idempotency-Key is currently in progress",
                        ));
                    }
                    return Ok(IdempotencyCheck::Replay {
                        status_code: status.unwrap_or(200) as u16,
                        response_body: body.unwrap_or_default(),
                    });
                } else {
                    tx.execute(
                        "DELETE FROM idempotency_keys WHERE principal_id = ?1 AND key = ?2",
                        params![principal_id, key],
                    )?;
                }
            }

            tx.execute(
                "INSERT INTO idempotency_keys
                 (principal_id, key, method, path_with_query, request_hash, state, created_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'in_progress', ?6, ?7)",
                params![principal_id, key, method, path_with_query, request_hash, now, expires_at],
            )?;
            Ok(IdempotencyCheck::Proceed)
        })
    }

    pub fn finish_idempotency(
        &self,
        principal_id: i64,
        key: &str,
        status_code: u16,
        response_body: &str,
    ) {
        let _ = self.db.with_immediate_tx(|tx| {
            if status_code >= 500 {
                tx.execute(
                    "DELETE FROM idempotency_keys WHERE principal_id = ?1 AND key = ?2 AND state = 'in_progress'",
                    params![principal_id, key],
                )?;
            } else {
                tx.execute(
                    "UPDATE idempotency_keys
                     SET state = 'completed', status_code = ?1, response_body = ?2
                     WHERE principal_id = ?3 AND key = ?4 AND state = 'in_progress'",
                    params![status_code as i64, response_body, principal_id, key],
                )?;
            }
            Ok(())
        });
    }

    /// Whose the refs are, and who pushed the commits: decided and recorded before any ref moves, all of it or nothing.
    /// A branch belongs to who pushed it first and stays theirs after its deletion; an admin may push to all of them.
    /// One that nobody pushed (the import brought it) and every tag is for admins only.
    pub async fn accept_push(&self, repo: &Repo, by: &str, updates: &[crate::hook::HookRefUpdate], commits: &[String]) -> AppResult<()> {
        let principal = self.get_principal_by_name(by)?;
        let role = self.effective_repo_role(&principal, repo.id)?;
        let admin = role.ok_or_else(|| AppError::forbidden("no access to repository"))?.is_admin();
        let mut branches = Vec::new();
        for u in updates {
            if u.ref_name.starts_with("refs/tags/") && !admin {
                return Err(AppError::forbidden(format!("'{}': only an admin may push or delete a tag", u.ref_name)));
            }
            if let Some(branch) = u.ref_name.strip_prefix("refs/heads/") {
                // Asked of the repository: the old value in the push is only what the client says.
                let there = git::list_refs(&self.repo_path(&repo.org, &repo.name), &u.ref_name, self.config.git_timeout_secs).await?;
                branches.push((branch, there.iter().any(|(name, _)| *name == u.ref_name)));
            }
        }
        self.db.with_immediate_tx(|tx| {
            for (branch, exists) in &branches {
                if !exists {
                    tx.execute("INSERT OR IGNORE INTO branch_owners (repo_id, branch, principal_id) VALUES (?1, ?2, ?3)", params![repo.id, branch, principal.id])?;
                }
                let owner: Option<String> = tx
                    .query_row(
                        "SELECT p.name FROM branch_owners b JOIN principals p ON p.id = b.principal_id WHERE b.repo_id = ?1 AND b.branch = ?2",
                        params![repo.id, branch],
                        |r| r.get(0),
                    )
                    .optional()?;
                if !admin && owner.as_deref() != Some(by) {
                    let whose = owner.unwrap_or_else(|| "the admins".into());
                    return Err(AppError::forbidden(format!("branch '{branch}' belongs to {whose}; push under another name")));
                }
            }
            let tips = updates.iter().map(|u| &u.new_oid).filter(|o| *o != ZERO_OID);
            for oid in tips.chain(commits) {
                tx.execute("INSERT OR IGNORE INTO pushes (repo_id, oid, principal_id) VALUES (?1, ?2, ?3)", params![repo.id, oid, principal.id])?;
            }
            Ok(())
        })
    }

    /// Gives a branch name to somebody else.
    pub fn set_branch_owner(&self, actor_id: i64, repo: &Repo, req: &SetBranchOwnerRequest) -> AppResult<()> {
        validate_branch_name(&req.branch).map_err(AppError::invalid)?;
        let target = self.get_principal_by_name(&req.principal)?;
        self.db.with_immediate_tx(|tx| {
            tx.execute(
                "INSERT INTO branch_owners (repo_id, branch, principal_id) VALUES (?1, ?2, ?3)
                 ON CONFLICT(repo_id, branch) DO UPDATE SET principal_id = excluded.principal_id",
                params![repo.id, req.branch, target.id],
            )?;
            insert_audit_tx(tx, Some(actor_id), "repo.branch_owner_set", "repo", &format!("{}/{}", repo.org, repo.name),
                &json!({ "branch": req.branch, "principal": target.name }))
        })
    }

    pub fn record_push_event(
        &self,
        repo_id: i64,
        actor_id: i64,
        updates: &[crate::hook::HookRefUpdate],
    ) -> AppResult<()> {
        // Filter out private per-principal `refs/staging/*` refs so other readers cannot see hidden OIDs.
        let public_updates: Vec<&crate::hook::HookRefUpdate> = updates
            .iter()
            .filter(|u| !u.ref_name.to_ascii_lowercase().starts_with("refs/staging/"))
            .collect();
        if public_updates.is_empty() {
            return Ok(());
        }
        self.db.with_immediate_tx(|tx: &Transaction<'_>| {
            insert_event_tx(
                tx,
                Some(repo_id),
                Some(actor_id),
                "push.received",
                "repo",
                &repo_id.to_string(),
                &json!({ "updates": public_updates }),
            )?;
            Ok(())
        })?;
        self.notify_events();
        Ok(())
    }
}

pub enum IdempotencyCheck {
    Proceed,
    Replay { status_code: u16, response_body: String },
}

fn merge_json_patch(target: &mut Value, patch: Value) {
    match (target, patch) {
        (Value::Object(dst), Value::Object(src)) => {
            for (k, v) in src {
                if v.is_null() {
                    dst.remove(&k);
                } else {
                    merge_json_patch(dst.entry(k).or_insert(Value::Null), v);
                }
            }
        }
        (slot, val) => *slot = val,
    }
}

/// A title becomes the first line of a commit.
fn validate_title(title: &str) -> AppResult<()> {
    if title.trim().is_empty() || title.len() > 256 || title.chars().any(char::is_control) {
        return Err(AppError::invalid("PR title must be 1..=256 characters on one line, without control characters"));
    }
    Ok(())
}

fn validate_repo_config(cfg: &RepoConfig) -> AppResult<()> {
    for b in &cfg.protected_branches {
        validate_branch_name(b).map_err(AppError::invalid)?;
    }
    if cfg.max_variants_per_trial == 0 || cfg.max_variants_per_trial > 128 {
        return Err(AppError::invalid("max_variants_per_trial must be 1..=128"));
    }
    if cfg.changed_files_limit == 0 || cfg.changed_files_limit > 10_000 {
        return Err(AppError::invalid("changed_files_limit must be 1..=10000"));
    }
    if cfg.lease_timeout_secs < 5 || cfg.lease_timeout_secs > 86_400 {
        return Err(AppError::invalid("lease_timeout_secs must be 5..=86400"));
    }
    if cfg.default_max_attempts == 0 || cfg.default_max_attempts > 10 {
        return Err(AppError::invalid("default_max_attempts must be 1..=10"));
    }
    if cfg.max_runner_faults == 0 || cfg.max_runner_faults > 1000 {
        return Err(AppError::invalid("max_runner_faults must be 1..=1000"));
    }
    if cfg.max_non_admin_trial_priority < -100 || cfg.max_non_admin_trial_priority > 1000 {
        return Err(AppError::invalid(
            "max_non_admin_trial_priority must be -100..=1000",
        ));
    }
    if cfg.queue.max_batch_size == 0 || cfg.queue.max_batch_size > 64 {
        return Err(AppError::invalid("queue.max_batch_size must be 1..=64"));
    }
    if cfg.queue.max_speculative_batches == 0 || cfg.queue.max_speculative_batches > 8 {
        return Err(AppError::invalid(
            "queue.max_speculative_batches must be 1..=8",
        ));
    }
    let named = |s: &str| !s.trim().is_empty() && s.len() <= 64;
    if !(1..=8).contains(&cfg.queue.stages.len()) || !cfg.queue.stages.iter().all(|s| named(&s.name) && named(&s.profile)) {
        return Err(AppError::invalid("queue.stages must be 1..=8 stages, name and profile of each 1..=64 chars"));
    }
    if cfg.queue.max_flaky_retries > 10 {
        return Err(AppError::invalid("queue.max_flaky_retries must be 0..=10"));
    }
    for r in &cfg.approval_rules {
        if r.path_glob.trim().is_empty() || r.path_glob.len() > 256 {
            return Err(AppError::invalid("approval_rule path_glob must be 1..=256 chars"));
        }
        if r.hand_edits_allowed.len() > 32 || r.hand_edits_allowed.iter().any(|g| g.trim().is_empty() || g.len() > 256) {
            return Err(AppError::invalid("approval_rule hand_edits_allowed must be at most 32 globs of 1..=256 chars"));
        }
    }
    for d in &cfg.merge_drivers {
        if d.path_glob.trim().is_empty() || d.path_glob.len() > 256 {
            return Err(AppError::invalid("merge_driver path_glob must be 1..=256 chars"));
        }
    }
    Ok(())
}

fn row_to_pr(r: &rusqlite::Row<'_>) -> rusqlite::Result<PullRequest> {
    let state_s: String = r.get(6)?;
    let strat_s: String = r.get(11)?;
    let meta_s: String = r.get(18)?;
    Ok(PullRequest {
        id: r.get(0)?,
        repo_id: r.get(1)?,
        number: r.get(2)?,
        author: r.get(3)?,
        title: r.get(4)?,
        body: r.get(5)?,
        state: PrState::parse(&state_s).unwrap_or(PrState::Open),
        base_branch: r.get(7)?,
        head_branch: r.get(8)?,
        base_oid: r.get(9)?,
        head_oid: r.get(10)?,
        merge_strategy: MergeStrategy::parse(&strat_s).unwrap_or_default(),
        depends_on_pr: r.get(12)?,
        parent_base_oid: r.get(13)?,
        restacked_oid: r.get(14)?,
        merged_commit_oid: r.get(15)?,
        merged_at: r.get(16)?,
        closed_at: r.get(17)?,
        meta: serde_json::from_str(&meta_s).unwrap_or_else(|_| json!({})),
        created_at: r.get(19)?,
        updated_at: r.get(20)?,
        changed_files: None,
    })
}

fn row_to_job(r: &rusqlite::Row<'_>) -> rusqlite::Result<Job> {
    let kind_s: String = r.get(3)?;
    let variants_s: String = r.get(10)?;
    let state_s: String = r.get(12)?;
    let result_s: Option<String> = r.get(17)?;
    let meta_s: String = r.get(18)?;
    Ok(Job {
        id: r.get(0)?,
        repo_id: r.get(1)?,
        repo: r.get(2)?,
        kind: JobKind::parse(&kind_s).unwrap_or(JobKind::Trial),
        requested_by: r.get(4)?,
        pr_id: r.get(5)?,
        priority: r.get(6)?,
        profile: r.get(7)?,
        base_oid: r.get(8)?,
        head_oid: r.get(9)?,
        variants: serde_json::from_str(&variants_s).unwrap_or_default(),
        supersede_key: r.get(11)?,
        state: JobState::parse(&state_s).unwrap_or(JobState::Queued),
        worker_id: r.get(13)?,
        lease_expires_at: r.get(14)?,
        attempt: r.get(15)?,
        max_attempts: r.get(16)?,
        result: result_s.and_then(|s| serde_json::from_str(&s).ok()),
        meta: serde_json::from_str(&meta_s).unwrap_or_else(|_| json!({})),
        created_at: r.get(19)?,
        started_at: r.get(20)?,
        finished_at: r.get(21)?,
        no_builder: false,
        builders_paused: false,
    })
}

/// An attempt that says nothing about the commit. The job waits for another runner; after its last attempt it is red, so
/// that no group waits for ever. If the runner says that the fault was its own, the attempt does not count, but the job
/// has met a fault, and `max_faults` of those end it too: it may be the commit that no runner has room for.
fn no_verdict_tx(
    tx: &rusqlite::Transaction<'_>,
    (repo_id, job_id, actor): (i64, i64, Option<i64>),
    (attempt, max_attempts): (u32, u32),
    max_faults: Option<u32>,
    reason: &str,
    mut result: JobResult,
) -> AppResult<()> {
    let (last, attempt, tried) = match max_faults {
        None => (attempt >= max_attempts, attempt, format!("{attempt} attempts")),
        Some(max) => {
            let count = "UPDATE jobs SET runner_faults = runner_faults + 1 WHERE id = ?1 RETURNING runner_faults";
            let faults: u32 = tx.query_row(count, [job_id], |r| r.get(0))?;
            (faults >= max, attempt.saturating_sub(1), format!("{faults} faults of runners"))
        }
    };
    if last {
        let error = result.first_error.as_deref().unwrap_or(reason);
        result.first_error = Some(format!("no verdict after {tried}: {error}"));
    }
    let state = if last { "failed" } else { "queued" };
    tx.execute(
        "UPDATE jobs SET state = ?1, worker_id = NULL, lease_token = NULL, lease_expires_at = NULL,
                         result_json = ?2, finished_at = ?3, attempt = ?5
         WHERE id = ?4",
        params![state, serde_json::to_string(&result)?, last.then(now_ms), job_id, attempt],
    )?;
    insert_event_tx(
        tx,
        Some(repo_id),
        actor,
        if last { "job.finished" } else { "job.requeued" },
        "job",
        &job_id.to_string(),
        &json!({
            "job_id": job_id, "state": state, "reason": reason, "attempt": attempt,
            "max_attempts": max_attempts, "first_error": result.first_error,
        }),
    )?;
    Ok(())
}
