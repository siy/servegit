use crate::error::{AppError, AppResult};
use servegit_core::{ChangedFile, ChangedFilesSummary, EMPTY_TREE_OID, ZERO_OID, validate_oid};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::Mutex;

#[derive(Debug, Clone)]
pub struct RefUpdate {
    pub ref_name: String,
    pub old_oid: String,
    pub new_oid: String,
}

#[derive(Clone)]
pub struct RepoCoordinator {
    locks: Arc<std::sync::Mutex<HashMap<i64, Arc<Mutex<()>>>>>,
}

impl Default for RepoCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl RepoCoordinator {
    pub fn new() -> Self {
        Self {
            locks: Arc::new(std::sync::Mutex::new(HashMap::new())),
        }
    }

    pub async fn lock_repo(&self, repo_id: i64) -> tokio::sync::OwnedMutexGuard<()> {
        let mutex = {
            let mut map = self.locks.lock().expect("repo coordinator mutex poisoned");
            map.entry(repo_id)
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        mutex.lock_owned().await
    }
}

/// Exclusive single-instance advisory lock for `<data_dir>/servegitd.pid.lock`.
pub struct InstanceLock {
    _file: File,
}

pub fn acquire_instance_lock(lock_path: &Path) -> AppResult<InstanceLock> {
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_path)?;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        return Err(AppError::conflict(format!(
            "another servegitd instance already holds {}",
            lock_path.display()
        )));
    }
    Ok(InstanceLock { _file: file })
}

/// What makes git force to the disk what it writes, before it answers. Each git of the server gets it in its environment,
/// which its children inherit and which wins over the file of the repository; the file has it for a git run by hand.
const FORCED_TO_DISK: [(&str, &str); 2] = [
    // Loose objects, packs and refs. Git's default leaves out the first and the last.
    ("core.fsync", "committed,reference"),
    // On a Mac git's default only hands the data to the drive, which may still hold it in its cache when the power goes.
    ("core.fsyncMethod", "fsync"),
];

/// Build a hardened `git` command with cleared environment and `kill_on_drop(true)`.
pub fn git_command() -> Command {
    let mut cmd = Command::new("git");
    cmd.env_clear();
    let path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin:/usr/local/bin".into());
    cmd.env("PATH", path);
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd.env("GIT_CONFIG_COUNT", FORCED_TO_DISK.len().to_string());
    for (i, (key, val)) in FORCED_TO_DISK.iter().enumerate() {
        cmd.env(format!("GIT_CONFIG_KEY_{i}"), key).env(format!("GIT_CONFIG_VALUE_{i}"), val);
    }
    cmd.kill_on_drop(true);
    cmd
}

/// Run git concurrently driving stdin + stdout + stderr inside a single timeout (no pipe deadlock).
pub async fn run_git_output(
    repo_path: Option<&Path>,
    args: &[&str],
    stdin_bytes: Option<&[u8]>,
    timeout_secs: u64,
) -> AppResult<std::process::Output> {
    let mut cmd = git_command();
    if let Some(dir) = repo_path {
        cmd.arg("--git-dir").arg(dir);
    }
    cmd.args(args);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    if stdin_bytes.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| AppError::git(format!("failed to spawn git: {e}")))?;

    let mut child_stdin = child.stdin.take();
    let mut child_stdout = child.stdout.take();
    let mut child_stderr = child.stderr.take();

    let fut = async {
        let write_fut = async {
            if let (Some(bytes), Some(mut sin)) = (stdin_bytes, child_stdin.take()) {
                // Ignore BrokenPipe so we still collect git's actual stderr error message!
                let _ = sin.write_all(bytes).await;
                let _ = sin.shutdown().await;
            }
        };
        let out_fut = async {
            let mut buf = Vec::new();
            if let Some(mut sout) = child_stdout.take() {
                let _ = sout.read_to_end(&mut buf).await;
            }
            buf
        };
        let err_fut = async {
            let mut buf = Vec::new();
            if let Some(mut serr) = child_stderr.take() {
                let _ = serr.read_to_end(&mut buf).await;
            }
            buf
        };
        let (_, stdout, stderr) = tokio::join!(write_fut, out_fut, err_fut);
        let status = child
            .wait()
            .await
            .map_err(|e| AppError::git(format!("failed waiting for git: {e}")))?;
        Ok::<std::process::Output, AppError>(std::process::Output {
            status,
            stdout,
            stderr,
        })
    };

    tokio::time::timeout(Duration::from_secs(timeout_secs), fut)
        .await
        .map_err(|_| AppError::git(format!("git command timed out after {timeout_secs}s")))?
}

