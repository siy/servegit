# servegit Architecture & Invariants

`servegit` is designed around **structural simplicity**: a single Rust workspace with shared wire types, one SQLite database in WAL mode, bare Git repositories mutated strictly through a per-repo coordinator, and one unified `jobs` execution table shared by standalone trials and merge-queue stages.

---

## 1. Storage & Crash-Consistency

- **SQLite (`rusqlite`, bundled, WAL mode, `synchronous = FULL`, `fullfsync = ON`, `foreign_keys = ON`)**: All timestamps are integer Unix epoch milliseconds. All write transactions use `BEGIN IMMEDIATE`.
- **Bare Git repositories**: Each git process of the server gets `core.fsync` and `core.fsyncMethod` in its environment, so what it writes is forced to the disk whatever the file of the repository says. The file, written at the creation of the repository and at every start where it differs, is for git run by hand and for `max_push_bytes`; where a start cannot write it, it warns, naming the repository, and goes on:
  - `core.fsync = committed,reference` (loose objects, packs and refs are forced to the disk before git answers)
  - `core.fsyncMethod = fsync` (on a Mac git's default leaves them in the cache of the drive)
  - `gc.auto = 0`
  - `receive.autogc = false`
  - `maintenance.auto = false`
  - `fetch.writeCommitGraph = false`
  - `transfer.fsckObjects = true`
  Git starts no maintenance of its own; `servegitd` repacks once a night, drops no object and lets pushes go on meanwhile.
- **Single-instance lock & stale lock cleanup**: `servegitd` holds an exclusive advisory `flock` on `<data_dir>/servegitd.pid.lock`. On startup, before binding SSH/HTTP sockets, it verifies via `ps -ww -eo comm=,args=` that no live `git` process references `<data_dir>/repos` (failing closed if `ps` fails or any live `git` writer exists) before removing stale Git `.lock` files.
- **Two-phase intent log (`ref_ops`) for the move of a protected branch**, which only the merge queue makes:
  1. Hold the per-repo lock.
  2. Reconcile the open PRs with their refs.
  3. Ask the gate (section 6).
  4. **DB Tx 1**: Insert `ref_ops(state = 'pending')`.
  5. **Git CAS**: Execute NUL-delimited `git update-ref --stdin -z` (`start` / `update` / `prepare` / `commit`) with brief retry on transient `packed-refs.lock` contention.
  6. **DB Tx 2**: Guarded by `WHERE id = ? AND state = 'pending'`, mark `ref_ops` `committed`, close the group and its queue entries, mark its PRs `merged`, close `Closes #N` issues and append `events`, in one SQLite transaction.
  7. **Startup & periodic recovery**: Runs `reconcile_pending_ref_ops` *before* answering leftover `in_progress` idempotency keys with `409`, comparing live Git refs to either complete Tx 2 idempotently or abort cleanly.

---

## 2. SSH Transport & Hook Security

- Embedded SSH daemon (`russh`) with persisted Ed25519 host key (`0600` atomic creation).
- Public keys are normalized (comments stripped) and authenticated against `ssh_keys` in SQLite, again before each command of an open connection.
- `exec_request` allows **only** `git-upload-pack '<org>/<repo>[.git]'` and `git-receive-pack '<org>/<repo>[.git]'`, checked against `repo_memberships`.
- Child Git processes run with `env_clear()` and a strict allowlist (`PATH`, `GIT_TERMINAL_PROMPT=0`, and validated `GIT_PROTOCOL=version=0|1|2`).
- `git-upload-pack` hides `refs/trials/` and other principals' `refs/staging/` for non-CI/non-admin users (and only enables `allowTipSHA1InWant` / `allowRefInWant` for `ci_worker` and `admin`).
- `git-receive-pack` uses `-c core.hooksPath=<data_dir>/hooks`, where `pre-receive` is an atomic symlink to `servegitd` itself (zero `/bin/sh` spawning). It communicates over a `0700`/`0600` Unix domain socket verified with peer UID (`getpeereid` / `SO_PEERCRED`) and a single-use 256-bit CSPRNG session token.
- **Protected branches (case-insensitive match for APFS safety) and server-owned ref namespaces (`refs/pull/*`, `refs/trials/*`, `refs/merge-queue/*`) are read-only over SSH, even for admins.**
- A branch belongs to whoever pushed it first; others may neither push to it nor delete it. Tags are for admins. Who pushed which commit is recorded before the ref moves.
- Whether a principal has a role, and is not disabled, is asked again before a push is taken, so an open connection gives nothing that was withdrawn.

---

## 3. Stacked PRs Surviving Squash Merges

When PR `B` depends on PR `A`, and `A` is squash-merged into `main` as `S_A`:

1. On every push to `B`, `servegitd` records `parent_base_oid` (`A_in_B`) = the newest commit of `A` (including `A`'s `restacked_oid` and `pr_head_history`) contained in `B`.
2. Let `M_in_B = git merge-base <protected_main_tip> <B_head>`.
3. Compute the **virtual base tree** `V_tree`:
   - If `M_in_B` is an ancestor of `A_in_B`: `V_tree = tree(A_in_B)`.
   - If `B` merged newer `main` (`M_in_B` is not an ancestor of `A_in_B`):
     `V_tree = git merge-tree --write-tree --merge-base=merge-base(A_in_B, M_in_B) A_in_B M_in_B`.
4. Reviewing `B` diffs `V_tree..B_head` (showing **only `B`'s own changes**, never `A`'s or merged `main`'s).
5. Restacking `B` onto `S_A` runs:
   `git merge-tree --write-tree --merge-base=<V_tree> <S_A> <B_head>` (Git >= 2.45 raw tree support, completely worktree-free).
6. The restacked commit is pinned to `refs/pull/<B>/restacked` (never modifying `refs/heads/<B>` or `refs/pull/<B>/head`), emitting `pr.restacked`. Authors sync locally with `sg pr sync <B>`, which checks clean worktree and matching branch first.

This guarantees **no conflicts caused by squashing** (genuine semantic/adjacent-line conflicts still surface normally).

---

## 4. Content-Tied Approvals

When a reviewer (never the author, nor whoever pushed a commit of the PR) approves a PR, `servegitd` records `(orig_base_oid, orig_base_tree_oid, orig_head_oid, orig_head_tree_oid)`.

When the PR updates (clean merge of `main`, empty commit, or server restack):
1. **Server selects the trusted new base exclusively**:
   - Unstacked PR: `M_in_new = merge-base(live_base, effective_head)`. Carry-over onto a newer base commit is allowed **only** when `base_branch` is in `protected_branches`.
   - Stacked PR: parent base commit must be unchanged, in protected `main`, or fully satisfy `approval_rules` on the parent PR.
2. **Always compared against the ORIGINAL approval** (never chained carry-over to carry-over):
   `expected_tree = merge_tree_3way(orig_base_tree_oid, trusted_new_base_tree, orig_head_oid, main_merge_drivers)`.
3. If `expected_tree == tree(effective_head)`: approval carries over (`carried_over`).
4. Otherwise `servegitd` stores **only the resolution delta** (`expected_tree..actual_tree`, or conflicted merge tree vs hand-resolved tree), accessible via `GET /pulls/{n}/resolution-diff`, and cancels the approval (`approval.cancelled`) unless a rule keeps it:
   - The edited paths are those which differ between the two trees, without rename detection, plus every file in conflict. The approval counts for a rule only if each of them matches a glob of the rule's `hand_edits_allowed` (empty by default, so nothing is kept).
   - No list is made, and the approval ends, for a symlink, a submodule, a changed mode, a new executable file, a name that is not UTF-8, more than `changed_files_limit` paths, and for a PR moved to another base.
   - A kept approval is stored with the paths (`hand_edits_json`) and with `verified_head_oid = "hand:<head>"`. Which rules it counts for is decided from the rules of the present at every status request.
5. **Fail-closed enforcement**:
   - `get_pr_approval_status` only counts approvals where `verified_head_oid` is the effective head, plain or with the `hand:` mark.
   - Closing, pushing, and reopening a PR always re-evaluates approvals.
   - If `changed_files` is truncated at `changed_files_limit`, all configured `approval_rules` apply, and one of them must be `**`.
   - At least one approval is needed. A file that no rule covers cannot be approved; with no rules at all, which is the default, that is every PR.
   - Approval rules and custom merge drivers are loaded strictly from repo configuration (never from PR branches).

**An older server on the same data** (7f26b80 and before) does not know `hand_edits_allowed` or the mark. An approval kept
despite edits is to it an approval of another head: it does not count it, and cancels it at its next start. It ignores the
field in the stored rules and drops it when the configuration is PATCHed through it. So going back ends the kept approvals,
which then have to be given again, and never lets a PR land that it would not have let land.

---

## 5. Server-Installed Custom Merge Drivers

Applied only when `git merge-tree` reports 3-way regular-file (`100644`/`100755`) content conflicts and **all** conflicted paths match a configured driver:

- `unique_lines`: 3-way set merge `(ours ∪ theirs) \ ((base \ ours) ∪ (base \ theirs))` preserving order, respecting deletions, and removing duplicates.
- `pom_xml`: 3-way XML merge for single `<modules>` and `<dependencies>` blocks (keyed by `groupId:artifactId:classifier:type:scope`), respecting deletions, rejecting conflicting edits to the same dependency or ambiguous multi-block/commented/duplicate-coordinate POMs, and verifying strict XML well-formedness.

Resolved blobs are written via `git hash-object -w` and combined into a tree using an isolated temporary `GIT_INDEX_FILE` + `git update-index -z --index-info` + `git write-tree` (zero working tree, zero repo `index.lock`).

---

## 6. Unified Jobs, Trials & Speculative Merge Queue

One `jobs` table backs both standalone trials (`kind = 'trial'`) and merge-queue builds (`kind = 'queue_stage'`):

- **Reserved capacity**: `claim_job` always prioritizes `queue_stage` ahead of `trial`, and caps concurrent `trial` jobs (`state IN ('running', 'cancelling')`) at `repo.config.max_concurrent_trials`. Superseded running jobs move to `cancelling` and continue counting against capacity until the worker stops or the lease expires.
- **Who may build what**: a token names the kinds of jobs it may claim. `queue_stage` covers every stage and every retry, and a token has it only if an admin gave it by name.
- **Expect-fail & multi-variant trials**: Every trial has `1..=max_variants_per_trial` variants pinned at `refs/trials/<job_id>/v<idx>` (avoiding Git D/F conflicts). A variant with `expect_fail` passes **only** when `compiler_errors` is empty, `test_runner_completed == true`, `infra_error == false`, and `Set(actual_failed_tests) == Set(expect_fail)`.
- **Speculative batched merge queue**:
  - Groups PRs (up to `max_batch_size`, placing approved stacks `[A, B, C]` in topological order) with up to `max_speculative_batches` (e.g. Group 1 on `main` + Group 2 speculatively on Group 1).
  - Each group passes the configured `stages` one after the other, all on the same commit (default: one stage, `merge`), on `refs/merge-queue/batches/<batch_id>` (flat ref name, cleaned up on terminal state).
  - **Compile suspects**: When the compiler errors of a red batch name files of exactly one PR (path-boundary matched), that PR is built alone next, at its original queue position, and the others stay together. It leaves the queue only if it is red alone.
  - **Red groups**: the group limit of every member is halved, so the halves are built next, until the culprit is alone and leaves the queue.
  - **Flaky-test registry**: Builds the stage again, at most `max_flaky_retries` times (default 1), without evicting anyone, if every failing test matches an unexpired flaky entry whose `associated_paths` is untouched by any PR in the batch (failing closed on truncated diffs).
  - **The gate**: right before `main` moves to the head of the group, asked of the present state: the last of the stages, as they are configured now, passed on exactly this commit; `main` stands where the group was built on; the group is one commit per PR and nothing else; every PR is open, at the head that was built, and approved.
  - **Innocent displacement**: Any PR invalidated by an upstream failure, base branch move, `infra_error`, or flaky retry keeps its `original_enqueued_at` queue position.

---

## 7. Event Stream

`GET /api/v1/events?since=<seq>&follow=true` uses pure SQLite tailing (`WHERE seq > cursor ORDER BY seq ASC LIMIT 100`) woken by a pinned, pre-enabled `tokio::sync::Notify` waiter. It guarantees strictly monotonic `seq` ordering, zero missed commits, at-least-once delivery, and continuous token/membership authorization re-checking.
