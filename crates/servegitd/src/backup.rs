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
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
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
        state.db.with_writer(|conn| {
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
        tar.env("LC_ALL", "C").arg("-cf").arg("-").arg("-C").arg(&self.dir).arg(DB);
        if self.dir.join(HOST_KEY).exists() {
            tar.arg(HOST_KEY);
        }
        tar.args(["repos", MANIFEST]).stdin(Stdio::null()).kill_on_drop(true);
        tar
    }
}

/// GNU tar ends with 1 when a file's times changed while it was read. A push that sends an object
/// the server has already touches its file's time, never its content. Any other exit-1 warning
/// (e.g. a vanished or shrunk file) fails the backup.
pub fn tar_succeeded(status: ExitStatus, stderr: &str) -> bool {
    if status.success() {
        return true;
    }
    if cfg!(target_os = "linux") && status.code() == Some(1) {
        let mut lines = stderr.lines().map(str::trim).filter(|l| !l.is_empty()).peekable();
        return lines.peek().is_some() && lines.all(|l| l.ends_with(": file changed as we read it"));
    }
    false
}

/// The archive as a file only its owner can read: it holds the server's host key.
pub async fn create_backup(state: &AppState, output: &Path) -> AppResult<BackupManifest> {
    let snapshot = snapshot(state).await?;
    let file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(output)?;
    let out = snapshot.tar().stdout(Stdio::from(file)).stderr(Stdio::piped()).spawn()?.wait_with_output().await?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !tar_succeeded(out.status, &stderr) {
        let _ = std::fs::remove_file(output);
        return Err(AppError::internal(format!("tar failed ({}): {}", out.status, stderr.trim())));
    }
    Ok(snapshot.manifest.clone())
}

/// Verify every entry in an uncompressed tar archive is a safe relative regular file or directory
/// before extracting it (blocks `..`, absolute paths, symlinks, hardlinks, and special files).
fn validate_tar_archive(archive: &Path) -> AppResult<()> {
    let mut file = std::fs::File::open(archive)?;
    let mut hdr = [0u8; 512];
    let mut pax_size: Option<u64> = None;
    let mut entries = 0usize;

    loop {
        match read_full_or_eof(&mut file, &mut hdr)? {
            false => break,
            true if hdr.iter().all(|&b| b == 0) => break,
            true => {}
        }
        if !valid_tar_checksum(&hdr) {
            return Err(AppError::invalid("the archive has a corrupt tar header"));
        }
        let raw_size = parse_tar_size(&hdr[124..136])
            .ok_or_else(|| AppError::invalid("the archive has an unreadable entry size"))?;
        let typeflag = hdr[156];

        match typeflag {
            b'x' | b'g' => {
                // PAX extended/global header: inspect path/linkpath/size records.
                if raw_size > 1024 * 1024 {
                    return Err(AppError::invalid("the archive has an oversized PAX header"));
                }
                let mut payload = vec![0u8; raw_size as usize];
                file.read_exact(&mut payload)
                    .map_err(|_| AppError::invalid("the archive is truncated inside a PAX header"))?;
                skip_tar_padding(&mut file, raw_size)?;
                let (path_val, has_link, size_val) = parse_pax_records(&payload)?;
                if has_link {
                    return Err(AppError::invalid("the archive contains a forbidden link entry"));
                }
                if let Some(p) = path_val {
                    check_safe_tar_path(&p)?;
                }
                if typeflag == b'x' {
                    pax_size = size_val;
                }
                continue;
            }
            b'L' => {
                // GNU long name for next entry.
                if raw_size > 1024 * 1024 {
                    return Err(AppError::invalid("the archive has an oversized GNU long name"));
                }
                let mut payload = vec![0u8; raw_size as usize];
                file.read_exact(&mut payload)
                    .map_err(|_| AppError::invalid("the archive is truncated inside a GNU long name"))?;
                skip_tar_padding(&mut file, raw_size)?;
                while payload.last() == Some(&0) {
                    payload.pop();
                }
                let name = std::str::from_utf8(&payload)
                    .map_err(|_| AppError::invalid("the archive contains a non-UTF-8 long path"))?;
                check_safe_tar_path(name)?;
                continue;
            }
            0 | b'0' | b'5' => {}
            other => {
                return Err(AppError::invalid(format!(
                    "the archive contains a forbidden entry type ({other:?})"
                )));
            }
        }

        let name = cstr_lossy(&hdr[0..100]);
        let prefix = if &hdr[257..262] == b"ustar" { cstr_lossy(&hdr[345..500]) } else { "" };
        let full = if prefix.is_empty() { name.to_string() } else { format!("{prefix}/{name}") };
        if !full.is_empty() {
            check_safe_tar_path(&full)?;
        }

        let size = pax_size.take().unwrap_or(raw_size);
        let padded = size.checked_add(511).ok_or_else(|| AppError::invalid("entry size overflow"))? & !511;
        let skip = i64::try_from(padded).map_err(|_| AppError::invalid("entry size too large"))?;
        file.seek(SeekFrom::Current(skip))?;
        entries += 1;
    }
    if entries == 0 {
        return Err(AppError::invalid("the archive is empty"));
    }
    Ok(())
}

