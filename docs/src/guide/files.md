# Files and the Editor

## The Files pane

**Show/hide files** ⌃⌘E (Ctrl+Shift+E) shows a tree of the focused block's
directory beside your blocks; **Focus Files** ⇧⌘E (Ctrl+0) moves the
keyboard there. It follows the block you work in; **Files: Pin folder /
Follow block** keeps it on one folder, and **Files: Open folder…** picks one.
**Files: Filter…** narrows the tree by name.

Drag the pane's edge to resize it, or double-click the edge to reset it.
Each tab remembers its own width, even when two tabs show the same folder.

Rows show git's state: modified, staged, untracked and conflicted files,
and folders holding them. A folder that is a checkout of its own (a clone
inside the folder you browse, a submodule) shows its own changes too, even
outside any repository.

A click on a file glimpses it: Tern shows it in a card over your blocks
until you click elsewhere. ↑ and ↓ step through files and Esc closes the
card. Double-click a file, or drag it onto a pane or tab, to keep it open
as a file block. Settings › Files & Editor › Files pane › Open on click
turns the glimpse off, so a click only selects (double-click or Space
opens).

An HTML file shows as its page when you open it from Files, a link or
`tern open`, on a remote host too. **Source** in the page's toolbar, or ⌘E
(Ctrl+E), shows its text in the same place, and **Rendered** goes back to the
page. The page is the file as saved: with unsaved edits, **Rendered** opens it
beside the text. A link to a line opens the source, and so does a file with
unsaved text. In the card, the page loads in a private profile, away from your
sign-ins, until you keep it open.

Settings › Files & Editor › Files pane also sets:

- **Side of the window**: Files stands left of your blocks, or right of
  them at the window's edge.
- **Show hidden files**: dotfiles show. `.git` and `.DS_Store` never do.
- **Show ignored files**: what git ignores shows dimmed.
- **Exclude files**: hide names or glob patterns, separated by commas, even when
  hidden and ignored files are shown. Names such as `AGENTS.md` match at any
  depth, `*.log` matches names ending in `.log`, and paths such as
  `src/generated` are relative to the Files pane's root. A leading `/`, as in
  `/AGENTS.md`, matches only in the root itself. Patterns are case
  sensitive, and `**` in a path pattern matches across folders. Matching
  folders (including a folder named with a trailing `/`) and their contents
  are hidden. Invalid patterns are skipped while editing. The empty list shows
  everything allowed by the other settings. In `settings.json`, set
  `file_tree.exclude` to an array of patterns, for example
  `["AGENTS.md", "*.log", ".agent"]`. Exclusions apply to the Files pane's tree
  and its name filter.
- **Search ignored files**: the filter looks inside ignored folders such as
  `node_modules`.
- **Compact folders**: a folder holding only one folder shows as one row.
- **Reveal the active file**: the tree follows the file block you work in.

**Sort By** in the pane's ⋯ menu orders each folder by Name, Date
Modified, Date Created or Manual, Ascending or Descending; folders always
come first. With Manual, drag a row onto the top or bottom edge of a
sibling to put it there, or move the selection with ⇧⌘↑ and ⇧⌘↓
(Ctrl+Shift+↑ and Ctrl+Shift+↓) or the up and down buttons of the row
menu's **Move**. Tern keeps each folder's order; new files go after the ones
you placed.

Right-click a file, folder or selection and choose **Send to Agent…** to
insert the paths into an agent's draft without submitting it. A folder
adds its path, not its contents. If you select both `docs` and `docs/guide.md`,
Tern inserts `docs/ docs/guide.md` once each. Paths with spaces are quoted,
and line breaks are escaped so the paths stay on one line. If several agents
are running, pick one.

The Files pane also has Changes and Refs tabs for the repository; see
[Git](git.md).

On a remote host, **Files: Upload files to remote folder…** and **Files:
Download to this machine** move files between the host and your computer.

## Files blocks

**New files block** opens a folder in its own block. Choose **Grid**, **List**,
**Columns**, or **Gallery** under **Settings › Files & Editor › Default Files
block view**. In `settings.json`, set `files.default_block_view` to `"grid"`,
`"list"`, `"columns"`, or `"gallery"`. Grid is the default when the setting is
omitted. Existing and restored blocks keep their views; the Files pane stays
a tree.
In the web client, select one or more files and choose **Download** from
the file menu or **Files: Download to this machine** from the palette.
Folders cannot be downloaded. Your browser may ask you to allow multiple
downloads.

