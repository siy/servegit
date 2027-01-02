use crate::error::{AppError, AppResult};
use rand::RngCore;
use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior, params};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS orgs (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    slug        TEXT NOT NULL UNIQUE,
    created_at  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS principals (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    name        TEXT NOT NULL UNIQUE,
    kind        TEXT NOT NULL CHECK(kind IN ('user', 'agent', 'service')),
    is_admin    INTEGER NOT NULL DEFAULT 0 CHECK(is_admin IN (0, 1)),
    created_at  INTEGER NOT NULL,
    disabled_at INTEGER
);

CREATE TABLE IF NOT EXISTS ssh_keys (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    principal_id INTEGER NOT NULL REFERENCES principals(id) ON DELETE CASCADE,
    title        TEXT NOT NULL,
    key_type     TEXT NOT NULL,
    key_blob     TEXT NOT NULL UNIQUE,
    fingerprint  TEXT NOT NULL UNIQUE,
    created_at   INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS api_tokens (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    principal_id INTEGER NOT NULL REFERENCES principals(id) ON DELETE CASCADE,
    name         TEXT NOT NULL,
    token_hash   TEXT NOT NULL UNIQUE,
    scopes_json  TEXT NOT NULL,
    kinds_json   TEXT,
    expires_at   INTEGER,
    revoked_at   INTEGER,
    last_used_at INTEGER,
    created_at   INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS repos (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    org_id         INTEGER NOT NULL REFERENCES orgs(id),
    name           TEXT NOT NULL,
    default_branch TEXT NOT NULL DEFAULT 'main',
    config_json    TEXT NOT NULL,
    created_at     INTEGER NOT NULL,
    UNIQUE(org_id, name)
);

CREATE TABLE IF NOT EXISTS repo_memberships (
    repo_id      INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
    principal_id INTEGER NOT NULL REFERENCES principals(id) ON DELETE CASCADE,
    role         TEXT NOT NULL CHECK(role IN ('read', 'ci_worker', 'write', 'land', 'admin')),
    PRIMARY KEY(repo_id, principal_id)
);

CREATE TABLE IF NOT EXISTS audit_log (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    actor_id     INTEGER REFERENCES principals(id),
    action       TEXT NOT NULL,
    target_type  TEXT NOT NULL,
    target_id    TEXT NOT NULL,
    details_json TEXT NOT NULL,
    created_at   INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS ref_ops (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    repo_id             INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
    branch              TEXT NOT NULL,
    expected_old_oid    TEXT NOT NULL,
    target_oid          TEXT NOT NULL,
    domain_payload_json TEXT NOT NULL,
    state               TEXT NOT NULL CHECK(state IN ('pending', 'committed', 'aborted')),
    error_text          TEXT,
    created_at          INTEGER NOT NULL,
    completed_at        INTEGER
);
CREATE INDEX IF NOT EXISTS idx_ref_ops_state ON ref_ops(state);

CREATE TABLE IF NOT EXISTS pull_requests (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    repo_id           INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
    number            INTEGER NOT NULL,
    author_id         INTEGER NOT NULL REFERENCES principals(id),
    title             TEXT NOT NULL,
    body              TEXT NOT NULL DEFAULT '',
    state             TEXT NOT NULL CHECK(state IN ('open', 'merged', 'closed')),
    base_branch       TEXT NOT NULL,
    head_branch       TEXT NOT NULL,
    base_oid          TEXT NOT NULL,
    head_oid          TEXT NOT NULL,
    merge_strategy    TEXT NOT NULL CHECK(merge_strategy IN ('squash', 'merge', 'rebase')),
    depends_on_pr_id  INTEGER REFERENCES pull_requests(id),
    parent_base_oid   TEXT,
    restacked_oid     TEXT,
    resolution_diff   TEXT,
    merged_commit_oid TEXT,
    merged_by         INTEGER REFERENCES principals(id),
    merged_at         INTEGER,
    closed_at         INTEGER,
    meta_json         TEXT NOT NULL DEFAULT '{}',
    created_at        INTEGER NOT NULL,
    updated_at        INTEGER NOT NULL,
    UNIQUE(repo_id, number)
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_pr_open_branch_pair
    ON pull_requests(repo_id, head_branch, base_branch) WHERE state = 'open';
CREATE INDEX IF NOT EXISTS idx_pr_repo_state ON pull_requests(repo_id, state);
CREATE INDEX IF NOT EXISTS idx_pr_depends ON pull_requests(depends_on_pr_id) WHERE depends_on_pr_id IS NOT NULL;

CREATE TABLE IF NOT EXISTS pr_head_history (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    pr_id       INTEGER NOT NULL REFERENCES pull_requests(id) ON DELETE CASCADE,
    head_oid    TEXT NOT NULL,
    recorded_at INTEGER NOT NULL,
    UNIQUE(pr_id, head_oid)
);

-- Who pushed which commit: a pusher's approval of it does not count.
CREATE TABLE IF NOT EXISTS pushes (
    repo_id      INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
    oid          TEXT NOT NULL,
    principal_id INTEGER NOT NULL REFERENCES principals(id),
    PRIMARY KEY (repo_id, oid, principal_id)
) WITHOUT ROWID;

-- Whose a branch name is: its first pusher's, also after its deletion. No row: only the admins'.
CREATE TABLE IF NOT EXISTS branch_owners (
    repo_id      INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
    branch       TEXT NOT NULL,
    principal_id INTEGER NOT NULL REFERENCES principals(id),
    PRIMARY KEY (repo_id, branch)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS pr_approvals (
    id                 INTEGER PRIMARY KEY AUTOINCREMENT,
    pr_id              INTEGER NOT NULL REFERENCES pull_requests(id) ON DELETE CASCADE,
    repo_id            INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
    approver_id        INTEGER NOT NULL REFERENCES principals(id),
    orig_base_oid      TEXT NOT NULL,
    orig_base_tree_oid TEXT NOT NULL,
    orig_head_oid      TEXT NOT NULL,
    orig_head_tree_oid TEXT NOT NULL,
    verified_head_oid  TEXT NOT NULL,
    state              TEXT NOT NULL CHECK(state IN ('active', 'carried_over', 'cancelled', 'revoked')),
    cancel_reason      TEXT,
    created_at         INTEGER NOT NULL,
    updated_at         INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_pr_approvals_pr ON pr_approvals(pr_id, state);

CREATE TABLE IF NOT EXISTS jobs (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    repo_id          INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
    kind             TEXT NOT NULL CHECK(kind IN ('trial', 'pr_check', 'queue_stage')),
    requested_by     INTEGER NOT NULL REFERENCES principals(id),
    pr_id            INTEGER REFERENCES pull_requests(id),
    priority         INTEGER NOT NULL DEFAULT 10,
    profile          TEXT NOT NULL,
    base_oid         TEXT NOT NULL,
    head_oid         TEXT NOT NULL,
    variants_json    TEXT NOT NULL,
    supersede_key    TEXT,
    state            TEXT NOT NULL CHECK(state IN (
                         'pending_ref', 'queued', 'running', 'cancelling',
                         'passed', 'failed', 'infra_error', 'cancelled'
                     )),
    worker_id        TEXT,
    lease_token      TEXT,
    lease_expires_at INTEGER,
    attempt          INTEGER NOT NULL DEFAULT 0,
    max_attempts     INTEGER NOT NULL DEFAULT 2,
    runner_faults    INTEGER NOT NULL DEFAULT 0,
    result_json      TEXT,
    meta_json        TEXT NOT NULL DEFAULT '{}',
    refs_cleaned_at  INTEGER,
    created_at       INTEGER NOT NULL,
    started_at       INTEGER,
    finished_at      INTEGER
);
CREATE INDEX IF NOT EXISTS idx_jobs_claim
    ON jobs(state, kind, priority DESC, created_at ASC);
CREATE INDEX IF NOT EXISTS idx_jobs_repo_state_kind
    ON jobs(repo_id, state, kind);
CREATE INDEX IF NOT EXISTS idx_jobs_supersede
    ON jobs(repo_id, requested_by, supersede_key) WHERE supersede_key IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_jobs_lease
    ON jobs(state, lease_expires_at) WHERE lease_expires_at IS NOT NULL;

CREATE TABLE IF NOT EXISTS events (
    seq          INTEGER PRIMARY KEY AUTOINCREMENT,
    repo_id      INTEGER REFERENCES repos(id) ON DELETE CASCADE,
    actor_id     INTEGER REFERENCES principals(id),
    event_type   TEXT NOT NULL,
    entity_type  TEXT NOT NULL,
    entity_id    TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    created_at   INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_events_repo_seq ON events(repo_id, seq);

CREATE TABLE IF NOT EXISTS idempotency_keys (
    principal_id    INTEGER NOT NULL REFERENCES principals(id) ON DELETE CASCADE,
    key             TEXT NOT NULL,
    method          TEXT NOT NULL,
    path_with_query TEXT NOT NULL,
    request_hash    TEXT NOT NULL,
    state           TEXT NOT NULL CHECK(state IN ('in_progress', 'completed')),
    status_code     INTEGER,
    response_body   TEXT,
    created_at      INTEGER NOT NULL,
    expires_at      INTEGER NOT NULL,
    PRIMARY KEY(principal_id, key)
);
CREATE INDEX IF NOT EXISTS idx_idem_expires ON idempotency_keys(expires_at);

CREATE TABLE IF NOT EXISTS queue_batches (
    id                     INTEGER PRIMARY KEY AUTOINCREMENT,
    repo_id                INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
    branch                 TEXT NOT NULL,
    parent_batch_id        INTEGER REFERENCES queue_batches(id),
    base_oid               TEXT NOT NULL,
    head_oid               TEXT NOT NULL,
    target_ref             TEXT NOT NULL,
    pr_specs_json          TEXT NOT NULL,
    job_id                 INTEGER REFERENCES jobs(id),
    tree_oid               TEXT,
    state                  TEXT NOT NULL CHECK(state IN ('testing', 'failed', 'landed', 'invalidated')),
    created_at             INTEGER NOT NULL,
    updated_at             INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_queue_batches_active ON queue_batches(repo_id, branch, state);

CREATE TABLE IF NOT EXISTS queue_entries (
    id                    INTEGER PRIMARY KEY AUTOINCREMENT,
    repo_id               INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
    branch                TEXT NOT NULL,
    pr_id                 INTEGER NOT NULL REFERENCES pull_requests(id) ON DELETE CASCADE,
    pr_number             INTEGER NOT NULL,
    priority              INTEGER NOT NULL DEFAULT 10,
    original_enqueued_at  INTEGER NOT NULL,
    state                 TEXT NOT NULL CHECK(state IN ('waiting', 'queued', 'in_batch', 'merged', 'evicted', 'dequeued')),
    waiting_reason        TEXT,
    action_required_by    TEXT NOT NULL DEFAULT 'none',
    eviction_reason       TEXT,
    eviction_details_json TEXT,
    batch_id              INTEGER REFERENCES queue_batches(id),
    group_max             INTEGER,
    created_at            INTEGER NOT NULL,
    updated_at            INTEGER NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_queue_active_pr
    ON queue_entries(pr_id) WHERE state IN ('waiting', 'queued', 'in_batch');
CREATE INDEX IF NOT EXISTS idx_queue_entries_branch
    ON queue_entries(repo_id, branch, state, priority DESC, original_enqueued_at ASC);

CREATE TABLE IF NOT EXISTS flaky_tests (
    id                    INTEGER PRIMARY KEY AUTOINCREMENT,
    repo_id               INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
    test_name             TEXT NOT NULL,
    associated_paths_json TEXT NOT NULL DEFAULT '[]',
    expires_at            INTEGER NOT NULL,
    hit_count             INTEGER NOT NULL DEFAULT 0,
    created_by            INTEGER NOT NULL REFERENCES principals(id),
    created_at            INTEGER NOT NULL,
    UNIQUE(repo_id, test_name)
);

CREATE TABLE IF NOT EXISTS issues (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    repo_id          INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
    number           INTEGER NOT NULL,
    author_id        INTEGER NOT NULL REFERENCES principals(id),
    title            TEXT NOT NULL,
    body             TEXT NOT NULL DEFAULT '',
    state            TEXT NOT NULL CHECK(state IN ('open', 'closed')),
    labels_json      TEXT NOT NULL DEFAULT '[]',
    blocked_by_json  TEXT NOT NULL DEFAULT '[]',
    assignee_id      INTEGER REFERENCES principals(id),
    claim_expires_at INTEGER,
    meta_json        TEXT NOT NULL DEFAULT '{}',
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL,
    closed_at        INTEGER,
    UNIQUE(repo_id, number)
);
CREATE INDEX IF NOT EXISTS idx_issues_repo_state ON issues(repo_id, state);

CREATE TABLE IF NOT EXISTS issue_comments (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    issue_id   INTEGER NOT NULL REFERENCES issues(id) ON DELETE CASCADE,
    author_id  INTEGER NOT NULL REFERENCES principals(id),
    body       TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
"#;

/// For a database that was made before the column.
fn add_column(conn: &Connection, table: &str, column: &str, kind: &str) -> AppResult<()> {
    let there: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2)",
        params![table, column],
        |r| r.get(0),
    )?;
    if !there {
        conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {kind}"))?;
    }
    Ok(())
}

/// Older versions kept the answer to a request for a token, with the token in it. What was deleted since is still in the
/// free pages of the file, so all of it is written anew, once.
fn forget_kept_tokens(conn: &Connection) -> AppResult<()> {
    if conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? == 0 {
        conn.execute(r#"DELETE FROM idempotency_keys WHERE instr(response_body, '"token":"sg_') > 0"#, [])?;
        conn.execute_batch("VACUUM; PRAGMA wal_checkpoint(TRUNCATE); PRAGMA user_version = 1;")?;
    }
    Ok(())
}

const MAX_READERS: usize = 8;

struct ReaderPool {
    path: PathBuf,
    idle: Mutex<Vec<Connection>>,
}

impl ReaderPool {
    fn open_reader(&self) -> AppResult<Connection> {
        let conn = Connection::open_with_flags(
            &self.path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.pragma_update(None, "query_only", "ON")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "fullfsync", "ON")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "busy_timeout", 5000i64)?;
        Ok(conn)
    }

    fn checkout(&self) -> AppResult<Connection> {
        if let Some(conn) = self
            .idle
            .lock()
            .map_err(|_| AppError::internal("db reader pool mutex poisoned"))?
            .pop()
        {
            return Ok(conn);
        }
        self.open_reader()
    }

    fn checkin(&self, conn: Connection) {
        if let Ok(mut idle) = self.idle.lock() {
            if idle.len() < MAX_READERS {
                idle.push(conn);
            }
        }
    }
}

#[derive(Clone)]
pub struct Db {
    writer: Arc<Mutex<Connection>>,
    readers: Arc<ReaderPool>,
}

impl Db {
    pub fn open(path: &Path, default_org: &str) -> AppResult<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        // A landing or a cancelled approval that was answered is there after a power cut.
        conn.pragma_update(None, "synchronous", "FULL")?;
        // On a Mac a plain fsync leaves the data in the cache of the drive. Elsewhere this changes nothing.
        conn.pragma_update(None, "fullfsync", "ON")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "busy_timeout", 5000i64)?;
        conn.execute_batch(SCHEMA_SQL)?;
        add_column(&conn, "principals", "disabled_at", "INTEGER")?;
        add_column(&conn, "principals", "paused_at", "INTEGER")?;
        add_column(&conn, "api_tokens", "last_used_at", "INTEGER")?;
        add_column(&conn, "api_tokens", "kinds_json", "TEXT")?;
        add_column(&conn, "queue_entries", "group_max", "INTEGER")?;
        add_column(&conn, "queue_batches", "tree_oid", "TEXT")?;
        add_column(&conn, "issues", "claim_tell_at", "INTEGER")?;
        add_column(&conn, "jobs", "runner_faults", "INTEGER NOT NULL DEFAULT 0")?;
        add_column(&conn, "pr_approvals", "hand_edits_json", "TEXT")?;
        forget_kept_tokens(&conn)?;

        let now = now_ms();
        conn.execute(
            "INSERT OR IGNORE INTO orgs (slug, created_at) VALUES (?1, ?2)",
            params![default_org, now],
        )?;

        Ok(Self {
            writer: Arc::new(Mutex::new(conn)),
            readers: Arc::new(ReaderPool {
                path: path.to_path_buf(),
                idle: Mutex::new(Vec::new()),
            }),
        })
    }

    /// Run a read-only query on a WAL reader connection so concurrent readers do not block on writer fsyncs.
    pub fn with_conn<F, R>(&self, f: F) -> AppResult<R>
    where
        F: FnOnce(&Connection) -> AppResult<R>,
    {
        let conn = self.readers.checkout()?;
        let res = f(&conn);
        self.readers.checkin(conn);
        res
    }

    /// Run an operation that needs the exclusive writer connection outside an explicit transaction (e.g. `VACUUM INTO`).
    pub fn with_writer<F, R>(&self, f: F) -> AppResult<R>
    where
        F: FnOnce(&Connection) -> AppResult<R>,
    {
        let guard = self
            .writer
            .lock()
            .map_err(|_| AppError::internal("db mutex poisoned"))?;
        f(&guard)
    }

    pub fn with_immediate_tx<F, R>(&self, f: F) -> AppResult<R>
    where
        F: FnOnce(&Transaction<'_>) -> AppResult<R>,
    {
        let mut guard = self
            .writer
            .lock()
            .map_err(|_| AppError::internal("db mutex poisoned"))?;
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let res = f(&tx)?;
        tx.commit()?;
        Ok(res)
    }
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn random_hex(num_bytes: usize) -> String {
    let mut buf = vec![0u8; num_bytes];
    rand::rngs::OsRng.fill_bytes(&mut buf);
    hex::encode(buf)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

pub fn insert_event_tx(
    tx: &Transaction<'_>,
    repo_id: Option<i64>,
    actor_id: Option<i64>,
    event_type: &str,
    entity_type: &str,
    entity_id: &str,
    payload: &Value,
) -> AppResult<i64> {
    let payload_json = serde_json::to_string(payload)?;
    let now = now_ms();
    tx.execute(
        "INSERT INTO events (repo_id, actor_id, event_type, entity_type, entity_id, payload_json, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![repo_id, actor_id, event_type, entity_type, entity_id, payload_json, now],
    )?;
    Ok(tx.last_insert_rowid())
}

pub fn insert_audit_tx(
    tx: &Transaction<'_>,
    actor_id: Option<i64>,
    action: &str,
    target_type: &str,
    target_id: &str,
    details: &Value,
) -> AppResult<()> {
    let details_json = serde_json::to_string(details)?;
    let now = now_ms();
    tx.execute(
        "INSERT INTO audit_log (actor_id, action, target_type, target_id, details_json, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![actor_id, action, target_type, target_id, details_json, now],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn reader_pool_enforces_query_only_and_reads_concurrently_with_writer() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Db::open(&dir.path().join("test.db"), "default").unwrap();

        // Pooled reader connections are strictly read-only.
        let write_attempt = db.with_conn(|conn| {
            conn.execute("INSERT INTO orgs (slug, created_at) VALUES ('bad', 1)", [])?;
            Ok(())
        });
        assert!(write_attempt.is_err());

        // Readers do not block while the writer holds an open BEGIN IMMEDIATE transaction.
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let writer_db = db.clone();
        let handle = std::thread::spawn(move || {
            writer_db
                .with_immediate_tx(|tx| {
                    tx.execute("INSERT INTO orgs (slug, created_at) VALUES ('extra', 1)", [])?;
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    Ok(())
                })
                .unwrap();
        });
        entered_rx.recv().unwrap();

        let count: i64 = db
            .with_conn(|conn| Ok(conn.query_row("SELECT COUNT(*) FROM orgs", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(count, 1);

        release_tx.send(()).unwrap();
        handle.join().unwrap();

        let count_after: i64 = db
            .with_conn(|conn| Ok(conn.query_row("SELECT COUNT(*) FROM orgs", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(count_after, 2);
    }
}
