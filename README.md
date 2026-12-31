# servegit

A headless, agent-first Git server written in Rust, purpose-built for automated build pipelines.

`servegit` replaces brittle scripts bolted onto web-first Git forges with a small, crash-safe daemon (`servegitd`) and a `gh`-like CLI (`sg`) that treat **stacked pull requests**, **content-tied approvals**, **standalone trial builds**, and a **two-stage speculative batched merge queue** as first-class primitives.

## Highlights

- **Embedded SSH Git Transport (`russh`) + System `git` (>= 2.45)**: No OS user accounts or `authorized_keys` management. Public keys, scoped API tokens, and per-repo roles live in SQLite. Protected branches (`main`) and server-owned ref namespaces (`refs/pull/*`, `refs/trials/*`, `refs/merge-queue/*`) are read-only over SSH even for admins.
- **Crash-Safe Storage & Lock Discipline**: Bare Git repos (`gc.auto=0`, `maintenance.auto=false`, `fetch.writeCommitGraph=false`) coordinated by a per-repo single-writer coordinator and a two-phase `ref_ops` intent log. Startup and periodic reconciliation heal crashes and drift automatically without wedged `.lock` files or stale PR heads.
- **Stacked PRs That Survive Squash Merges**: Uses Git 2.45+ `git merge-tree --write-tree --merge-base=<V_tree>` where `V_tree = merge-tree(A_in_B, M_in_B)` so stacked PRs survive parent squash merges cleanly—even after `B` merges `main`. Never rewrites the author's branch (`refs/heads/<B>`); publishes restacked commits to `refs/pull/<B>/restacked` with `sg pr sync <B>`.
- **Unbypassable Content-Tied Approvals**: Approvals survive clean merges of protected `main`, empty commits, and automatic restacks via exact tree-equivalence proof against the **original** approval using a **server-selected** trusted base. One byte changed by hand cancels approval and exposes only the resolution delta (`sg pr resolution-diff <n>`). Supports per-path approval rules and blocks self-approval.
- **Server-Installed Custom Merge Drivers**: Configured strictly from protected `main` (never executing repository code):
  - `pom_xml`: 3-way XML-aware merge for Maven `<modules>` and `<dependencies>` that respects deletions and verifies well-formed XML.
  - `unique_lines`: 3-way line-set merge respecting deletions without duplicates.
- **Standalone Trial Builds (No PR Clutter)**: Run single- or multi-variant trial builds on any commit without opening a PR, with `--expect-fail <test>` exact-set evaluation, per-agent quotas, priority clamping, `--supersede-key`, and reserved build capacity for the merge queue.
- **Two-Stage Speculative Batched Merge Queue**: Batches PRs (and whole approved stacks in topological order) with a speculative next group on top, advances through configurable stages (e.g., `quick_compile` -> `full_build`), provisionally drops single compile suspects only finalizing eviction once the remaining group compiles cleanly, retries known flaky tests (with mandatory expiry, hit count, and code-under-test exclusion), preserves original queue position on innocent displacement, and fast-forwards the exact tested commit onto `main`.
- **Per-Repo Issues for Agent Coordination**: Labels, comments, `blocked_by` DAG validation (no cycles), optimistic claiming with TTL leases, and automatic closing via `Closes #N` / `Fixes #N` on PR merge with `issue.unblocked` events.
- **Durable Catch-Up Events & Strict Idempotency**: Monotonic `seq` event log with `sg events --since <seq> --follow` (NDJSON) and `Idempotency-Key` enforcement (`409` on payload mismatch).
- **Consistent Backup, Restore & Automated Restore-Test**: Coordinator write-barrier snapshots SQLite (`VACUUM INTO`) and all repos (`git bundle create --all`) from the exact same moment into a verified `.tar.gz` archive with `servegitd backup verify`.

## Requirements

- **Git >= 2.45.0** on the server host (verified at daemon startup; required for `git merge-tree --write-tree --merge-base=<tree-oid>`)
- **Rust** (edition 2024, only if building from source)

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

This produces two binaries in `target/release/`:
- `servegitd` — the server daemon (HTTP API + SSH Git transport + hook client + backup CLI)
- `sg` — the `gh`-like CLI client

## Quick Start

### 1. Initialize an Admin Principal & Start the Server

```bash
export SERVEGIT_DATA_DIR=./servegit-data

# Bootstrap initial admin principal and mint an admin bearer token
servegitd init-admin --name admin

# Start HTTP (:8080) and SSH (:2222)
servegitd serve
```

### 2. Configure `sg` and Create a Repository

```bash
sg auth login --url http://127.0.0.1:8080 --token sg_<your-admin-token>
sg auth status

# Create a repository (multi-org ready: <org>/<repo>)
sg repo create default/my-service

# Create an agent principal, register its SSH key, mint a token, grant write access
sg principal create agent-1 --kind agent
sg principal add-key agent-1 --title laptop --file ~/.ssh/id_ed25519.pub
sg principal mint-token agent-1 --token-name ci --scopes repo:write
sg repo add-member agent-1 --role write -R default/my-service
```

### 3. Push, Open Stacked PRs, Approve, Enqueue, or Run Trials

```bash
# Push a seed branch over SSH and land initial `main` atomically
git push ssh://git@127.0.0.1:2222/default/my-service.git HEAD:refs/heads/seed
sg branch land main \
  --from 0000000000000000000000000000000000000000 \
  --to "$(git rev-parse HEAD)" \
  -R default/my-service

# Create a PR (or stacked PR with --depends-on <parent>)
sg pr create --title "Add parser" --head feat/parser --base main
sg pr create --title "Wire parser into CLI" --head feat/cli --base main --depends-on 1

# Approve (as a different principal) and enqueue into the merge queue
sg pr approve 1
sg pr enqueue 1 --priority 10
sg queue status

# Run a standalone trial build without creating a PR
sg trial create --commit "$(git rev-parse HEAD)" --profile quick --expect-fail "ParserTest#invalidSyntax"

# Follow events without polling
sg events --since 0 --follow
```

### 4. Backup & Automated Restore Verification

```bash
# Stop servegitd first so the instance lock guarantees a clean offline cut
servegitd backup create --output ./backup.tar.gz
servegitd backup verify --archive ./backup.tar.gz
servegitd backup restore --archive ./backup.tar.gz --target-dir ./restored-data
```

## Documentation

- [Architecture & Invariants](docs/architecture.md) — crash-consistency (`ref_ops`), stack virtual-base formula, content-tied approval proofs, merge queue state machine, and security boundaries.
- [HTTP API & CLI Reference](docs/api-and-cli.md) — endpoints, scopes/roles, worker protocol, deterministic CLI exit codes, and event types.

## Workspace Layout

```text
crates/
├── servegit-core/   # Shared API DTOs, error codes, glob matcher, validation
├── servegitd/       # HTTP + SSH server, Git coordinator, merge/stack/approval/queue/issues/backup
└── sg/              # Headless, JSON-capable CLI client
```

## Testing

```bash
cargo test --workspace
```

The test suite includes unit tests (XML/POM merge driver, unique-lines driver, `expect_fail` exact-set verification, validation, word-boundary issue closing) and end-to-end integration tests exercising real SSH `git push`, `pre-receive` hooks, stacked PR squash-restacking after `main` merges, approval carry-over and anti-bypass checks, two-stage speculative merge queue, flaky-test retries, provisional suspect drops, issues, and backup/restore verification.

## License

Dual-licensed under [MIT](LICENSE-MIT) or Apache-2.0.