## File blocks

A file block is an editor. Open one with:

- **Open file…** ⌘P (Ctrl+F12), which finds files by name.
- **Search in project…** ⇧⌘F (Ctrl+Alt+Shift+F), or Find pressed again in
  a find bar (⌘F ⌘F), which searches file contents: a search bar drops from
  the top of the window and the matching lines stream in under it, grouped
  by file. ↑↓ choose a line, ↵ opens it (⌘↵ beside the focused pane), Esc
  puts the bar away and keeps the search for next time. Aa, ab and .* match
  case, whole words and regular expressions; the replace glyph (⇧⌘H) adds a
  Replace bar, and the funnel include and exclude globs and hidden and
  ignored files. With the Replace bar open, every matching line shows the
  match struck through and its replacement after it before you replace.
- **Find in Folder…** in a folder's menu in the Files pane, or **Search in
  current folder…** in the palette, opens the same bar over that one folder
  rather than its whole project. A chip before the query names the folder;
  its × searches the whole project again.
- A file link in terminal output or a chat, or the Files pane. A link to a
  line (`src/app.rs:12`) opens there; one to a range (`src/app.rs:10-20`,
  `src/app.rs#L10-L20`) opens with those lines selected.
- `tern open PATH[:LINE[:COL]]` from a shell in Tern; `--split right`,
  `--split down`, `--tab` and `--preview` choose where it opens.

| Action | Shortcut |
| --- | --- |
| **Save** | ⌘S (Ctrl+S) |
| **Save as…** | ⌥⇧⌘S (Ctrl+Alt+Shift+S) |
| **Find** | ⌘F (Ctrl+F) |
| **Find and replace**, or the find bar's chevron | ⌥⌘F (Ctrl+Alt+F) |
| **Go to line…** | ⌃G (Ctrl+G) |
| **Wrap lines** | ⌥Z (Alt+Z) |
| **Toggle Markdown source** | ⌘E (Ctrl+E) |
| **Next change**, **Previous change** | ⌥F5 ⌥⇧F5 (Alt+F5 Alt+Shift+F5) |
| **Send selection to agent** | ⌥⌘L (Ctrl+Alt+Shift+L) |

Markdown files open as formatted text you edit in place. Turn off **Settings ›
Files & Editor › Edit rendered Markdown** to read without editing and open
links, including `[[wikilinks]]`, with a single click. Use **Toggle Markdown
source** to edit the file; it shows an HTML page's source too. Notes and
drafts stay editable in Rendered.
**Revert to saved**, **Reopen with encoding…** and **Convert line endings…**
are in the palette.

Type `[[` in a Markdown file or note to link another note: Tern lists the
Markdown files in the file's folder and the rest of its repository (a note's:
its pane's folder), best match first as you type, and ⏎ writes `[[name]]`.
⌘-click (Ctrl-click) a `[[name]]` link to open the note, or ⌥⌘-click to open
it beside; `[[name|shown text]]` and `[[name#Heading]]` work too. A link to a
note that doesn't exist yet offers to create it next to the file.

JSON Lines (`.jsonl` and `.ndjson`) opens in the JSON outline with one row per
record, in file order. Expand a row to inspect or edit its fields. Use the
filter above the rows (⌘F / Ctrl+F) to search keys and values without regard
to case, or match one field exactly:

- `.level=error` matches the string `"error"`; `.request.method=POST`
  follows a nested object.
- `.status=404` matches a number; `.status="404"` matches a string.
  Numbers match as written. `.retry=null` matches an explicit null, not a
  missing field.

For jq-style queries, use `jq:` followed by a path or a pipeline:

- `jq: .request.path` shows just the paths. Each result names its original
  record and field; editing it changes that value in the file.
- `select(.level == "error" and .request.status >= 500)` keeps whole
  records. A query starting with `select(` doesn't need the `jq:` prefix.
- `jq: select(.retry) | .attempts[] | .duration` shows one duration per
  attempt. Use `.attempts[-1]` for the last item or `.["request.id"]` for
  a key that contains a dot.

This is a subset of jq for selecting existing values, not a shell command.
Missing projections produce no row; an explicit `null` is a result.
Use **Table** for SQL or run `jq` in a terminal for transformations such as
`map` or `group_by`. Press ↓ to move to results, → to expand, and Esc to
clear the query. **Source** shows the original lines.

