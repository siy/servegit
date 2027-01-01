# The runner

The runner claims a job, checks its commit out, runs one command on it and reports the verdict. It is a part of `sg`.

## Add a builder

A builder is a machine with Linux, systemd, git and ssh; no compiler and no container engine is needed for the runner.
It has to reach the server: [the addresses](#the-addresses-of-the-server). `add` tests that from there before it installs
anything; if it sees only the SSH port, add
`--ssh HOST:2222`; if nothing, see [a server that nobody reaches](#a-server-that-nobody-reaches). You need a login there with ssh,
as root or with sudo, and here one as an admin of the server (`sg auth login`). With the number of builds it can bear at
the same moment:

```sh
sg server add ops@build1.example.org --places 4 -R default/demo
```

That takes seconds, says what it has changed, and then `Server and git let them in: they take jobs of default/demo`. Only
your first build shows whether its tools (compiler, libraries) are there.
Each build runs `sh ci/build.sh` of its commit; another command goes to the end of the line, `-- make test`. **The same
line again** repairs or updates, or changes the number of places; running builds end first if something has to change.

```sh
sg server list -R default/demo                  # what each may take, what it builds now, when it was last heard
sg server retire ops@build1.example.org         # waits for its running builds; --now stops them, another builder takes their jobs
```

To keep a machine but give it no new build for a while, say for an update or when something else needs its power:

```sh
sg server pause ops@build1.example.org          # running builds end with their verdict; sg server list shows "paused"
sg server resume ops@build1.example.org         # takes builds again
```

The server keeps the pause, not the machine. So it holds over a restart of either, it works for a machine that does not
answer and for a runner that no systemd holds, and it needs no ssh. The runners stay up and are told that there is no job.
A pause is for the login of the machine, in every repository; a builder added by hand is named as its login. While only
paused builders would take a job, `sg job wait`, `sg pr wait` and `sg status` say so. A job whose lease ends, because the
machine went away, goes to another builder as always. A server restored from an older backup may not know the pause: look
at `sg server list` afterwards.

`retire` takes everything away there but `sg` itself, and the server lets this builder in no more. It names what else
stays: files that are not of the runner, and a disk that is mounted at its work folder. If the machine is gone or hangs, `retire --now` does the second half alone. A machine that comes back gets a new login, `build1.example.org_2`.

It takes trials and checks of pull requests; `--for queue` makes one for [the merge queue](#the-merge-queue). All places
together may use 90 percent of the machine's memory, each an equal share; `--memory 60` makes it 60. The builder gets
your own `sg`. If that does not run there, because you sit at a Mac or the processor is another one, take the `sg` of a
release for the builder: `--program FILE`.

| It says | Do this, then type the line again |
|---|---|
| `does not reach the server` and an address | nothing has been installed; say the address that is right from there, `sg --url URL server add ...`, for git with `--git URL`; or `--ssh HOST:2222` if only that port can be reached |
| `the server does not answer`, `git cannot read` | the addresses in `/etc/servegit-runner/runner.toml` on the builder have to be right from there: no `127.0.0.1` if the server is another machine |
| `the server refuses their token` | somebody has disabled its login: `sg server retire` first |
| `does not stay up:` and a reason | the reason is a way for a build to reach the token. Mostly: use `https`, or a port below 1024 |
| `is there already, with` and a name | a folder of the runner holds what is of somebody else: move that away. An empty disk may be mounted there |
| `git is not installed` | install git and the client of ssh |

If your terminal closes while `add` copies the access, a valid login remains, and its token lies in `servegit-access-*` in
`$TMPDIR` or `/tmp` here and in `~/servegit.*` there. `sg server retire ops@build1.example.org` makes the login void. Then
these folders are worth nothing: delete them, and type the first line again if you want the builder.

Why does a builder take no work? Is it `paused` in `sg server list`? `sg status` says first whether anything [needs somebody](api-and-cli.md#status-what-is-stuck-and-who-has-to-act). `sg server list` says what it may take and when it was last heard, `sg job list` whether
there is work of that kind, and `journalctl -fu 'servegit-runner@*'` on the builder what its runners do. And however many
places there are, the server lets 4 trials of a repository run at once, until
[`max_concurrent_trials`](operation.md#settings) says another number, and builds 2 groups of the queue at once, until
`max_speculative_batches` does: more places for the queue than that are idle.

Which builder built a job? The list shows only what runs. The event `job.claimed` keeps it, as `worker_id`; for job 8
`sg events --limit 500 | grep 'job.claimed job:8 '`, with `--since <number>` if there are more events than that.

**By hand**, when you cannot reach the builder with ssh from here:

```sh
sg runner add builder1 ./builder1 --for trials -R default/demo      # here: the folder holds its token and its key
sg runner install ./builder1 --places 4                             # there, as root, with the folder and sg copied to it
sg runner remove                                                    # there, to retire it; it waits, --now does not
sg principal disable builder1                                       # here, after that: token and key are void
```

### On the machine of the server

The server and a builder can share one machine; for a small team that is all it takes. There, as root, with `sg` logged in
as an admin:

```sh
sg runner add here ./here --for queue -R default/demo --ssh 127.0.0.1:2222
sg runner install ./here --places 2 --memory 50 -- sh ci/build.sh
```

- **Leave something for the server.** `--memory 50` gives all builds together half of the memory; without it they may take
  90 percent. They share the processors and the disk with the server too, so begin with few places.
- The builds run as users of their own. They can read neither the data folder of the server nor the token of the runner.
- **One machine for the queue, another one for trials** is safer: a trial runs code that nobody has approved, here beside
  your server and beside the builds that decide about `main`. Keep the machine of the server for `--for queue`, and take
  trials to [another one](#add-a-builder), or do without them.
- `sg runner remove` and then `sg principal disable here` end it. When you need more, add a builder; this one may stay.

## What the installation is

- The folder of `sg runner add`, moved to `/etc/servegit-runner`, for root only. `runner.toml` in it has the name, the
  repository, the address of the server and the one of git: `ssh://git@HOST:2222` with the host of the server, or what
  `--git` says; with `--ssh` both are the SSH port. `known_hosts` has the server's SSH key, as the server itself has told it.
- The program at `/usr/local/bin/sg`, unless it was started from below `/usr`. `sg runner remove` leaves it there.
- For each place a user, `build1` and so on, and a service, `servegit-runner@1` and so on, with its files in
  `/var/lib/servegit-runner/1`. The runner is started by root, the builds are not.
- The unit `/etc/systemd/system/servegit-runner@.service`. A runner and its build together get 4000 processes and their
  share of the memory at most. Other limits, or other options of `sg runner start`:
  `systemctl edit servegit-runner@.service`, then `systemctl restart 'servegit-runner@*'`, which stops running builds.

`--for trials` lets a runner claim `trial` and `pr_check`, `--for queue` only `queue_stage`; no runner gets both this way,
because whoever runs unlanded code must not hold a token whose word lets a change land.

If the server gets another SSH key, put the one that `GET /api/v1/ssh-host-key` says into `known_hosts`, after the word
`servegit`. To check the server in another way delete that file and start the runner again: then the `known_hosts` of root
has to know it, or `$GIT_SSH_COMMAND` says how. The runner's own git reads no settings, neither those of the machine nor
root's.

## Without systemd

A machine needs Linux, `sg` and git 2.32 or newer with ssh. An older git works, but does read the settings of the machine.
It was tried on Debian 11 to 13, Ubuntu 26.04 and Alpine 3. As root, for each place with a user and a `--work` of its own:

```sh
useradd --system --no-create-home --home-dir /nonexistent --shell /usr/sbin/nologin build1
sg runner start /etc/servegit-runner --work /var/lib/servegit-runner/1 --build-user build1 -- sh ci/build.sh
```

`sg runner start --help` has every option and what the command is told. An option wins over `runner.toml`, and so does
`SERVEGIT_REPO` in the environment.

If the runner itself is in a container, start that one with an init process (`docker run --init`). Without it nobody
removes the processes that a killed runner leaves dead, and thousands of them slow the machine down. Docker also opens
the low ports to every user. With `--build-user` and a server at `http://` in the same container, take them back, or the
runner does not start and says `a build could listen there while the server is away`. A server at `ssh://` needs none of it:

```sh
docker run --init --sysctl net.ipv4.ip_unprivileged_port_start=1024 ...
```

## The addresses of the server

**One port is enough.** With `ssh_addr = "0.0.0.0:2222"` and nothing else open, `--ssh git.example.org:2222` at `sg server
add` and at `sg runner add` makes a builder that asks for work through the SSH port too. All of it is encrypted, and the
token goes only to a server with the right SSH key. People use `ssh://git@git.example.org:2222` at `sg auth login`. Then
nothing of the following is needed but the first half of step 1.

### A server that nobody reaches

It stands in an office behind a router, and the builder is rented. The server can reach the builder, so it makes the way,
with a login of its own there; as a service on the machine of the server:

```
[Unit]
After=network-online.target
Wants=network-online.target

[Service]
ExecStart=ssh -NT -o ExitOnForwardFailure=yes -o ServerAliveInterval=15 -R 127.0.0.1:2222:127.0.0.1:2222 way@build1.example.org
Restart=always
RestartSec=5

[Install]
WantedBy=multi-user.target
```

Then `sg server add ops@build1.example.org --places 4 --ssh 127.0.0.1:2222`. If a build takes this port there while the way
is down, it gets no token: it has not the key of the server.

### With HTTP

The server listens on `127.0.0.1` only, until its `servegit.toml` says otherwise. With `git.example.org` for the server:

1. On the server set `ssh_addr = "0.0.0.0:2222"`, which is encrypted, and start it again. HTTP is not encrypted and
   carries the tokens: leave `http_addr` on `127.0.0.1:80` with a proxy with TLS in front, or set it to the server's
   address in a private network, `10.0.0.1:80` say. After such a change of `http_addr` nothing answers at `127.0.0.1`:
   log in again with `sg auth login` at the new address, and write it into the `runner.toml` of each runner on the server.
2. Make the runner with an address of the server that is right from the build machine. Without `--url` it is the one you
   are logged in at. The one of git gets the same host, if `--git` does not say another:

   ```sh
   sg --url https://git.example.org server add ops@build2.example.org --places 4 -R default/demo
   ```

   The option `--url` is for this one command; the token is still the one of your login. No `127.0.0.1` may be
   left in `/etc/servegit-runner/runner.toml` on the builder.

## What a build can do, and what it cannot

A build runs code that nobody may have read. With `--build-user` it runs as that user, without other groups, and
`sudo` and other set-user-ID programs give it nothing. So it cannot

- read the token or the SSH key, or report a verdict of its own;
- read the environment or the memory of the runner, or stop it;
- change the runner's copy of the repository, or the next checkout: each build gets a new working copy, and the git that
  makes it reads no settings, attributes or hooks from a home folder;
- be told the token by taking the server's place while that is away. The runner does not start if the server is at an
  `http://` address of this same machine with a port that a user may open (1024 and up): use a lower one, or https;
- find what an earlier build has left: each build gets an empty home folder beside its working copy, which is its
  `$TMPDIR` too. Both are deleted afterwards, and so are the files of the build user in `/tmp`, `/var/tmp` and
  `/dev/shm`;
- leave a process behind. Every process of the build user is killed before and after each build.

The runner looks at its start and does not run if the build user can read the token or the key, can change the `--work`
folder or the home folder of its account (it needs none), has processes already, or may use a container engine. Whoever
may use an engine that runs as root is root on the machine. It does not run either if one of these checks gets no
answer. The runner finds the engines by the names of their sockets, at its start only: start it after the engine. It
does not find an engine that listens on a TCP port. The build user has to be in `/etc/passwd`: the released programs for
Linux do not know the users of a directory service.

What stays open:

- **A pull request decides its own result.** The command and the tests are in the commit, so it can always say "green".
  Against that stands the approval, by somebody who has read it.
- **A build can change what the next build does** with `--cache FOLDER`, through what it writes to that folder. By
  default there is no cache. With it `$SERVEGIT_CACHE` stays from build to build, and the command says what
  goes there (`export CARGO_HOME=$SERVEGIT_CACHE/cargo`). Whoever writes into the cache decides about every later build:
  a build can put a changed library there, the next one uses it, and its verdict is worth no more than that. So never
  give the builds of the merge queue the cache or the build user of the trials.
- **A build can read every repository this runner has fetched.** Give a runner with `--repo` only what its builds may
  see.
- **The network is open to a build,** and with it all that answers there without a password, like the metadata service
  of a cloud machine.
- Memory, disk and the number of processes are not limited by the runner. The unit of `sg runner install` limits memory
  and processes.
  A build that fills the disk of the work folder holds up the queue: give the builds a quota, or a container each with a
  limit.

`--command-isolates` is your word that the command itself keeps the build away, and nothing is checked. The command has
the home folder of the runner. If the word is
wrong, or if the build itself may use a container engine, it can read the credentials of the machine. The token of such
a runner must never carry `queue_stage`.

## A container for each build

The command can start a container that sees the working copy and nothing else of the machine:

```sh
#!/bin/sh
# One container for each build. This file belongs to the machine of the runner, not to the repository.
name=servegit-build-$SERVEGIT_JOB
trap 'docker kill "$name"' TERM
docker rm -f "$name" >/dev/null 2>&1        # left behind when the runner was killed
docker run --rm --init --name "$name" --user "$(id -u):$(id -g)" \
    --cpus 2 --memory 4g --pids-limit 1000 \
    -v "$PWD:/src" -w /src -v "$SERVEGIT_FAILED_TESTS:/failed-tests" \
    -e SERVEGIT_FAILED_TESTS=/failed-tests -e SERVEGIT_PROFILE \
    debian:bookworm-slim sh ci/build.sh &
wait $!
code=$?
[ $code = 125 ] && exit 75                  # docker itself failed: try again, 3 times at most
exit $code
```

Put it on the machine of the runner, for example as `/etc/servegit-build.sh`, with your image and your limits. The
runner's user needs the right to use docker, and no root. Without `--work` the runner works in the folder `work` beside
its token:

```sh
sg runner start ./runner1 --command-isolates -- sh /etc/servegit-build.sh
```

The build must not get the socket of docker, a folder of the machine or `--privileged`: then your word holds, and this
runner may build for the queue. The container ends with its build, also when the runner is stopped or killed. Add
`--network none` if the build needs no network.

## The merge queue

The runner of the queue is one of its own, with its own build user:

```sh
sg runner add queue1 /etc/servegit-queue --for queue -R default/demo
```

To build on a machine of its own, [add a builder](#add-a-builder) with `--for queue`. It must be one that
has never built unlanded code. If the server has a runner of the queue itself, end that one first:
`systemctl disable --now servegit-queue`.

The server holds to this whatever the runner asks for, and only the build of a queue stage moves `main`: a green trial,
even of the very same commit, does not stand in for it.

## When there is no verdict

**The runner's own fault:** it does not reach git, its disk is full, its folder cannot be used, or it is stopped, all
before the command has started. The job goes back into the row, and none of its tries is used up. Whether the
disk is full the runner measures itself, whatever git or the build may say. After `max_runner_faults` of these (10),
all runners together, the job is red with the last one as its reason. In the merge queue the pull requests wait;
`sg queue status` has a line for each group with the last error. So that a machine at fault does not take each job away
from the others, the runner takes none for 10 seconds, for twice as long after each more fault in a row, up to 5
minutes, and none before git can read the repository again. It says so in its output. A commit too large for the disk
therefore holds up the other jobs of a single runner for about half an hour; a lower `max_runner_faults` shortens that.

**A try is used up** when the build ends with exit code 75, its word for "not the commit, the machine"; when the runner
is stopped, dies or has any other fault while the command runs, because it may be the build that brings that about; and
when git answers but the commit cannot be fetched or checked out. Then the runner goes on at once. After
`default_max_attempts` such tries (3) the job is red, and in the merge queue it costs the pull request its place.

A git that hangs is ended after 30 minutes, and a fetch is tried twice while git answers otherwise: a job at which git
always hangs may take 3 hours until it is red.

The end of the log is kept, 8 MB of it, and the first 1 MiB of the names of failed tests. If a proxy before the server
takes less, the verdict is sent without both.

If the server does not let the runner in (401: its login is disabled, its token withdrawn), the runner says so once and
asks once a minute, without end (`--ask-again SECONDS`, default 60).

## Ending a runner

| | the present job | exit code |
|---|---|---|
| `SIGTERM`, `SIGINT` | the build is stopped, the job goes back into the row; a try is used up if the command had started | 0 |
| `SIGUSR1` | ends with its verdict | 0 |
| `--until 2030-01-31T18:00` | ends with its verdict | 0 |

None of them takes a new job. The time is local unless it names its zone (`...T18:00+00:00`). The signal is for the
runner alone and would end a build that gets it, so under systemd:

```sh
systemctl kill --kill-who=main --signal=USR1 servegit-runner@1
```

systemd does not start it again after that, because of `Restart=on-failure`. A runner that is killed (`SIGKILL`, power)
leaves no process behind, and its job goes to another one when its lease ends; that uses up a try. Only if its helper
process is killed at the same moment, and there is no systemd to end the rest, the build runs on. Then the next runner
does not start and says that the build user has running processes: end them by hand, `pkill -KILL -u build1`.

To take a machine away for good: [retire it](#add-a-builder).
