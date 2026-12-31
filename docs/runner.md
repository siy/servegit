# The runner

`runner/servegit-runner.py` claims a job, checks its commit out, runs one command on it and reports the verdict. It is
one file, needs Linux, Python 3 and git, and builds one job at a time: start as many as the machine can bear, each with
a `--work` of its own. `servegit-runner.py --help` has every option and what the command is told.

## Set-up

A build user, a key and a token for a machine that builds trials and checks of pull requests:

```sh
useradd --system --create-home --shell /usr/sbin/nologin build1

ssh-keygen -q -t ed25519 -N "" -f /etc/servegit-runner/key      # root's own, mode 0600
sg principal create builder1 --kind service
sg repo add-member builder1 --role ci_worker
sg principal add-key builder1 --title builder1 --file /etc/servegit-runner/key.pub
sg principal mint-token builder1 --token-name builder1 --scopes ci:worker   # into /etc/servegit-runner/token, mode 0600

servegit-runner.py --server http://127.0.0.1:8080 --git ssh://git@127.0.0.1:2222 \
    --token-file /etc/servegit-runner/token --ssh-key /etc/servegit-runner/key \
    --work /var/lib/servegit-runner/1 --build-user build1 -- sh ci/build.sh
```

The runner is started by root, the builds are not. Root's `known_hosts` has to know the server, or `$GIT_SSH_COMMAND`
says how to check it.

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

`--command-isolates` is for builds that keep themselves away, or that need a container engine. It is your word, and
nothing is checked. If the word is wrong a build can read the credentials of the machine. The token of such a runner
must never carry `queue_stage`.

## The merge queue

A token claims `trial` and `pr_check` unless an admin gives it more. The runner of the queue gets its own:

```sh
sg principal mint-token queue1 --token-name queue1 --scopes ci:worker --kinds queue_stage
```

The server holds to this whatever the runner asks for, and only the build of a queue stage moves `main`: a green trial,
even of the very same commit, does not stand in for it.

## Ending a runner

| | the present job | exit code |
|---|---|---|
| `SIGTERM`, `SIGINT` | the build is stopped, the job goes to another runner | 0 |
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
