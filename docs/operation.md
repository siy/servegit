# Running the server

## From the programs to the first landed change

For one machine with Linux and systemd, all of it as root, `servegitd` and `sg` lying in `/usr/local/bin`
([install](../README.md#install)). It also needs git 2.45 or newer, `ps`, `tar` and `ssh`. At the end a change has gone
through the merge queue into `main`. To try it out without root, take the
[five minutes of the README](../README.md#start-in-five-minutes).

**1. A user for the server, and its settings.** Put its folder on a local disk with ext4 or XFS, and let NTP keep the
machine's clock: leases and tokens end by it.

```sh
useradd --system --create-home --home-dir /var/lib/servegit --shell /usr/sbin/nologin servegit
cat > /etc/servegit.toml <<'END'
data_dir = "/var/lib/servegit/data"
http_addr = "127.0.0.1:80"
ssh_addr = "127.0.0.1:2222"
END
```

With these addresses only this machine reaches the server. For people and runners on other machines write its address in a
private network into both lines, and below in place of `127.0.0.1`. HTTP is not encrypted, and tokens travel in it.
Port 80 because only root can open it: on a higher one a build could wait for the server to be away and be told the token
of a runner. So `sg runner start` refuses such an address on its own machine.

**2. The admin and your repository.** Both commands run as the user of the server; it refuses to work in a folder that
belongs to another. The first one prints the admin's token, once. `--approvals 1`: every pull request needs one approval.
If your repository lies on another machine without an address, make the mirror clone there and copy it here with `scp -r`.

```sh
cd /
runuser -u servegit -- servegitd --config /etc/servegit.toml init-admin --name admin
git clone --mirror https://example.org/demo.git /var/lib/servegit/demo.git
chown -R servegit: /var/lib/servegit/demo.git
runuser -u servegit -- servegitd --config /etc/servegit.toml import default/demo /var/lib/servegit/demo.git --approvals 1
```

**3. The server as a service.**

```sh
cat > /etc/systemd/system/servegit.service <<'END'
[Unit]
Wants=network-online.target
After=network-online.target

[Service]
User=servegit
AmbientCapabilities=CAP_NET_BIND_SERVICE
ExecStart=/usr/local/bin/servegitd --config /etc/servegit.toml serve
Restart=always
RestartSec=2

[Install]
WantedBy=multi-user.target
END
systemctl enable --now servegit
sg auth login --url http://127.0.0.1 --token sg_...      # the token of step 2
sleep 2 && sg auth status                                     # says who you are
```

The admin reads changes with git before approving them, and for that needs an SSH key too:
`sg principal add-key admin --title desk --file KEY.pub`.

**4. A runner for the merge queue.** It builds as a user of its own. The build here is `true`, which is always green; put
your command in its place, for example `sh ci/build.sh`. The server and this runner share the machine; [more places, and how much memory they
may take](runner.md#on-the-machine-of-the-server). If a machine of its own is to build, leave this step out and add
that one now: `sg server add [<user>@]<host> --places 1 --for queue -R default/demo -- true`
([a builder](runner.md#add-a-builder)). The address of the server must be one that it reaches.

```sh
useradd --system --no-create-home --home-dir /nonexistent --shell /usr/sbin/nologin build-queue
sg runner add queue1 /etc/servegit-queue --for queue -R default/demo
cat > /etc/systemd/system/servegit-queue.service <<'END'
[Unit]
Wants=network-online.target
After=network-online.target

[Service]
ExecStart=/usr/local/bin/sg runner start /etc/servegit-queue --work /var/lib/servegit-queue \
    --build-user build-queue -- true
Restart=on-failure
RestartSec=2
KillMode=mixed
PrivateTmp=yes
OOMPolicy=continue

[Install]
WantedBy=multi-user.target
END
systemctl enable --now servegit-queue
```

**5. A person.** `ann.pub` is the public SSH key of Ann. The second command prints a token for her `sg`.

```sh
sg principal create ann --kind user --key ann.pub --role write -R default/demo
sg principal mint-token ann --token-name laptop --scopes repo:write
```

**6. The first change.** Ann, with her key and her token. `sg auth login` writes one file for each user of a machine, and
the next login replaces it. So two people on one account, as here if you try it alone: one logs in, the other sets
two variables in a terminal of their own. At the first connection git shows the fingerprint of the server's key. It must be the
one that `ssh-keygen -lf /var/lib/servegit/data/ssh_host_ed25519_key` says on the server.

```sh
git clone ssh://git@127.0.0.1:2222/default/demo.git && cd demo
git switch -c hello && echo hello > hello.txt && git add hello.txt && git commit -m "Say hello"
git push origin hello
export SERVEGIT_URL=http://127.0.0.1 SERVEGIT_TOKEN=sg_...    # the token of step 5
sg pr create --title "Say hello" --head hello
sg pr enqueue 1
```

The admin approves, in another terminal, and a few seconds later the change is in `main`:

```sh
sg -R default/demo pr approve 1
sg -R default/demo pr view 1
```

If not, `sg -R default/demo pr view 1` says what is missing, and `journalctl -u servegit -u servegit-queue` what went
wrong. Now set up a [backup](#backup).

Next: [runners for trials and for real builds](runner.md), [approval, stages and unreliable tests](queue.md).

## The service

One process, `servegitd`, and one folder with everything in it: `data_dir`. The folder belongs to the user of the server,
and at each start the server closes it to all others.

`SIGTERM` stops it: it takes no new work and gives the running work 15 seconds. `GET /healthz` answers without a token
while HTTP is served. HTTP is not encrypted: leave it on the loopback address. Others then reach it through the SSH port,
with `ssh://git@HOST:2222` as the address of the server; or put a proxy with TLS or a private network in front.

**A newer version.** Stop the server, take a [backup](#backup), put the new programs in place, start it. The first start
brings the database up to date; there is no way back but the backup. Coming from 0.1.0: branches that were there belong to
the admins until one [hands them over](#first-content), and a runner of the merge queue needs a new token, one with the
kind `queue_stage`. An older version kept a token in the database if the call that made it had an `Idempotency-Key`. The
new one deletes it there, but not in old archives: revoke those tokens and make new ones, or throw the old archives away.

## First content

Nobody can push to `main`, so a repository gets its first one from a bare repository on this machine, while the server is
stopped. The clone has to belong to the user of the server, or git refuses to read it:

```sh
systemctl stop servegit && cd /
git clone --mirror https://example.org/second.git /var/lib/servegit/second.git
chown -R servegit: /var/lib/servegit/second.git
runuser -u servegit -- servegitd --config /etc/servegit.toml import default/second /var/lib/servegit/second.git --approvals 1
systemctl start servegit
```

It creates the repository if it is not there and takes all branches and tags. The default branch is the one that the
`HEAD` of the source names; `servegitd import --default-branch <name> ...` names another. The pull request heads (`refs/pull/*`) go to
`refs/archive/pull/*`. It only fills an empty repository. After an interruption, call it again. With `--approvals 1` every
pull request needs one approval; without it nobody can approve until [the rules](queue.md#approval) are set.

A branch belongs to whoever pushes it first; only the owner and an admin can push to it again or delete it. An imported
branch belongs to the admins until one of them hands it over with
`PUT /api/v1/repos/<org>/<name>/branch-owner` and `{"branch": "...", "principal": "..."}`. Only an admin can push or
delete a tag.

## People

As an admin. With `-R` a role counts in that one repository; the roles are in [API and client](api-and-cli.md).

```sh
sg principal create bob --kind user --key bob.pub --role write -R default/demo    # a new person
sg principal mint-token bob --token-name laptop --scopes repo:write               # prints a token for the person's sg
sg -R default/second repo add-member bob --role read                              # one more repository, or another role
sg principal add-key bob --title desk --file desk.pub                             # one more key

sg principal remove-key bob desk                                                  # a lost key
sg token list                                                                     # each token with its number
sg token revoke 7                                                                 # a lost token
sg -R default/second repo remove-member bob                                       # out of one repository
sg principal disable bob                                                          # out of everything
```

All of it holds at once, also for connections that are open. Nobody is deleted: the history names them, and
`sg principal enable bob` lets the person in again with the same keys and tokens.

## Settings

The server reads them at its start, from the file given with `--config` (TOML). The first four can also be set in the
environment, which wins: `SERVEGIT_DATA_DIR`, `SERVEGIT_HTTP_ADDR`, `SERVEGIT_SSH_ADDR`, `SERVEGIT_DEFAULT_ORG`. The
settings of a repository are in the database: `sg --json repo view` shows them, and `PATCH .../config` merges only the
fields you send into them (omitted fields stay, `null` resets to the default; [example](queue.md#approval)). They hold at once.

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
| `approval_rules` | none: nobody can approve | [who has to approve what](queue.md#approval), and [which files may be edited by hand](queue.md#files-which-may-be-edited-by-hand) |
| `merge_drivers` | none | `[{"path_glob": "**/pom.xml", "driver": "pom_xml"}]`; the other driver is `unique_lines` |
| `changed_files_limit` | 500 | up to 10000; a PR with more files needs an approval rule for `**` |
| `lease_timeout_secs` | 120 | a runner silent for so long has lost its job; 5 to 86400 |
| `default_max_attempts` | 3 | how often a job is tried when its runner dies or the build ends with 75; 1 to 10. A fault the runner reports as its own does not count |
| `max_runner_faults` | 10 | how many faults that runners report as their own a job meets before it is red; all runners together, 1 to 1000 |
| `max_concurrent_trials` | 4 | trials that are built at once |
| `max_active_trials_per_agent` | 4 | trials of one person that wait or run |
| `max_variants_per_trial` | 16 | up to 128 |
| `max_non_admin_trial_priority` | 20 | highest priority without admin rights, for trials and in the queue |
| `trial_ref_retention_secs` | 86400 (a day) | how long the commits of an ended trial are kept |
| **repository, under `queue`** | | |
| `enabled` | `true` | `false`: PRs can be put in the row, nothing else happens |
| `paused` | `false` | `true`: no new group is started, a running one still lands. `sg queue pause` and `sg queue resume` |
| `max_batch_size` | 8 | PRs in one group, 1 to 64 |
| `max_speculative_batches` | 2 | groups built at once, 1 to 8 |
| `stages` | one, name and profile `merge` | [the builds of a group](queue.md#stages), 1 to 8 |
| `max_flaky_retries` | 1 | [second builds](queue.md#unreliable-tests) when only unreliable tests failed, 0 to 10 for each stage |

The program itself says more or less with `RUST_LOG`, for example `RUST_LOG=warn`; default `info`.

## Backup

```sh
sg backup --output /backup/servegit.tar                     # while the server runs, by an admin; the file lands where sg runs
servegitd backup verify --archive /backup/servegit.tar      # restores it beside the archive and looks at everything
```

While the server is stopped, its user can make one too, into a folder that this user can write to:

```sh
runuser -u servegit -- servegitd --config /etc/servegit.toml backup create --output /var/lib/servegit/servegit.tar
```

An archive has the database, all repositories and the SSH host key as they were at one moment. New work waits until that
moment is taken, not until the archive is written. If running work does not end within 10 seconds, the backup says so:
try it again. A request whose body has not arrived holds nothing up; after 60 seconds it is answered with `408`. **Whoever has the archive can pretend to be your server**, so keep it like a key. Not in it: the
configuration file and the logs of builds.

`verify` needs the space of the whole archive, unpacked. An archive that was cut off is refused.

### On another machine

A backup on the disk of the server dies with it. On a second machine, which needs `sg` and a way to the server, a timer
fetches one each hour. Here, as an admin, a login that can do nothing else:

```sh
sg principal create keeper --kind service
sg principal mint-token keeper --token-name backup --scopes backup        # prints the token
```

There, once, as the user who shall keep them, and then the line for `crontab -e`:

```sh
sg auth login --url https://git.example.org --token sg_...
```

```
7 * * * *  /usr/local/bin/sg backup --keep-in /backup/servegit --verify
```

The folder has a file for each archive, named by its moment in UTC, `servegit-20300131T180700Z.tar`, for this user only. The
newest 24 stay, and of each of the last 14 days the last one: `--last` and `--days` say other numbers. Files with other names
stay. An archive counts only when it is there as a whole; with `--verify` it has been restored beside the others before, which
needs the program `servegitd` and the space. If anything fails, no old one goes. If this machine reaches the SSH port only,
the address is `ssh://git@git.example.org:2222`, and the login needs a key: `--key KEY.pub` at `principal create`.

**Only when something has landed.** With `--at-least-every` an archive is made only when the tip of a default branch of
some repository differs from what the newest archive in the folder has, or when that archive is older than the time given
(`90s`, `30m`, `1h`, `2d`):

```
*/5 * * * *  /usr/local/bin/sg backup --keep-in /backup/servegit --verify --at-least-every 1h
```

The longest time matters: open pull requests, approvals, reviews, issues, tokens, settings and other branches change
without a default branch moving. Until the next archive, they are not in any. The server says which state an archive holds by a fingerprint of those tips,
taken from the archive itself, so a landing while it is asked or made is not lost: the next call sees it. The folder keeps
the fingerprint of the newest whole archive in `.servegit-newest`, with its size and SHA-256. Remove the newest archive, or
give the folder to a server without this, and the next call makes an archive. Without the option, each call makes one.

A newest archive which is not what was written counts as not there: every call compares its size, with `--verify` its
content too, and so does a `.servegit-newest` which is not complete. A new archive is made, and a damaged one is renamed to
`NAME.damaged`, which no rule removes: look at the disk, then delete it.

One call at a time writes into a folder: a second one fails at once and says so, whatever timer started it.

A default branch which the server cannot read is not one which is not there: the call fails, with an archive or without,
until the repository is repaired. The server's log names it.

For a file of your own, name the fingerprint: `sg backup --output FILE --unless FINGERPRINT` makes no file and ends with
9 if nothing has landed since. The command says the fingerprint with each archive it writes.

**Somebody has to notice when none comes any more.** This ends with 1 if the newest one is older than three hours or there
is none, and asks no server; give it to what watches your machines:

```sh
sg backup --check /backup/servegit --max-age-hours 3
```

It fails too, and names the clock, if the newest archive or the last such call is dated ahead of the clock; such an
archive is never young, so each call makes a new one until it is removed.

A call that found nothing new counts as a good one: it is the time of the last such call that may not be too old. So it
sees that the calls have stopped or fail. It also fails if the newest archive has not the size which was written, or the
note about it is not complete, and says which. It does not see that approvals or issues have changed since the newest
archive, nor does it read the content: that it still restores, only `servegitd backup verify` says.

### Restore

**1. Stop the old server** if it still runs, so that nobody works on two: `systemctl disable --now servegit`, and there
`servegit-queue` too if it has one. Before that, let it tell the admin what was withdrawn. The restored server will not
know what of it came after the backup, and step 5 needs it:

```sh
timeout 60 sg events --all --follow | grep -E 'token.revoked|principal.disabled|principal.key_removed|repo.member_'
```

If it is stopped already and still starts, start it once more for this, reached by nobody else as in step 4.

**2. A new machine** first gets the programs, the user and the settings of
[step 1](#from-the-programs-to-the-first-landed-change), or your copy of `/etc/servegit.toml`, and the file
`servegit.service` of step 3, not started yet. Leave out `init-admin` and `import`: people, tokens and repositories come
from the archive. If its address is another one, people log in again with it, their old token and all, and each builder
is added again with `sg server add`.

**3. Unpack.** Copy the archive to the machine of the server. The target is a new or empty folder, and the user of the
server does it, so that the folder belongs to it:

```sh
install -o servegit -m 600 /backup/servegit.tar /var/lib/servegit/servegit.tar
runuser -u servegit -- servegitd backup restore --archive /var/lib/servegit/servegit.tar --target-dir /var/lib/servegit/restored
```

**4. Start** it with `data_dir = "/var/lib/servegit/restored"` in `/etc/servegit.toml`: `systemctl enable --now servegit`.
Nobody else is to reach it before step 5 is done. So write `127.0.0.1` for the address in `http_addr` and `ssh_addr` for
so long, and leave a proxy on this machine stopped. Afterwards put the addresses back and `systemctl restart servegit`.

**5. End again what you had ended. Every token, SSH key, login and role that was withdrawn after the backup is valid
again.** On the machine of the server, with the token of an admin:

```sh
export SERVEGIT_URL=http://127.0.0.1 SERVEGIT_TOKEN=<token>
sg token list                                   # who has which, and which are withdrawn; for each that must not be valid:
sg token revoke <id>
sg principal disable <name>                     # a person or a builder that has left: all its tokens and keys at once
sg principal remove-key <name> <title>
sg repo remove-member <name> -R <org/repo>      # or add-member with --role, if it has another role now
```

What it was, step 1 has told: each line has the time, and the name or the number. If the old server could not be asked,
withdraw all tokens that you do not know for sure, and make new ones.

What was pushed, approved and merged after the backup is not there; clients see the same host key. The numbers of pull
requests made since the backup are given out again, to other ones.

**6. The mirror**, if you have one. The folder has a file `restored`. **While it is there, nothing is pushed to a mirror**,
because the mirror may be newer. Fetch from the mirror what is missing, once for each repository. Do this before you
delete the file: what was not fetched is lost there.

The user of the server needs an SSH key and `known_hosts` on this machine too, see [Mirror](#mirror). Branches and tags
you can fetch into a clone and push here; only an admin may push a tag. Nobody can push `main`: fetch it on the machine
of the server, while the server is stopped.

```sh
systemctl stop servegit
runuser -u servegit -- git -C /var/lib/servegit/restored/repos/<org>/<repo>.git fetch <address of the mirror> main:main
systemctl start servegit
```

Then delete the file. Within 30 seconds the server makes the mirror as it is itself. A folder that you copied back in
another way has no such file: create it before the start, with `touch`.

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

Start it again; there is nothing to repair by hand. Before it takes connections, it removes the locks and
half-received pushes that git left behind, and completes or drops the landing that was under way, by looking where the branch stands. Within
`reconcile_interval_secs` it frees the PRs of a group that had ended half way.

- **It waits up to 10 seconds for the server before it to be gone,** and ends if that one still runs then.
- **It refuses to start while a git process still works on its repositories.** Those end by themselves in moments. Let
  the service manager start it again (`Restart=always` above).
- **A call without an answer.** After a kill it may have been done: look before you repeat it. Repeated with the same
  `Idempotency-Key` (`sg --idempotency-key`) it is not done again: you get the kept answer, or `409` if the server ended
  before it had one. Then look, and if nothing was done, repeat it with a new key. This holds for `idempotency_ttl_secs`.
  Repeating a push or an enqueue does no harm in any case.
- **A push may be there without its event `push.received`.** Whoever follows the events looks at the state itself once
  after each new connection.
- A runner goes on with its build and reports when the server is back. A lease that ended meanwhile gives the job to
  another runner.

**Power cut.** An answered push, approval or landing has been forced to the disk before the answer: the database with each
transaction, git's objects and refs with each write. On a Mac that means through the cache of the drive too, where a plain
sync ends before it. For the last step, the rename of a ref or a pack into its place, servegit relies on a file system with
one journal, as ext4 and XFS have. This is by reading and by tracing system calls; nobody has pulled the plug.
