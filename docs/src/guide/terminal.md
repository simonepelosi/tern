# The Terminal

A shell block is a terminal running your shell. Settings › General › Shell
› Shell sets which shell; empty runs your login shell.

## Shell integration

Tern hands its [shell integration](../guides/shell.md) to zsh, bash, fish,
nushell and PowerShell as it starts them, after your own startup files. It
tells Tern where each prompt and command begins and ends, how a command
ended, the directory and the title. Command lenses, prompt jumps, folding,
the native prompt and the busy state of a block all come from it.

With Settings › Terminal › Prompt › Native prompt on, Tern draws the
shell's prompt line itself. **Prompt style…** and **Prompt segments…** set
how it looks.

## Command lenses

Tern shows the output of commands it recognizes, such as git, ls, cargo and
docker, as native views: tables, trees and badges. The raw output stays one
click away. Settings › Terminal › Programs › Native command output turns
this off, and Settings › Lenses turns each built-in lens on or off.
Plugins can add lenses of their own ([Command
Lenses](../guides/lenses.md)).

In the same section:

- **Command blocks** (off by default): a line divides each command and its
  output from the next, whatever ran, pipelines and `&&` lists included.
  Point at one for how it ended, how long it took, **Copy command**, **Copy
  output** and, for output longer than the screen, **Fold**. With its
  prompt scrolled away, they stay at the top of the view beside the command
  itself, on one line: point at a shortened one to read more of it, click it
  to go back there. The command palette's **Copy command**, **Copy output**,
  **Copy command and output** and **Fold or unfold long output** take the
  last command in view, or the one at the top while scrolled back; a
  right-click offers **Copy command and output** for the command under it.
  The status, the duration, the command at the top and copying the command
  need Native prompt on; the last two also need a command run since Command
  blocks was turned on. Lens blocks keep their own toolbar.
- **Fold output longer than**: a command's long output folds to its first
  and last lines once it finishes. **Fold or unfold long output** toggles
  it.
- **Native completion**: Tab completions show in a native popover; the
  shell still decides what completes.
- **Native program surfaces**: programs that speak the Tern Surface
  Protocol, such as omp, draw native views.

## Scrollback and find

| Action | Shortcut |
| --- | --- |
| **Find in scrollback** | ⌘F (Ctrl+Shift+F) |
| Older and newer match | ⌘G ⇧⌘G (F3 Shift+F3) |
| Search the project for the query | ⌘F again (Ctrl+Shift+F again) |
| **Jump to previous prompt**, **Jump to next prompt** | ⌘↑ ⌘↓ (Ctrl+Shift+Z Ctrl+Shift+X) |
| **Scroll up a page**, **Scroll down a page** | ⌘PgUp ⌘PgDn (Ctrl+Shift+PgUp Ctrl+Shift+PgDn) |
| **Scroll to top**, **Scroll to bottom** | ⌘Home ⌘End (Ctrl+Shift+Home Ctrl+Shift+End) |
| **Clear screen and scrollback** | ⇧⌘K (Ctrl+Shift+K) |
| **Open scrollback in editor** | none on a Mac (Ctrl+Shift+H) |

Settings › Terminal › Scrolling › Scrollback sets how many lines each
terminal keeps. The same section sets smooth scrolling, the scrollbar and
scroll speed. **Restart shell** starts the block's shell again.

