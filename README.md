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
- **A runner** that needs Python and git: [docs/runner.md](docs/runner.md).
- **Issues** with labels, claims that expire, and `blocked_by`; a merged `Closes #12` closes them.
- **Events** in one numbered stream, to read again from any number on: `sg events --since 0 --follow`.
- **Merge drivers** for `pom.xml` and for files of unique lines, installed on the server, not taken from the repository.
- **Backup while it runs**, mirror to a second server, repack at night: [docs/operation.md](docs/operation.md).

**What it is not**

- Not a website: no code browser, no review comments on lines. Reviewers read the change with git.
- Not a cluster: one process on one machine. When it is down, nobody pushes; the mirror and the backup are your way back.
- Not a CI system: it hands out jobs and takes verdicts. The build is your command. The server believes the runner.
- No TLS for HTTP. Leave it on the loopback address or put a proxy in front.
- No protection against an admin.

## Requirements

- **git 2.45 or newer** on the server, checked at its start; `ps` and `tar`
- Linux or macOS; the runner needs Linux
- Rust, only to build it from source

## Install

### Prebuilt Binaries (Linux & macOS, `x86_64` / `arm64`)

Install both `servegitd` and `sg` from the latest GitHub Release (with automatic SHA-256 verification):

```bash
curl -fsSL https://raw.githubusercontent.com/siy/servegit/main/install.sh | sh
```

Optional environment variables:

```bash
# Pin a specific release tag and custom install directory
SERVEGIT_VERSION=v0.1.0 SERVEGIT_INSTALL_DIR=/usr/local/bin \
  curl -fsSL https://raw.githubusercontent.com/siy/servegit/main/install.sh | sh
```

By default, binaries are installed to `~/.local/bin` (or `/usr/local/bin` when run as root).

### Build from Source

```bash
cargo build --release
```

The programs are `target/release/servegitd` (the server) and `target/release/sg` (the client).

## Start in five minutes

All of it on one machine, in the folder of this source after `cargo build --release`. You need a repository with a branch
`main` and an SSH key. In each terminal first:

```bash
export PATH=$PWD/target/release:$PATH
```

**1. The server, with your repository in it.** Nobody can push to `main`, so its first content is imported before the start.

```bash
export SERVEGIT_DATA_DIR=$PWD/servegit-data
servegitd init-admin                                       # prints the token of "admin"
git clone --mirror /path/to/your/repository /tmp/demo.git
servegitd import default/demo /tmp/demo.git
servegitd serve                                            # API on 127.0.0.1:8080, git on 127.0.0.1:2222
```

**2. A developer, and the rule that one approval is needed.** In a second terminal, as the admin:

```bash
export TOKEN=sg_...                                        # the token of "admin"
sg auth login --url http://127.0.0.1:8080 --token $TOKEN
sg principal create dev --kind user
sg principal add-key dev --title laptop --file ~/.ssh/id_ed25519.pub
sg repo add-member dev --role write -R default/demo
curl -sf -X PATCH -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
    http://127.0.0.1:8080/api/v1/repos/default/demo/config \
    -d '{"approval_rules": [{"path_glob": "**", "required_count": 1}]}'
```

**3. A runner for the queue.** Here the build is `true`, which is always green. For real builds read
[docs/runner.md](docs/runner.md) first: a build runs code that nobody may have read.

```bash
ssh-keygen -q -t ed25519 -N "" -f ./runner-key
sg principal create queue1 --kind service
sg principal add-key queue1 --title queue1 --file ./runner-key.pub
sg repo add-member queue1 --role ci_worker -R default/demo
sg --json principal mint-token queue1 --token-name queue1 --scopes ci:worker --kinds queue_stage \
    | python3 -c 'import json,sys; print(json.load(sys.stdin)["token"])' > ./runner-token
chmod 600 ./runner-token
python3 runner/servegit-runner.py --server http://127.0.0.1:8080 --git ssh://git@127.0.0.1:2222 \
    --token-file ./runner-token --ssh-key ./runner-key --work ./runner-work --command-isolates -- true
```

**4. A pull request.** In a third terminal; the developer pushes, the admin approves. The first
connection asks whether you trust the server's host key; the runner relies on that answer too.

```bash
git clone ssh://git@127.0.0.1:2222/default/demo.git && cd demo
git switch -c feat/hello && echo hello > hello.txt && git add hello.txt && git commit -m "Say hello"
git push origin feat/hello

export DEV=$(sg --json principal mint-token dev --token-name laptop --scopes repo:write \
    | python3 -c 'import json,sys; print(json.load(sys.stdin)["token"])')
sg --token $DEV pr create --title "Say hello" --head feat/hello
sg --token $DEV pr enqueue 1
sg pr approve 1

sg pr view 1                                               # merged, a few seconds later
git switch main && git pull
```

## Documentation

- [Operation](docs/operation.md): all settings with their defaults, backup and restore, mirror, repack, after a crash
- [The merge queue](docs/queue.md): approval, stages, unreliable tests, stacks, every state and reason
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

The second one kills the server at random moments under load and looks from outside whether anything was lost.

## License

Dual-licensed under [MIT](LICENSE-MIT) or Apache-2.0.
