# The runner

The runner claims a job, checks its commit out, runs one command on it and reports the verdict. It is a part of `sg`: a
build machine needs Linux, that one file and git with ssh. It builds one job at a time: start as many as the machine can
bear, each with a `--work` of its own. `sg runner start --help` has every option and what the command is told.

## Set-up

For a machine that builds trials and checks of pull requests. As root, logged in to the server as an admin
(`sg auth login`):

```sh
useradd --system --create-home --shell /usr/sbin/nologin build1
sg runner add builder1 /etc/servegit-runner --for trials -R default/demo
ssh-keyscan -p 2222 127.0.0.1 >> ~/.ssh/known_hosts      # compare it with the server's key

sg runner start /etc/servegit-runner --work /var/lib/servegit-runner/1 --build-user build1 -- sh ci/build.sh
```

`sg runner add` makes a login with the role `ci_worker` in that one repository, a key and a token, and writes them
into a new folder that only you can read. The token is shown nowhere. Beside them lies `runner.toml` with the name, the
repository, the address of the server and the one of git: `ssh://git@HOST:2222` with the host of the server, or what
`--git` says. The runner reads it at its start, and an option of `sg runner start` wins over it. So the folder can be made
anywhere and moved to the build machine; the two addresses have to be right from there. `--for trials` lets it claim `trial` and
`pr_check`, `--for queue` only `queue_stage`; no runner gets both this way, because whoever runs unlanded code must not
hold a token whose word lets a change land.

The runner is started by root, the builds are not. Root's `known_hosts` has to know the server, or `$GIT_SSH_COMMAND`
says how to check it. On the server, `ssh-keygen -lf <data_dir>/ssh_host_ed25519_key` prints its key.

## What a build can do, and what it cannot

A build runs code that nobody may have read. With `--build-user` it runs as that user, without other groups, and
`sudo` and other set-user-ID programs give it nothing. So it cannot

- read the token or the SSH key, or report a verdict of its own;
- read the environment or the memory of the runner, or stop it;
- change the runner's copy of the repository, or leave a hook or a git setting for the next build: each build gets a new
  working copy;
- leave a process behind. Every process of the build user is killed before and after each build.

The runner looks at its start and does not run if the build user can read the token or the key, can change the `--work`
folder, has processes already, or may use a container engine. Whoever may use an engine that runs as root is root on
the machine. The runner finds the engines by the names of their sockets, at its start only: start it after the engine.
It does not find an engine that listens on a TCP port.

What stays open:

- **A pull request decides its own result.** The command and the tests are in the commit, so it can always say "green".
  Against that stands the approval, by somebody who has read it.
- **The home folder, `/tmp` and caches of the build user outlive a build.** One build can put something there for the
  next. So the builds of the merge queue need a runner with a build user and a token of their own.
- **A build can read every repository this runner has fetched.** Give a runner with `--repo` only what its builds may see.
- **The network is open to a build,** and with it all that answers there without a password, like the metadata service
  of a cloud machine.
- Memory, disk and the number of processes are not limited here. Set limits for the build user or the service.

`--command-isolates` is your word that the command itself keeps the build away, and nothing is checked. If the word is
wrong, or if the build itself may use a container engine, it can read the credentials of the machine. The token of such a
runner must never carry `queue_stage`.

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
[ $code = 125 ] && exit 75                  # docker itself failed: another runner takes the job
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

The server holds to this whatever the runner asks for, and only the build of a queue stage moves `main`: a green trial,
even of the very same commit, does not stand in for it.

## Ending a runner

| | the present job | exit code |
|---|---|---|
| `SIGTERM`, `SIGINT` | the build is stopped, the job goes to another runner; it counts as one of its attempts | 0 |
| `SIGUSR1` | ends with its verdict | 0 |
| `--until 2030-01-31T18:00` | ends with its verdict | 0 |

None of them takes a new job. The time is local unless it names its zone (`...T18:00+00:00`). The signal is for the
runner alone and would end a build that gets it, so under systemd:

```sh
systemctl kill --kill-whom=main --signal=USR1 servegit-runner@1
```

with `Restart=on-failure`, or systemd starts it again. A runner that is killed (`SIGKILL`, power) leaves no process
behind, and its job goes to another one when its lease ends.

To take a machine away for good: `sg principal disable builder1`. Its tokens and its key are void at once.