fn read_full_or_eof(r: &mut impl Read, buf: &mut [u8]) -> std::io::Result<bool> {
    let mut read = 0;
    while read < buf.len() {
        match r.read(&mut buf[read..])? {
            0 if read == 0 => return Ok(false),
            0 => return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "truncated tar header")),
            n => read += n,
        }
    }
    Ok(true)
}

fn skip_tar_padding(file: &mut std::fs::File, size: u64) -> AppResult<()> {
    let rem = size % 512;
    if rem != 0 {
        file.seek(SeekFrom::Current((512 - rem) as i64))?;
    }
    Ok(())
}

fn valid_tar_checksum(hdr: &[u8; 512]) -> bool {
    let stored = std::str::from_utf8(&hdr[148..156])
        .ok()
        .and_then(|s| u32::from_str_radix(s.trim_matches(|c: char| c == '\0' || c == ' '), 8).ok());
    let Some(stored) = stored else { return false };
    let unsigned: u32 = hdr.iter().enumerate().map(|(i, &b)| if (148..156).contains(&i) { b' ' as u32 } else { b as u32 }).sum();
    let signed: i32 = hdr.iter().enumerate().map(|(i, &b)| if (148..156).contains(&i) { b' ' as i32 } else { (b as i8) as i32 }).sum();
    stored == unsigned || stored as i32 == signed
}

fn parse_tar_size(field: &[u8]) -> Option<u64> {
    if field[0] & 0x80 != 0 {
        // GNU base-256 big-endian encoding.
        let mut val = u64::from(field[0] & 0x7f);
        for &b in &field[1..] {
            val = val.checked_shl(8)?.checked_add(u64::from(b))?;
        }
        return Some(val);
    }
    let s = std::str::from_utf8(field).ok()?.trim_matches(|c: char| c == '\0' || c == ' ');
    if s.is_empty() { Some(0) } else { u64::from_str_radix(s, 8).ok() }
}

