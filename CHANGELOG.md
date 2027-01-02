# Changes

## 0.3.4

Nothing to do for an update from 0.3.3 or 0.3.2 but to put the new programs in place; no database migration is needed. Whoever
runs 0.3.3 should update: both points below are faults of that release alone. Nothing stored was harmed by them.

- **Larger pushes over SSH broke off.** When more than 32 MiB waited for git, 0.3.3 closed the channel, and the client only
  said "the remote end hung up unexpectedly". Now the sender waits: a channel has at most 2 MiB on the way, and a push above
  `max_push_bytes` is told again that it is too large.
- **A long SSH connection was refused everything after 64 commands.** 0.3.3 counted every channel a connection ever had and not
  those that are open, which hits a shared connection (`ControlMaster`) and the connection of `sg` to the API. The limit is now
  64 open channels.

## 0.3.3

Nothing to do for an update from 0.3.2 but to put the new programs in place; no database migration is needed.

- **SSH API tunnel uses a private Unix socket.** When `sg` or a runner talks to the API over `ssh://`, the local listener is
  now a `0600` Unix socket inside a `0700` directory instead of a loopback TCP port, so a `--build-user` on the same machine
  cannot reach it.
- **Bounded SSH channels and idle timeout.** Inbound SSH channel buffers are capped in messages and bytes (32 MiB), each SSH
  session allows at most 64 concurrent channels, and idle `servegit-api` channels close after 10 minutes.
- **Safer backups and restores.** `servegitd backup create` and `POST /api/v1/backup` only accept GNU `tar` exit code 1 when
  every warning is `: file changed as we read it`. `restore` validates tar headers before unpacking (blocking `..`, absolute
  paths, symlinks, hardlinks, and special files) and unpacks with `--no-same-owner`.
- **SQLite WAL reader pool.** Read requests run on pooled read-only connections (`query_only = ON`) instead of sharing the
  single writer mutex, and token last-use timestamps only touch the writer once per minute.
- **Partial `PATCH /api/v1/repos/{org}/{repo}/config`.** Sends a JSON Merge Patch (RFC 7396) into the existing configuration
  so updating one field no longer resets the rest to defaults; full configuration payloads still work and `null` resets a
  field to its default.
- **`merge_strategy: "rebase"` is rejected.** The merge queue requires one commit per PR (`squash` or `merge`), so `rebase`
  is now refused at PR create/update instead of silently behaving like `squash`.
- **Runner and CLI fixes:**
  - `sg runner start` fetches `$SERVEGIT_BASE` directly by commit OID (with `uploadpack.allowReachableSHA1InWant` enabled for
    workers and admins) before falling back to `HEAD`, so non-default protected branches have their base commit too.
  - `sg runner start --build-user` locks the build user with a root-owned `flock` file under `/run/servegit-runner/` instead
    of an abstract Unix socket that an unprivileged user could squat on.
  - `sg` CLI query parameters are percent-encoded (`branch`, `label`, `commit`, `repo`, etc.), so branch names with `#` or
    `+` work in filters.
  - `sg pr sync` refuses a detached `HEAD` and verifies local `HEAD` matches the PR head before resetting to the restacked
    ref.
  - Repository creation initializes the bare repository atomically before inserting the DB row, and `sg status` / `sg server`
    consistently match any token whose scopes include `ci:worker`.

## 0.3.2

Nothing to do for an update from 0.3.1 but to put the new programs in place; the first start adds two columns to the
database. Look at the first point below: it says how to find the file names it is about.

- **A `*` in a file name led past a rule, in every release so far.** A file `src/*evil.rs` was not matched by a rule for
  `src/*`, so only the other rules which cover it, such as `**`, were asked for. Fixed. Look for such names in your
  repositories: `git log --all -m --name-only --format= | grep '\*' | sort -u`.
- **`sg status`.** What is stuck in a repository and who has to act, then what is being built and what has landed, in one
  call. `sg status --check` says only the first and ends with 1 if something needs somebody. The server has one read call
  for it, `GET /api/v1/repos/{org}/{repo}/status`.
