# Tabs, Panes and Sessions

A Tern window holds **sessions**; a session holds **tabs**; a tab holds
**blocks** (panes) laid out in splits. A block is a shell, an agent chat, a
file, a browser page or another kind of [block](blocks.md).

## Tabs

| Action | Shortcut |
| --- | --- |
| **New tab** | ⌘T (Ctrl+Shift+T) |
| **New window** | ⌘N (Ctrl+Shift+N) |
| **Close tab** | ⌥⌘W (Ctrl+Shift+Q) |
| **Reopen closed tab** | ⌥⇧⌘T (Ctrl+Alt+Shift+U) |
| **Next tab**, **Previous tab** | ⇧⌘] ⇧⌘[ (Ctrl+Shift+→ Ctrl+Shift+←) |
| Tab 1 to 9 | ⌘1…⌘9 (Ctrl+Shift+1…9, or Alt+1…9) |
| **Show previous tab** | ⌃⇧Tab (Ctrl+Shift+Tab) |
| **Rename tab…** | ⇧⌘R (Ctrl+Alt+Shift+T) |

To step through tabs with ⌃Tab and ⌃⇧Tab (Ctrl+Tab and Ctrl+Shift+Tab), as
in a browser, record them in Settings › Keyboard: **+** on **Next tab**,
press ⌃Tab, then **+** on **Previous tab**, press ⌃⇧Tab. They step through
the current session's tabs and wrap from the last tab to the first. A
browser block with tabs keeps the keys for its own tabs, and the SQL editor
keeps ⌃Tab for its next query. ⌃⇧Tab no longer runs **Show previous tab**.
In `settings.json` the same is:

```json
"keybinds": {
  "ctrl+tab": ["browser.next_tab", "sqlite.execute.next_tab", "next_tab"],
  "ctrl+shift+tab": ["browser.previous_tab", "previous_tab"]
}
```

The Ghostty and kitty presets (Settings › Keyboard › Preset) bind them that
way too.

Settings › General › Tabs and splits sets what new tabs and splits start
(a shell, an agent, or **Ask every time**). **New tabs start in** lets you
choose between **Current directory** and **Start folder**. Splits inherit
the directory of the block they split when available.

Whenever Tern uses **Start folder**, it looks for the [session's own
folder](#session-start-folder) first, then the computer's **Global start
folder**. Set the latter in the desktop app or leave it empty to use your
home folder. An explicitly chosen directory always takes precedence.

Hold or right-click **+** to pick a block for a new tab. On desktop, **omp**
appears next to Terminal when Tern detects it. Click the icon to open omp
even if another agent is your default, or drag it onto a pane to open a split.

With **Ask every time**, a new tab or split opens a block chooser where the
block will stand: the terminal, the agent, the browser, note, database,
notebook, board, canvas, task manager, screen and git blocks, Carly, and the
blocks your plugins add. Click one, or type to filter and press ↵ (1–9 open
the numbered ones, ↑↓ move); the block opens in the chooser's place, in the
same directory. Esc clears the filter, then closes the chooser. Its note links
to Settings › General.

### Side tabs

Tabs run along the top or down the side: Settings › Appearance › Interface
style › Tabs, or **Toggle tab orientation** ⇧⌘S (Ctrl+Shift+\\). Side tabs
list every session's tabs. Right-click a session heading, a tab or empty
space in the sidebar and choose **New session** to start one.

With **Hide side tabs** on, the list tucks into
a strip at the window's edge and slides out while the pointer rests there;
**Show/hide sidebar** ⌘B (Ctrl+Alt+Shift+\\) hides or shows it. This also
works with Rail's own tab column, without switching to the grouped list. On a
trackpad, a two-finger swipe left hides the sidebar and a swipe right
shows it. The gesture leaves the sidebar alone if content scrolled or the
pointer is over a horizontal scroller, Git block, GitHub page, diff, code
view or carousel, even at the end. Turn it off in Settings › Terminal ›
Scrolling › **Two-finger sidebar swipes**; three-finger gestures stay as
they are.

Settings › Appearance › Interface style has **Scroll over side tabs to switch
tabs**, **Number side tabs across sessions** and **Show agent activity in
tabs**: while an agent works, waits on you, has failed, or has finished and
you haven't looked yet, its tab says under its name what the agent reports
(its OSC 7501 status message). When it reports no text, the tab says the step
over its chat's composer while it works, as with omp, or else its state. In a
split tab, the block that needs you most speaks for the tab. Side tabs and the
Rail layout show it.

The button at the end of the filter groups the side tabs by session, git
remote, directory or status, as do Settings › Appearance › **Group side
tabs** and the palette:

- **Git remote** puts every tab in a checkout of one repository together,
  clones over HTTPS and SSH and worktrees alike. It goes by the remote named
  `origin`, else the first one: GitHub and GitLab repositories show their mark
  and `owner/repo`, others their whole address.
- **Directory** goes by the directory a tab's block works in.
- **Status** goes by what programs report (OSC 7501), most urgent first:
  Blocked, Failed, Working, Completed, Idle, then the tabs that report
  nothing.

The same button (or Settings › Appearance › **Sort side tabs**, or the
palette) sorts the tabs in each group: **Manual** keeps the order you give
them, **Status** puts the most urgent first and **Name** goes by title.

A tab whose status, directory, remote or title changes moves once that has
held for a moment, and never while the pointer is over the list.

A split tab goes by its most urgent block's status, and by its first block's
directory. Tabs keep their sessions and their numbers however they are
listed, and each remote host keeps its own groups. **Next tab** and **Previous
tab** go through the tabs in the order shown. Grouped by session, a tab can be
dragged to another session or out of the window; to rearrange a session's tabs
by dragging, sort by Manual too.

**Peek at tabs** ⌃⌥↓ (Ctrl+Alt+↓) and **Mission Control** ⌃⌥↑ (Ctrl+Alt+↑)
show your tabs at a glance. On a Mac trackpad, Settings › Terminal ›
Scrolling › Three-finger swipes does the same by swiping down.

## Splits

| Action | Shortcut |
| --- | --- |
| **Split right** | ⌘D (Ctrl+Shift+Enter) |
| **Split down** | ⇧⌘D (Ctrl+Shift+O) |
| **Close block** | ⌘W (Ctrl+Shift+W) |
| **Next block**, **Previous block** | ⌘] ⌘[ (Ctrl+Shift+] Ctrl+Shift+[) |
| Focus the block in a direction | ⌥⌘ and an arrow (Ctrl+Alt+Shift and an arrow) |
| Move a divider | ⌃⌘ and an arrow (Alt+Shift and an arrow) |
| Move the block | ⌥⇧⌘ and an arrow (Ctrl+Alt+Shift+Home/End/PgUp/PgDn) |
| **Zoom block** | ⇧⌘↩ (Ctrl+Shift+R) |
| **Broadcast input** | ⌃⌘B (Ctrl+Alt+Shift+B) |
| **Even out splits** | ⌃⌘= (Alt+Shift+=) |

**Broadcast input** sends what you type or paste in one terminal to every
visible terminal in the tab. Look for the broadcast icon on each terminal
before you type. Agent chats and other blocks don’t receive the input.
Run the command again or switch tabs to stop broadcasting.

Blocks that place themselves (a new agent, a page or file opened beside,
a parked pane brought back, a block dropped onto a tab or moved there
with **Move pane to tab…**) fill the tab evenly: a tab wider than tall
splits left to right first, a third block stacks below the right one and
leaves the left one at full height, and a fourth goes below the left one.
A fifth starts a third column if every column keeps about 800px of width,
and a sixth goes below it. Past that, or without the width, the block takes
a row across the whole tab, or else halves the largest block. Set
**Relayout on close** in Settings › General › Tabs and splits to
	re-arrange remaining blocks into those shapes whenever closing, parking
	or moving one to another tab, session or window leaves fewer than the
	chosen count. **Split right** and **Split down** always split the focused
	block.

**Move pane to tab…**, **Move pane to session…** and **Move pane to
window…** move a block elsewhere. **Park pane** ⌃⇧↓ (Ctrl+Shift+↓) puts a
block aside without ending it; **Parked panes** ⌃⇧↑ (Ctrl+Shift+↑) brings
it back. **Picture in picture** ⌃⌘P (Ctrl+Alt+Shift+P) floats a block over
the others.

A block also drags by the grip on its top edge: onto another block to
split, swap or float there, onto a tab, the New tab button or the pile of
parked panes. Hold it over another tab for a moment and that tab opens
under it, so you can drop it where you want it there. Dropped on empty
space in the tab bar or the sidebar, it gets a new tab: in the sidebar, in
the session you drop it on, while the side tabs are grouped by session.
Cards drag out of the pile of parked panes the same way.

Parked panes wait as a pile of cards on the window's bottom edge. **Parked
panes** deals them out in columns by what they need from you: needs you,
done, failed, working, idle. Selection starts in the leftmost occupied column. A card shows where its agent's plan stands,
what it is doing or waiting on, its recent tool calls and how full its
context is; a shell's shows its command. Beneath each agent's summary,
its two most changed folders show lines added and removed, with a count
of any other folders it edited. The selected card, or one the pointer
rests on, shows its pane updating as it prints. ↓↑ step through the cards and →← through the columns; ⏎ brings
the selected one back beside the focused block, ⌫ closes its pane and Esc
puts the cards away.

Settings › Appearance › Panes sets when blocks show a header and whether
unfocused ones dim. **Show parked panes** there can keep each card to the tab
it was parked from instead of showing it in every tab of the session. A card
whose tab has closed or moved to another session shows in every tab, and
**Parked panes** still deals out the whole session's.

## Sessions

A session is a set of tabs with a name, like a tmux session.
**Switch session…** ⌃⌘K (Ctrl+Shift+Space) lists them; **New session** ⇧⌘N
(Ctrl+Shift+F9), **Rename session…** and **Close session** do what
they say. While Files has focus, ⇧⌘N makes a new folder there instead.
**Lock session** keeps a session from being closed. With tabs down the side,
drag a tab onto another session on the same computer to move it there.

A new session and its first tab share a name. While that tab is alone,
**Rename session…** (also available from the tab) names the window,
session and tab together. With other tabs open, you can rename the session
and tabs separately. To give even a one-tab session an independent name,
use `tern rename session SESSION NAME`. Clear the tab name to go back to
its pane's title.

With **New tabs start in** set to **Current directory**, an empty session
remembers its last directory for new tabs until you close the window. In a
session on this computer, a folder you pick with **Files: Open folder…**
while it is empty takes that directory's place.

The palette (⌘K) finds panes in the current session. **Find pane in all
sessions…** ⌃⌥⌘K (Ctrl+Alt+Shift+Space), or the palette's Panes tab, finds
them in every session: each pane is listed under its session's name, and ⏎
switches to that session and focuses the pane.

Both also find a pane or tab in any session by its whole ID. **Copy pane ID**
and **Copy tab ID** copy one, from the palette or a right-click on the block or
tab.

Settings › Sessions › This window › Clicking another session's tab sets
whether clicking a tab of another session in the side tabs switches to it
at once.

### Session start folder

Choose **Set session start folder…** from the command palette or a session
heading's right-click menu. To edit another session without switching
to it, select its row in **Switch session…** or the palette's **All** scope
and press F3 or click the folder icon.

Type a path or pick a suggestion. Press Enter to save or Esc to cancel.
Clear the field to follow **Global start folder** again. For [phones and
tablets](remote.md#phones-and-tablets), use the session menu or switcher.

The session's computer resolves relative paths from your home folder.
Enter `~` to use that folder even if the global default points elsewhere.
If the path isn't a directory at launch, Tern warns you and uses your
home folder without changing the saved path.

Renaming or restarting a session keeps its folder. Existing tabs stay where they are.

## The session daemon

Quitting Tern or closing the last window leaves your programs running in
the session daemon. The next launch brings the sessions back with their
screens and scrollback. Closing one of several windows ends its programs
unless another window keeps them running.

By default, **Confirm before closing** in Settings › Sessions › Closing
also applies when you quit. On desktop, if the daemon keeps your programs
running, check **Don't ask again** when quitting or closing the last window
and confirm. To bring those prompts back, turn on **Confirm before quitting**
in the same settings. Other windows still follow the closing rule, even if
someone else is viewing them. Tern still asks about unsaved notebooks and
databases.

Settings › Sessions › Daemon shows whether the daemon runs. There:

- **Start at login** starts the daemon when you log in, with no window, and
  brings back the sessions it kept.
- **Show in the menu bar** (macOS) or **Show in the system tray** (Windows
  and Linux) shows what is working and what needs you while the daemon
  runs. Stop Sessions is in its menu.

**Restart session daemon** restarts the daemon as the build you run now. **Restart Tern** and the
`tern restart` command start Tern again, as installed now.

A window's sessions stay in the daemon while no window shows them.
At launch or restart, Tern reopens up to eight windows automatically. If
more than eight would open, only the first opens. To bring back another
window, pick it under **Reopen Window** in the menu bar or tray menu, or run
`tern reopen KEY` (`tern reopen ""` for the first window; `tern reopen`
alone opens every such window). Its tabs and programs come back as they
were; a key the daemon keeps nothing for gets the list of keys it has.

To reach these sessions from another computer or a phone, see [Remote Hosts
and Phones](remote.md). To script them from a shell, the `tern` command has
`ls`, `new`, `split`, `run`, `send` and more; `tern COMMAND --help` prints how to use each.
