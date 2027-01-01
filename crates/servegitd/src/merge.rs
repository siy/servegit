use crate::error::{AppError, AppResult};
use crate::git::{self, run_git_output};
use servegit_core::{MergeDriverKind, MergeDriverRule, ZERO_OID, glob_match, validate_oid};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use tempfile::TempDir;

#[derive(Debug, Clone)]
pub enum MergeOutcome {
    Clean { tree_oid: String },
    Conflict { files: Vec<String>, message: String },
}

#[derive(Debug, Clone)]
struct ConflictStages {
    base: Option<(String, String)>,   // (mode, oid)
    ours: Option<(String, String)>,   // (mode, oid)
    theirs: Option<(String, String)>, // (mode, oid)
}

/// Resolve any commit or tree-ish to its 40-char tree OID.
pub async fn rev_tree(repo_path: &Path, spec: &str, timeout_secs: u64) -> AppResult<String> {
    let query = format!("{spec}^{{tree}}");
    let out = run_git_output(
        Some(repo_path),
        &["rev-parse", "--verify", "--quiet", "--end-of-options", &query],
        None,
        timeout_secs,
    )
    .await?;
    if !out.status.success() {
        return Err(AppError::git(format!("cannot resolve tree for '{spec}'")));
    }
    let oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    validate_oid(&oid).map_err(AppError::git)?;
    Ok(oid)
}

/// Create a commit object in a bare repository without touching any working tree.
pub async fn first_parent(repo_path: &Path, commit: &str, timeout_secs: u64) -> AppResult<String> {
    git::resolve_commit(repo_path, &format!("{commit}^1"), timeout_secs).await
}

