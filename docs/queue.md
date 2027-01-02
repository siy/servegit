# The merge queue

A protected branch (default: `main`) moves in one way: the queue lands a group of approved pull requests whose build was
green. Nobody can push to it, an admin neither. The first content comes with [`servegitd import`](operation.md#first-content).

## Why a queue

Two changes can each be green and break `main` together: pull request 1 gives a function a new name, 2 adds a call with
the old name. Each was built on a `main` without the other. So the queue builds what `main` will be, with everything that
lands before, and only then moves it. One build for several PRs saves time; a red one is taken apart.

An example: 1 and 2 as above, and 3 changes a text. All three are approved and in the queue.

| build | verdict | what follows |
|---|---|---|
| `main` + 1 + 2 + 3 | red | one of them is at fault, or two together: try fewer |
| `main` + 1 + 2 | red | fewer still |
| `main` + 1 | green | **1 is merged** |
| `main` + 1 + 2 | red | 1 is in `main` by now, so it is 2: **2 leaves the queue**, `check_failed` |
| `main` + 1 + 3 | green | **3 is merged** |

What the queue builds ahead in the meantime and throws away again is left out here.

The author of 2 merges `main`, puts the call right, pushes, gets a new approval and calls `sg pr enqueue 2` again. Nobody
had to do anything for 1 and 3.

**My PR does not move. What do I look at?**

`sg status` answers for the whole repository at once: what needs somebody, and what is going on
([status](api-and-cli.md#status-what-is-stuck-and-who-has-to-act)). For one PR:

1. `sg pr wait <n>` ends at once if it is merged, has left the queue or needs somebody, and says why. If it goes on
   waiting, stop it and look further.
2. `sg --json queue status`: is the PR in `entries`? If not, it was never put in: `sg pr enqueue <n>`. If it is, its
   `waiting_reason` is explained under [Every state and reason](#every-state-and-reason).
3. `sg queue status`: `paused=true` means that no new build starts, until an admin calls `sg queue resume`. A group whose job stays `queued` has no free runner that takes such
   jobs. `attempts=2/3` means that a build ended without a verdict and is tried again.
4. It was red: `sg job list --kind queue_stage --state failed`, then `sg job view <id>` shows the end of the log, `sg job log <id>` all of it.

## The way of a pull request

```sh
sg pr create --title "Add parser" --head feat/parser
sg pr approve 1                 # somebody else
sg pr enqueue 1                 # --priority 10 is the default; higher goes first, then the older entry
sg --json queue status          # every entry with its state and reason, and the groups that are being built
```

1. The PR waits until it is approved. It may be put in the queue before that.
2. The queue takes up to `max_batch_size` PRs from the head of the row and makes one commit of each, on top of each
   other. A runner builds only the last commit.
3. **Green:** the branch moves to exactly the commit that was built, and all PRs of the group are merged.
4. **Red:** the group is halved and the halves are built, until the culprit is alone. A PR that is red alone leaves the
   queue; the others keep their places. The author pushes a repair, gets a new approval and calls `sg pr enqueue` again.

While one group is built, the next is built on top of it already (`max_speculative_batches`). If the first one fails, the
second is put together again. If the second one fails first, its place is free at once and nobody leaves the queue: the
fault may be the first one's. Its PRs are built again when that has ended.

Right before the branch moves, everything is looked at once more: each PR is open, at the head that was built and
approved; the build was of this very commit; the branch has not moved.

What was red once is not built again: when the first half of a red group has landed, the other half on top of it is the
same content, and it is halved at once. Only a PR that is alone is always built before it leaves the queue, for a test may
have been unsteady.

If a compiler error names a file that only one PR of the group changes, that PR is built alone next instead of halving.
A runner has to report `compiler_errors` for it; the one that comes with servegit does not.

## Approval

Without a rule nobody can approve anything. The usual rule is one approval for every file:

```sh
curl -sf -X PATCH -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
    http://127.0.0.1/api/v1/repos/default/demo/config \
    -d '{"approval_rules": [{"path_glob": "**", "required_count": 1}]}'
```

- **PATCH merges into the existing configuration.** Omitted fields stay as they are; send `null` to reset a field to its
  default, or send the full object from `sg --json repo view`.
- A rule may name people: `"required_approvers": ["alice"]`. Every changed file needs a rule that covers it.
- The author of a PR and everybody who pushed one of its commits cannot approve it.
- An approval counts only while its giver is enabled and may write to the repository. This is asked again just before
  the PR lands.
- An approval holds for the content. It survives a clean merge of `main` into the PR and the move of a stacked PR onto
  `main`. A changed byte ends it, unless the rule says otherwise (below); `sg pr resolution-diff <n>` shows what the
  reviewer has not seen.
- A PR with more changed files than `changed_files_limit` needs a rule for `**`.

### Files which may be edited by hand

A rule may name files whose edit by hand does not end an approval *for that rule*: `"hand_edits_allowed": ["**/DESIGN.md"]`,
globs written like `path_glob`, at most 32. The default is none.

```json
{"approval_rules": [
  {"path_glob": "**", "required_count": 1, "required_approvers": ["reader"]},
  {"path_glob": "runtime/agreement/**", "required_count": 1, "required_approvers": ["cto"],
   "hand_edits_allowed": ["**/DESIGN.md"]}
]}
```

Here a hand-made change of a design page ends the approval of `reader`, and the approval of `cto` still counts for
`runtime/agreement/**`. It then no longer counts for `**`; `sg pr approvals <n>` says so.

- The edited files are those which differ from what the approval, as first given, makes on the present base. A file in
  a merge conflict is an edited one, also when one side was taken as it stood. A moved file counts under both names.
- Every edited file must match a glob of the rule. A new or deleted file counts like any other.
- A symlink, a submodule, a changed file mode, a new file that can be run, a name that is not UTF-8, or more edited
  files than `changed_files_limit` ends the approval, whatever the globs say.
- A rule that names people does not count the kept approval of somebody else, unless its number is higher than the
  names it has.
- An approval which was kept despite edits ends when the PR is then put on another PR or taken off one (`--depends-on`),
  unless nothing is edited any more against the new base.
- Merging `main` into the PR, or the landing of its parent, does not by itself end it. What is then changed by hand counts
  like any edit, and a conflict which the server meets when it puts a child on its landed parent ends it.
- The rules of the present are asked each time. An approval which ended stays ended.

What this cannot stop: one person with two logins; an admin, who can give out logins and change the rules; a runner that
reports green without building.

## Stages

By default a group has one build, with the profile `merge`. Several stages are built one after the other on the same
commit; only a green last one moves the branch. A quick one first finds most faults early:

```json
{"queue": {"stages": [{"name": "quick", "profile": "quick"}, {"name": "full", "profile": "full"}]}}
```

The runner's command gets the profile as `$SERVEGIT_PROFILE`. If the stages are changed while a group is built, that
group is put together again and starts from the first stage.

## Unreliable tests

```sh
sg flaky add 'NetTest#timeout' --path 'net/**' --expires-in-secs 604800
```

If only listed tests failed, the same commit is built again, `max_flaky_retries` times for each stage (default 1). A test
is not excused when the group changes a file under its `--path`, or when its entry has expired. The build command has to
write the names of the failed tests into `$SERVEGIT_FAILED_TESTS`.

The price: a real fault that shows only sometimes, and only in a listed test, can enter `main`.

## Stacks

```sh
sg pr create --title "Use parser" --head feat/cli --depends-on 1
```

The child is reviewed as its own change only. It is built and merged with its parent or after it. When the parent has
landed, the server moves the child onto `main` as `refs/pull/<n>/restacked` and leaves the author's branch alone;
`sg pr sync <n>` brings the result into the local branch. If the move ends in a conflict, the child is an ordinary PR from
then on, without approval, and the event `pr.restack_conflict` says which files: the author merges `main` and pushes.

`sg pr edit <n> --depends-on <m>` puts an open PR on another one, `--depends-on none` takes it off. Its approvals stay if
its own change stays the same and the new base is one an approval may move to (the same commit, one in `main`, or one
approved on the new parent); else they go.

## Every state and reason

What is in the row, as `sg --json queue status` shows it:

| state | `waiting_reason` | what it means | who acts |
|---|---|---|---|
| `waiting` | `new` | not looked at yet; that takes a moment, or as long as the queue is paused or disabled | nobody |
| `waiting` | `approval_required` | an approval is missing, or the content changed after it | reviewer |
| `waiting` | `waits for approval of #<n>` | this one is approved, a PR below it in the stack is not | reviewer of `#<n>` |
| `waiting` | `dependency_not_merged` | its parent is neither merged nor in the queue: put the parent in the queue | author |
| `waiting` | `conflict_with_upstream` | conflicts with a group that is being built; tried again when that has ended | nobody |
| `waiting` | `error: ...` | git or the server failed on this PR; the others go on, and every pass tries it again | admin |
| `queued` | | ready, waits for its turn | nobody |
| `in_batch` | | in a group that is being built | runner |

What has left the row is no longer in that list; its event says why (`sg events`):

| event | `reason` | what it means | who acts |
|---|---|---|---|
| `pr.merged` | | on the branch | |
| `queue.evicted` | `check_failed` | red when built alone; `details` has the report of the build, and its number as `job_id` | author |
| `queue.evicted` | `merge_conflict` | conflicts with the branch itself; `details` names the files | author |
| `queue.dequeued` | `pr_dequeued`, `pr_closed` | taken out by `sg pr dequeue`, or the PR was closed | |

A new push to a PR in the queue ends its group and keeps its place. A paused queue starts no group and does not renew the
reasons; a build that is under way still lands. `sg queue pause` and `sg queue resume` do that, for an admin; the
events `queue.paused` and `queue.resumed` say who and when.

A group ends as `failed` (red) or `invalidated` (no verdict about it). The second happens when a PR of it changed, was
closed or taken out, when the branch or the stages changed, or when the build gave no verdict. Its PRs are free at once.

**A build without a verdict:** when a runner dies, or a build says that the machine is at fault (exit code 75), another
runner takes the job, up to `default_max_attempts` times (default 3). After that the job is red with `no verdict after
<n> attempts`. A fault that the runner reports as its own, like a full disk, is not such a try: the PRs
wait, and `sg queue status` says why. After `max_runner_faults` of them (default 10), whichever runners they were, the
job is red too: it may be the commit that finds no room anywhere. More: [runner.md](runner.md#when-there-is-no-verdict).

To follow all of it: `sg events --since 0 --follow`. The queue writes `queue.enqueued`,
`queue.batch_created`, `queue.stage_advanced`, `queue.flaky_retry`, `queue.bisecting`, `queue.batch_invalidated`,
`queue.evicted` and `queue.dequeued`; a landing writes `branch.landed` and `pr.merged`.

## Waiting without asking again and again

An agent starts one of two commands in the background and is woken by what it prints. `sg pr wait <n>` ends with one
line: exit code 0 for `merged`, 1 for `evicted`, `conflict`, `closed` and `needs_action` (within half a minute, because no
event tells it). Code 1 is only for such a line; a fault of the server or of the way to it has another one. What was so before the call ends it at once.
So while a review is awaited it is no help, but `sg watch --mine` is: it runs on, with a line for each event about your
own PRs and jobs in this repository, `pr.approved` too. A build of the queue is yours if one of your PRs is in it.
A long queue ends neither. Both connect again when the server was away, and go on after the last event seen; only the
first call has to reach it. A connection on which nothing at all comes for 90 s, not even the server's sign of life, is
made anew. When the event stream has brought nothing for 30 minutes in spite of that, they end with exit code 7. When
the answer is one that waiting does not change, such as a 401 or 404 of a proxy, they end at once, with the exit code of
that fault. Both faults stand on stderr, and no line is printed.

| `needs_action` | what is to be done |
|---|---|
| `reviewer approval_required` | approve this PR |
| `reviewer approval_required PR <n>` | approve the PR `<n>` below it in the stack |
| `author dequeued` | it was taken out: `sg pr enqueue` |
| `author not_in_queue` | it is not in the queue: `sg pr enqueue` |
| `author parent_not_in_queue` | the PR below it is neither merged nor in the queue: put that one in |
| `admin error` | the server fails on this PR: `sg --json queue status` has the message |

`sg pr wait` also says on stderr, once, when the PR waits for a build of the queue, its own or that of a group it
conflicts with, and no builder for the queue has asked for work for 10 minutes. If it stays so for 30 minutes more, it
gives up with exit code 8; when a builder asks, the 30 minutes begin anew. `sg job wait` does the same for a job that is
queued. `sg watch --mine` does not look for builders. A queue that is paused or switched off is the same case for `sg pr wait`: it
says so once, and gives up after 30 minutes with exit code 8.

If the server was restored from a backup and the last
event seen is not there any more, both say so once and go on from now, also when the server has come past that number
again: they compare the time of that event. It makes no difference whether `servegitd backup restore` or a copy by hand
brought the data back. `sg pr wait` then ends with `needs_action author` if the PR is not in the queue, and with an
error (exit code 4) if its number belongs to another PR now; so does `sg job wait` for a job. The lines hold only
numbers, words of servegit and commit ids, never a title, a branch name, a comment or a log.

`sg events --follow` connects again and ends in the same way; its lines are the events as the server gives them, with all
that people wrote.

```
$ sg pr enqueue 7 && sg pr wait 7
PR 7 evicted check_failed job 31
$ sg watch --mine
412 PR 7 queue.enqueued
415 job 31 job.created
419 job 31 job.finished failed
421 PR 7 queue.evicted check_failed job 31
```

All settings with their defaults: [operation.md](operation.md#settings). Setting up a runner: [runner.md](runner.md).
