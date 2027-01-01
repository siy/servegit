# servegit

A Git server for repositories where many people and agents work at once and a build decides what enters `main`. One
process (`servegitd`), one SQLite database, plain bare Git repositories, and a command line client (`sg`). No web pages.

**What it does**

- **A merge queue is the only way to `main`.** Approved pull requests are put together in groups, the group is built
  once, and `main` moves to exactly the commit that was built. A red group is halved until the culprit is alone. Stages,
  a next group built ahead, a second build when only known unreliable tests failed: [docs/queue.md](docs/queue.md).
- **Stacked pull requests.** The child shows only its own change, and moves onto `main` by itself when its parent is
  squashed into it.
- **Approvals hold for the content.** A clean merge of `main` keeps them, a changed byte ends them. Rules by path; neither
  the author nor anybody who pushed one of the commits can approve.
- **Trial builds** of any commit without a pull request, also with several variants and with tests that must fail.
- **A runner** that needs `sg` and git, nothing else, and [one line to make a machine a builder](docs/runner.md#add-a-builder).
  The [machine of the server](docs/runner.md#on-the-machine-of-the-server) can be one too.
- **One look at all of it:** [`sg status`](docs/api-and-cli.md#status-what-is-stuck-and-who-has-to-act) says what is stuck and who has to act.
- **Issues** with labels, claims that expire (they say who works on what, and [lock nothing](docs/issues.md#a-claim)), and `blocked_by`; a merged `Closes #12` closes them.
- **Events** in one numbered stream, to read again from any number on: `sg events --since 0 --follow`.
- **Merge drivers** for `pom.xml` and for files of unique lines, installed on the server, not taken from the repository.
- **Backup while it runs**, also kept by a second machine, mirror to a second server, repack at night: [docs/operation.md](docs/operation.md).

**What it is not**

- Not a website: no code browser, no review comments on lines. Reviewers read the change with git.
- Not a cluster: one process on one machine, and no second one beside it on the same data. When it is down, nobody pushes; the mirror and the backup are your way back.
- Not a CI system: it hands out jobs and takes verdicts. The build is your command. The server believes the runner.
- No TLS for HTTP. Leave it on the loopback address: `sg` and the runners can use the SSH port for everything. Or put a
  proxy in front.
- No protection against an admin.

**What it takes to run it**

- **The server:** two programs, installed with [one line](#install). No database to set up, no container, no web server. It
  starts without a configuration file; the one it can have sets where the data lies and the addresses.
- **The merge queue** is there from the start, for private repositories too. What a repository can set has a default; only
  the rule who has to approve is yours to say.
- **A worker:** one line, typed where you sit, for any Linux machine with systemd, git and ssh. The same line again updates
  or repairs it, and a second one takes it away:

  ```bash
  sg server add ops@build1.example.org --places 4 -R default/demo
  sg server retire ops@build1.example.org
  ```

  No plugin, no pipeline language: a build is `sh ci/build.sh` of the commit, or the command you name.
- **No paid edition.** MIT or Apache-2.0, all of it.

## Requirements

- **git 2.45 or newer** on the server, checked at its start; `ps` and `tar`. Debian 13 and Ubuntu 26.04 bring such a git.
  Debian 12 and Ubuntu 24.04 do not; for Ubuntu there is a newer one in `ppa:git-core/ppa`.
- OpenSSH's `ssh` and `ssh-keygen` for the client
- Linux or macOS; the runner needs Linux
- Rust, only to build it from source

## Install

### Prebuilt Binaries (Linux & macOS, `x86_64` / `arm64`)

Install both `servegitd` and `sg` from the latest GitHub Release (with automatic SHA-256 verification). On Linux they are
static programs, which need no libraries of the distribution:

```bash
curl -fsSL https://raw.githubusercontent.com/siy/servegit/main/install.sh | sh
```

Optional environment variables:

```bash
# Pin a specific release tag and custom install directory
curl -fsSL https://raw.githubusercontent.com/siy/servegit/main/install.sh |
  SERVEGIT_VERSION=v0.3.1 SERVEGIT_INSTALL_DIR=/usr/local/bin sh
```

By default, binaries are installed to `~/.local/bin` (or `/usr/local/bin` when run as root). Only root may write to
`/usr/local/bin`: for the second example be root, or put `sudo env` before `SERVEGIT_VERSION`. `sg --version` and
`servegitd --version` say what is installed. Many Linux systems have another `sg`, `/usr/bin/sg`, which changes groups. If
`sg --version` names no servegit version, put `~/.local/bin` before it in `PATH`.

### Build from Source

```bash
cargo build --release
```

The programs are `target/release/servegitd` (the server) and `target/release/sg` (the client).

## Start in five minutes

All of it on one machine, in an empty folder, with both programs [installed](#install). You need a repository with a
branch `main` and an SSH key. If you have built from source, first in each terminal, in the folder of the source:

```bash
export PATH=$PWD/target/release:$PATH
```

**1. The server, with your repository in it.** Nobody can push to `main`, so its first content is imported before the
start. Every pull request will need one approval.

```bash
export SERVEGIT_DATA_DIR=$PWD/servegit-data
servegitd init-admin                                       # prints the token of "admin"
git clone --mirror /path/to/your/repository /tmp/demo.git
servegitd import default/demo /tmp/demo.git --approvals 1
servegitd serve                                            # API on 127.0.0.1:8080, git on 127.0.0.1:2222
```

**2. A developer and a runner for the queue.** In a second terminal, as the admin. Here the build is `true`, which is
always green. For real builds read [docs/runner.md](docs/runner.md) first: a build runs code that nobody may have read.

```bash
sg auth login --url http://127.0.0.1:8080 --token sg_...   # the token of "admin"
sg principal create dev --kind user --key ~/.ssh/id_ed25519.pub --role write -R default/demo
sg runner add queue1 ./runner1 --for queue -R default/demo
sg runner start ./runner1 --command-isolates -- true
```

**3. A pull request.** In a third terminal; the developer pushes, the admin approves. The first connection asks whether
you trust the server's host key: compare it with what `ssh-keygen -lf` says of `ssh_host_ed25519_key` in the server's
data folder.

```bash
git clone ssh://git@127.0.0.1:2222/default/demo.git && cd demo
git switch -c feat/hello && echo hello > hello.txt && git add hello.txt && git commit -m "Say hello"
git push origin feat/hello

export DEV=$(sg principal mint-token dev --token-name laptop --scopes repo:write | cut -d' ' -f2)
sg --token $DEV pr create --title "Say hello" --head feat/hello
sg --token $DEV pr enqueue 1
sg pr approve 1

sg pr view 1                                               # merged, a few seconds later
git switch main && git pull
```

## Documentation

- [SKILL.md](SKILL.md): the steps of daily work, for an agent or a person in a hurry
- [Operation](docs/operation.md): all settings with their defaults, backup and restore, mirror, repack, after a crash
- [The merge queue](docs/queue.md): approval, stages, unreliable tests, stacks, every state and reason
- [Issues](docs/issues.md): find work, claim it, finish it by a pull request
- [The runner](docs/runner.md): set-up, and what a build can do and cannot
- [API and client](docs/api-and-cli.md): endpoints, roles, exit codes, events
- [Architecture](docs/architecture.md): how it works inside

## Workspace Layout

```text
crates/
├── servegit-core/   # Shared API DTOs, error codes, glob matcher, validation
├── servegitd/       # HTTP + SSH server, Git coordinator, merge/stack/approval/queue/issues/backup
└── sg/              # Headless, JSON-capable CLI client
```

## Testing

```bash
cargo test --workspace                                                       # needs git, ssh and python3
cargo build --release && python3 scripts/kill.py target/release/servegitd /tmp/kill 300   # 300 times, about 10 minutes
```

Five tests are left out of the first line, because they need root and a small disk. In a container they also need the low
ports closed to ordinary users, or the runner refuses to start:

```bash
docker run --rm --init --sysctl net.ipv4.ip_unprivileged_port_start=1024 --tmpfs /small:size=300m -e SERVEGIT_SMALL_DISK=/small \
    -v "$PWD:/src" -w /src rust:1-trixie cargo test -p servegitd --test operation -- --ignored
```

`scripts/kill.py` kills the server at random moments under load and looks from outside whether anything was lost.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).
