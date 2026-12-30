# Cleaning up worktrees

`git waku clean` lists worktrees that are candidates for removal and removes the
ones you select.

## Options

| Option | Effect |
| --- | --- |
| `--dry-run` | Show the candidate table without removing |
| `--json` | Print candidates and judgments as JSON without removing (conflicts with `--yes`) |
| `-y`, `--yes` | Remove the default selection without prompting |
| `-f`, `--force` | Also select dirty worktrees by default |
| `--no-fetch` | Skip `git fetch --prune` |
| `--show-kept` | Include kept and protected worktrees in the list |

## Candidate table

| Column | Values |
| --- | --- |
| `REASON` | `merged`, `merged PR`, `closed PR`, `merge-only`, `stale`, `closed` (upstream deleted), `detached`, `unchanged`, or (with `--show-kept`) `open PR`, `config`, `kept` |
| `FILES` | `clean`, `dirty`, `active agent`, or `agent check unavailable` |
| `COMMITS` | `merged`, or the number of commits unique to the worktree |
| `UNPUSHED` | Unique commits not reachable from any remote ref (shown when present) |
| `IDLE` | Time since the branch ref last moved (shown for stale candidates) |
| `PR` | GitHub PR state via `gh`: `open`, `merged`, `closed` (prefixed with `~` when the branch moved off the PR head) |
| `UPDATED`, `SUBJECT` | The latest commit. Hidden on narrow terminals |

Candidates are sorted by attention priority: default-selected removals first,
then candidates needing review, then protected/kept worktrees (longest idle
first within each group).

## Default selection

`[✔]` marks the default selection, which `--yes` removes without prompting:

- Clean worktrees whose branch is merged or squash-merged
- Clean worktrees matching a merged or closed GitHub pull request (at PR head,
  gone upstream with a merged PR, or a finished PR with no local-only commits
  and no live upstream)
- Clean worktrees whose only unique commits are merge commits (`merge-only`)
- Clean `stale` worktrees (idle >= `waku.clean.staleDays`, default 7 days) with
  no local-only commits and no live upstream
- Clean `closed` or `detached` worktrees with no unique commits
- Dirty worktrees whose tracked working files match the default branch, whose
  index matches either `HEAD` or the default branch, and that have no untracked
  non-artifact files

These stay unchecked:

- Other dirty worktrees, unless `--force` is passed
- `unchanged` branches, which have no commits since they were created.
  Fast-forward merged branches can land here
- Worktrees with unique commits (or unpushed commits for `stale`), or whose
  unique commit count is unknown
- Kept worktrees (`open PR`, `waku.clean.keep`, or active unmerged work)

Select unchecked worktrees by hand (except agent-protected ones), or use
`git waku remove`.

## Protection

- **Active AI agents** — Worktrees used by running Claude Code, Codex, OpenCode,
  Gemini CLI, aider, or Grok CLI processes (including sessions waiting for
  input) are marked `active agent`. Branches whose name matches an active
  worktree directory are also protected. They cannot be selected, even with
  `--force`. If the check fails, every worktree is kept and marked
  `agent check unavailable`.
- **Open pull requests** — When `origin` is on GitHub and `gh` is
  authenticated, branches with an open PR are kept (`open PR`).
- **`waku.clean.keep`** — Branches matching any configured wildcard pattern
  (e.g. `git waku config --add waku.clean.keep 'release-*'`) are kept.

## Checks before removal

Before removing each worktree, `clean`:

1. Checks for active agents again.
2. Verifies that the branch and HEAD have not changed since listing.
3. Without `--force`, checks that a worktree listed as clean is still clean (or
   that a dirty worktree matching the default branch still matches it).

Dirty worktrees selected by hand are removed without the third check.

## Background deletion and recovery

Both `git waku clean` and `git waku remove` print each deleted branch's
abbreviated commit hash so you can restore it while the commit is still in the
object database:

```sh
git branch <branch-name> <commit-hash>
```

Non-trivial worktree files are staged aside and deleted serially in the
background (`$XDG_STATE_HOME/waku/trash`, default `~/.local/state/waku/trash`)
so the command returns immediately and the worktree path is free right away.
Pending deletions resume on the next normal run (`--dry-run` and `--json` do
not drain trash).

## Selector keys

| Key | Action |
| --- | --- |
| `↑` / `↓`, `k` / `j` | Move |
| `G` | Jump to the `run` confirmation row |
| `/` | Filter candidates by branch/worktree name (`Enter` finishes, `Esc` clears; hidden items keep their selection state) |
| `Space` | Toggle selection |
| `d` | Diff against the primary worktree's branch, including uncommitted tracked changes |
| `l` | Commits absent from that branch and its upstream |
| `s` | Status, including untracked files |
| `Enter` | Remove the selection (on the `run` row) |
| `Esc` | Clear active search filter, or quit without removing |
| `q` | Quit without removing |
| `Ctrl-C`, `Ctrl-D` | Cancel immediately without removing |

In the `d`, `l`, and `s` views, scroll with the arrow keys, `j` / `k`, `Space`,
`Home` / `End`, or Page Up/Down. `Enter`, `Esc`, or `q` returns to the list.
