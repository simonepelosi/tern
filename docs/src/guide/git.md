# Git

Tern reads the repository of the directory you work in. Git shows up in
three places:

- **Git blocks**: **New git block** ⌥⌘G (Ctrl+Alt+Shift+G) opens one on
  the focused block's checkout, beside it. It shows the commit graph,
  branches, a commit's details and diffs, and your working changes.
- **The Files pane**'s Changes and Refs tabs, for the same work next to
  your files ([Files and the Editor](files.md#the-files-pane)). **Checkouts**
  in Changes lists the repository's ovnfs checkouts with uncommitted changes
  and their changed-file counts. Select one to review its changes without
  moving the agent session.
- **Review changes**: reviews the focused block's checkout's changes over
  the tab. A click on the branch widget does the same.

`git` commands typed in a shell also show as native views; see [command
lenses](terminal.md#command-lenses).

## GitHub

GitHub blocks show a github.com repository's pull requests, issues and
Actions runs natively, each with its list. Run **List pull requests**,
**List issues** or **List Actions runs** from the palette ⌘K for the
focused block's repository: a checkout's `upstream` remote, else `origin`,
else its first other github.com remote. This works for panes on [remote
hosts](remote.md) too. Or click any github.com link to a pull request,
issue, list or run: in a terminal, an agent chat, Markdown or a file.
⌥-click opens the link where web links open instead; Settings › General ›
Links › Open GitHub pages in Tern turns this off.

- **Pull requests**: the conversation (description, comments, reviews with
  their comments on the diff, commits and events), Commits, Checks and
  Files changed, and the reviewers, assignees, labels, milestone, projects
  and linked issues beside them. Comment, approve or request changes,
  merge (squash, rebase or a merge commit, or auto-merge), mark ready or
  convert to draft, close and reopen, edit the title, labels, assignees and
  reviewers, and check the branch out in a new tab (when the block was
  opened from a checkout of the repository).
  **Send review threads to agent** and **Ask agent about failing check** put
  the threads, or the check's failure, in the prompt of the agent working in
  the repository (or of a new one beside the block), quoted. Read it, then
  send it yourself: the text is what others wrote on GitHub.
- **Issues**: the same conversation and facts; comment, close as completed
  or not planned, reopen, edit the title.
- **Actions**: runs by workflow, status, branch and actor; a run's jobs,
  annotations and artifacts, each job's steps and logs. Re-run all or
  failed jobs, re-run one job, or cancel a run.

The toolbar goes Back and Forward (⌘[ and ⌘]), reloads (⌘R) and opens the
page on GitHub in your browser (↗). The × at the right closes the block,
not the pull request or issue. With pane headers on, the × is in the header.
Runs in progress and pending checks refresh on their own.

GitHub blocks talk to GitHub through the [GitHub CLI](https://cli.github.com)
on the computer running the Tern window, for panes on remote hosts too.
Install it and sign in there with `gh auth login` (a block that finds it
signed out offers to). On Windows without it, Tern uses the `gh` of your
default WSL distribution, and for pull request badges and **Check out** the
one in the checkout's own distribution. Phones and browser tabs open GitHub
pages in the browser.

## Moving around

In a git block or the Files pane's git tabs:

| Key | Does |
| --- | --- |
| j k, or ↓ ↑ | Next and previous commit, or line in a diff |
| ⇧↓ ⇧↑ (also ⇧J ⇧K) | The commit's first parent, or first child |
| H, ⇧H | Go to HEAD, or to the branch's upstream |
| ⌘Home ⌘End (Ctrl+Home Ctrl+End) | First and last commit |
| ⌥↓ ⌥↑ (also ⌃↓ ⌃↑) | Next and previous hunk |
| ] [ | Next and previous file |
| Space | Peek at the selected commit or file |
| Enter | Click the plugin's note the line cursor is on, in Review changes |
| z, ⇧z | Show more context, or all of it |
| w | Wrap lines, or select the working tree |
| ⌥Z (Alt+Z) | Wrap lines |
| ⌥H (Alt+H) | File history: the open file's commits, through renames |
| e | Edit the file |
| / | Filter refs |
| r | Refresh |
| ⌘L (Ctrl+L) | Fetch |
| ⌘F (Ctrl+Shift+F) | Find in the diff, or search the graph |
| ⌃- ⌃⇧- (Alt+← Alt+→) | Back and forward |

The graph's column menu shows, hides and orders its columns, and **Blame** in
a diff's header shows who last changed each line. A branch's menu can pin it
to the graph's left edge, show it alone (**Solo**) or hide it.
⌘/ (Ctrl+Alt+/) lists every shortcut of Tern, wherever you are.

## Staging and committing

| Key | Does |
| --- | --- |
| s or u | Stage or unstage the selection |
| x | Discard the selected lines |
| ⌫ or Delete | Discard the file |
| c | Write the commit message |
| ⌘Z ⇧⌘Z (Ctrl+Z Ctrl+Y) | Undo and redo |
| ⌘B (Ctrl+B) | New branch |
| ⌘S (Ctrl+S) | Save the file edited in the block, or save and stage the open conflict |

Settings › Git sets fetching, how history and diffs show, your commit
identity, SSH and signing, git notifications and the git executable.
Large file storage and Sparse checkout apply to the repository in focus.
**Open in external editor** uses the [external editor](files.md#external-editor)
set in Settings › Files & Editor.

**Stash changes around Git operations** (Settings › Git, on by default) sets
uncommitted changes aside before a merge, rebase, cherry-pick or revert and
puts them back after it; a checkout or fast-forward pull does so only when they
are in the way. When they conflict with what came in, they stay in the stash
list. While it is on, ⌘Z also brings back discarded files, but not discarded
lines or deleted files.

**Fast-forward the default branch** (Settings › Git, off by default) keeps
the checkouts your panes and git blocks work in current: after each
auto-fetch interval Tern fetches each one's remote (`origin`, or its only
remote) and moves the branch the remote's `HEAD` names to what the remote
has, when it has no commits of its own. It never merges. A checked-out
default branch waits while tracked files have uncommitted changes, a merge,
rebase, cherry-pick or revert runs, or an agent or command works in that
checkout; with another branch checked out only the branch moves, unless
another worktree has it checked out. A toast says when a branch moved, and
once when it diverged from the remote.

## Rebasing and resolving conflicts

**Interactive rebase** in a commit's or branch's menu opens a plan of the
commits after it: drag them into another order and set each to Pick, Reword,
Squash or Drop. Nothing changes until you start it. It is not offered across a
merge commit. **Interactive cherry-pick**, with commits selected, plans copying
them onto the current branch.

When a merge, rebase, cherry-pick or revert stops at conflicts, the block
lists the files. Open one to see both sides next to each other over the
result: pick a side, single lines or edit the result, then ⌘S (Ctrl+S) saves
and stages it. **Continue**, **Skip** and **Abort** finish the operation.
Settings › Git › External tools › Merge tool names a program to resolve in
instead.

Both are for computers, not phones. On a [remote host](remote.md) they need
the host's Tern to be as new as this one: update it in Settings › Hosts.

## Reviewing

**Review changes** reads your changes file after file: the working tree's,
unstaged or staged, or, picked at the top of its sheet, the checked-out
branch since it left the default branch (as a pull request shows it), the
branch's pull request when `gh` knows one, or a recent commit. **Review**
in a commit's menu in a git block reviews that commit (**Review selected
commits** with several selected reviews them as one change); **Review** in
a branch's menu reviews that branch.

From a shell, `tern review --base main` opens the focused checkout's branch
review against `main` in a background tab; `--name` names it and `--focus`
shows it. See [Command line review](../scripts/git.md#reviewing-a-branch-from-a-shell).

- **Comments**: pick lines in the gutter (click, ⇧-click or drag) and
  press c, or **Comment** in the bar over the picked lines; or hover a
  line and click its **+**. Write the comment and press ⌘↩ (Ctrl+Enter).
  It shows under its lines, with Edit and Delete, and follows its line
  when lines above it change. A comment whose line is gone says
  **Outdated**. The comment button in the file's header comments on the
  whole file (an image, a binary file, or the change as a whole); those
  comments show under the header.
- **Ask an agent**: **Ask agent** in the comment box sends what you wrote
  as a question about the lines, with the file, the line numbers and the
  change around them, to the agent working in the repository (one is
  started in it when there is none) and focuses it; a comment's own
  **Ask agent** asks about it. **Send comments to agent** in the list asks
  the agent to address every comment as one review.
- **Reviewed files**: v, or the check before a file in the list, marks the
  file reviewed. The list shows how many files are reviewed; a file whose
  changes change again is no longer marked.

Comments and reviewed files belong to what you review (a branch's stay as it
gains commits) and stay with the repository after Tern restarts.

## AI help

Git blocks can ask an AI model for help. It runs through
[omp](agents.md#omp) with omp's sign-ins, so it needs omp installed:

- **Explain with AI** on a commit, in its details or its right-click menu,
  explains what the commit does. It also reads the `AGENTS.md` at the
  repository's root, as it is in the working tree on the machine where the
  repository lives (up to 24 KiB), for context. **Copy**, beside
  **Dismiss**, copies the whole explanation as Markdown.
- The commit message composer writes the message from the staged changes.
- **Stage with AI…** stages only the changes a description you type
  matches.

Settings › Git › AI assistant › Model picks the omp model or role; empty
uses omp's commit role, else its smol role.

## Sending code to an agent

Select text in a file block and choose **Send selection to agent** ⌥⌘L
(Ctrl+Alt+Shift+L): the selection goes into an agent's prompt with its path
and lines. See [Agents and Carly](agents.md).

The same works in a diff, unstaged, staged, a commit's or a range's, unified
or split: select code text, or pick lines in the line-number gutter (Shift
extends, ⌘ (Ctrl) adds lines apart; in a commit or range picking only
selects), and press ⌥⌘L. The agent's prompt gets the file's path (old → new
for a rename), the change (`unstaged changes`, `staged changes`,
`commit <id> <subject>` or the range) and the old and new line numbers, then
a `diff` block of just those lines: removed lines on their old line numbers,
added ones on their new ones, unchanged lines in between as context, one `@@`
hunk per stretch of lines. In split view the selection takes the side or
sides it covers.
Nothing is sent or staged; finish the prompt and send it yourself.
