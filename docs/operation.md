# Running the server

One process, `servegitd`, and one folder with everything in it: `data_dir`. It needs git 2.45 or newer, `ps` and `tar`.
Put the folder on a local disk with ext4 or XFS, and let NTP keep the machine's clock: leases and tokens end by it.

```sh
export SERVEGIT_DATA_DIR=/var/lib/servegit
servegitd init-admin --name admin         # prints this admin's token, once
servegitd --config /etc/servegit.toml serve
```

As a service, with a user of its own:

```ini
[Service]
User=servegit
ExecStart=/usr/local/bin/servegitd --config /etc/servegit.toml serve
Restart=always
RestartSec=2
```

`SIGTERM` stops it: it takes no new work and gives the running work 15 seconds. `GET /healthz` answers without a token
while HTTP is served. HTTP is not encrypted, and tokens travel in it: leave it on the loopback address, or put a proxy
with TLS or a private network in front.

**A newer version.** Stop the server, take a [backup](#backup), put the new programs in place, start it. The first start
brings the database up to date; there is no way back but the backup. Coming from 0.1.0: branches that were there belong to
the admins until one [hands them over](#first-content), and a runner of the merge queue needs a new token, one with the
kind `queue_stage`.

## First content

Nobody can push to `main`, so a repository gets its first one from a bare repository on this machine, while the server is
stopped:

```sh
git clone --mirror https://example.org/demo.git /tmp/demo.git
servegitd import default/demo /tmp/demo.git --approvals 1
```

It creates the repository if it is not there and takes all branches and tags. The default branch is the one that the
`HEAD` of the source names; `servegitd import --default-branch <name> ...` names another. The pull request heads (`refs/pull/*`) go to
`refs/archive/pull/*`. It only fills an empty repository. After an interruption, call it again. With `--approvals 1` every
pull request needs one approval; without it nobody can approve until [the rules](queue.md#approval) are set.

A branch belongs to whoever pushes it first; only the owner and an admin can push to it again or delete it. An imported
branch belongs to the admins until one of them hands it over with
`PUT /api/v1/repos/<org>/<name>/branch-owner` and `{"branch": "...", "principal": "..."}`. Only an admin can push or
delete a tag.

## Settings

The server reads them at its start, from the file given with `--config` (TOML). The first four can also be set in the
environment, which wins: `SERVEGIT_DATA_DIR`, `SERVEGIT_HTTP_ADDR`, `SERVEGIT_SSH_ADDR`, `SERVEGIT_DEFAULT_ORG`. The
settings of a repository are in the database: `sg --json repo view` shows them, `PATCH .../config` replaces **all** of
them and what it leaves out goes back to the default ([example](queue.md#approval)). They hold at once.

| setting | default | what it does |
|---|---|---|
| **server, in the file** | | |
| `data_dir` | `./servegit-data` | database, repositories, host key, logs of builds |
| `http_addr` | `127.0.0.1:8080` | API |
| `ssh_addr` | `127.0.0.1:2222` | git |
| `default_org` | `default` | organization of a repository named without one |
| `reconcile_interval_secs` | 15 | how often it looks for what no event announced: ended leases, moved refs |
| `max_refs_per_push` | 256 | a push with more refs is refused |
| `max_push_bytes` | 104857600 (100 MiB) | a larger push is refused |
| `git_timeout_secs` | 60 | time limit of one git command |
| `idempotency_ttl_secs` | 86400 (a day) | how long the answer to an `Idempotency-Key` is kept |
| `hook_binary` | this program | the program git calls before it accepts a push |
| `repack_hour_utc` | 3 | hour of the nightly [repack](#repack), 0 to 23, UTC |
| `[mirrors]` | none | [mirrors](#mirror), one line for each repository |
| **repository** | | |
| `protected_branches` | `["main"]` | only the queue moves these, and always the default branch |
| `approval_rules` | none: nobody can approve | [who has to approve what](queue.md#approval) |
| `merge_drivers` | none | `[{"path_glob": "**/pom.xml", "driver": "pom_xml"}]`; the other driver is `unique_lines` |
| `changed_files_limit` | 500 | up to 10000; a PR with more files needs an approval rule for `**` |
| `lease_timeout_secs` | 120 | a runner silent for so long has lost its job; 5 to 86400 |
| `default_max_attempts` | 3 | how often a job is tried when a runner dies or its machine fails; 1 to 10 |
| `max_concurrent_trials` | 4 | trials that are built at once |
| `max_active_trials_per_agent` | 4 | trials of one person that wait or run |
| `max_variants_per_trial` | 16 | up to 128 |
| `max_non_admin_trial_priority` | 20 | highest priority without admin rights, for trials and in the queue |
| `trial_ref_retention_secs` | 86400 (a day) | how long the commits of an ended trial are kept |
| **repository, under `queue`** | | |
| `enabled` | `true` | `false`: PRs can be put in the row, nothing else happens |
| `paused` | `false` | `true`: no new group is started, a running one still lands |
| `max_batch_size` | 8 | PRs in one group, 1 to 64 |
| `max_speculative_batches` | 2 | groups built at once, 1 to 8 |
| `stages` | one, name and profile `merge` | [the builds of a group](queue.md#stages), 1 to 8 |
| `max_flaky_retries` | 1 | [second builds](queue.md#unreliable-tests) when only unreliable tests failed, 0 to 10 for each stage |

The program itself says more or less with `RUST_LOG`, for example `RUST_LOG=warn`; default `info`.

## Backup

```sh
sg backup --output /backup/servegit.tar                     # while the server runs, by an admin
servegitd backup create --output /backup/servegit.tar       # while it is stopped
servegitd backup verify --archive /backup/servegit.tar      # restores it beside the archive and looks at everything
```

An archive has the database, all repositories and the SSH host key as they were at one moment. New work waits until that
moment is taken, not until the archive is written. If running work does not end within 10 seconds, the backup says so:
try it again. **Whoever has the archive can pretend to be your server**, so keep it like a key. Not in it: the
configuration file and the logs of builds.

`verify` needs the space of the whole archive, unpacked. An archive that was cut off is refused.

### Restore

```sh
servegitd backup restore --archive /backup/servegit.tar --target-dir /var/lib/servegit-new     # an empty folder
```

Then start the server with this `data_dir`. What was pushed, approved and merged after the backup is not there; clients see
the same host key.

The folder has a file `restored`. **While it is there, nothing is pushed to a mirror**, because the mirror may be newer.
Fetch from the mirror what is missing, then delete the file; within 30 seconds the server makes the mirror as it is
itself, and what you did not fetch is lost there. A folder that you copied back in another way has no such file: create it
before the start, with `touch`.

## Mirror

```toml
[mirrors]
"default/demo" = "ssh://git@example.org/demo.git"
```

Branches and tags of the repository are kept the same there, a second or two behind. It is forced: what exists only there
is deleted. Pull requests, approvals, issues and the queue are not in a mirror. The push runs as the server's own user, with
that user's SSH key and `known_hosts`; an address with a password belongs in a file that only this user can read. A
mirror that cannot be reached holds nothing up. The log says once that it is behind, and once when it has caught up. A
repository without a branch is not mirrored.

## Repack

Every night in the hour `repack_hour_utc` the server puts small packs and loose refs together, and removes logs of builds
older than 30 days. Pushes and fetches go on. No object is deleted, so a repository only grows. A server that is started
within that hour does it at once. Git's own maintenance is switched off; do not run `git gc` in these folders.

## After a crash

Start it again; there is nothing to repair by hand. Before it takes connections, it removes locks that git left behind
and completes or drops the landing that was under way, by looking where the branch stands. Within
`reconcile_interval_secs` it frees the PRs of a group that had ended half way.

- **It refuses to start while a git process still works on its repositories.** Those end by themselves in moments. Let
  the service manager start it again (`Restart=always` above).
- **A call without an answer.** After a kill it may have been done: look before you repeat it. An `Idempotency-Key`
  (`sg --idempotency-key`) keeps a call from being done twice while the server runs, not across a kill: the work and
  its answer are written one after the other. Repeating a push or an enqueue does no harm in any case.
- A runner goes on with its build and reports when the server is back. A lease that ended meanwhile gives the job to
  another runner.

**Power cut.** An answered push, approval or landing has been forced to the disk before the answer: the database with each
transaction, git's objects and refs with each write. For the last step, the rename of a ref or a pack into its place,
servegit relies on a file system with one journal, as ext4 and XFS have. This is by reading and by tracing system calls;
nobody has pulled the plug.