/// Startup check: require Git >= 2.45 (`--merge-base` 2.40 + raw tree OIDs 2.45).
pub async fn verify_git_version() -> AppResult<(u32, u32)> {
    let needed = |found: &str| AppError::git(format!("servegit needs git 2.45 or newer on its PATH, found {found}"));
    let out = git_command().arg("--version").stdin(Stdio::null()).output().await;
    let out = out.map_err(|e| needed(&format!("none ({e})")))?;
    let text = String::from_utf8_lossy(&out.stdout);
    match parse_git_version(&text) {
        Some(version) if out.status.success() && version >= (2, 45) => Ok(version),
        _ => Err(needed(&format!("\"{}\"", text.trim()))),
    }
}

pub fn parse_git_version(s: &str) -> Option<(u32, u32)> {
    let token = s.split_whitespace().nth(2)?;
    let mut parts = token.split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    let minor: u32 = parts.next()?.parse().ok()?;
    Some((major, minor))
}

/// Initialize a bare repository and disable all automatic background Git maintenance.
pub async fn init_bare_repo(
    repo_path: &Path,
    default_branch: &str,
    max_push_bytes: u64,
    timeout_secs: u64,
) -> AppResult<()> {
    if let Some(parent) = repo_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let path_str = repo_path
        .to_str()
        .ok_or_else(|| AppError::internal("non-UTF8 repo path"))?;
    let init = run_git_output(
        None,
        &["init", "--bare", "--initial-branch", default_branch, "--", path_str],
        None,
        timeout_secs,
    )
    .await?;
    if !init.status.success() {
        return Err(AppError::git(format!(
            "git init --bare failed: {}",
            String::from_utf8_lossy(&init.stderr).trim()
        )));
    }
    if let Err(e) = configure_bare_repo(repo_path, max_push_bytes, timeout_secs).await {
        let _ = std::fs::remove_dir_all(repo_path);
        return Err(e);
    }
    Ok(())
}