fn parse_pax_records(mut data: &[u8]) -> AppResult<(Option<String>, bool, Option<u64>)> {
    let (mut path, mut has_link, mut size) = (None, false, None);
    while !data.is_empty() {
        let sp = data.iter().position(|&b| b == b' ')
            .ok_or_else(|| AppError::invalid("malformed PAX record"))?;
        let len: usize = std::str::from_utf8(&data[..sp])
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| AppError::invalid("malformed PAX record length"))?;
        if len <= sp + 1 || len > data.len() || data[len - 1] != b'\n' {
            return Err(AppError::invalid("malformed PAX record bounds"));
        }
        let kv = &data[sp + 1..len - 1];
        if let Some(eq) = kv.iter().position(|&b| b == b'=') {
            let key = &kv[..eq];
            let val = &kv[eq + 1..];
            match key {
                b"path" => {
                    let s = std::str::from_utf8(val)
                        .map_err(|_| AppError::invalid("non-UTF-8 PAX path"))?;
                    path = Some(s.to_string());
                }
                b"linkpath" => has_link = true,
                b"size" => {
                    let s = std::str::from_utf8(val)
                        .map_err(|_| AppError::invalid("invalid PAX size"))?;
                    size = Some(s.parse::<u64>().map_err(|_| AppError::invalid("invalid PAX size"))?);
                }
                _ => {}
            }
        }
        data = &data[len..];
    }
    Ok((path, has_link, size))
}

fn cstr_lossy(bytes: &[u8]) -> &str {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    std::str::from_utf8(&bytes[..end]).unwrap_or("")
}

fn check_safe_tar_path(path: &str) -> AppResult<()> {
    if path.starts_with('/') || path.contains('\0') {
        return Err(AppError::invalid(format!("the archive contains an unsafe path '{path}'")));
    }
    for comp in Path::new(path).components() {
        if matches!(comp, Component::ParentDir | Component::RootDir | Component::Prefix(_)) {
            return Err(AppError::invalid(format!("the archive contains an unsafe path '{path}'")));
        }
    }
    Ok(())
}

