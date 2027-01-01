//! One moment of the database and of every repository, taken while the server runs.
//!
//! Under the write side of `AppState::gate` nothing is half done: the database is copied and every
//! file of the repositories gets a second name (a hard link). Git replaces files, it never writes
//! into them, so these names keep the moment while the server goes on and `tar` reads.

use crate::config::RESTORED;
use crate::db::{Db, now_ms};
use crate::error::{AppError, AppResult};
use crate::git;
use crate::service::AppState;
use rusqlite::{Connection, OptionalExtension};
use servegit_core::{BackupManifest, BackupVerifyResult, Repo};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;
use tempfile::TempDir;
use tokio::process::Command;
use tokio::sync::OwnedMutexGuard;

pub const BACKUP_SCHEMA_VERSION: u32 = 2;

const DB: &str = "servegit.db";
const HOST_KEY: &str = "ssh_host_ed25519_key";
/// Last in the archive: an archive that has it is whole.
const MANIFEST: &str = "manifest.json";

/// How long a backup waits for running work, new work waiting behind it.
const GATE_WAIT: Duration = Duration::from_secs(10);
const FSCK_TIMEOUT_SECS: u64 = 3600;

/// The folder with the second names; gone when this is dropped.
pub struct Snapshot {
    dir: PathBuf,
    pub manifest: BackupManifest,
    /// Of the repositories as they are in this archive.
    pub tips: Tips,
    /// A repack would make the disk hold the old packs and the new ones.
    _maintenance: OwnedMutexGuard<()>,
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The commit of the default branch of each repository, by `org/name`; none for one without a commit.
#[derive(Default, Clone, PartialEq, Eq)]
pub struct Tips(BTreeMap<String, Option<String>>);

impl Tips {
    fn line(repo: &str, commit: &Option<String>) -> String {
        format!("{repo}={}", commit.as_deref().unwrap_or("-"))
    }

    /// As the header `servegit-tips` has them.
    pub fn text(&self) -> String {
        self.0.iter().map(|(repo, commit)| Self::line(repo, commit)).collect::<Vec<_>>().join(" ")
    }

    pub fn fingerprint(&self) -> String {
        let mut sum = Sha256::new();
        for (repo, commit) in &self.0 {
            sum.update(Self::line(repo, commit));
            sum.update("\n");
        }
        hex::encode(sum.finalize())
    }

