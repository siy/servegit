# The runner

The runner claims a job, checks its commit out, runs one command on it and reports the verdict. It is a part of `sg`.

## Add a builder

A builder is a machine with Linux, systemd, git and ssh; no compiler and no container engine is needed for the runner.
It has to reach the server: [the addresses](#the-addresses-of-the-server). First, wherever you are logged in to the server
as an admin (`sg auth login`):

```sh
sg runner add builder1 ./builder1 --for trials -R default/demo
scp -rp sg builder1 root@BUILDER: && rm -r builder1
```

`sg` is the program for Linux. The folder holds the token and the key of this builder, so no copy stays here. Then on the
builder, as root, with the number of builds it can bear at the same moment:

```sh
./sg runner install ./builder1 --places 4
```

That takes seconds, says what it has changed, and ends with `Server and git let them in: they take jobs of default/demo`.
Each build runs `sh ci/build.sh` of its commit; another command goes to the end of the line, `-- make test`. `sg job list`
shows the jobs, `journalctl -fu 'servegit-runner@*'` on the builder what its runners do. **The same line again** repairs
or updates; running builds end first if something has to change.

| It says | Do this, then type the line again |
|---|---|
| `the server does not answer`, `git cannot read` | the addresses in `/etc/servegit-runner/runner.toml` have to be right from the builder: no `127.0.0.1` if the server is another machine |
| `does not stay up:` and a reason | the reason is a way for a build to reach the token. Mostly: use `https`, or a port below 1024 |
| `git is not installed` | install git and the client of ssh |

**Retire it:** on the builder `sg runner remove`. It waits for the running builds; with `--now` they are stopped and
their jobs go to another builder. Then, as an admin, `sg principal disable builder1`: token and key are void.

## What the installation is

- The folder of `sg runner add`, moved to `/etc/servegit-runner`, for root only. `runner.toml` in it has the name, the
  repository, the address of the server and the one of git: `ssh://git@HOST:2222` with the host of the server, or what
  `--git` says. `known_hosts` has the server's SSH key, as the server itself has told it.
- The program at `/usr/local/bin/sg`, unless it was started from below `/usr`. `sg runner remove` leaves it there.
- For each place a user, `build1` and so on, and a service, `servegit-runner@1` and so on, with its files in
  `/var/lib/servegit-runner/1`. The runner is started by root, the builds are not.
- The unit `/etc/systemd/system/servegit-runner@.service`. A runner and its build together get 4000 processes and an equal
  share of nine tenths of the memory at most. Other limits, or other options of `sg runner start`:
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
runner does not start:

```sh
docker run --init --sysctl net.ipv4.ip_unprivileged_port_start=1024 ...
```

## The addresses of the server

The server listens on `127.0.0.1` only, until its `servegit.toml` says otherwise. With `git.example.org` for the server:

1. On the server set `ssh_addr = "0.0.0.0:2222"`, which is encrypted, and start it again. HTTP is not encrypted and
   carries the tokens: leave `http_addr` on `127.0.0.1:80` with a proxy with TLS in front, or set it to the server's
   address in a private network, `10.0.0.1:80` say. After such a change of `http_addr` nothing answers at `127.0.0.1`:
   log in again with `sg auth login` at the new address, and write it into the `runner.toml` of each runner on the server.
2. Make the runner with an address of the server that is right from the build machine. Without `--url` it is the one you
   are logged in at. The one of git gets the same host, if `--git` does not say another:

   ```sh
   sg --url https://git.example.org runner add builder2 ./builder2 --for trials -R default/demo
   ```

   The option `--url` is for this one command; the token is still the one of your login. Look into `runner.toml`: no
   `127.0.0.1` may be left in it.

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

To build on a machine of its own, [add a builder](#add-a-builder) with `--for queue` and a new name. It must be one that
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
asks once a minute, without end.

## Ending a runner

| | the present job | exit code |
|---|---|---|
| `SIGTERM`, `SIGINT` | the build is stopped, the job goes back into the row; a try is used up if the command had started | 0 |
| `SIGUSR1` | ends with its verdict | 0 |
| `--until 2030-01-31T18:00` | ends with its verdict | 0 |

None of them takes a new job. The time is local unless it names its zone (`...T18:00+00:00`). The signal is for the
runner alone and would end a build that gets it, so under systemd:

```sh
systemctl kill --kill-whom=main --signal=USR1 servegit-runner@1
```

systemd does not start it again after that, because of `Restart=on-failure`. A runner that is killed (`SIGKILL`, power)
leaves no process behind, and its job goes to another one when its lease ends; that uses up a try. Only if its helper
process is killed at the same moment, and there is no systemd to end the rest, the build runs on. Then the next runner
does not start and says that the build user has running processes: end them by hand, `pkill -KILL -u build1`.

To take a machine away for good: [retire it](#add-a-builder).
