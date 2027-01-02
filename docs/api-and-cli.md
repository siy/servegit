# HTTP API & CLI Reference

## Authentication & Authorization

- **Header**: `Authorization: Bearer <token>`
- **Idempotency**: Mutating endpoints accept `Idempotency-Key: <key>`. Replaying the same key with the same `(method, path+query, body)` replays the stored response; reusing the same key with a different request returns `409 Conflict` (`idempotency_key_conflict`). Concurrent in-flight duplicates return `409` (`idempotency_in_progress`). A token is never kept: repeating the request that made one returns `409` (`conflict`); revoke that token and make another one. If the server was killed before it answered, the same key returns `409` (`conflict`): the call may have been done, so [look before you repeat it](operation.md#after-a-crash) with a new key.
- **Token scopes**: `repo:read`, `repo:write`, `ci:worker`, `backup` (only the call for a backup, of the whole server), `admin`. `branch:land` is still accepted and opens no more than `repo:read`.
- **Through the SSH port**: whoever has a valid SSH key gets a connection to this API by the command `servegit-api` in the place of one of git. The token is needed as always. `sg` does that for an address like `ssh://git@HOST:2222`; the key of the server has to be in `~/.ssh/known_hosts`, and its own key is the one in `$SERVEGIT_SSH_KEY`, or one of the agent, or `~/.ssh/id_ed25519`, `id_ecdsa` or `id_rsa` without a passphrase.
- **Repo roles**: `read`, `ci_worker`, `write`, `land` (`write`, and may name flaky tests), `admin`. Effective permission is the intersection of token scopes and repo role.

## Error Format & Deterministic `sg` Exit Codes

All HTTP errors return:

```json
{
  "error": {
    "code": "conflict",
    "message": "human/agent-readable explanation",
    "details": {}
  }
}
```

| `ErrorCode` | HTTP Status | `sg` Exit Code |
|---|---|---|
| `invalid_input` | 400 | `2` |
| `unauthenticated` / `forbidden` | 401 / 403 | `3` |
| `not_found` | 404 | `4` |
| `request_timeout` (the body did not arrive within 60 seconds) | 408 | `1` |
| `conflict` / `idempotency_key_conflict` / `idempotency_in_progress` | 409 | `5` |
| `quota_exceeded` | 429 | `6` |
| `git_error` / `internal` | 500 | `1` |
| none: `sg backup --unless`, nothing has landed, no file made | 304 | `9` |

Two codes say nothing about the build: `7`, a command that waits has not reached the server for 30 minutes, or has met
a fault of it that has no other code; `8`, `sg job wait` or `sg pr wait` has waited for 30 minutes in which no builder for
it was there, or the queue was paused. With these two commands `1` is the end that is not the good one: red, closed, or
somebody has to act. `sg status --check` ends with `1` when something needs somebody, and also when it could not find
out (see [status](#status-what-is-stuck-and-who-has-to-act)).

---

## REST Endpoints (v1)

### Principals, Keys, Tokens & Repositories
- `GET  /healthz`
- `GET  /api/v1/principals/me`
- `GET  /api/v1/ssh-host-key` — `{ "public_key": "ssh-ed25519 ..." }`, the key by which git over ssh knows the server. For everybody with a token.
- `POST /api/v1/principals` *(admin)*
- `POST /api/v1/principals/{name}/ssh-keys` *(admin)*
- `POST /api/v1/principals/{name}/ssh-keys/remove` *(admin)* — `{ "key": "<title or fingerprint>" }`. The key is void for the next git command, also on a connection that is open. A push that has begun still ends. The other keys and the tokens of the principal stay.
- `POST /api/v1/principals/{name}/tokens` *(admin)* — `name`, `scopes`, optional `expires_in_secs` and `kinds`: the kinds of jobs the token may claim, whatever the claim asks for. Default: `trial` and `pr_check`. A runner for the merge queue needs `queue_stage`, given here by name; without it such a runner is told `204`, though a stage waits. Tokens from before this field, admin tokens too, have the default.
- `POST /api/v1/principals/{name}/disable` *(admin)* — all tokens and SSH keys of the principal are void at once, also on a connection that is open and for a push that is under way. A job it had claimed goes back when its lease ends. Its branches and PRs stay. Its approvals do not count until it is enabled again. The last admin cannot be disabled. A server restored from an older backup knows the principal as valid again.
- `POST /api/v1/principals/{name}/enable` *(admin)* — takes it back; a token withdrawn by itself stays withdrawn.
- `POST /api/v1/principals/{name}/pause` *(admin)* — from the answer on, a claim of this principal is told `204`: it gets no new job. All else stays as it was, so a job it has claimed goes on to its verdict. A second time changes nothing.
- `POST /api/v1/principals/{name}/resume` *(admin)* — it is given jobs again.
- `GET  /api/v1/tokens` *(admin)* — name, principal, scopes, kinds, last use (right to the minute), and `principal_paused_at` while it is paused; never the token itself.
- `POST /api/v1/tokens/revoke` *(admin)* — `{ "id": 7 }` or `{ "name": "..." }`. The token is refused from the next request on. A job it had claimed gets no more heartbeats and no verdict from it, so the job goes back when its lease ends. SSH keys of the principal stay: `disable` ends both. A server restored from an older backup knows the token as valid again: withdraw it once more.
- `POST /api/v1/repos` *(admin)*
- `GET  /api/v1/repos/{org}/{repo}` *(read)*
- `PATCH /api/v1/repos/{org}/{repo}/config` *(admin)* — merges the sent fields into the existing configuration (RFC 7396): omitted fields stay as they are, `null` resets a field to its default. [All settings](operation.md#settings).
- `PUT  /api/v1/repos/{org}/{repo}/members/{principal}` *(admin)*
- `DELETE /api/v1/repos/{org}/{repo}/members/{principal}` *(admin)* — it has no role there from the next request and git command on, and its approvals do not count. Tokens and keys stay for other repositories.
- `PUT  /api/v1/repos/{org}/{repo}/branch-owner` *(admin)* — `{ "branch": "...", "principal": "..." }`. A branch belongs to whoever pushed it first; only the owner and admins may push to it or delete it. This call gives it to somebody else. Tags, and branches that nobody pushed, are for admins only.
- `POST /api/v1/backup` *(admin, or scope `backup`)* — the running server, all repositories and its host key as one tar archive, in the body of the answer (`sg backup`). The header `ETag` is a fingerprint of the tips of the default branches of all repositories as the archive has them, `servegit-tips` names them (`org/name=commit`, `-` for none). With `If-None-Match: <fingerprint>` the answer is `304` and no archive is made, if the tips are still these.

### Pull Requests, Stacks & Approvals
- `POST /api/v1/repos/{org}/{repo}/pulls` *(write)* — accepts `title`, `body`, `head_branch`, `base_branch`, `merge_strategy` (`squash|merge`), optional `depends_on_pr`, `meta`.
- `GET  /api/v1/repos/{org}/{repo}/pulls?state=&head_branch=&base_branch=` *(read)*
- `GET  /api/v1/repos/{org}/{repo}/pulls/{number}` *(read)* — includes on-demand `changed_files` (scoped to `V_tree..head` for stacked PRs).
- `PATCH /api/v1/repos/{org}/{repo}/pulls/{number}` *(author or admin)* — `title`, `body`, `state`, `merge_strategy`, `meta`, `depends_on_pr` (a number, or `null` for none).
- `POST /api/v1/repos/{org}/{repo}/pulls/{number}/approve` *(write)* — refused to the author and to whoever pushed a commit of the PR; optional `expected_head_oid`.
- `GET  /api/v1/repos/{org}/{repo}/pulls/{number}/approvals` *(read)*
- `GET  /api/v1/repos/{org}/{repo}/pulls/{number}/resolution-diff` *(read)*

No call and no push moves a protected branch: only the merge queue does. The first commit of `main` comes with `servegitd import`.

### Merge Queue & Flaky Tests
- `POST /api/v1/repos/{org}/{repo}/pulls/{number}/enqueue` *(write)* — `{ "priority": 10 }`. `409` if the PR closes an issue that somebody has claimed who is neither its author nor the caller; an admin may send `"despite_claim": true`
- `POST /api/v1/repos/{org}/{repo}/pulls/{number}/dequeue` *(author or admin)*
- `GET  /api/v1/repos/{org}/{repo}/pulls/{number}/queue-entry` *(read)* — the last entry of this PR in the queue, also when it was evicted or dequeued; 404 if it never was in it. `"no_builder": true` while it waits for a build and no builder for the queue is there, as for a job, with `"builders_paused"` likewise; `"held": "paused"` or `"disabled"` while the queue is
- `GET  /api/v1/repos/{org}/{repo}/queue?branch=main` *(read)* — `paused`, `enabled`, the entries and the groups
- `GET  /api/v1/repos/{org}/{repo}/status` *(read)* — what [`sg status`](#status-what-is-stuck-and-who-has-to-act) shows: `needs`, then `head`, `landed_secs_ago`, `groups`, `behind`, `running`, `waiting` and, for an admin only, `builders`. Times are seconds of age by the server's clock
- `POST /api/v1/repos/{org}/{repo}/queue/pause` *(admin)* — changes `queue.paused` and no other setting
- `POST /api/v1/repos/{org}/{repo}/queue/resume` *(admin)*
- `POST /api/v1/repos/{org}/{repo}/flaky-tests` *(role `land`, scope `repo:write`)* — `{ "test_name": "...", "associated_paths": ["net/**"], "expires_in_secs": 86400 }`
- `GET  /api/v1/repos/{org}/{repo}/flaky-tests` *(read)*

### Trials & CI Worker Protocol
- `POST /api/v1/repos/{org}/{repo}/trials` *(write)* — single (`commit_oid` + optional `expect_fail`) or multi-variant (`variants: [{ name, commit_oid, expect_fail }]`), `base_ref`, `profile`, `priority`, `supersede_key`, `meta`.
- `GET  /api/v1/repos/{org}/{repo}/jobs?kind=&state=&commit=&limit=` *(read)* — newest first. `commit`: only the builds of this commit, named by at least 8 of its characters; the limit counts those.
- `GET  /api/v1/repos/{org}/{repo}/jobs/{id}` *(read)* — `"no_builder": true` while it is queued and no builder is there for it: none with a valid key for jobs of its kind in this repository has used that key for 10 minutes. A paused builder does not count as there; if one has a key for the job, `"builders_paused": true` says so, however long ago it was heard. The answer to a new trial has these too, the list has not. Left out otherwise. The key of an admin, which may claim everything, is not one of a builder.
- `GET  /api/v1/repos/{org}/{repo}/jobs/{id}/log` *(read)* — what the runner sent, as text; `404` if there is none.
- `POST /api/v1/repos/{org}/{repo}/jobs/{id}/cancel` *(requester or admin)*
- `POST /api/v1/jobs/claim` *(`ci:worker`)* — returns `200 ClaimedJob` or `204 No Content`.
- `POST /api/v1/jobs/{id}/heartbeat` *(`ci:worker`)* — returns `{ "cancelled": bool, "lease_expires_at": i64 }`.
- `POST /api/v1/jobs/{id}/report` *(`ci:worker`)* — `{ "worker_id", "lease_token", "outcome": "completed"|"infra_error"|"cancelled", "summary", "first_error", "variant_results": [...] }`. `infra_error` is a fault of the runner itself: the job waits for another and no attempt is used up. `completed` with `"infra_error": true` in a variant is a build without a verdict: it counts as an attempt. If the job was cancelled meanwhile, any report ends it, and the answer has the state `cancelled`.

### Per-Repo Issues
- `POST /api/v1/repos/{org}/{repo}/issues` *(write)*
- `GET  /api/v1/repos/{org}/{repo}/issues?state=&label=&unclaimed=` *(read)*
- `GET  /api/v1/repos/{org}/{repo}/issues/{number}` *(read)*
- `PATCH /api/v1/repos/{org}/{repo}/issues/{number}` *(author, active claimant, or admin)*
- `POST /api/v1/repos/{org}/{repo}/issues/{number}/claim` *(write)* — `{ "ttl_secs": 1800 }`
- `POST /api/v1/repos/{org}/{repo}/issues/{number}/release` *(claimant or admin)*
- `POST /api/v1/repos/{org}/{repo}/issues/{number}/comments` *(write, idempotent)*
- `GET  /api/v1/repos/{org}/{repo}/issues/{number}/comments` *(read)*

### Durable Events
- `GET /api/v1/events?since=<seq>&repo=<org/repo>&follow=<bool>&limit=<n>` *(read)*

With `follow=true` there is one event to a line. An empty line comes at once and then every 20 s while there is no event: a
stream that is silent for longer is broken, or something on the way holds it back.

Every answer has the header `servegit-newest-event`: the number of the server's newest event. If it is lower than the one you ask from, the server was restored from a backup. It was too if `servegit-event-time` is not the `created_at` of the event you ask from: another event has its number now. (That header is not there if there is no such event; if you ask from beyond the newest, it is about the newest.)

Key event types: `token.revoked`, `principal.disabled`, `principal.enabled`, `principal.paused`, `principal.resumed`, `principal.key_removed` (admins only), `repo.member_removed`, `push.received`, `pr.created`, `pr.updated`, `pr.approved`, `approval.carried_over`, `approval.cancelled`, `pr.restacked`, `pr.restack_conflict`, `pr.merged`, `branch.landed`, `job.created`, `job.claimed`, `job.requeued`, `job.cancel_requested`, `job.finished`, `queue.enqueued`, `queue.dequeued`, `queue.batch_created`, `queue.stage_advanced`, `queue.flaky_retry`, `queue.bisecting`, `queue.batch_invalidated`, `queue.evicted`, `queue.paused`, `queue.resumed`, `issue.created`, `issue.updated`, `issue.claimed`, `issue.claim_ends_soon`, `issue.claim_expired`, `issue.released`, `issue.commented`, `issue.closed`, `issue.unblocked`.

---

## `sg` CLI Quick Reference

Global flags: `--url`, `--token`, `-R/--repo <org/repo>` (auto-detected from `git remote origin`), `--json`, `--idempotency-key <key>`.

```bash
sg auth login --url <url> --token <tok>
sg auth status

sg status [--check]

sg principal create <name> --kind <user|agent|service> [--admin] [--key <pub>] [--role <role> -R <org/repo>]
sg principal add-key <name> --title <t> --file <pub>
sg principal remove-key <name> <title|fingerprint>
sg principal mint-token <name> --token-name <n> --scopes repo:write [--expires-in-secs <s>]
sg principal mint-token <name> --token-name <n> --scopes ci:worker [--kinds trial,pr_check,queue_stage]
sg principal disable <name>
sg principal enable <name>
sg token list
sg token revoke <id|name>

sg repo create <org/repo> [--default-branch main]
sg repo view
sg repo add-member <principal> --role <read|ci_worker|write|land|admin>
sg repo remove-member <principal>

sg pr create --title "..." [--body "..."] [--head <b>] [--base main] [--strategy squash] [--depends-on <n>]
sg pr list [--state open]
sg pr view <n>
sg pr edit <n> [--title "..."] [--body "..."] [--depends-on <n>|none]
sg pr close <n> | reopen <n>
sg pr approve <n> [--expected-head <oid>]
sg pr approvals <n>
sg pr resolution-diff <n>
sg pr sync <n> [--remote origin]
sg pr enqueue <n> [--priority 10] [--despite-claim]
sg pr dequeue <n>
sg pr wait <n>

sg queue status [--branch main]
sg queue pause
sg queue resume
sg flaky add <test_name> --path <glob> [--expires-in-secs 604800]
sg flaky list

sg trial create --commit <oid> [--base main] [--expect-fail <test>]... [--profile quick] [--priority 10] [--supersede-key <k>]
sg trial create --variants-file variants.json [--profile quick]
sg job list [--kind k] [--state s] [--limit 50] [--commit c] | view <id> | log <id> | cancel <id> | wait <id> [--poll-secs 2]
sg job log --commit <at least 8 characters>      # of the newest build of the commit

sg server add [<user>@]<host> --places <number> [--memory 90] [--for trials|queue] [--git ssh://git@host:2222 | --ssh <host>[:2222]] [--program <file>] [-- <command>...]
sg server list | retire [<user>@]<host> [--now]
sg server pause | resume [<user>@]<host>

sg runner add <name> <new folder> --for <queue|trials> [--git ssh://git@host:2222 | --ssh <host>[:2222]]
sg runner install [<folder>] --places <number> [--memory 90] [-- <command>...]
sg runner remove [--now]
sg runner start <folder> (--build-user <user> | --command-isolates) [--work <folder>] [--name <name>] [--time-limit 3600] [--ask-again 60] [--cache <folder>] [--until 2030-01-31T18:00] [--server <url>] [--git <url>] [--token-file <file>] [--ssh-key <file>] -- <command>...
sg worker claim --worker-id <id> [--kinds queue_stage,trial] [--profiles merge]
sg worker heartbeat <id> --worker-id <id> --lease-token <tok>
sg worker report <id> --worker-id <id> --lease-token <tok> --file report.json

sg issue create --title "..." [--body "..."] [--label l] [--blocked-by 1]
sg issue list [--state open] [--label l] [--unclaimed]
sg issue edit <n> [--title "..."] [--body "..."] [--label l] [--blocked-by 1] [--reopen]
sg issue view <n> | close <n> | claim <n> --ttl-secs 1800 | release <n> | comment <n> --body "..."

sg watch --mine [--since <seq>]
sg events [--since 0] [--limit 100] [--follow] [--all]

sg backup --output <file> [--unless <fingerprint>]
sg backup --keep-in <folder> [--last 24] [--days 14] [--verify] [--at-least-every <time>]
sg backup --check <folder> [--max-age-hours 26]
```

## Status: what is stuck, and who has to act

`sg status` says it in at most about 25 lines:

```text
! no builder for trial builds has asked for work for 10 minutes; waiting: 2, the longest 14 min
! builder build2 is silent for 22 min
! waiting for a reviewer: #51 (1 d 2 h), #57 (3 h 5 min)
main 9aad5036: last PR landed 12 min ago, 5 in the last 24 h
queue: groups under test: 1; 3 in no group, the longest in the queue for 20 min
  #48 #49  stage merge  6 min  on build1-1
other builds: 1 running; 2 waiting, the longest for 14 min
  #312 PR check topic/parser  2 min  on build1-2
builders: build1 busy, build2 free (heard 22 min ago)
```

The lines with `!` are what needs somebody; without one, the first line is `Nothing needs anybody.` They tell of: a
queue which is paused, or switched off with PRs in it; builds which wait while no builder for them has asked for work
for 10 minutes; a builder not heard for a minute longer than a lease (`lease_timeout_secs`; the use of a key is written
down once a minute). A [paused builder](runner.md#add-a-builder) is marked `paused` in the last line and is not told as
silent; builds which only paused ones would take are told as that. Further: a group whose build ended without a verdict and is tried again; and the PRs of the queue which wait
for a reviewer, their author or an admin, the longest first, counted from the last change of what the queue says about
them. PRs which the queue has thrown out are not listed: they are no longer in it.

A build which has no verdict after its last attempt is red like any other and is not told of here. "Landed" counts PRs;
a commit pushed to the branch past the queue is not one.

Whoever may read the repository may ask. The builders, and with them the silent ones, are for an admin only; for others
the answer says that they are left out. `--json` gives the same facts, in full where the text is cut.

`--check` prints only the first part and ends with `1` if there is something in it, so that cron or a timer can act:

```bash
sg status --check -R default/demo || notify "$(sg status --check -R default/demo)"
```

It also ends with another code than `0`, and says why on standard error, when it cannot ask. An admin's token is needed
to have silent builders noticed. With `--json` it prints `needs` and `builders_left_out`.