    /// `at` says where each repository is: in the data folder, or in the folder of a snapshot.
    async fn read(state: &AppState, repos: &[Repo], at: impl Fn(&Repo) -> PathBuf) -> AppResult<Self> {
        let mut tips = BTreeMap::new();
        for repo in repos {
            let branch = format!("refs/heads/{}", repo.default_branch);
            let commit = git::read_ref(&at(repo), &branch, state.config.git_timeout_secs).await.map_err(|e| {
                tracing::error!(org = %repo.org, repo = %repo.name, "no backup and no tips: {e}");
                e
            })?;
            tips.insert(format!("{}/{}", repo.org, repo.name), commit);
        }
        Ok(Self(tips))
    }
}

/// The tips as they are now, without waiting for anything and without an archive.
pub async fn tips_now(state: &AppState) -> AppResult<Tips> {
    Tips::read(state, &state.list_all_repos_public()?, |repo| state.repo_path(&repo.org, &repo.name)).await
}

pub async fn snapshot(state: &AppState) -> AppResult<Snapshot> {
    let maintenance = state.maintenance.clone().lock_owned().await;
    let gate = tokio::time::timeout(GATE_WAIT, state.gate.clone().write_owned())
        .await
        .map_err(|_| AppError::conflict("work is running that does not end, try the backup again"))?;
    let state = state.clone();
    let reader = state.clone();
    let (mut snapshot, repos) = tokio::task::spawn_blocking(move || {
        let _gate = gate;
        let dir = state.config.backup_tmp_dir();
        remove_leftover(&dir)?;
        let mut snapshot = Snapshot {
            manifest: BackupManifest {
                schema_version: BACKUP_SCHEMA_VERSION,
                created_at: now_ms(),
                repos: Vec::new(),
            },
            dir: dir.clone(),
            tips: Tips::default(),
            _maintenance: maintenance,
        };
        std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let db = dir.join(DB);
        let db = db.to_str().ok_or_else(|| AppError::internal("data_dir is not UTF-8"))?;
        state.db.with_conn(|conn| {
            conn.execute("VACUUM INTO ?1", [db])?;
            Ok(())
        })?;
        let host_key = state.config.ssh_host_key_path();
        if host_key.exists() {
            std::fs::hard_link(host_key, dir.join(HOST_KEY))?;
        }
        std::fs::create_dir(dir.join("repos"))?;
        let repos = state.list_all_repos_public()?;
        for repo in &repos {
            let to = dir.join("repos").join(&repo.org).join(format!("{}.git", repo.name));
            link_tree(&state.repo_path(&repo.org, &repo.name), &to)?;
            snapshot.manifest.repos.push(format!("{}/{}", repo.org, repo.name));
        }
        std::fs::write(dir.join(MANIFEST), serde_json::to_vec_pretty(&snapshot.manifest)?)?;
        Ok::<_, AppError>((snapshot, repos))
    })
    .await
    .map_err(|e| AppError::internal(format!("snapshot failed: {e}")))??;
    // The second names keep the moment, so this is read after new work goes on again.
    let dir = snapshot.dir.join("repos");
    snapshot.tips = Tips::read(&reader, &repos, |repo| dir.join(&repo.org).join(format!("{}.git", repo.name))).await?;
    Ok(snapshot)
}

/// What a killed server left behind.
pub fn remove_leftover(dir: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Left out: what git has not finished (`tmp_*`, among it the objects of a push not yet accepted) and its locks.
fn link_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name();
        let text = name.to_string_lossy();
        if text.starts_with("tmp_") || text.ends_with(".lock") {
            continue;
        }
        if entry.file_type()?.is_dir() {
            link_tree(&entry.path(), &to.join(name))?;
        } else {
            std::fs::hard_link(entry.path(), to.join(name))?;
        }
    }
    Ok(())
}

impl Snapshot {
    /// `tar` writing the archive to its standard output. Not compressed: git's files are.
    pub fn tar(&self) -> Command {
        let mut tar = Command::new("tar");
        tar.arg("-cf").arg("-").arg("-C").arg(&self.dir).arg(DB);
        if self.dir.join(HOST_KEY).exists() {
            tar.arg(HOST_KEY);
        }
        tar.args(["repos", MANIFEST]).stdin(Stdio::null()).kill_on_drop(true);
        tar
    }
}

/// GNU tar ends with 1 when a file's times changed while it was read. A push that sends an object
/// the server has already touches its file's time, never its content.
pub fn tar_succeeded(status: ExitStatus) -> bool {
    status.success() || (cfg!(target_os = "linux") && status.code() == Some(1))
}

/// The archive as a file only its owner can read: it holds the server's host key.
pub async fn create_backup(state: &AppState, output: &Path) -> AppResult<BackupManifest> {
    let snapshot = snapshot(state).await?;
    let file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(output)?;
    let status = snapshot.tar().stdout(Stdio::from(file)).status().await?;
    if !tar_succeeded(status) {
        let _ = std::fs::remove_file(output);
        return Err(AppError::internal(format!("tar failed: {status}")));
    }
    Ok(snapshot.manifest.clone())
}

/// Unpack an archive into an empty folder; a server can be started on it. The repositories come with
/// their git configuration, so an archive is trusted as much as the server it is from.
pub async fn restore_backup(archive: &Path, target: &Path) -> AppResult<BackupManifest> {
    if target.exists() && std::fs::read_dir(target)?.next().is_some() {
        return Err(AppError::conflict("the target folder is not empty"));
    }
    crate::own_data_dir(target)?;
    // First of all: a mirror may be newer than the archive, and no server on this folder may push to it unasked.
    std::fs::write(target.join(RESTORED), "")?;
    let tar = Command::new("tar").arg("-xpf").arg(archive).arg("-C").arg(target).output().await?;
    if !tar.status.success() {
        let why = String::from_utf8_lossy(&tar.stderr).trim().to_string();
        return Err(AppError::invalid(format!("the archive cannot be unpacked: {why}")));
    }
    let manifest = std::fs::read(target.join(MANIFEST))
        .map_err(|_| AppError::invalid("the archive is not whole: it has no manifest"))?;
    let manifest: BackupManifest = serde_json::from_slice(&manifest)?;
    if manifest.schema_version != BACKUP_SCHEMA_VERSION {
        return Err(AppError::invalid(format!("unsupported backup version {}", manifest.schema_version)));
    }
    std::fs::remove_file(target.join(MANIFEST))?;
    Ok(manifest)
}