Settings › General › Saving › Auto-save saves file blocks after a delay or
when focus moves. Unsaved text survives quitting either way, and a file
changed on disk is never saved over.

**New note** ⌥⌘N (Ctrl+Alt+Shift+N) opens a Markdown note, kept with the
session, beside the focused block. **Session note** shows the session's own
note, which every tab of the session reaches.

Paste an image into a note to show it where the cursor is, or in place of the
selected text, even if you type on while it is saved. Tern keeps a copy with the
note, on the note's host, up to 20 MB per image as PNG. Paste in the formatted
view: the Markdown source takes no images. A remote host needs a Tern that
keeps images too; update it if the paste fails.

In the formatted view, drop image files on a note on this computer to show them
where you drop them. The note links to the originals and copies nothing, so an
image you move or delete no longer shows. A note on a remote host takes no
dropped images.

On a desktop, type `/` and choose **Image** to pick image files in the system
file dialog instead. They are linked at the cursor, in a note or a Markdown file
on this computer.

Deleting the note deletes the images pasted into it. **Save as…** copies the
pasted images the text links to beside the new file. It fails, and the note
stays, when a different file there has an image's name.

## External editor

On desktop, **Settings › Files & Editor › External editor › Editor** takes
a command that opens its own window, such as `code --wait`. Tern appends the
path as the last argument. Git's **Open in external editor** and opening a
command's full output from its marker in the terminal use this setting, as
does the terminal's **Open scrollback in editor** when Settings › Terminal ›
Scrolling › Open scrollback in is **External editor**.

Tern does not open a terminal pane for this command. Terminal editors such
as `nvim` and `vim` can wait without showing a window, even when started
through a script. Use a graphical editor or a launcher that opens a terminal
window itself. Clear **Editor** to open scrollback and command output in the
system's default app for text files.

## Commenting on documents

Review a PDF or rendered Markdown where it is drawn, then hand all your
comments to an agent at once.

- **On text**: select it and choose **Comment on selection** ⌥⌘M
  (Ctrl+Alt+Shift+M), also in the context menu, or press the comment button
  in the PDF's toolbar or in the bar over selected Markdown.
- **On a figure, equation or table in a PDF**: press the comment button with
  nothing selected and drag a box around it, or ⌥-drag (Alt-drag) at any time.

⌘↩ (Ctrl+Enter) saves a comment. What you commented on stays marked, and a
bar at the foot counts the comments: click the count to go back to one,
change it or delete it. They stay with the file, across restarts, until you
send them.

**Send to agent** sends every comment on the document to an agent block as
one message; with several agent blocks you pick one. The agent gets each
comment with its page or source lines and the text it is on. For a PDF it also
gets a picture of the passage as drawn. If a PDF changes on disk first, the
agent is told those comments are on an earlier version, without pictures.

## Vim shortcuts

On desktop, turn on **Vim mode** and **Use .vimrc** in Settings › Files &
Editor to use a local configuration in the source editor. Leave the path
empty for `~/.vimrc` (`~/_vimrc` on Windows), or enter an absolute path.
Tern never looks for a `.vimrc` in the project. Turn **Use .vimrc** off
and back on to reload the file.

```vim
" Use the system clipboard and save with Space w
set clipboard=unnamedplus
let mapleader = " "
nnoremap <Leader>w :w<CR>
vnoremap H ^
xnoremap <Leader>d "_d
inoremap jk <Esc>
```

`clipboard=unnamed` and `clipboard=unnamedplus` both use the system
clipboard for ordinary yanks, deletes, changes and puts. Explicit registers
still work: the Visual mapping above deletes without copying. With `jk`
mapped to Escape in Insert mode, a single `j` is inserted after one second
or as soon as the next key rules out the shortcut.

The four mapping commands above are non-recursive: their replacements use
the original keys. Use one character for the leader and `<Space>` for spaces
inside a mapping. The only supported Ex command in a mapping is `:w<CR>`
(or `:write<CR>`) to save the current file. Tern reports skipped lines and
blocks, including conditionals. It doesn't run Vimscript, shell commands
or plugins.

## Language servers

