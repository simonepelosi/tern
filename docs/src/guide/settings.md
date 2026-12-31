# Settings and Shortcuts

**Settings…** ⌘, (Ctrl+,) opens Settings, its pages listed down the side.
Every change applies at once.

## Settings pages

| Page | What it holds |
| --- | --- |
| General | Your shell; what new tabs and splits start; copy on select; links; browser data; macOS permissions, Windows Explorer integration and other system integration; updates; the tools Tern manages (omp, ovnfs, ABKit) |
| Files & Editor | The [Files pane](files.md), including which names or globs to exclude; reading, editing and saving files; language servers |
| Agents | The agent new agent blocks run, agent notifications, ACP chats, custom agents and MCP servers |
| Appearance | Theme, light or dark, terminal backgrounds, interface style (layout, tabs on top or side), panes, fonts, chat style, the cursor |
| Terminal | Scrolling and scrollback, native program surfaces and command output, folding, the native prompt, security (clipboard, links, notifications from programs) and pasting |
| Lenses | Each built-in command lens, on or off |
| Databases | SQLite blocks |
| Notebooks | Notebook blocks: the kernel, running, editing, outputs, saving |
| Carly | Carly's model, memory, voice and schedule |
| Keyboard | Every shortcut, a preset from another terminal, modifiers, global hotkeys, the quick terminal, input methods, Secure Keyboard Entry |
| Git | Git blocks and the repository in focus |
| Plugins | Which plugins load; reload and install |
| Sessions | The session daemon, start at login, the menu bar or tray icon, reconnecting hosts, confirming before closing |
| Hosts | Remote hosts, sharing this machine's sessions, host keys |
| Advanced | `settings.json`, logs and diagnostics, crash reports, themes and syntaxes folders, rendering |

Settings live in `settings.json`, which holds only what you changed from
the defaults. **Open settings.json** opens it and **Reload settings**
applies edits made by hand; Settings › Advanced › Settings file shows where
it is. Custom CSS themes go in the themes folder shown there ([Custom
Themes](../guides/themes.md)).

Tern keeps window and sidebar sizes, the parked panes’ position, recent
databases and other last-used view options in
`state.json` on this device. It moves these entries out of `settings.json`
on first load, following symlinks. You can sync `settings.json` without
syncing that state.

- Linux: `$XDG_STATE_HOME/tern/state.json` (default `~/.local/state/tern/state.json`)
- macOS: `~/Library/Application Support/Tern/state.json`
- Windows: `%LOCALAPPDATA%\Tern\state.json`

