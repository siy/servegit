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

- It is refused (exit code 5) while somebody else holds the issue, while the issue is closed, and while an issue it is
  blocked by is open. `--unclaimed` lists blocked issues too, and closed ones without `--state open`.
- **Renew it by claiming again**, before it ends: the time counts from then. That too is refused if an issue it is blocked by
  was opened again in the meantime.
- **It ends in silence.** No event tells it and nobody is stopped: who works on does not notice, and another may claim the
  issue, so that two do the same work. So choose a time that is long enough, or renew at half of it. If the renewal is refused
  because somebody else has it, stop and talk to them in a comment.
- It guards only the issue. Branches and PRs do not ask for it: a PR of the one whose claim ended still lands and closes the
  issue.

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