- **An approval can stay for a rule after an edit by hand.** A rule may name such files in `hand_edits_allowed`, none by
  default: if every file edited since the approval is one of them, the approval still counts for that rule, and for no
  other. The first start adds one column to the database. A server of before does not count a kept approval and cancels it at
  its next start, and it drops the setting when the configuration is changed through it.
- **A runner that is not let in** asks again after `--ask-again SECONDS`, 60 as before.
- **Pause a builder.** `sg server pause <host>` gives the machine no new build, its running ones end with their verdict,
  and `sg server resume <host>` takes it back. The server keeps it, so it holds over a restart and for a machine that does
  not answer. `sg server list` and `sg status` show it, and a job that only paused builders would take says so. The first
  start adds one column to the database.
- **Builds of a commit.** `sg job log <job>` prints what the runner sent. `sg job list --commit <c>` has the builds of a
  commit, and `sg job log --commit <c>` the output of its newest one, however many builds came after.
- **A backup only when something landed.** `sg backup --keep-in <folder> --at-least-every 1h` asks the server, which makes
  an archive only when a default branch has moved or the newest one is older than that; `sg backup --output <file> --unless
  <fingerprint>` makes no file then and ends with 9. The call has an `ETag` and takes `If-None-Match`.
- **A damaged archive is noticed.** `sg backup --keep-in` keeps size and SHA-256 of the newest archive. One which is not what
  was written is renamed to `NAME.damaged` and a new one is made; `--check` fails on a wrong size.
- **A backup fails when a default branch cannot be read.** Before, the archive was made without a word about it. The server's
  log names the repository.

## 0.3.1

Nothing to do for an update from 0.3.0 but to put the new programs in place; the first start adds one column to the database.

- **The queue does not build again what was red.** When the first half of a red group has landed, the other half on top of it is
  the same content; it is halved without a build. A pull request alone is still built before it leaves the queue.
- The downloads have the notices of all libraries in them: `THIRD-PARTY-NOTICES.txt` and `RUST-LIBRARY-NOTICES.html`.

## 0.3.0

**To update from 0.2.0** stop the server, take a backup, put the new programs in place, start it: the first start adds one
column to the database. Runners of 0.2.0 go on working. Look at scripts that use two things: `sg pr wait` and `sg job wait`
end with 7 instead of 1 when the fault is not the pull request's or the build's, and `sg pr enqueue` can refuse a pull request
because of a claim. Both are described below.

- A stacked pull request's base follows its parent's head, also when the child was pushed first or both in one push.
  Before, approving it could fail with "cannot compute clean stack base".
- `sg pr edit <n> --depends-on <m>|none` (API: `depends_on_pr`, a number or `null`) changes what a pull request stands on.
  Approvals stay if its own change stays the same; before, it had to be closed and opened anew.
- What the server keeps in memory of each pull request's files and commits is bounded by 100 MB. Before, 10,000 heads were
  kept, whatever their size.
- **One port is enough.** `ssh://git@HOST:2222` is an address of the server for `sg`, too: its requests go through the SSH
  port, encrypted, and the server is known by its key. `sg server add ... --ssh HOST:2222` makes a builder that needs no
  other way, and `sg runner add --ssh` a runner.
- **Claims of issues:**
  - `sg watch --mine` says when a claim of yours ends soon, has ended, or was taken by somebody else, and when somebody has
    closed or released the issue. Events: `issue.claim_ends_soon`, `issue.claim_expired`. Before, a claim ended in silence.
  - A claim does not end while a pull request of its holder that closes the issue is in the queue.
  - A pull request that closes an issue which somebody else has claimed is refused by the queue (exit code 5). An admin can say
    `sg pr enqueue <n> --despite-claim`.