**Open scrollback in editor** opens a new temporary text snapshot in a Tern
editor block on this device, including when the terminal runs on a remote
host. Choose **External editor** in Settings › Terminal › Scrolling ›
Open scrollback in to use the configured
[external editor](files.md#external-editor) or, if none is set, the system's
default app for text files. In `settings.json`, set
`"scrollback_target": "external"` to make the same choice. The default
value is `"tern"`. Snapshots are stored in Tern's local cache. Capturing
another snapshot removes cached snapshots older than 30 days that are
no longer open in the current session. Use Save As to keep a permanent copy.

On Windows, click the mouse wheel in scrollback, a chat, a file or a diff,
then move the mouse to scroll: faster the farther you move. Any button or
Esc stops it. Holding the wheel while you move scrolls until you let go.
Programs that use the mouse still get the click.

## Links

Links in terminal output open with a click, or with ⌘-click (Ctrl-click)
only: Settings › General › Links › Open links with. ⌘-click always opens
one. **Open web links in** picks Tern (a browser block), your default
browser, or Tern for localhost: a browser block for `localhost`, `127.0.0.1`
and `[::1]`, the default browser for every other site. ⌥ (Alt) with the click
opens a link in the other place. File links always open in Tern.

A file path needs a folder (`src/main.rs`, `./notes.txt`), a line
(`main.rs:12`) or quotes to open with a click alone; ⌘-click also opens a
bare name. In the command you are typing, a click moves the cursor instead,
and a double-click always selects the path.

The ID of an open pane or tab (`$TERN_PANE`, or as `tern ls` lists it) is a
link too: it goes to that pane or tab, in whichever session of the window it
is. It works in a pane on the same host, a remote one included. Programs can
also print `tern://pane/ID` and `tern://tab/ID`, with `?host=NAME` for an ID
of another connected host. The few small IDs (`7`) a new session daemon
starts with are links only in that form.

Programs can also print links whose text hides the address (OSC 8):
Settings › Terminal › Security › Program links sets whether they open, ask
first, or are ignored.

## Clipboard

Copy and paste with ⌘C ⌘V (Ctrl+Shift+C Ctrl+Shift+V, or Ctrl+Insert
Shift+Insert). **Paste selection** (Ctrl+Shift+S on a PC) pastes the text
last selected.

- Settings › General › Selection › Copy on select puts every finished
  selection on the clipboard. On Linux, **Middle-click paste** is there too.
- Settings › Terminal › Security › Programs copy to the clipboard sets
  whether vim, tmux and programs over ssh may copy (OSC 52). Programs never
  read the clipboard: they get only what you paste, which a program that
  turns on mode 5522 reads as a paste event (`tern docs protocol/input`).
- Settings › Terminal › Pasting asks before risky pastes (control codes, or
  line breaks into a program that would run each line) and large ones, and
  quotes URLs pasted at the shell prompt.

## Keyboard

On a Mac, Settings › Keyboard › Modifiers › Option as Alt sets which Option
keys send Alt to programs; the others type your layout's characters. Auto
uses both on U.S. layouts and neither on others.

**Right Option as Control**, in the same section, makes right Option act as
Control: right Option+C interrupts a program, and right Option+A moves to
the start of the shell's line. It overrides **Option as Alt** for that key;
left Option is unchanged. Keys typed into a web page keep the usual Option
behavior. Off by default.

⌘← and ⌘→ move to the start and end of the line, and ⌘⌫ deletes to the
start, as in Terminal, in shells and other programs that read those keys.

**Insert path…** ⌥⌘P (Ctrl+Shift+/) types a path you pick.

### Secure Keyboard Entry

On macOS, while the focused block waits for a password (`sudo`, `ssh`),
other apps can't read what you type, and a lock shows in the block's
corner. Settings › Keyboard › Secure Keyboard Entry has **At password
prompts**, **Always** and **Show a lock**.

## Notifications

Programs' alerts (OSC 9, 99 and 777) show as toasts and in the
Notification Center: **Show needs-attention inbox** ⇧⌘I (Ctrl+Shift+I).
A program waiting on you, and a command that failed, stay as cards at the
window's top right until resolved; see [When an agent needs
you](agents.md#when-an-agent-needs-you).
Settings › Terminal › Security › Program notifications turns them off.
A program that reports its status (OSC 7501), such as omp, says when it
waits on you or finished that way instead, and its alerts don't show.

## tmux

tmux runs in a block like any program, and Tern draws its status line as
its own. See [tmux in Tern](../guides/tmux.md).