/// Restore beside the archive and look: the database is sound, `git fsck` finds nothing, and every
/// object a row names is there.
pub async fn verify_backup_restore_test(archive: &Path, timeout_secs: u64) -> AppResult<BackupVerifyResult> {
    let beside = archive.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let tmp = TempDir::new_in(beside)?;
    let manifest = restore_backup(archive, tmp.path()).await?;
    let mut errors = Vec::new();

    let db_path = tmp.path().join(DB);
    let _ = Db::open(&db_path, "default")?;
    let named = {
        let conn = Connection::open(&db_path)?;
        let integrity: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        if integrity != "ok" {
            errors.push(format!("database: {integrity}"));
        }
        if conn.query_row("PRAGMA foreign_key_check", [], |_| Ok(())).optional()?.is_some() {
            errors.push("database: a row names a row that is not there".to_string());
        }
        named_objects(&conn)?
    };

    let mut objects_verified = 0;
    for repo in &manifest.repos {
        let path = tmp.path().join("repos").join(format!("{repo}.git"));
        let fsck = git::run_git_output(Some(&path), &["fsck", "--full", "--no-dangling"], None, FSCK_TIMEOUT_SECS).await?;
        if !fsck.status.success() {
            errors.push(format!("{repo}: git fsck: {}", String::from_utf8_lossy(&fsck.stderr).trim()));
        }
        let Some(oids) = named.get(repo) else { continue };
        let ask = oids.iter().map(|o| format!("{o}\n")).collect::<String>();
        let out = git::run_git_output(Some(&path), &["cat-file", "--batch-check"], Some(ask.as_bytes()), timeout_secs).await?;
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            if line.ends_with(" missing") {
                errors.push(format!("{repo}: a row names an object that is not there: {line}"));
            } else {
                objects_verified += 1;
            }
        }
    }
    Ok(BackupVerifyResult {
        ok: errors.is_empty(),
        schema_version: manifest.schema_version,
        repos_verified: manifest.repos.len(),
        objects_verified,
        errors,
    })
}

/// By repository, what the columns `*_oid` of all tables and the variants of the jobs name. Not the
/// table `pushes`: it also has the commits of pushes git refused in the end.
fn named_objects(conn: &Connection) -> AppResult<BTreeMap<String, BTreeSet<String>>> {
    let mut columns = conn.prepare(
        "SELECT t.name, c.name, EXISTS (SELECT 1 FROM pragma_table_info(t.name) WHERE name = 'repo_id')
         FROM sqlite_master t, pragma_table_info(t.name) c
         WHERE t.type = 'table' AND c.name LIKE '%\\_oid' ESCAPE '\\'",
    )?;
    let mut sources: Vec<String> = columns
        .query_map([], |r| {
            let (table, column, has_repo): (String, String, bool) = (r.get(0)?, r.get(1)?, r.get(2)?);
            Ok(if has_repo {
                format!("SELECT repo_id, {column} AS oid FROM {table}")
            } else {
                format!("SELECT p.repo_id, x.{column} FROM {table} x JOIN pull_requests p ON p.id = x.pr_id")
            })
        })?
        .collect::<Result<_, _>>()?;
    sources.push("SELECT j.repo_id, json_extract(v.value, '$.commit_oid') FROM jobs j, json_each(j.variants_json) v".into());

    let mut named: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut rows = conn.prepare(&format!(
        "SELECT o.slug || '/' || r.name, n.oid FROM ({}) n JOIN repos r ON r.id = n.repo_id JOIN orgs o ON o.id = r.org_id
         WHERE n.oid IS NOT NULL AND trim(n.oid, '0') <> ''",
        sources.join(" UNION ")
    ))?;
    let mut rows = rows.query([])?;
    while let Some(row) = rows.next()? {
        named.entry(row.get(0)?).or_default().insert(row.get(1)?);
    }
    Ok(named)
}
