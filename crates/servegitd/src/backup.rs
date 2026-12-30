use crate::db::{Db, now_ms, sha256_hex};
use crate::error::{AppError, AppResult};
use crate::git;
use crate::service::AppState;
use rusqlite::Connection;
use servegit_core::{BackupManifest, BackupRepoEntry, BackupVerifyResult, validate_branch_name, validate_slug};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

pub const BACKUP_SCHEMA_VERSION: u32 = 1;

/// Create a consistent point-in-time backup archive (`.tar.gz`) containing:
/// - SQLite snapshot via `VACUUM INTO`
/// - `git bundle create --all` for every repository
/// - `manifest.json` with SHA-256 checksums
/// Acquires all repo coordinator locks in sorted `repo_id` order so DB and Git refs match the exact same moment!
pub async fn create_backup(state: &AppState, output_archive: &Path) -> AppResult<BackupManifest> {
    let mut repos = state.list_all_repos_public()?;
    repos.sort_by_key(|r| r.id);

    let mut guards = Vec::with_capacity(repos.len());
    for r in &repos {
        guards.push(state.coordinator.lock_repo(r.id).await);
    }

    let staging = TempDir::new()?;
    let staging_dir = staging.path();
    let repos_stage = staging_dir.join("repos");
    std::fs::create_dir_all(&repos_stage)?;

    let db_stage = staging_dir.join("servegit.db");
    let db_stage_str = db_stage
        .to_str()
        .ok_or_else(|| AppError::internal("non-UTF8 backup path"))?
        .replace('\'', "''");
    state.db.with_conn(|conn| {
        conn.execute(&format!("VACUUM INTO '{db_stage_str}'"), [])?;
        Ok(())
    })?;
    let db_bytes = std::fs::read(&db_stage)?;
    let db_sha256 = sha256_hex(&db_bytes);

    let mut repo_entries = Vec::with_capacity(repos.len());
    for repo in &repos {
        let repo_path = state.repo_path(&repo.org, &repo.name);
        let refs = git::list_refs(&repo_path, "refs/", state.config.git_timeout_secs).await?;
        if refs.is_empty() {
            repo_entries.push(BackupRepoEntry {
                org: repo.org.clone(),
                name: repo.name.clone(),
                default_branch: repo.default_branch.clone(),
                bundle_file: None,
                sha256: None,
                empty: true,
            });
            continue;
        }
        let bundle_rel = format!("repos/{}__{}.bundle", repo.org, repo.name);
        let bundle_path = staging_dir.join(&bundle_rel);
        let bundle_str = bundle_path
            .to_str()
            .ok_or_else(|| AppError::internal("non-UTF8 bundle path"))?;

        let out = git::run_git_output(
            Some(&repo_path),
            &["bundle", "create", bundle_str, "--all"],
            None,
            state.config.git_timeout_secs.max(120),
        )
        .await?;
        if !out.status.success() {
            return Err(AppError::git(format!(
                "git bundle create failed for {}/{}: {}",
                repo.org,
                repo.name,
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }

        let b_bytes = std::fs::read(&bundle_path)?;
        repo_entries.push(BackupRepoEntry {
            org: repo.org.clone(),
            name: repo.name.clone(),
            default_branch: repo.default_branch.clone(),
            bundle_file: Some(bundle_rel),
            sha256: Some(sha256_hex(&b_bytes)),
            empty: false,
        });
    }

    drop(guards);

    let manifest = BackupManifest {
        schema_version: BACKUP_SCHEMA_VERSION,
        created_at: now_ms(),
        db_file: "servegit.db".to_string(),
        db_sha256,
        repos: repo_entries,
    };
    std::fs::write(
        staging_dir.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest)?,
    )?;

    if let Some(parent) = output_archive.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }

    let tar_out = Command::new("tar")
        .args(["-czf"])
        .arg(output_archive)
        .args(["-C"])
        .arg(staging_dir)
        .arg(".")
        .output()?;
    if !tar_out.status.success() {
        return Err(AppError::internal(format!(
            "tar archive creation failed: {}",
            String::from_utf8_lossy(&tar_out.stderr).trim()
        )));
    }

    Ok(manifest)
}

/// Strictly inspect archive entries BEFORE extraction to block tar-slip (`..`, leading `/`),
/// symlinks, hardlinks, and device nodes.
fn validate_tar_archive_safety(archive: &Path) -> AppResult<()> {
    let list_out = Command::new("tar").args(["-tvzf"]).arg(archive).output()?;
    if !list_out.status.success() {
        return Err(AppError::invalid(format!(
            "failed inspecting backup archive: {}",
            String::from_utf8_lossy(&list_out.stderr).trim()
        )));
    }
    let text = String::from_utf8_lossy(&list_out.stdout);
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // First mode char MUST be regular file '-' or directory 'd' (rejects 'l' symlink, 'h' hardlink, 'c'/'b'/'p').
        let first = trimmed.chars().next().unwrap_or('?');
        if first != '-' && first != 'd' {
            return Err(AppError::invalid(format!(
                "backup archive contains forbidden non-file entry: {trimmed}"
            )));
        }
        // Check the entry path (last whitespace-separated token; also reject ` -> ` link syntax).
        if trimmed.contains(" -> ") || trimmed.contains(" link to ") {
            return Err(AppError::invalid("backup archive contains forbidden link entry"));
        }
        let path_part = trimmed.split_whitespace().last().unwrap_or("");
        if path_part.starts_with('/') {
            return Err(AppError::invalid(format!(
                "backup archive contains absolute path '{path_part}'"
            )));
        }
        for comp in Path::new(path_part).components() {
            if matches!(comp, Component::ParentDir | Component::RootDir | Component::Prefix(_)) {
                return Err(AppError::invalid(format!(
                    "backup archive contains unsafe path component in '{path_part}'"
                )));
            }
        }
    }
    Ok(())
}

