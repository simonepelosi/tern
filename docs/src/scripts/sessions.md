# Sessions and Blocks

These commands group tabs into named sessions, switch between them, protect
work from closing, and choose what new terminal blocks run. Use them to set
up a workspace or give an agent block a predictable command in a script.

## Sessions

| Command | Does |
| --- | --- |
| `session new [<name>]` | Creates a session, switches to it and opens its first tab. |
| `session switch <name>` | Switches to the first session matching the name, ignoring ASCII letter case. |
| `session rename <name>` | Renames the current session. |
| `session close` | Requests closure of the current session and its tabs' programs. |
| `session lock` | Toggles the current session's lock. |
| `session end-on-success` | Makes the focused block end its session once its program exits with status 0, as `tern new … --end-on-success` starts one. |
| `sessions [<query>]` | Opens the palette's Sessions scope with the query filled in. |

Quote names and queries containing spaces. An omitted or blank new-session
name produces a unique random two-word name. New sessions start unlocked;
their first tab uses the new-tab directory and the `new-blocks` setting.
Explicit names need not be unique. Switching to an unknown name fails with
`no session named …`; switching and renaming require a nonempty name.
Unknown `session` subcommands fail. `session close`, `session lock` and
`session end-on-success` do not take arguments, though the parser ignores
trailing words for them. `session end-on-success` fails with `no focused
block` when the current session has no tab. A block marked so that exits
with any other status stays, its status shown, as any other; in a locked
session a success closes only the block.

Closing the current session goes back to the session the window showed
before it; when none of those is left, it selects the next session, or the
previous one if there is no next session. Closing the only session leaves
it present with no tabs. A lock refuses closure of the session, its tabs and its
blocks, showing a toast rather than failing the script. Toggle the lock
again to unlock it. Confirmation and unsaved-data questions can leave the
session open; a successful command reply does not mean it was closed.

`session close` and `sessions` settle for 450 ms without waiting for an
answer to a question or a palette choice. The other commands wait in real
time until visible program panes are at a prompt or have ended, then settle
for 450 ms. The normal 20-second timeout applies; a busy session can make
switching to it time out.

In `tern ctl state`, `sessions` lists each session's `name`, tab count and
`current` flag. `tabs`, `panes` and `focused` show the resulting workspace.
The lock is not exposed in state. `palette` holds the switcher's query and
`palette_scope` identifies its scope.

## Closing policy

| Command | Does |
| --- | --- |
| `confirm-close never\|running\|always` | Sets when closing a block, tab, session or window asks for confirmation. |

The default is `running`: ask when a program other than an idle shell would
end, including a running command, an editor or an agent mid-turn. Idle
shells and agents between turns close without asking. `always` asks every
time; `never` skips this confirmation. Invalid or missing values fail.

This does not bypass locks or questions about unsaved database or notebook
data. Use the harness's dialog commands to answer questions in headless
runs. The policy also applies to quitting. It is not exposed in
`tern ctl state`; observe the affected `sessions` and `tabs` after answering.
Setting it uses the same prompt wait and 450 ms settle as above.

## Shell and agent blocks

| Command | Does |
| --- | --- |
| `block shell\|agent` | Opens the explicitly chosen kind of block and focuses it. |
| `agent-command <command>` | Sets the command future agent blocks run through the login shell. `{fixtures}` is the file fixtures' directory, as `run` writes it. |
| `new-blocks shell\|agent\|ask` | Chooses what new tabs and splits open; `ask` opens a block chooser. |

A shell block opens beside the focused pane, in its directory; with no tab
open it gets a tab of its own. Agent blocks follow the agent-placement
preference: by default a new pane where the tab has room (automatic
placement, as other blocks), optionally a new tab or
replacement of the tab's only idle shell. Explicit `block` commands ignore
`new-blocks`.

With `ask`, a new tab or split opens a block chooser in the directory and on
the host the new block would start in: a filter over the block types
(terminal, agent, the New tab button's blocks, Carly, the current host's
plugin blocks). `type` filters, `key Enter` opens the selected one,
`key 1`…`key 9` the numbered one, and `key Escape` clears the filter, then
closes the chooser. The chosen block takes the chooser's place. State shows a
focused chooser's `label` as `New block`; reading the block reports kind
`chooser` with its `choices`.

New tabs and splits default to `shell`. The default agent command is `omp`;
set a deterministic command for screenshots instead of relying on an
installed agent. Changing `agent-command` does not restart existing blocks.
It requires nonempty text. `block` accepts only `shell` or `agent`,
`new-blocks` only `shell`, `agent` or `ask`; missing, extra or invalid words
fail.

These commands wait in real time for visible program panes to be at a
prompt or ended, then settle for 450 ms, with the normal 20-second timeout.
A command that keeps a program busy can therefore time out. None of this
family is restricted to desktop-only or headless-only use.

State shows the new block in `tabs[].panes`, `panes` and `focused` (including
its `label`, `running`, `prompt` and `error`). Neither the configured agent
command nor the new-block kind is exposed directly in `tern ctl state`.

## Reading agents