If you set `TERN_CONFIG_DIR`, both files live in that directory, with Tern's
other state such as installed agent adapters and chat prompt history. Caches
and logs [stay where they are](../concepts/packages.md#directories).

The palette also changes the look directly: **Change theme…** ⌃⌘T
(Ctrl+Shift+M), **Next layout**, **Increase font size** ⌘= (Ctrl+Shift+=),
**Decrease font size** ⌘- (Ctrl+Shift+-) and **Reset font size** ⌘0
(Ctrl+Shift+Backspace).

## Bold and italic text

**Settings › Appearance › Text** has a font for each of the terminal's
bold, italic and bold italic text, and a switch beside each. Turn a switch
off to draw that text in the regular font; its color stays. The switches are
independent, so turn off both **Bold font** and **Bold italic font** for no
bold at all.

Tern slants italic text when its font has no italic. Turn off **Synthetic
italics** to keep it upright. Tern never thickens a font that has no bold.

In `settings.json` these are `font_style_bold`, `font_style_italic`,
`font_style_bold_italic` and `font_synthetic_style`, all `true` by default.

## Terminal backgrounds

On desktop, open **Settings › Appearance › Background**. In **Source**,
type or browse to a local image, animated GIF, video or folder, then press
Enter or click **Apply**. Paths can start with `~/` for your home folder.
The background appears in every shell and agent chat. **Opacity** starts
at 20% and affects only the background. **Clear** removes it.

GIFs and videos loop without sound. Video support depends on the codecs
available to Tern. A folder can mix stills, animations and videos. Tern
skips unsupported files and subfolders. **Reload settings** picks up changes
to the files.

Slides change every 15 seconds by default, even if a video is still playing.
Set **Change every** to any interval from 1 second to 24 hours. Turn off
**Shuffle** for file name order. **Crossfade** blends slides for 1,400 ms
by default. Adjust **Fade duration** or turn off **Crossfade** for instant
cuts. A fade never lasts longer than half the slide interval. **Reduce
motion** pauses animations and videos and switches slides without fading.

## Mobile key row

**Settings › Keyboard › Key row › Show key row** (`show_key_row`) says where
the iOS and Android apps show a row of keys above the keyboard: `"always"`
(the default), `"terminals"` or `"never"`. In a chat without the row, **+** in
the message box has **New line** and **Escape**, and a tap on the
conversation hides the keyboard. With `"terminals"`, the row still shows
where there is no **+**, such as while you answer a question from omp.

Swipe sideways on the row to reach
more keys, including Paste, Enter and Hide keyboard. In **Settings ›
Keyboard › Key row**, use the arrows to reorder keys, × to remove one
and + to put it back. The order stays on this device. Swipe up on an
arrow key to use Home, Page Down, Page Up or End.

The `key_row` setting lists the keys from left to right. Its default is
`["esc", "tab", "ctrl", "alt", "left", "down", "up", "right", "paste", "enter", "hide_keyboard"]`.
**Your keys** (`extra_keys`) adds a separate row of shortcuts above them:
separate shortcuts with spaces and steps of a sequence with `>`, for
example `ctrl+alt+delete ctrl+b>%`.

## Changing shortcuts

Settings › Keyboard lists every shortcut by area. Hover a command: **+**
records a shortcut, and **×** on a keycap removes one. Keys typed one after
another make a sequence, and a modifier tapped alone counts, like ⌘ twice. Changes are kept as `keybinds` in `settings.json`, and a dot
marks each changed row.

Record ⌃Tab for **Next tab** and ⌃⇧Tab for **Previous tab** to cycle through
the [current session's tabs](tabs-panes-sessions.md#tabs). A browser block
with its own tabs still uses those keys to switch between them.

Settings › Keyboard › Preset › Shortcuts lays another terminal's default
keys over Tern's: Ghostty, kitty, cmux or tmux. Its chords take their keys;
Tern's other shortcuts stay. With tmux, you press the prefix, then a key of
tmux's table.

### The quick terminal

On macOS and Windows, Settings › Keyboard › Global hotkeys sets a key that
shows Tern from any app, and one for the quick terminal: a terminal over
whatever app is in front. On Linux, bind `tern quick` to a key in your
desktop's keyboard settings. Settings › Keyboard › Quick terminal sets its
style and whether it hides when it loses focus. **Keep as a tab in the main
window** ⌘↩ (Ctrl+Alt+Enter) keeps its terminal.

Drag the card's edges to size it; it opens at that size from then on. As
**Summon** it grows with its output until you drag its top or bottom edge;
drag it back down to a line and it sizes itself again. Summon remembers its
size on macOS, on Windows and on Wayland desktops where the quick terminal is
an ordinary window, not on X11 or as a layer surface. If a bar of your own
covers the top of **Drop**, raise **Distance from the top** to hang it lower.

## Default shortcuts

Mac chords first, PC chords (Windows and Linux) in parentheses. Settings ›
Keyboard shows the ones your keyboard and preset use.

### Window and palette

| Command | Shortcut |
| --- | --- |
| Command palette | ⌘K (Ctrl+Shift+P) |
| **Show all commands** | ⇧⌘P (Ctrl+Shift+F1) |
| **Settings…** | ⌘, (Ctrl+,) |
| **New window** | ⌘N (Ctrl+Shift+N) |
| Ask Carly | ⌘ twice (Ctrl twice) |
| **Show needs-attention inbox** | ⇧⌘I (Ctrl+Shift+I) |
| **Show/hide files** | ⌃⌘E (Ctrl+Shift+E) |
| **Focus Files** | ⇧⌘E (Ctrl+0) |
| **Toggle tab orientation** | ⇧⌘S (Ctrl+Shift+\\) |
| **Show/hide sidebar** | ⌘B (Ctrl+Alt+Shift+\\); two-finger swipe left / right |
| **Show/hide widget bar** | ⌘J (Ctrl+Alt+Shift+J) |
| **Peek at tabs** | ⌃⌥↓ (Ctrl+Alt+↓) |
| **Mission Control** | ⌃⌥↑ (Ctrl+Alt+↑) |
| **Quit Tern** | ⌘Q (Alt+F4) |

### Tabs, blocks and sessions

| Command | Shortcut |
| --- | --- |
| **New tab** | ⌘T (Ctrl+Shift+T) |
| **New shell block** | ⇧⌘T (Ctrl+Shift+\`) |
| **New agent block** | ⇧⌘A (Ctrl+Shift+A) |
| **New browser block…** | ⇧⌘B (Ctrl+Shift+B) |
| **New git block** | ⌥⌘G (Ctrl+Alt+Shift+G) |
| **New canvas block** | ⌥⌘E (Ctrl+Alt+Shift+E) |
| **Split right** | ⌘D (Ctrl+Shift+Enter) |
| **Split down** | ⇧⌘D (Ctrl+Shift+O) |
| **Close block** | ⌘W (Ctrl+Shift+W) |
| **Close tab** | ⌥⌘W (Ctrl+Shift+Q) |
| **Reopen closed tab** | ⌥⇧⌘T (Ctrl+Alt+Shift+U) |
| **Zoom block** | ⇧⌘↩ (Ctrl+Shift+R) |
| **Broadcast input** | ⌃⌘B (Ctrl+Alt+Shift+B) |
| **Next tab**, **Previous tab** | ⇧⌘] ⇧⌘[ (Ctrl+Shift+→ Ctrl+Shift+←) |
| Tab 1 to 9 | ⌘1…⌘9 (Ctrl+Shift+1…9) |
| **Next block**, **Previous block** | ⌘] ⌘[ (Ctrl+Shift+] Ctrl+Shift+[) |
| **Switch session…** | ⌃⌘K (Ctrl+Shift+Space) |
| **Set session start folder…** (selected session in switcher or palette) | F3 |
| **New session** | ⇧⌘N (Ctrl+Shift+F9) |
| **Find pane in all sessions…** | ⌃⌥⌘K (Ctrl+Alt+Shift+Space) |
| **Show running tabs…** | ⌃⌥⌘R (Ctrl+Alt+Shift+D) |
| **Copy link to chat** (an omp chat) | ⌥⇧⌘C (Ctrl+Alt+Shift+C) |
| **Switch host…** | ⌃⌘H (Ctrl+Shift+J) |
| **Add remote host…** | ⌃⌘N (Ctrl+Shift+Y) |

### Terminal

| Command | Shortcut |
| --- | --- |
| **Copy**, **Paste** | ⌘C ⌘V (Ctrl+Shift+C Ctrl+Shift+V) |
| **Find in scrollback** | ⌘F (Ctrl+Shift+F) |
| **Jump to previous prompt** | ⌘↑ (Ctrl+Shift+Z) |
| **Jump to next prompt** | ⌘↓ (Ctrl+Shift+X) |
| **Clear screen and scrollback** | ⇧⌘K (Ctrl+Shift+K) |
| **Insert path…** | ⌥⌘P (Ctrl+Shift+/) |

### Files

| Command | Shortcut |
| --- | --- |
| **Open file…** | ⌘P (Ctrl+F12) |
| **Search in project…** | ⇧⌘F (Ctrl+Alt+Shift+F) |
| **Save** | ⌘S (Ctrl+S) |
| **Send selection to agent** | ⌥⌘L (Ctrl+Alt+Shift+L) |

More keys are on the pages for [tabs and splits](tabs-panes-sessions.md),
[the terminal](terminal.md), [files](files.md) and [git](git.md).
