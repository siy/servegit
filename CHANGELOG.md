# Changes

## 0.2.0

**Before you update from 0.1.0** read [a newer version](docs/operation.md#the-service). In short:

- Take a backup: the first start brings the database up to date, and there is no other way back.
- `sg branch land` is gone. `main` moves by the merge queue only, and begins with `servegitd import`.
- A runner of the queue needs a new token, one with the kind `queue_stage`.
- Branches that were there belong to the admins until one hands them over.

New:

- **A runner**, a part of `sg`: `sg runner start` builds each job as a user of its own, who reaches neither the token nor
  the next build. `sg server add`, `list` and `retire` take a build machine in and out with one line over ssh.
- **Waiting without asking again and again:** `sg pr wait` and `sg watch --mine` end or speak when something has happened.
- **The merge queue:** stages are settings, a group that was red only by a flaky test gets one second build, a job without
  a verdict does not hold the others up, and what waits says why.
- **Issues:** `sg issue edit` changes and reopens one, `sg issue view` shows its text and comments.
- **Operation:** a backup while the server runs, mirrors, a nightly repack that holds up nobody, tokens and members that can
  be listed and taken away one by one.
- [SKILL.md](SKILL.md) for agents, and pages on [the queue](docs/queue.md), [issues](docs/issues.md) and
  [the runner](docs/runner.md).
- The programs for Linux are static and run on any distribution; `--version` names the commit.