pub async fn commit_tree(
    repo_path: &Path,
    tree_oid: &str,
    parents: &[&str],
    message: &str,
    author_name: &str,
    author_email: &str,
    timeout_secs: u64,
) -> AppResult<String> {
    validate_oid(tree_oid).map_err(AppError::invalid)?;
    let mut cmd = git::git_command();
    cmd.arg("--git-dir")
        .arg(repo_path)
        .env("GIT_AUTHOR_NAME", author_name)
        .env("GIT_AUTHOR_EMAIL", author_email)
        .env("GIT_COMMITTER_NAME", author_name)
        .env("GIT_COMMITTER_EMAIL", author_email)
        .arg("commit-tree")
        .arg(tree_oid);
    for p in parents {
        validate_oid(p).map_err(AppError::invalid)?;
        cmd.arg("-p").arg(p);
    }
    cmd.arg("-m").arg(message);

    let out = tokio::time::timeout(
        std::time::Duration::from_secs(timeout_secs),
        cmd.output(),
    )
    .await
    .map_err(|_| AppError::git("git commit-tree timed out"))??;

    if !out.status.success() {
        return Err(AppError::git(format!(
            "git commit-tree failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    let oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    validate_oid(&oid).map_err(AppError::git)?;
    Ok(oid)
}

/// Compute a 3-way merge tree using Git 2.45+ `git merge-tree --write-tree --merge-base=<base>`.
/// Both `base`, `ours`, and `theirs` may be commits OR raw tree OIDs!
/// If conflicts occur and ALL conflicted paths match server-installed `merge_drivers`
/// (loaded strictly from protected `main` config), resolves them deterministically in-process.
pub async fn merge_tree_3way(
    repo_path: &Path,
    base: &str,
    ours: &str,
    theirs: &str,
    drivers: &[MergeDriverRule],
    timeout_secs: u64,
) -> AppResult<MergeOutcome> {
    validate_oid(base).map_err(AppError::invalid)?;
    validate_oid(ours).map_err(AppError::invalid)?;
    validate_oid(theirs).map_err(AppError::invalid)?;

    let mb_flag = format!("--merge-base={base}");
    let out = run_git_output(
        Some(repo_path),
        &["merge-tree", "--write-tree", "-z", &mb_flag, ours, theirs],
        None,
        timeout_secs,
    )
    .await?;

    match out.status.code() {
        Some(0) => {
            let tree_oid = first_nul_token(&out.stdout)
                .ok_or_else(|| AppError::git("missing tree OID from git merge-tree"))?;
            validate_oid(&tree_oid).map_err(AppError::git)?;
            Ok(MergeOutcome::Clean { tree_oid })
        }
        Some(1) => {
            let (base_merged_tree, stages, messages) = parse_merge_tree_conflict_z(&out.stdout)?;
            if !drivers.is_empty() && !stages.is_empty() {
                if let Some(resolved_tree) =
                    try_resolve_with_drivers(repo_path, &base_merged_tree, &stages, drivers, timeout_secs)
                        .await?
                {
                    return Ok(MergeOutcome::Clean {
                        tree_oid: resolved_tree,
                    });
                }
            }
            let files: Vec<String> = stages.keys().cloned().collect();
            Ok(MergeOutcome::Conflict {
                files,
                message: messages,
            })
        }
        _ => Err(AppError::git(format!(
            "git merge-tree error: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))),
    }
}

/// Compute the virtual base tree for stacked PR `B` depending on `A`:
/// - `parent_base_oid`: newest commit of `A` contained in `B`
/// - `main_tip`: current protected `main` tip (used only to compute `M_in_B = merge-base(main_tip, B_head)`)
/// - If `B` has merged newer `main` (i.e., `M_in_B` is not an ancestor of `parent_base_oid`),
///   virtual base is `merge-tree(merge-base(parent_base_oid, M_in_B), parent_base_oid, M_in_B)`.
/// - Otherwise virtual base is simply `tree(parent_base_oid)`.
pub async fn compute_stack_virtual_base_tree(
    repo_path: &Path,
    parent_base_oid: &str,
    main_tip: &str,
    child_head_oid: &str,
    drivers: &[MergeDriverRule],
    timeout_secs: u64,
) -> AppResult<MergeOutcome> {
    let m_in_b = git::merge_base(repo_path, main_tip, child_head_oid, timeout_secs).await?;
    let Some(m_in_b) = m_in_b else {
        let t = rev_tree(repo_path, parent_base_oid, timeout_secs).await?;
        return Ok(MergeOutcome::Clean { tree_oid: t });
    };

    if git::is_ancestor(repo_path, &m_in_b, parent_base_oid, timeout_secs).await? {
        let t = rev_tree(repo_path, parent_base_oid, timeout_secs).await?;
        return Ok(MergeOutcome::Clean { tree_oid: t });
    }

    // B merged newer main (`m_in_b`) after branching from `parent_base_oid`.
    let common = git::merge_base(repo_path, parent_base_oid, &m_in_b, timeout_secs).await?;
    match common {
        Some(c) => merge_tree_3way(repo_path, &c, parent_base_oid, &m_in_b, drivers, timeout_secs).await,
        None => {
            let t = rev_tree(repo_path, parent_base_oid, timeout_secs).await?;
            Ok(MergeOutcome::Clean { tree_oid: t })
        }
    }
}

/// The paths whose entry differs between two trees, both names of a moved file among them. `None`, which ends an approval: the
/// list is longer than `limit`, a name is not UTF-8, or an entry is a symlink, a submodule or changed its mode.
pub async fn edited_paths(repo_path: &Path, a: &str, b: &str, limit: usize, timeout_secs: u64) -> AppResult<Option<Vec<String>>> {
    validate_oid(a).map_err(AppError::invalid)?;
    validate_oid(b).map_err(AppError::invalid)?;
    let args = ["diff-tree", "-r", "-z", "--no-renames", "--ignore-submodules=none", a, b];
    let out = run_git_output(Some(repo_path), &args, None, timeout_secs).await?;
    if !out.status.success() {
        return Err(AppError::git(format!("git diff-tree failed: {}", String::from_utf8_lossy(&out.stderr).trim())));
    }
    let mut paths = Vec::new();
    let mut tokens = out.stdout.split(|&c| c == 0).filter(|t| !t.is_empty());
    while let Some(meta) = tokens.next() {
        let meta = String::from_utf8_lossy(meta);
        let mut fields = meta.trim_start_matches(':').split(' ');
        let (Some(old), Some(new)) = (fields.next(), fields.next()) else { return Ok(None) };
        let file = |m: &str| m == "100644" || m == "100755";
        let plain = match (old, new) {
            ("000000", new) => new == "100644",
            (old, "000000") => file(old),
            (old, new) => file(old) && old == new,
        };
        let Some(Ok(path)) = tokens.next().map(std::str::from_utf8) else { return Ok(None) };
        if !plain || paths.len() >= limit {
            return Ok(None);
        }
        paths.push(path.to_string());
    }
    Ok(Some(paths))
}

/// Are all of these paths in `tree` files or nothing?
pub async fn only_files(repo_path: &Path, tree: &str, paths: &[String], timeout_secs: u64) -> AppResult<bool> {
    validate_oid(tree).map_err(AppError::invalid)?;
    let mut args = vec!["--literal-pathspecs", "ls-tree", "-z", tree, "--"];
    args.extend(paths.iter().map(String::as_str));
    let out = run_git_output(Some(repo_path), &args, None, timeout_secs).await?;
    if !out.status.success() {
        return Err(AppError::git(format!("git ls-tree failed: {}", String::from_utf8_lossy(&out.stderr).trim())));
    }
    Ok(out.stdout.split(|&c| c == 0).filter(|t| !t.is_empty()).all(|t| t.starts_with(b"100644 ") || t.starts_with(b"100755 ")))
}

/// Compute unified diff between two tree/commit OIDs (capped at `max_bytes`).
pub async fn diff_trees_text(
    repo_path: &Path,
    a: &str,
    b: &str,
    max_bytes: usize,
    timeout_secs: u64,
) -> AppResult<String> {
    validate_oid(a).map_err(AppError::invalid)?;
    validate_oid(b).map_err(AppError::invalid)?;
    let out = run_git_output(Some(repo_path), &["diff", a, b], None, timeout_secs).await?;
    if !out.status.success() {
        return Err(AppError::git(format!(
            "git diff failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    let slice = if out.stdout.len() > max_bytes {
        &out.stdout[..max_bytes]
    } else {
        &out.stdout
    };
    Ok(String::from_utf8_lossy(slice).to_string())
}

/// Replay a linear series of commits `old_base..head` onto `onto_commit` without a worktree.
/// Used for `MergeStrategy::Rebase` when landing or building batches.
pub async fn replay_commits_onto(
    repo_path: &Path,
    old_base_tree_or_commit: &str,
    head_oid: &str,
    onto_oid: &str,
    drivers: &[MergeDriverRule],
    timeout_secs: u64,
) -> AppResult<MergeOutcome> {
    // List commits in topological order from old_base..head (if old_base is a commit).
    let range = format!("{old_base_tree_or_commit}..{head_oid}");
    let rev_out = run_git_output(
        Some(repo_path),
        &["rev-list", "--reverse", "--first-parent", &range],
        None,
        timeout_secs,
    )
    .await?;

    if !rev_out.status.success() {
        // Fallback when base is a raw tree (virtual stack base): single squashed replay commit.
        return merge_tree_3way(
            repo_path,
            old_base_tree_or_commit,
            onto_oid,
            head_oid,
            drivers,
            timeout_secs,
        )
        .await;
    }

    let commits: Vec<String> = String::from_utf8_lossy(&rev_out.stdout)
        .lines()
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect();
    if commits.is_empty() {
        let t = rev_tree(repo_path, onto_oid, timeout_secs).await?;
        return Ok(MergeOutcome::Clean { tree_oid: t });
    }

    let mut current_parent = onto_oid.to_string();
    let mut last_tree = rev_tree(repo_path, onto_oid, timeout_secs).await?;

    for c in commits {
        let parent_out = run_git_output(
            Some(repo_path),
            &["rev-parse", "--verify", &format!("{c}^1")],
            None,
            timeout_secs,
        )
        .await?;
        let c_base = if parent_out.status.success() {
            String::from_utf8_lossy(&parent_out.stdout).trim().to_string()
        } else {
            servegit_core::EMPTY_TREE_OID.to_string()
        };

        match merge_tree_3way(repo_path, &c_base, &current_parent, &c, drivers, timeout_secs).await? {
            MergeOutcome::Clean { tree_oid } => {
                let msg_out = run_git_output(
                    Some(repo_path),
                    &["log", "-1", "--format=%B", &c],
                    None,
                    timeout_secs,
                )
                .await?;
                let msg = String::from_utf8_lossy(&msg_out.stdout).to_string();
                let new_commit = commit_tree(
                    repo_path,
                    &tree_oid,
                    &[&current_parent],
                    msg.trim(),
                    "servegit",
                    "servegit@local",
                    timeout_secs,
                )
                .await?;
                last_tree = tree_oid;
                current_parent = new_commit;
            }
            conflict => return Ok(conflict),
        }
    }
    let _ = last_tree;
    // Return the final commit OID via Clean? Note callers needing commit vs tree use merge_pr_onto.
    let final_tree = rev_tree(repo_path, &current_parent, timeout_secs).await?;
    Ok(MergeOutcome::Clean {
        tree_oid: final_tree,
    })
}

fn first_nul_token(bytes: &[u8]) -> Option<String> {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    let s = String::from_utf8_lossy(&bytes[..end]).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

/// Parse `git merge-tree --write-tree -z` conflict output.
/// Format: `<tree_oid>\0<mode> <oid> <stage>\t<path>\0...\0<messages...>`
fn parse_merge_tree_conflict_z(
    bytes: &[u8],
) -> AppResult<(String, BTreeMap<String, ConflictStages>, String)> {
    let mut iter = bytes.split(|&b| b == 0);
    let tree_oid = iter
        .next()
        .map(|b| String::from_utf8_lossy(b).trim().to_string())
        .ok_or_else(|| AppError::git("empty merge-tree output"))?;
    validate_oid(&tree_oid).map_err(AppError::git)?;

    let mut stages: BTreeMap<String, ConflictStages> = BTreeMap::new();
    let mut messages = Vec::new();
    let mut in_messages = false;

    for token in iter {
        if token.is_empty() {
            in_messages = true;
            continue;
        }
        let s = String::from_utf8_lossy(token);
        if !in_messages {
            if let Some((meta, path)) = s.split_once('\t') {
                let parts: Vec<&str> = meta.split_whitespace().collect();
                if parts.len() == 3 {
                    let mode = parts[0].to_string();
                    let oid = parts[1].to_string();
                    let stage = parts[2];
                    let entry = stages.entry(path.to_string()).or_insert_with(|| ConflictStages {
                        base: None,
                        ours: None,
                        theirs: None,
                    });
                    match stage {
                        "1" => entry.base = Some((mode, oid)),
                        "2" => entry.ours = Some((mode, oid)),
                        "3" => entry.theirs = Some((mode, oid)),
                        _ => {}
                    }
                    continue;
                }
            }
            // If format switched to messages without double-NUL
            in_messages = true;
            messages.push(s.to_string());
        } else {
            messages.push(s.to_string());
        }
    }

    Ok((tree_oid, stages, messages.join("\n")))
}

async fn try_resolve_with_drivers(
    repo_path: &Path,
    merged_tree_oid: &str,
    conflicts: &BTreeMap<String, ConflictStages>,
    drivers: &[MergeDriverRule],
    timeout_secs: u64,
) -> AppResult<Option<String>> {
    // Every single conflicted file MUST match a server-installed driver and resolve cleanly.
    let mut resolved_blobs: Vec<(String, String, String)> = Vec::new();

    for (path, st) in conflicts {
        let Some(rule) = drivers.iter().find(|r| glob_match(&r.path_glob, path)) else {
            return Ok(None);
        };
        // Require regular file 3-way content conflict (all 3 stages present, regular files only, clean 3-way mode merge).
        let (Some((bm, b_oid)), Some((om, o_oid)), Some((tm, t_oid))) =
            (&st.base, &st.ours, &st.theirs)
        else {
            return Ok(None);
        };
        let is_reg = |m: &str| m == "100644" || m == "100755";
        if !(is_reg(bm) && is_reg(om) && is_reg(tm)) {
            return Ok(None);
        }
        let merged_mode = if om == tm || tm == bm {
            om.clone()
        } else if om == bm {
            tm.clone()
        } else {
            return Ok(None);
        };

        let Ok(base_txt) = cat_blob_utf8(repo_path, b_oid, timeout_secs).await else {
            return Ok(None);
        };
        let Ok(ours_txt) = cat_blob_utf8(repo_path, o_oid, timeout_secs).await else {
            return Ok(None);
        };
        let Ok(theirs_txt) = cat_blob_utf8(repo_path, t_oid, timeout_secs).await else {
            return Ok(None);
        };

        let merged_txt = match rule.driver {
            MergeDriverKind::UniqueLines => merge_unique_lines(&base_txt, &ours_txt, &theirs_txt),
            MergeDriverKind::PomXml => merge_pom_xml(&base_txt, &ours_txt, &theirs_txt),
        };
        let Some(content) = merged_txt else {
            return Ok(None);
        };

        let new_blob = hash_object_blob(repo_path, content.as_bytes(), timeout_secs).await?;
        resolved_blobs.push((merged_mode, new_blob, path.clone()));
    }

    // Write resolved tree using an isolated temporary index file (zero working tree, zero repo index.lock)
    // and NUL-delimited `update-index -z --index-info` (safe for any filename characters).
    let tmp = TempDir::new()?;
    let idx_path = tmp.path().join("merge.index");
    let rt = {
        let mut cmd = git::git_command();
        cmd.arg("--git-dir")
            .arg(repo_path)
            .env("GIT_INDEX_FILE", &idx_path)
            .args(["read-tree", merged_tree_oid]);
        tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), cmd.output())
            .await
            .map_err(|_| AppError::git("git read-tree timed out"))??
    };
    if !rt.status.success() {
        return Ok(None);
    }

    let mut index_info = Vec::new();
    for (mode, blob_oid, path) in &resolved_blobs {
        index_info.extend_from_slice(format!("{mode} {blob_oid}\t{path}").as_bytes());
        index_info.push(0);
    }
    {
        use tokio::io::AsyncWriteExt;
        let mut cmd = git::git_command();
        cmd.arg("--git-dir")
            .arg(repo_path)
            .env("GIT_INDEX_FILE", &idx_path)
            .args(["update-index", "-z", "--index-info"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = cmd.spawn()?;
        if let Some(mut sin) = child.stdin.take() {
            let _ = sin.write_all(&index_info).await;
            let _ = sin.shutdown().await;
        }
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(timeout_secs),
            child.wait_with_output(),
        )
        .await
        .map_err(|_| AppError::git("git update-index timed out"))??;
        if !out.status.success() {
            return Ok(None);
        }
    }

    let wt = {
        let mut cmd = git::git_command();
        cmd.arg("--git-dir")
            .arg(repo_path)
            .env("GIT_INDEX_FILE", &idx_path)
            .arg("write-tree");
        tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), cmd.output())
            .await
            .map_err(|_| AppError::git("git write-tree timed out"))??
    };
    if !wt.status.success() {
        return Ok(None);
    }

    let final_tree = String::from_utf8_lossy(&wt.stdout).trim().to_string();
    validate_oid(&final_tree).map_err(AppError::git)?;
    Ok(Some(final_tree))
}

async fn cat_blob_utf8(repo_path: &Path, oid: &str, timeout_secs: u64) -> AppResult<String> {
    let out = run_git_output(Some(repo_path), &["cat-file", "blob", oid], None, timeout_secs).await?;
    if !out.status.success() {
        return Err(AppError::git(format!("git cat-file blob {oid} failed")));
    }
    String::from_utf8(out.stdout)
        .map_err(|_| AppError::invalid("custom merge driver requires UTF-8 text"))
}

async fn hash_object_blob(repo_path: &Path, data: &[u8], timeout_secs: u64) -> AppResult<String> {
    let out = run_git_output(
        Some(repo_path),
        &["hash-object", "-w", "--stdin"],
        Some(data),
        timeout_secs,
    )
    .await?;
    if !out.status.success() {
        return Err(AppError::git("git hash-object failed"));
    }
    let oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    validate_oid(&oid).map_err(AppError::git)?;
    Ok(oid)
}

// ---------------------------------------------------------------------------
// Server-Installed Deterministic Merge Drivers (NO repo code ever executed!)
// ---------------------------------------------------------------------------

/// 3-way line-set merge that RESPECTS deletions and prevents duplicates!
/// Formula: `(ours ∪ theirs) \ ((base \ ours) ∪ (base \ theirs))` preserving order.
pub fn merge_unique_lines(base: &str, ours: &str, theirs: &str) -> Option<String> {
    let trailing_nl = ours.ends_with('\n') || theirs.ends_with('\n') || base.ends_with('\n');
    let base_set: BTreeSet<&str> = base.lines().collect();
    let ours_vec: Vec<&str> = ours.lines().collect();
    let theirs_vec: Vec<&str> = theirs.lines().collect();
    let ours_set: BTreeSet<&str> = ours_vec.iter().copied().collect();
    let theirs_set: BTreeSet<&str> = theirs_vec.iter().copied().collect();

    // Items deleted by either side must NOT be resurrected!
    let mut deleted: BTreeSet<&str> = BTreeSet::new();
    for line in &base_set {
        if !ours_set.contains(line) || !theirs_set.contains(line) {
            deleted.insert(line);
        }
    }

    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut out: Vec<&str> = Vec::new();
    for line in ours_vec.into_iter().chain(theirs_vec) {
        if deleted.contains(line) {
            continue;
        }
        if seen.insert(line) {
            out.push(line);
        }
    }

    let mut result = out.join("\n");
    if trailing_nl && !result.is_empty() {
        result.push('\n');
    }
    Some(result)
}

/// 3-way XML-aware merge for Maven `pom.xml`:
/// - Merges `<modules>` (`<module>...</module>`) and `<dependencies>` (`<dependency>...</dependency>`)
///   respecting deletions, deduplicating identical additions, and flagging conflicts if both sides
///   differently edited the same dependency coordinates!
/// - Outside `<modules>` and `<dependencies>`, requires at least one side identical to `base`
///   (if both modified the surrounding POM differently, falls back to conflict).
/// - Validates the final XML is well-formed (balanced tags) before returning `Some`.
pub fn merge_pom_xml(base: &str, ours: &str, theirs: &str) -> Option<String> {
    if !is_well_formed_xml(base) || !is_well_formed_xml(ours) || !is_well_formed_xml(theirs) {
        return None;
    }
    // Fail-safe: refuse ambiguous multi-section POMs (e.g. dependencyManagement + dependencies)
    // or placeholder collisions.
    for doc in [base, ours, theirs] {
        if doc.contains("__SERVEGIT_") {
            return None;
        }
        if doc.matches("<modules>").count() > 1 || doc.matches("<dependencies>").count() > 1 {
            return None;
        }
    }

    let (b_skel, b_mods, b_deps) = extract_pom_sections(base)?;
    let (o_skel, o_mods, o_deps) = extract_pom_sections(ours)?;
    let (t_skel, t_mods, t_deps) = extract_pom_sections(theirs)?;

    // Check surrounding XML outside <modules>/<dependencies>.
    let merged_skel = if o_skel == b_skel {
        t_skel
    } else if t_skel == b_skel || o_skel == t_skel {
        o_skel
    } else {
        return None;
    };

    let merged_mods = match (b_mods, o_mods, t_mods) {
        (Some(bm), Some(om), Some(tm)) => Some(merge_xml_list_block(&bm, &om, &tm, "module", None)?),
        (None, Some(om), None) => Some(om),
        (None, None, Some(tm)) => Some(tm),
        (None, Some(om), Some(tm)) if om == tm => Some(om),
        (None, None, None) => None,
        _ => return None,
    };

    let merged_deps = match (b_deps, o_deps, t_deps) {
        (Some(bd), Some(od), Some(td)) => {
            Some(merge_xml_list_block(&bd, &od, &td, "dependency", Some(dependency_coord_key))?)
        }
        (None, Some(od), None) => Some(od),
        (None, None, Some(td)) => Some(td),
        (None, Some(od), Some(td)) if od == td => Some(od),
        (None, None, None) => None,
        _ => return None,
    };

    let mut result = merged_skel;
    if let Some(m) = merged_mods {
        result = result.replacen("__SERVEGIT_MODULES_SLOT__", &m, 1);
    }
    if let Some(d) = merged_deps {
        result = result.replacen("__SERVEGIT_DEPS_SLOT__", &d, 1);
    }

    if !is_well_formed_xml(&result) {
        return None;
    }
    Some(result)
}

fn extract_pom_sections(xml: &str) -> Option<(String, Option<String>, Option<String>)> {
    let mut skel = xml.to_string();
    let mods = extract_tag_block(&mut skel, "modules", "__SERVEGIT_MODULES_SLOT__")?;
    let deps = extract_tag_block(&mut skel, "dependencies", "__SERVEGIT_DEPS_SLOT__")?;
    Some((skel, mods, deps))
}

fn extract_tag_block(xml: &mut String, tag: &str, placeholder: &str) -> Option<Option<String>> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let Some(start) = xml.find(&open) else {
        return Some(None);
    };
    let end_rel = xml[start..].find(&close)?;
    let end = start + end_rel + close.len();
    let block = xml[start..end].to_string();
    // Bail safely if comments, CDATA, or nested exclusions live inside the list block.
    if block.contains("<!--") || block.contains("<![CDATA[") || block.contains("<exclusions>") {
        return None;
    }
    xml.replace_range(start..end, placeholder);
    Some(Some(block))
}

fn dependency_coord_key(item: &str) -> String {
    let g = extract_inner_tag(item, "groupId").unwrap_or_default();
    let a = extract_inner_tag(item, "artifactId").unwrap_or_default();
    let c = extract_inner_tag(item, "classifier").unwrap_or_default();
    let t = extract_inner_tag(item, "type").unwrap_or_default();
    let s = extract_inner_tag(item, "scope").unwrap_or_default();
    format!("{g}:{a}:{c}:{t}:{s}")
}

fn extract_inner_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let s = xml.find(&open)? + open.len();
    let e = xml[s..].find(&close)?;
    Some(xml[s..s + e].trim().to_string())
}

fn parse_xml_items(block: &str, item_tag: &str) -> Option<(String, String, Vec<String>)> {
    let open = format!("<{item_tag}>");
    let close = format!("</{item_tag}>");
    let first_open = block.find(&open);
    let Some(first_pos) = first_open else {
        // Empty container like `<modules></modules>`
        let close_container = block.rfind("</")?;
        return Some((
            block[..close_container].to_string(),
            block[close_container..].to_string(),
            Vec::new(),
        ));
    };

    // Preserve indentation immediately before the first item.
    let prefix_line_start = block[..first_pos].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let header = block[..prefix_line_start].to_string();
    let mut items = Vec::new();
    let mut cursor = prefix_line_start;

    while let Some(rel) = block[cursor..].find(&open) {
        let item_start = cursor + rel;
        let line_start = block[cursor..item_start]
            .rfind('\n')
            .map(|i| cursor + i + 1)
            .unwrap_or(cursor);
        let end_rel = block[item_start..].find(&close)?;
        let item_end = item_start + end_rel + close.len();
        items.push(block[line_start..item_end].to_string());
        cursor = item_end;
        if block[cursor..].starts_with('\n') {
            cursor += 1;
        }
    }
    let footer = block[cursor..].to_string();
    Some((header, footer, items))
}

fn merge_xml_list_block(
    base: &str,
    ours: &str,
    theirs: &str,
    item_tag: &str,
    key_fn: Option<fn(&str) -> String>,
) -> Option<String> {
    let (_, _, b_items) = parse_xml_items(base, item_tag)?;
    let (o_header, o_footer, o_items) = parse_xml_items(ours, item_tag)?;
    let (_, _, t_items) = parse_xml_items(theirs, item_tag)?;

    let key_of = |s: &str| -> String {
        match key_fn {
            Some(f) => f(s),
            None => s.trim().to_string(),
        }
    };
    let norm = |s: &str| -> String {
        s.split_whitespace().collect::<Vec<_>>().join(" ")
    };

    let mut b_map: BTreeMap<String, String> = BTreeMap::new();
    for i in &b_items {
        if b_map.insert(key_of(i), i.clone()).is_some() {
            return None; // Bail safely on duplicate coordinate keys.
        }
    }
    let mut o_map: BTreeMap<String, String> = BTreeMap::new();
    for i in &o_items {
        if o_map.insert(key_of(i), i.clone()).is_some() {
            return None;
        }
    }
    let mut t_map: BTreeMap<String, String> = BTreeMap::new();
    for i in &t_items {
        if t_map.insert(key_of(i), i.clone()).is_some() {
            return None;
        }
    }

    let mut result_items: Vec<String> = Vec::new();
    let mut emitted_keys: BTreeSet<String> = BTreeSet::new();

    // Walk keys in ours order, then theirs additions.
    let ordered_keys: Vec<String> = o_items
        .iter()
        .chain(t_items.iter())
        .map(|i| key_of(i))
        .collect();

    for key in ordered_keys {
        if !emitted_keys.insert(key.clone()) {
            continue;
        }
        match (b_map.get(&key), o_map.get(&key), t_map.get(&key)) {
            (Some(b), Some(o), Some(t)) => {
                if norm(o) == norm(t) || norm(t) == norm(b) {
                    result_items.push(o.clone());
                } else if norm(o) == norm(b) {
                    result_items.push(t.clone());
                } else {
                    return None; // Both sides edited the same dependency/module differently!
                }
            }
            (Some(b), Some(o), None) => {
                if norm(o) != norm(b) {
                    return None; // Modify/delete conflict!
                }
                // Theirs deleted an unchanged item -> respect deletion!
            }
            (Some(b), None, Some(t)) => {
                if norm(t) != norm(b) {
                    return None; // Delete/modify conflict!
                }
                // Ours deleted an unchanged item -> respect deletion!
            }
            (Some(_), None, None) => {
                // Both deleted -> stay deleted.
            }
            (None, Some(o), Some(t)) => {
                if norm(o) == norm(t) {
                    result_items.push(o.clone());
                } else {
                    return None; // Both added same coordinate with different versions/content!
                }
            }
            (None, Some(o), None) => result_items.push(o.clone()),
            (None, None, Some(t)) => result_items.push(t.clone()),
            (None, None, None) => {}
        }
    }

    let mut out = o_header;
    if !out.is_empty() && !out.ends_with('\n') && !result_items.is_empty() {
        out.push('\n');
    }
    for item in &result_items {
        out.push_str(item);
        if !item.ends_with('\n') {
            out.push('\n');
        }
    }
    out.push_str(&o_footer);
    Some(out)
}

/// Strict XML well-formedness check (single root, balanced tags, rejects stray `-->` / `]]>`).
pub fn is_well_formed_xml(xml: &str) -> bool {
    let bytes = xml.as_bytes();
    let mut i = 0;
    let mut stack: Vec<String> = Vec::new();
    let mut root_count = 0usize;

    while i < bytes.len() {
        if bytes[i] != b'<' {
            if xml[i..].starts_with("-->") || xml[i..].starts_with("]]>") {
                return false;
            }
            if stack.is_empty() && !bytes[i].is_ascii_whitespace() {
                return false;
            }
            i += 1;
            continue;
        }
        if xml[i..].starts_with("<!--") {
            let Some(end) = xml[i + 4..].find("-->") else {
                return false;
            };
            i = i + 4 + end + 3;
            continue;
        }
        if xml[i..].starts_with("<?") {
            let Some(end) = xml[i + 2..].find("?>") else {
                return false;
            };
            i = i + 2 + end + 2;
            continue;
        }
        if xml[i..].starts_with("<![CDATA[") {
            let Some(end) = xml[i + 9..].find("]]>") else {
                return false;
            };
            i = i + 9 + end + 3;
            continue;
        }
        // Find closing `>` respecting single/double quoted attribute strings.
        let mut j = i + 1;
        let mut quote: Option<u8> = None;
        while j < bytes.len() {
            let b = bytes[j];
            if let Some(q) = quote {
                if b == q {
                    quote = None;
                }
            } else if b == b'"' || b == b'\'' {
                quote = Some(b);
            } else if b == b'>' {
                break;
            } else if b == b'<' {
                return false;
            }
            j += 1;
        }
        if quote.is_some() || j >= bytes.len() {
            return false;
        }
        let inside = xml[i + 1..j].trim();
        if inside.is_empty() {
            return false;
        }
        if let Some(close_name) = inside.strip_prefix('/') {
            let tag = close_name.trim();
            if stack.pop().as_deref() != Some(tag) {
                return false;
            }
        } else if inside.ends_with('/') {
            if stack.is_empty() {
                root_count += 1;
            }
        } else {
            let tag = inside.split_whitespace().next().unwrap_or("");
            if tag.is_empty() {
                return false;
            }
            if stack.is_empty() {
                root_count += 1;
            }
            stack.push(tag.to_string());
        }
        i = j + 1;
    }

    root_count == 1 && stack.is_empty()
}

pub const _KEEP_ZERO: &str = ZERO_OID;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unique_lines_respects_deletions_and_deduplicates() {
        let base = "a\nb\nc\n";
        let ours = "a\nc\nd\n"; // deleted b, added d
        let theirs = "a\nb\nc\nd\ne\n"; // added d (dup) and e
        let merged = merge_unique_lines(base, ours, theirs).unwrap();
        assert_eq!(merged, "a\nc\nd\ne\n");
    }

    #[test]
    fn pom_xml_merges_modules_and_dependencies_respecting_deletions() {
        let base = r#"<project>
  <modules>
    <module>mod-a</module>
    <module>mod-old</module>
  </modules>
  <dependencies>
    <dependency>
      <groupId>com.acme</groupId>
      <artifactId>core</artifactId>
      <version>1.0</version>
    </dependency>
  </dependencies>
</project>
"#;
        let ours = r#"<project>
  <modules>
    <module>mod-a</module>
    <module>mod-b</module>
  </modules>
  <dependencies>
    <dependency>
      <groupId>com.acme</groupId>
      <artifactId>core</artifactId>
      <version>1.0</version>
    </dependency>
    <dependency>
      <groupId>com.acme</groupId>
      <artifactId>http</artifactId>
      <version>2.0</version>
    </dependency>
  </dependencies>
</project>
"#;
        let theirs = r#"<project>
  <modules>
    <module>mod-a</module>
    <module>mod-old</module>
    <module>mod-c</module>
  </modules>
  <dependencies>
    <dependency>
      <groupId>com.acme</groupId>
      <artifactId>core</artifactId>
      <version>1.0</version>
    </dependency>
    <dependency>
      <groupId>com.acme</groupId>
      <artifactId>grpc</artifactId>
      <version>3.0</version>
    </dependency>
  </dependencies>
</project>
"#;
        let merged = merge_pom_xml(base, ours, theirs).expect("pom merge must succeed");
        assert!(is_well_formed_xml(&merged));
        assert!(merged.contains("<module>mod-a</module>"));
        assert!(merged.contains("<module>mod-b</module>"));
        assert!(merged.contains("<module>mod-c</module>"));
        assert!(!merged.contains("<module>mod-old</module>"), "deleted module must stay deleted!");
        assert!(merged.contains("<artifactId>http</artifactId>"));
        assert!(merged.contains("<artifactId>grpc</artifactId>"));
    }

    #[test]
    fn pom_xml_rejects_conflicting_dependency_versions() {
        let base = "<project><dependencies></dependencies></project>";
        let ours = "<project><dependencies>\n<dependency><groupId>g</groupId><artifactId>a</artifactId><version>1</version></dependency>\n</dependencies></project>";
        let theirs = "<project><dependencies>\n<dependency><groupId>g</groupId><artifactId>a</artifactId><version>2</version></dependency>\n</dependencies></project>";
        assert!(merge_pom_xml(base, ours, theirs).is_none());
    }
}