| Command | Does |
| --- | --- |
| `agents list` | Answers the window's agents as `agents`: the rows `cx.agents:list()` gives a plugin, whatever their session. |
| `agents get <agent>` | Answers one agent's row as `agent`, along with `wait` facts about its queued prompt and last reply. |
| `agents settled <pane> <ask>` | Answers as `settled` whether no question in the block waits for an answer: `false` while one does, `null` when its host is out of reach. `ask` is a number you use once. |
| `agents transcript <agent> [<last>]` | Answers the last messages of the agent's conversation as `messages`: 50 unless a count is given, at most 1000. |

An agent is named by its block id as `tern ls` shows it, `@focused`, a title
or a program name; a name of several words is quoted. Naming no block, or one
that runs no agent, fails. These commands change nothing and reply at once,
their answer merged into the reply line as the
[control protocol](control.md) merges an object result:

```text
$ tern ctl agents list
{"ok":true,"agents":[{"pane":7,"state":"idle","model":null,"title":"agent",…}]}
```

A scenario run by `tern shot` can run them, but shows their answer nowhere:
they are for control clients. `tern agents` asks them of a window and prints
the answer as text or JSON.

`tern agents --all-windows` asks local windows that accept control commands,
not browser tabs. Listing and transcript reads give each window 10 seconds to
answer. `tern agents wait AGENT --timeout SECONDS` gives the whole wait,
including every window reply, 30 seconds by default; expiry exits with 124.
It keeps waiting for the same block if its title changes, and fails if the
block closes. If the agent has a queued chat prompt, an idle snapshot with
the previous reply does not finish the wait. `--until idle,waiting_input` also
returns when the agent needs input. With `--until`, the first line printed is
the state that ended the wait and the last message follows; `--json` has it as
`state`:

```text
$ tern agents wait 7 --until idle,waiting_input
waiting_input
I can delete the old build or keep it.
```

A question already open counts, since a queued prompt waits behind it. One you
just answered does not, even while the agent still shows it: after `tern send`
answers a question, the next wait returns for the agent's next question or once
it is idle. A key, paste, click or button press in the block is an answer; if
the same question is still open 10 seconds after the last one, it counts again.
On a host with an older Tern, any question shown counts, answered or not.

If Tern reports an old daemon, run **Restart session daemon** from the command
palette.

### Agent states

`tern agents`, `--until`, `cx.agents:list()`, the plugin event `agent_state` and
the [`status_changed`](terminal.md#status-changes-from-a-shell) event name states
alike:

| State | Meaning |
| --- | --- |
| `working` | It works on a prompt. |
| `waiting_input` | A question or permission prompt waits for you, or a prompt could not be delivered. |
| `idle` | It rests: it finished, failed or never started. |
| `exited` | Its program exited. `status_changed` never says this; `pane_exited` does. |

## Opening tabs from a shell

`tern new tab [SESSION]` opens a tab in SESSION (its id or name), else in the
session shown, and fails when there is no such session. With `--create` a
missing session is made, with this tab as its first:

```text
$ tern new tab Profiles --create -- omp
```

Commands run at once make one session between them, and it keeps its name
when its only tab is renamed.

## Parking blocks from a shell

`tern park BLOCK` parks a block as Park pane does: it leaves its tab, its
program keeps running, and its card waits among its session's parked panes.
`tern unpark BLOCK [SESSION]` brings a parked block back in a new last tab of
SESSION, else of the session it was parked from, and the window shows it
there; `--no-focus` leaves the tab the window shows and its focus as they
are, for a script that moves a block where someone else will look at it.

```text
$ tern park nvim
$ tern unpark nvim work --no-focus --json
{"block":7}
```

BLOCK is named as for every `tern` command (an id, `@focused`, a title, a
program name, `SESSION/BLOCK`), parked blocks included; SESSION by id or
name. Both fail, saying why, for a block parked already, one that has its tab
to itself, and a block that is not parked.

While a window on this machine shows the sessions, both commands hand
[`park block` and `park unpark`](terminal.md) to it, as `tern ctl` does. With
none, as on a remote host, they change the sessions in the daemon: windows and
phones attached from other machines follow at once, and with nobody attached
the next one to connect finds the block where the command left it.

## Examples

Create sessions and filter the switcher, as in the sessions golden:

```text
ready
session rename "tern"
tab new
session new "website"
tab new
tab new
session new
run "printf 'deploying…\\n'"
session switch "website"
shot sessions-tabs
sessions "web"
shot sessions-filter
```

Open shell and agent blocks with the deterministic command used by the
blocks golden:

```text
ready
agent-command "printf '\\033[1m✻ Agent\\033[0m ready in %s\\n\\n> ' \"$PWD\"; sleep 600"
block shell
block agent
ready
shot blocks
```

## See also

- [Terminal and Panes](terminal.md): tabs, splits and prompt waits.
- [Tabs and Navigation](navigation.md): displaying and navigating session tabs.
- [Harness Commands](harness.md): answering dialogs and taking screenshots.
- [Scripts](index.md): syntax, timing and control endpoints.
- [Debugging](../guides/debugging.md): driving a window from a script.