/// At the creation of a repository and at every start: an older one, or one from a backup, gets what it lacks.
pub async fn configure_bare_repo(
    repo_path: &Path,
    max_push_bytes: u64,
    timeout_secs: u64,
) -> AppResult<()> {
    let max_bytes_str = max_push_bytes.to_string();
    let settings = [
        ("gc.auto", "0"),
        ("receive.autogc", "false"),
        ("maintenance.auto", "false"),
        ("fetch.writeCommitGraph", "false"),
        ("transfer.fsckObjects", "true"),
        ("receive.maxInputSize", max_bytes_str.as_str()),
    ];
    let list = run_git_output(Some(repo_path), &["config", "--local", "--list", "-z"], None, timeout_secs).await?;
    let list = String::from_utf8_lossy(&list.stdout);
    for (key, val) in FORCED_TO_DISK.into_iter().chain(settings) {
        let there = format!("{}\n{val}", key.to_lowercase());
        if list.split('\0').any(|setting| setting == there) {
            continue;
        }
        let out = run_git_output(Some(repo_path), &["config", key, val], None, timeout_secs).await?;
        if !out.status.success() {
            return Err(AppError::git(format!(
                "git config {key} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
    }
    Ok(())
}

/// Verify `<spec>` resolves to an existing commit object, returning its 40-char OID.
pub async fn resolve_commit(
    repo_path: &Path,
    spec: &str,
    timeout_secs: u64,
) -> AppResult<String> {
    let query = format!("{spec}^{{commit}}");
    let out = run_git_output(
        Some(repo_path),
        &["rev-parse", "--verify", "--quiet", "--end-of-options", &query],
        None,
        timeout_secs,
    )
    .await?;
    if !out.status.success() {
        return Err(AppError::invalid(format!(
            "commit '{spec}' does not exist in repository"
        )));
    }
    let oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    validate_oid(&oid).map_err(AppError::git)?;
    Ok(oid)
}

/// Resolve an exact full ref name (e.g. `refs/heads/main`) to its OID, or `None` if absent.
pub async fn resolve_ref(
    repo_path: &Path,
    ref_name: &str,
    timeout_secs: u64,
) -> AppResult<Option<String>> {
    let out = run_git_output(
        Some(repo_path),
        &["show-ref", "--verify", "--hash", "--", ref_name],
        None,
        timeout_secs,
    )
    .await?;
    if !out.status.success() {
        return Ok(None);
    }
    let oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if oid.is_empty() {
        return Ok(None);
    }
    validate_oid(&oid).map_err(AppError::git)?;
    Ok(Some(oid))
}

/// As `resolve_ref`, but `None` only if there is no such ref: one which cannot be read is an error.
pub async fn read_ref(repo_path: &Path, ref_name: &str, timeout_secs: u64) -> AppResult<Option<String>> {
    if let Some(oid) = resolve_ref(repo_path, ref_name, timeout_secs).await? {
        return Ok(Some(oid));
    }
    // 2 is git's answer for "no such ref".
    let args = ["show-ref", "--exists", ref_name];
    let out = run_git_output(Some(repo_path), &args, None, timeout_secs).await?;
    match out.status.code() {
        Some(2) => Ok(None),
        _ => Err(AppError::git(format!("{ref_name} cannot be read: {}", String::from_utf8_lossy(&out.stderr).trim()))),
    }
}

/// List all refs under `prefix` as `(ref_name, oid)`. Empty `prefix` lists all refs.
pub async fn list_refs(
    repo_path: &Path,
    prefix: &str,
    timeout_secs: u64,
) -> AppResult<Vec<(String, String)>> {
    let args: Vec<&str> = if prefix.is_empty() {
        vec!["for-each-ref", "--format=%(refname) %(objectname)"]
    } else {
        vec!["for-each-ref", "--format=%(refname) %(objectname)", "--", prefix]
    };
    let out = run_git_output(Some(repo_path), &args, None, timeout_secs).await?;
    if !out.status.success() {
        return Err(AppError::git(format!(
            "git for-each-ref failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    let mut refs = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if let Some((name, oid)) = line.split_once(' ') {
            refs.push((name.to_string(), oid.to_string()));
        }
    }
    Ok(refs)
}

pub async fn is_ancestor(
    repo_path: &Path,
    ancestor: &str,
    descendant: &str,
    timeout_secs: u64,
) -> AppResult<bool> {
    validate_oid(ancestor).map_err(AppError::invalid)?;
    validate_oid(descendant).map_err(AppError::invalid)?;
    let out = run_git_output(
        Some(repo_path),
        &["merge-base", "--is-ancestor", ancestor, descendant],
        None,
        timeout_secs,
    )
    .await?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(AppError::git(format!(
            "git merge-base --is-ancestor failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))),
    }
}

pub async fn merge_base(
    repo_path: &Path,
    a: &str,
    b: &str,
    timeout_secs: u64,
) -> AppResult<Option<String>> {
    validate_oid(a).map_err(AppError::invalid)?;
    validate_oid(b).map_err(AppError::invalid)?;
    let out = run_git_output(Some(repo_path), &["merge-base", a, b], None, timeout_secs).await?;
    if out.status.success() {
        let oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !oid.is_empty() {
            return Ok(Some(oid));
        }
    }
    Ok(None)
}

/// The commits a PR brings: reachable from its head, not from its base branch nor from the head it stands on.
pub async fn commits_of(repo_path: &Path, head: &str, base_branch: &str, below: Option<&str>, timeout_secs: u64) -> AppResult<std::collections::HashSet<String>> {
    validate_oid(head).map_err(AppError::invalid)?;
    let not_base = format!("^refs/heads/{base_branch}");
    let not_below = below.map(|b| format!("^{b}"));
    let mut args = vec!["rev-list", head, not_base.as_str()];
    args.extend(not_below.as_deref());
    let out = run_git_output(Some(repo_path), &args, None, timeout_secs).await?;
    if !out.status.success() {
        return Err(AppError::internal(format!("git rev-list failed: {}", String::from_utf8_lossy(&out.stderr).trim())));
    }
    Ok(String::from_utf8_lossy(&out.stdout).lines().map(str::to_string).collect())
}

/// Atomically apply one or more ref updates using NUL-delimited `git update-ref --stdin -z`.
/// Retries briefly on transient `packed-refs.lock` contention.
pub async fn update_refs_atomic(
    repo_path: &Path,
    updates: &[RefUpdate],
    timeout_secs: u64,
) -> AppResult<()> {
    if updates.is_empty() {
        return Ok(());
    }
    let mut script = Vec::new();
    script.extend_from_slice(b"start\0");
    for u in updates {
        if u.ref_name.is_empty()
            || u.ref_name.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r')
        {
            return Err(AppError::invalid(format!("invalid ref name '{}'", u.ref_name)));
        }
        validate_oid(&u.old_oid).map_err(AppError::invalid)?;
        validate_oid(&u.new_oid).map_err(AppError::invalid)?;
        if u.new_oid == ZERO_OID {
            script.extend_from_slice(b"delete ");
            script.extend_from_slice(u.ref_name.as_bytes());
            script.push(0);
            if u.old_oid != ZERO_OID {
                script.extend_from_slice(u.old_oid.as_bytes());
            }
            script.push(0);
        } else {
            script.extend_from_slice(b"update ");
            script.extend_from_slice(u.ref_name.as_bytes());
            script.push(0);
            script.extend_from_slice(u.new_oid.as_bytes());
            script.push(0);
            script.extend_from_slice(u.old_oid.as_bytes());
            script.push(0);
        }
    }
    script.extend_from_slice(b"prepare\0commit\0");

    let mut last_err = String::new();
    for attempt in 0..5 {
        let out = run_git_output(
            Some(repo_path),
            &["update-ref", "--stdin", "-z"],
            Some(&script),
            timeout_secs,
        )
        .await?;
        if out.status.success() {
            return Ok(());
        }
        last_err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let is_lock_contention = last_err.contains(".lock")
            && (last_err.contains("Unable to create") || last_err.contains("File exists"));
        if is_lock_contention && attempt < 4 {
            tokio::time::sleep(Duration::from_millis(25 * (attempt as u64 + 1))).await;
            continue;
        }
        break;
    }

    if (last_err.contains("is at") && last_err.contains("but expected"))
        || (last_err.contains("cannot lock ref") && last_err.contains("expected"))
        || last_err.contains("reference already exists")
    {
        return Err(AppError::conflict(format!(
            "ref compare-and-swap failed: {last_err}"
        )));
    }
    Err(AppError::git(format!("git update-ref failed: {last_err}")))
}

/// Compute structured changed files from an explicit base tree/commit to `head_oid`.
/// When `use_merge_base` is true, computes three-dot diff (`merge-base(base, head)..head`);
/// when false (e.g. virtual stack base tree `V_tree`), diffs `base_oid..head_oid` directly.
pub async fn changed_files_from_base(
    repo_path: &Path,
    base_oid: &str,
    head_oid: &str,
    use_merge_base: bool,
    limit: u32,
    timeout_secs: u64,
) -> AppResult<ChangedFilesSummary> {
    let effective_base = if base_oid == ZERO_OID {
        EMPTY_TREE_OID.to_string()
    } else if use_merge_base {
        match merge_base(repo_path, base_oid, head_oid, timeout_secs).await? {
            Some(mb) => mb,
            None => EMPTY_TREE_OID.to_string(),
        }
    } else {
        base_oid.to_string()
    };

    let mut cmd = git_command();
    cmd.arg("--git-dir")
        .arg(repo_path)
        .args([
            "-c",
            "diff.renameLimit=1000",
            "diff",
            "--name-status",
            "-z",
            "-M",
            &effective_base,
            head_oid,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| AppError::git(format!("failed spawning git diff: {e}")))?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| AppError::git("missing git diff stdout"))?;
    let mut stderr = child.stderr.take();
    let mut reader = BufReader::new(stdout);
    let max_files = limit as usize;

    let parse_fut = async {
        let mut files = Vec::new();
        let mut truncated = false;
        let mut buf = Vec::new();

        loop {
            buf.clear();
            let n = reader.read_until(0, &mut buf).await?;
            if n == 0 {
                break;
            }
            if buf.last() == Some(&0) {
                buf.pop();
            }
            if buf.is_empty() {
                continue;
            }
            let status = String::from_utf8_lossy(&buf).to_string();
            let is_rename_or_copy = status.starts_with('R') || status.starts_with('C');

            let item = if is_rename_or_copy {
                let Some(old_path) = read_nul_string(&mut reader).await? else {
                    break;
                };
                let Some(new_path) = read_nul_string(&mut reader).await? else {
                    break;
                };
                ChangedFile {
                    path: new_path,
                    status,
                    old_path: Some(old_path),
                }
            } else {
                let Some(path) = read_nul_string(&mut reader).await? else {
                    break;
                };
                ChangedFile {
                    path,
                    status,
                    old_path: None,
                }
            };

            if files.len() >= max_files {
                truncated = true;
                let _ = child.kill().await;
                break;
            }
            files.push(item);
        }

        if !truncated {
            let status = child.wait().await?;
            if !status.success() {
                let mut err_buf = Vec::new();
                if let Some(mut serr) = stderr.take() {
                    let _ = serr.read_to_end(&mut err_buf).await;
                }
                return Err(AppError::git(format!(
                    "git diff failed: {}",
                    String::from_utf8_lossy(&err_buf).trim()
                )));
            }
        } else {
            let _ = child.wait().await;
        }

        Ok(ChangedFilesSummary {
            base_oid: base_oid.to_string(),
            head_oid: head_oid.to_string(),
            truncated,
            files,
        })
    };

    tokio::time::timeout(Duration::from_secs(timeout_secs), parse_fut)
        .await
        .map_err(|_| AppError::git(format!("git diff timed out after {timeout_secs}s")))?
}

/// Compute structured changed files using three-dot semantics (`merge-base(base, head)..head`).
pub async fn changed_files(
    repo_path: &Path,
    base_oid: &str,
    head_oid: &str,
    limit: u32,
    timeout_secs: u64,
) -> AppResult<ChangedFilesSummary> {
    changed_files_from_base(repo_path, base_oid, head_oid, true, limit, timeout_secs).await
}

async fn read_nul_string<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
) -> std::io::Result<Option<String>> {
    let mut buf = Vec::new();
    let n = reader.read_until(0, &mut buf).await?;
    if n == 0 {
        return Ok(None);
    }
    if buf.last() == Some(&0) {
        buf.pop();
    }
    Ok(Some(String::from_utf8_lossy(&buf).to_string()))
}

pub fn parse_name_status_z(bytes: &[u8], limit: usize) -> (Vec<ChangedFile>, bool) {
    let mut parts = bytes.split(|&b| b == 0).filter(|s| !s.is_empty());
    let mut files = Vec::new();
    let mut truncated = false;

    while let Some(status_bytes) = parts.next() {
        let status = String::from_utf8_lossy(status_bytes).to_string();
        let is_rename_or_copy = status.starts_with('R') || status.starts_with('C');

        let item = if is_rename_or_copy {
            let Some(old_b) = parts.next() else { break };
            let Some(new_b) = parts.next() else { break };
            ChangedFile {
                path: String::from_utf8_lossy(new_b).to_string(),
                status,
                old_path: Some(String::from_utf8_lossy(old_b).to_string()),
            }
        } else {
            let Some(path_b) = parts.next() else { break };
            ChangedFile {
                path: String::from_utf8_lossy(path_b).to_string(),
                status,
                old_path: None,
            }
        };

        if files.len() >= limit {
            truncated = true;
            break;
        }
        files.push(item);
    }

    (files, truncated)
}

/// Safe startup stale-lock cleanup:
/// Fails closed if `ps` fails or any live `git` executable references `repos_dir`.
pub fn reap_stale_locks(repos_dir: &Path) -> AppResult<usize> {
    if !repos_dir.exists() {
        return Ok(0);
    }
    let canonical = std::fs::canonicalize(repos_dir).unwrap_or_else(|_| repos_dir.to_path_buf());
    let canonical_s = canonical.to_string_lossy();
    let raw_s = repos_dir.to_string_lossy();

    let output = std::process::Command::new("ps")
        .args(["-ww", "-eo", "comm=,args="])
        .output()
        .map_err(|e| AppError::internal(format!("failed running ps to verify no live git writers: {e}")))?;
    if !output.status.success() {
        return Err(AppError::internal(
            "refusing to reap git locks because `ps` exited non-zero",
        ));
    }

    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        let trimmed = line.trim_start();
        let Some((comm, args)) = trimmed.split_once(char::is_whitespace) else {
            continue;
        };
        let comm_base = Path::new(comm)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(comm);
        let is_git_proc = comm_base == "git" || comm_base.starts_with("git-");
        if is_git_proc
            && (args.contains(canonical_s.as_ref()) || (!raw_s.is_empty() && args.contains(raw_s.as_ref())))
        {
            return Err(AppError::conflict(format!(
                "refusing to reap git locks while a live git process references {}: {}",
                canonical_s,
                args.trim()
            )));
        }
    }

    let mut removed = 0usize;
    let mut stack = vec![repos_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file() && is_known_git_lock_file(&path) {
                if std::fs::remove_file(&path).is_ok() {
                    removed += 1;
                }
            }
        }
    }
    Ok(removed)
}

/// What a killed push (`tmp_objdir-*`) or repack (`pack/tmp_*`) left in one repository. Only while no git works
/// there, and only in these two folders: a branch or a repository may have such a name.
pub fn remove_leftover_objects(repo: &Path) -> AppResult<usize> {
    let mut removed = 0;
    for (folder, prefix) in [("objects", "tmp_objdir-"), ("objects/pack", "tmp_")] {
        for entry in std::fs::read_dir(repo.join(folder))? {
            let entry = entry?;
            if !entry.file_name().to_string_lossy().starts_with(prefix) {
                continue;
            }
            if entry.file_type()?.is_dir() {
                std::fs::remove_dir_all(entry.path())?;
            } else {
                std::fs::remove_file(entry.path())?;
            }
            removed += 1;
        }
    }
    Ok(removed)
}

fn is_known_git_lock_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if matches!(
        name,
        "packed-refs.lock" | "config.lock" | "HEAD.lock" | "shallow.lock"
    ) {
        return true;
    }
    if name.ends_with(".lock") {
        return path
            .components()
            .any(|c| c.as_os_str() == "refs" || c.as_os_str() == "objects");
    }
    false
}

/// Atomically ensure `<hooks_dir>/pre-receive` is a symlink to the `servegitd` executable.
pub fn ensure_pre_receive_symlink(
    hooks_dir: &Path,
    binary_override: Option<&Path>,
) -> AppResult<PathBuf> {
    std::fs::create_dir_all(hooks_dir)?;
    let hook_path = hooks_dir.join("pre-receive");
    let tmp_path = hooks_dir.join(format!(".pre-receive.tmp.{}", std::process::id()));
    let exe = match binary_override {
        Some(p) => p.to_path_buf(),
        None => std::env::current_exe()?,
    };
    if tmp_path.symlink_metadata().is_ok() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    std::os::unix::fs::symlink(&exe, &tmp_path)?;
    std::fs::rename(&tmp_path, &hook_path)?;
    Ok(hook_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_git_versions() {
        assert_eq!(parse_git_version("git version 2.54.0 (Apple Git-157)"), Some((2, 54)));
        assert_eq!(parse_git_version("git version 2.45.1"), Some((2, 45)));
        assert_eq!(parse_git_version("git version 2.40.0"), Some((2, 40)));
    }

    #[test]
    fn parses_nul_delimited_name_status_with_renames_and_truncation() {
        let raw = b"A\0src/new file.rs\0R100\0old/path.rs\0new/path.rs\0M\0Cargo.toml\0";
        let (files, truncated) = parse_name_status_z(raw, 2);
        assert!(truncated);
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].status, "A");
        assert_eq!(files[0].path, "src/new file.rs");
        assert_eq!(files[1].status, "R100");
        assert_eq!(files[1].old_path.as_deref(), Some("old/path.rs"));
        assert_eq!(files[1].path, "new/path.rs");
    }
}