/// Unpack an archive into an empty folder; a server can be started on it. The repositories come with
/// their git configuration, so an archive is trusted as much as the server it is from.
pub async fn restore_backup(archive: &Path, target: &Path) -> AppResult<BackupManifest> {
    if target.exists() && std::fs::read_dir(target)?.next().is_some() {
        return Err(AppError::conflict("the target folder is not empty"));
    }
    validate_tar_archive(archive)?;
    crate::own_data_dir(target)?;
    // First of all: a mirror may be newer than the archive, and no server on this folder may push to it unasked.
    std::fs::write(target.join(RESTORED), "")?;
    let tar = Command::new("tar")
        .args(["--no-same-owner", "-xpf"])
        .arg(archive)
        .arg("-C")
        .arg(target)
        .output()
        .await?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::process::ExitStatusExt;

    fn tar_header(name: &str, typeflag: u8, size: u64) -> [u8; 512] {
        let mut hdr = [0u8; 512];
        hdr[..name.len()].copy_from_slice(name.as_bytes());
        hdr[100..108].copy_from_slice(b"0000644\0");
        hdr[108..116].copy_from_slice(b"0000000\0");
        hdr[116..124].copy_from_slice(b"0000000\0");
        hdr[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
        hdr[136..148].copy_from_slice(b"00000000000\0");
        hdr[148..156].fill(b' ');
        hdr[156] = typeflag;
        hdr[257..263].copy_from_slice(b"ustar\0");
        hdr[263..265].copy_from_slice(b"00");
        let sum: u32 = hdr.iter().map(|&b| b as u32).sum();
        hdr[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        hdr
    }

    fn write_tar(dir: &Path, name: &str, chunks: &[&[u8]]) -> PathBuf {
        let path = dir.join(name);
        let mut f = std::fs::File::create(&path).unwrap();
        for chunk in chunks {
            f.write_all(chunk).unwrap();
        }
        f.write_all(&[0u8; 1024]).unwrap();
        path
    }

    #[test]
    fn validate_tar_archive_accepts_regular_and_blocks_unsafe_entries() {
        let dir = TempDir::new().unwrap();

        let empty = dir.path().join("empty.tar");
        std::fs::write(&empty, b"").unwrap();
        assert!(validate_tar_archive(&empty).is_err());

        let ok_hdr = tar_header("manifest.json", b'0', 2);
        let mut ok_data = [0u8; 512];
        ok_data[..2].copy_from_slice(b"{}");
        let valid = write_tar(dir.path(), "valid.tar", &[&ok_hdr, &ok_data]);
        assert!(validate_tar_archive(&valid).is_ok());

        for (case, hdr) in [
            ("traversal.tar", tar_header("../escape", b'0', 0)),
            ("abs.tar", tar_header("/etc/passwd", b'0', 0)),
            ("symlink.tar", tar_header("link", b'2', 0)),
            ("hardlink.tar", tar_header("hard", b'1', 0)),
            ("chardev.tar", tar_header("dev", b'3', 0)),
        ] {
            let p = write_tar(dir.path(), case, &[&hdr]);
            assert!(validate_tar_archive(&p).is_err(), "{case} should be rejected");
        }

        // PAX extended header with binary vendor xattr value (e.g. macOS bsdtar) is accepted.
        let xattr_rec = b"25 LIBARCHIVE.xattr.a=\xff\xfe\n";
        let xattr_hdr = tar_header("PaxHeaders", b'x', xattr_rec.len() as u64);
        let mut xattr_body = [0u8; 512];
        xattr_body[..xattr_rec.len()].copy_from_slice(xattr_rec);
        let xattr_tar = write_tar(dir.path(), "pax-xattr.tar", &[&xattr_hdr, &xattr_body, &ok_hdr, &ok_data]);
        assert!(validate_tar_archive(&xattr_tar).is_ok());

        // PAX extended header carrying a forbidden path traversal.
        let pax_rec = b"17 path=../pwned\n";
        let pax_hdr = tar_header("PaxHeaders", b'x', pax_rec.len() as u64);
        let mut pax_body = [0u8; 512];
        pax_body[..pax_rec.len()].copy_from_slice(pax_rec);
        let pax_tar = write_tar(dir.path(), "pax-traversal.tar", &[&pax_hdr, &pax_body, &ok_hdr, &ok_data]);
        assert!(validate_tar_archive(&pax_tar).unwrap_err().message.contains("unsafe path"));

        // PAX extended header carrying linkpath.
        let pax_link = b"19 linkpath=/etc/a\n";
        let pax_link_hdr = tar_header("PaxHeaders", b'x', pax_link.len() as u64);
        let mut pax_link_body = [0u8; 512];
        pax_link_body[..pax_link.len()].copy_from_slice(pax_link);
        let pax_link_tar = write_tar(dir.path(), "pax-link.tar", &[&pax_link_hdr, &pax_link_body, &ok_hdr, &ok_data]);
        assert!(validate_tar_archive(&pax_link_tar).unwrap_err().message.contains("forbidden link"));

        // GNU long name carrying traversal.
        let long_name = b"../evil-long-name\0";
        let gnu_hdr = tar_header("././@LongLink", b'L', long_name.len() as u64);
        let mut gnu_body = [0u8; 512];
        gnu_body[..long_name.len()].copy_from_slice(long_name);
        let gnu_tar = write_tar(dir.path(), "gnu-long.tar", &[&gnu_hdr, &gnu_body, &ok_hdr, &ok_data]);
        assert!(validate_tar_archive(&gnu_tar).is_err());
    }

    #[test]
    fn tar_succeeded_only_allows_file_changed_warnings_on_linux_exit_1() {
        let ok = ExitStatus::from_raw(0);
        let exit1 = ExitStatus::from_raw(1 << 8);
        let exit2 = ExitStatus::from_raw(2 << 8);

        assert!(tar_succeeded(ok, ""));
        assert!(!tar_succeeded(exit2, "tar: repos/a: file changed as we read it\n"));
        assert!(!tar_succeeded(exit1, ""));
        assert!(!tar_succeeded(exit1, "tar: repos/a: File removed before we read it\n"));
        assert!(!tar_succeeded(
            exit1,
            "tar: repos/a: file changed as we read it\ntar: repos/b: File shrank by 12 bytes\n"
        ));
        assert_eq!(
            tar_succeeded(exit1, "tar: repos/a: file changed as we read it\n"),
            cfg!(target_os = "linux")
        );
    }
}
