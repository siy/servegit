# Issues

An issue is a piece of work with a number of its own: issue 12 and pull request 12 have nothing to do with each other.
Several agents can take work from one list, because an issue is claimed by one of them at a time.

```sh
sg issue create --title "Read the settings from a file" --body "..." --label cli --blocked-by 11
sg issue list --state open --unclaimed          # also --label cli
sg issue view 12                                # the text and the comments, oldest first; times are UTC
sg issue claim 12 --ttl-secs 3600               # it is mine for an hour; the default is 1800, the most 86400
sg issue comment 12 --body "The parser is done, the defaults are not"
sg pr create --title "Settings from a file" --body "Closes #12" --head feat/settings
```

When the PR lands, issue 12 is closed. Without a PR: `sg issue close 12`. To give it back: `sg issue release 12`.

A text that begins with `-` needs the equals sign: `--body="- first point"`. `sg --json issue view 12` has the comments in the
field `comments`; the server gives them alone too, at `GET /api/v1/repos/{org}/{repo}/issues/{number}/comments`.

## A claim

**A claim says who works on what. It does not lock anything.** It keeps others from claiming the same issue, and that is
nearly all: whether a change lands is decided by its approval and its build. Only at the door of the queue a claim counts.

| What may happen | What follows |
|---|---|
| The claim ends while its holder still works | `sg watch --mine` tells the holder, before and at the end; another one may claim the issue and do the same work |
| A PR of the holder that `Closes #12` is in the queue | the claim does not end while it is there, and lasts at least 15 minutes more when it leaves |
| The former holder puts such a PR in the queue, and somebody else has claimed the issue | refused with exit code 5, until they release it or an admin says `--despite-claim`. Nobody else has? Then it goes in |
| Somebody claims the issue while such a PR of a former holder is in the queue already, or the text of a PR there is changed | nothing stops it: it lands and closes the issue, and `sg watch --mine` tells the one who holds it |
| Two agents use the same login | to the server they are one: both hold the claim, and neither is refused |
| An agent dies | its claim ends by itself, and then the issue is free again |

So each agent does three things. Nothing beside the agents is needed for that:

1. It has **a login of its own** (`sg principal create <name> --kind agent`), not one that several share.
2. It claims again at half of the time, and looks at the exit code. Code 5: somebody else has the issue, or it is closed or
   blocked. Then stop.
3. It has `sg watch --mine` running in the background. That says `issue 12 issue.claim_ends_soon 7 min` when a quarter of the
   time is left, `issue.claim_expired`, `issue.claimed somebody_else` after that, and `issue.released` or `issue.closed` when
   somebody else has done it.

servegit starts no agents, so it stops none either: whoever starts them ends those that hang.

In detail:

- It is refused (exit code 5) while somebody else holds the issue, while the issue is closed, and while an issue it is
  blocked by is open. `--unclaimed` lists blocked issues too, and closed ones without `--state open`.
- **Renew it by claiming again**, before it ends: the time counts from then. That too is refused if an issue it is blocked by
  was opened again in the meantime.
- It ends by itself. Choose a time that is long enough, or renew at half of it. If the renewal is
  refused because somebody else has it, talk to them in a comment.

## Blocked by

`--blocked-by 11` means: nobody can claim this before 11 is closed. The list stays as it is when 11 is closed; what counts is
whether an issue in it is open at that moment. When the last one closes, the event `issue.unblocked` tells it. If 11 is
opened again, it blocks again, but takes no claim away that was there. An issue can only wait for issues that exist, and not
in a circle.

## Who may do what

| | who |
|---|---|
| read | everybody who may read the repository |
| create, claim, comment | everybody who may write to it |
| `edit`, `close` | the author or the one who holds the claim, if they may write to the repository; an admin |
| `release` | the one who holds the claim, an admin |
| close by a PR | everybody whose PR lands, whoever wrote the issue |

`sg issue edit 12` changes only what is named: `--title`, `--body`, `--label`, `--blocked-by`, `--reopen`. Labels and blockers
are replaced as a whole; name each that shall be there (`--label cli --label easy`), or none to have none (`--label`).

## Closed by a pull request

`Closes #12` in the title or the text of a PR, not in a commit message; `close`, `fix`, `fixes`, `resolve` and `resolves` do the
same, in any case, and several may be named, each with its word. It counts what stands there when the PR lands, not before.

## Where they are kept

In the database of the server. They are not in git, so **no clone and no mirror has them, only the
[backup](operation.md#backup)**.