- The documentation has the steps for [a builder on the machine of the server](docs/runner.md#on-the-machine-of-the-server).
- **Backups on another machine.** `sg backup --keep-in <folder>` fetches an archive and deletes the old ones that are too
  many, `--verify` restores it for a test, and `sg backup --check <folder>` ends with 1 if the newest one is too old. The new
  scope `backup` makes a token that can do nothing else.
- `sg queue pause` and `sg queue resume` (admin) change this one setting. Before, all settings had to be sent again.
- A group built ahead on top of another one frees its place as soon as it is red. Before, it held it until the group below
  had ended.
- `sg pr wait`:
  - Exit code 1 means the end of the pull request only. A fault that had 1 before now has 7.
  - `evicted check_failed job 31` names the build. `sg watch` says it too.
  - `needs_action` has the reason behind it, such as `needs_action author parent_not_in_queue`.
  - A paused or disabled queue is said once on stderr. After 30 minutes it gives up with exit code 8, as without a builder.
- A runner fetches the commit that a build is compared with, `$SERVEGIT_BASE`, also when nothing that is built contains it.
- A raised `changed_files_limit` counts at once for pull requests that the server has looked at before.

## 0.2.0

**Before you update from 0.1.0** read [a newer version](docs/operation.md#the-service). In short:

- Take a backup: the first start brings the database up to date, and there is no other way back.
- `sg branch land` is gone. `main` moves by the merge queue only, and begins with `servegitd import`.
- A runner of the queue needs a new token, one with the kind `queue_stage`.
- Branches that were there belong to the admins until one hands them over.

Security:

- **Tokens kept in the database.** 0.1.0 kept a new token in its database, in plain text, if the call that made it had an
  `Idempotency-Key`. Who could read the database or a backup could use it. 0.2.0 keeps no such answer, and its first start
  deletes the old ones, but not in old backups. Renew such tokens: `sg token list` shows them, `sg token revoke <id>` ends
  one, `sg principal mint-token <name> --token-name <n> --scopes <s>` makes a new one. Throw old backups away.
- **A runner of your own.** 0.1.0 had no runner. If you wrote one and its builds ran as its own user, a build could read
  its token. Use the runner of `sg` with `--build-user`, which gives the builds a user of their own; `sg server add` and
  `sg runner install` set it. `sg runner add <name> <new folder> --for <queue|trials>` makes a new token. End the old one
  with `sg token revoke <id>`.
- **New tokens alone are not enough: update.** The SSH library and the SQLite in 0.1.0 have known security holes. In 0.1.0
  the role `land` could move `main` without an approval or a build, who had pushed a commit could approve it in a pull
  request of somebody else, and everybody who may write could overwrite the branches of others.
- **A power cut could take back what was confirmed.** 0.1.0 answered a push or a landing before the disk had all of it. Now
  the answer waits for the disk, and the first start gives the repositories that are there the same settings.

New:

- **A runner**, a part of `sg`: `sg runner start --build-user` builds each job as a user of its own, who reaches neither
  the token nor the next build. `sg server add`, `list` and `retire` take a build machine in and out with one line over ssh.
- **Waiting without asking again and again:** `sg pr wait` and `sg watch --mine` end or speak when something has happened.
- **The merge queue:** stages are settings, a group that was red only by a flaky test gets one second build, a job without
  a verdict does not hold the others up, and what waits says why.
- **Issues and pull requests:** `sg issue edit` changes and reopens one, `sg issue view` shows its text and comments,
  `sg pr edit` changes title and text.
- **What waits for a builder that is not there says so:** `no_builder` in the API, for a job and for a pull request in the
  queue; `sg job wait` and `sg pr wait` give up after 30 minutes, with code 8.
- In the result of a job `failure_reason` is `build_failed` where 0.1.0 said `test_runner_incomplete`.
- **Operation:** a backup while the server runs, mirrors, a nightly repack that holds up nobody, tokens and members that can
  be listed and taken away one by one.
- [SKILL.md](SKILL.md) for agents, and pages on [the queue](docs/queue.md), [issues](docs/issues.md) and
  [the runner](docs/runner.md).
- The programs for Linux are static and run on any distribution; `--version` names the commit.