Open a source file to start an installed language server on **the host that owns the file**.
Tern looks on that host’s PATH, then among the servers Zed downloaded on that host; it does
not download servers itself. For example, Go uses `gopls`, Rust uses `rust-analyzer`, C and
C++ use `clangd`, C# uses `csharp-ls`, Elixir uses `elixir-ls`, and shell scripts use
`bash-language-server`. A script without an extension is read by its `#!` line, so
`#!/usr/bin/env bash` gets Bash highlighting and the shell server.

For C#, run `dotnet tool install -g csharp-ls` on that host. Tern needs version 0.30.0 or newer,
which requires the .NET 11 SDK; on Linux and macOS, `~/.dotnet/tools` must also be on your login
shell’s PATH.

To see server status, open **Edit widgets…** in the palette and add **Language Server**
under **Focused pane**. Like **Branch**, it lives in the widget bar and follows focus.
It shows the server for the selected source file and disappears on a terminal or an
unsupported file. Click the widget for server details, to enable servers, or to retry
after installing one. Settings › Files & Editor › Language Servers lets you turn
individual features off or specify a different server command.

In **Custom server commands**, use a name on the host’s PATH, an absolute path
or a path from the host’s home folder, e.g. `rust=~/.cargo/bin/rust-analyzer; go=~/go/bin/gopls`.
The same applies to `servers.*.command` in `settings.json`. Tern expands `~/`
only at the start of the executable path. Arguments are literal; no shell runs.
On a Windows host, include the extension, e.g. `~/go/bin/gopls.exe`.

Spaces in your home folder are fine: Tern expands `~/` after splitting the
command into words. If the path you **type** contains spaces, use
`servers.*.command` in `settings.json` and put arguments in `args`. Quoting
the path in **Custom server commands** won't keep the words together.

To connect a server for a language Tern doesn't recognize, add an entry to `lsp.servers`
in `settings.json`. The key is the `languageId` the server receives; use the ID the
server expects. The command is found as above, on the file's host, and it must
speak LSP over standard input and output.

```json
{
  "lsp": {
    "servers": {
      "blood": {
        "command": "blood",
        "args": ["lsp"],
        "extensions": ["blood"],
        "root_markers": ["package.blood"]
      }
    }
  }
}
```

Extensions are case-insensitive, with or without a leading dot. Only the part after a
file name's last dot counts, so `blade.php` never matches; use `php`. Explicit mappings
take precedence over built-in language detection; if two entries list the same
extension, the first key in alphabetical order wins. This only changes language-server
matching, not syntax highlighting.

With `root_markers`, Tern starts the server in the nearest ancestor containing any listed
file or directory; `*.ext` stands for any file with that extension. The list also works
under a built-in server's name, such as `rust-analyzer`. If no marker matches or the list
is omitted, Tern uses the language's normal markers (`.git` for a new language), then the
file's directory. The host that owns the file looks for these markers.

A server keeps running for a while after its last file (or plugin query) closes, so reopening
a file doesn't restart it: 60 seconds by default, up to an hour. Settings › Files & Editor ›
Language Servers › **Idle timeout** changes it; **Off** stops the server at once. In
`settings.json` it is `lsp.idle_timeout_secs`, in seconds (`0` for Off).

With a ready server, press **F12** or **⌘-click** (**Ctrl-click** on PCs) on a symbol to
go to its definition. If you're already on the only definition, Tern lists its uses
instead, without the declaration. **Shift+F12** still finds references including the
declaration. Hold **Shift** while clicking to go to its **type definition**, or add
**Option** (**Alt** on PCs) to open the result beside the current file. Option/Alt-click
alone still adds a caret. Right-click a symbol for navigation, references, rename and
code actions, including **Open Definition Beside** without a modifier key.
Type an identifier for completions, or request them with **Ctrl+Space**. Use ↑/↓ to
choose, Tab or Enter to accept, and Esc to dismiss. The actions available depend on
what the server supports. If macOS uses Ctrl+Space to switch input sources, choose
**Trigger Autocomplete** in Tern’s palette instead. In a file no server completes, three
typed letters (or Ctrl+Space) suggest words already in the file, nearest first.

## Previews

Besides text, file blocks and glimpses show images, PDFs, video and audio.
Video and audio play when ABKit is installed: **Install ABKit** in the
palette (or Settings › General) installs it and keeps it up to date.

The web client uses your browser's video codecs. Videos up to 512 MiB
play with sound after the file finishes loading. Standalone audio files
do not play in the web client.

A SQLite file opens as a database, and a notebook as a notebook; see
[Browser and Other Blocks](blocks.md).