/// Safely resolve a validated relative regular file strictly inside `root` (rejecting symlinks & traversal).
fn safe_regular_file_under(root: &Path, rel: &str) -> AppResult<PathBuf> {
    let rel_path = Path::new(rel);
    if rel_path.is_absolute() {
        return Err(AppError::invalid(format!("absolute path forbidden: '{rel}'")));
    }
    for comp in rel_path.components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(AppError::invalid(format!("unsafe path component in '{rel}'")));
        }
    }
    let joined = root.join(rel_path);
    let meta = std::fs::symlink_metadata(&joined)?;
    if !meta.file_type().is_file() {
        return Err(AppError::invalid(format!("'{rel}' is not a regular file")));
    }
    let canon_root = std::fs::canonicalize(root)?;
    let canon_file = std::fs::canonicalize(&joined)?;
    if !canon_file.starts_with(&canon_root) {
        return Err(AppError::invalid(format!("path '{rel}' escapes archive root")));
    }
    Ok(canon_file)
}

/// Restore a backup archive into a fresh, completely empty `target_data_dir`.
pub async fn restore_backup(
    archive: &Path,
    target_data_dir: &Path,
    max_push_bytes: u64,
    timeout_secs: u64,
) -> AppResult<BackupManifest> {
    if target_data_dir.exists() {
        let mut entries = std::fs::read_dir(target_data_dir)?;
        if entries.next().is_some() {
            return Err(AppError::conflict(
                "target data_dir must be absent or completely empty (prevents stale WAL/repo corruption)",
            ));
        }
    }

    validate_tar_archive_safety(archive)?;

    let unpack = TempDir::new()?;
    let tar_out = Command::new("tar")
        .args(["-xzf"])
        .arg(archive)
        .args(["-C"])
        .arg(unpack.path())
        .output()?;
    if !tar_out.status.success() {
        return Err(AppError::invalid(format!(
            "failed extracting backup archive: {}",
            String::from_utf8_lossy(&tar_out.stderr).trim()
        )));
    }

    let manifest_file = safe_regular_file_under(unpack.path(), "manifest.json")?;
    let manifest_bytes = std::fs::read(manifest_file)?;
    let manifest: BackupManifest = serde_json::from_slice(&manifest_bytes)?;
    if manifest.schema_version != BACKUP_SCHEMA_VERSION {
        return Err(AppError::invalid(format!(
            "unsupported backup schema_version {}",
            manifest.schema_version
        )));
    }
    if manifest.db_file != "servegit.db" {
        return Err(AppError::invalid("manifest db_file must be 'servegit.db'"));
    }

    let db_src = safe_regular_file_under(unpack.path(), &manifest.db_file)?;
    let db_bytes = std::fs::read(&db_src)?;
    if sha256_hex(&db_bytes) != manifest.db_sha256 {
        return Err(AppError::conflict("backup servegit.db SHA-256 mismatch"));
    }

    std::fs::create_dir_all(target_data_dir)?;
    std::fs::write(target_data_dir.join("servegit.db"), &db_bytes)?;

    let repos_dir = target_data_dir.join("repos");
    std::fs::create_dir_all(&repos_dir)?;

    for entry in &manifest.repos {
        validate_slug(&entry.org).map_err(AppError::invalid)?;
        validate_slug(&entry.name).map_err(AppError::invalid)?;
        validate_branch_name(&entry.default_branch).map_err(AppError::invalid)?;

        let dst_repo = repos_dir.join(&entry.org).join(format!("{}.git", entry.name));
        if entry.empty {
            git::init_bare_repo(&dst_repo, &entry.default_branch, max_push_bytes, timeout_secs)
                .await?;
            continue;
        }
        let expected_rel = format!("repos/{}__{}.bundle", entry.org, entry.name);
        let rel = entry
            .bundle_file
            .as_deref()
            .ok_or_else(|| AppError::invalid("missing bundle_file in manifest"))?;
        if rel != expected_rel {
            return Err(AppError::invalid(format!(
                "unexpected bundle_file '{rel}' (expected '{expected_rel}')"
            )));
        }
        let bundle_path = safe_regular_file_under(unpack.path(), rel)?;
        let b_bytes = std::fs::read(&bundle_path)?;
        if entry.sha256.as_deref() != Some(sha256_hex(&b_bytes).as_str()) {
            return Err(AppError::conflict(format!(
                "bundle SHA-256 mismatch for {}/{}",
                entry.org, entry.name
            )));
        }

        if let Some(parent) = dst_repo.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let out = git::run_git_output(
            None,
            &[
                "clone",
                "--mirror",
                "--",
                bundle_path.to_str().unwrap_or(""),
                dst_repo.to_str().unwrap_or(""),
            ],
            None,
            timeout_secs.max(120),
        )
        .await?;
        if !out.status.success() {
            return Err(AppError::git(format!(
                "git clone --mirror from bundle failed for {}/{}: {}",
                entry.org,
                entry.name,
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        let _ = git::run_git_output(
            Some(&dst_repo),
            &["remote", "remove", "origin"],
            None,
            timeout_secs,
        )
        .await;
        git::configure_bare_repo(&dst_repo, max_push_bytes, timeout_secs).await?;
    }

    Ok(manifest)
}

/// Automated restore-test: unpacks archive into a temporary directory, restores all bundles,
/// runs SQLite integrity + foreign-key checks, and verifies every open PR's `head_oid` exists!
pub async fn verify_backup_restore_test(
    archive: &Path,
    timeout_secs: u64,
) -> AppResult<BackupVerifyResult> {
    let tmp = TempDir::new()?;
    let target = tmp.path().join("restored");
    let manifest = restore_backup(archive, &target, 104_857_600, timeout_secs).await?;

    let mut errors = Vec::new();

    let db_path = target.join("servegit.db");
    let conn = Connection::open(&db_path)?;
    let integrity: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
    if integrity != "ok" {
        errors.push(format!("SQLite integrity_check failed: {integrity}"));
    }
    let mut fk_stmt = conn.prepare("PRAGMA foreign_key_check")?;
    let fk_rows = fk_stmt.query_map([], |_| Ok(()))?.count();
    if fk_rows > 0 {
        errors.push(format!("SQLite foreign_key_check found {fk_rows} violations"));
    }
    drop(fk_stmt);

    let mut pr_stmt = conn.prepare(
        "SELECT o.slug, r.name, pr.number, pr.head_oid
         FROM pull_requests pr
         JOIN repos r ON r.id = pr.repo_id
         JOIN orgs o ON o.id = r.org_id
         WHERE pr.state = 'open'",
    )?;
    let open_prs: Vec<(String, String, i64, String)> = pr_stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    drop(pr_stmt);
    drop(conn);

    let _ = Db::open(&db_path, "default")?;

    let mut open_prs_verified = 0usize;
    for (org, name, num, head_oid) in open_prs {
        if validate_slug(&org).is_err() || validate_slug(&name).is_err() {
            errors.push(format!("invalid org/repo slug in DB: {org}/{name}"));
            continue;
        }
        let repo_path = target.join("repos").join(&org).join(format!("{name}.git"));
        match git::resolve_commit(&repo_path, &head_oid, timeout_secs).await {
            Ok(_) => open_prs_verified += 1,
            Err(e) => errors.push(format!("{org}/{name} PR #{num} missing head {head_oid}: {e}")),
        }
    }

    Ok(BackupVerifyResult {
        ok: errors.is_empty(),
        schema_version: manifest.schema_version,
        repos_verified: manifest.repos.len(),
        open_prs_verified,
        errors,
    })
}
