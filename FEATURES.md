# Features

Tern is a multiplexing terminal. StencilKit is the native UI stack it is built on. Both are in this repository, in Rust, under the MIT License.

This page lists what they do, with a pointer to the code or the documentation for each claim. The user guide and the plugin SDK book live in [`docs/src`](docs/src) and are published at [docs.stencil.so/tern](https://docs.stencil.so/tern/). Release-by-release detail is in [`app/tern/CHANGELOG.md`](app/tern/CHANGELOG.md).

## Contents

- [At a glance](#at-a-glance)
- [Tern](#tern)
  - [Sessions and the session daemon](#sessions-and-the-session-daemon)
  - [Remote hosts, phones and the browser](#remote-hosts-phones-and-the-browser)
  - [Blocks](#blocks)
  - [Agents](#agents)
  - [The Tern Surface Protocol](#the-tern-surface-protocol)
  - [Command lenses](#command-lenses)
  - [The terminal core](#the-terminal-core)
  - [Shell integration and the native prompt](#shell-integration-and-the-native-prompt)
  - [Files, the editor and file viewers](#files-the-editor-and-file-viewers)
  - [Git](#git)
  - [Plugins and SDKs](#plugins-and-sdks)
  - [The `tern` command line](#the-tern-command-line)
  - [Windows, tabs, settings and themes](#windows-tabs-settings-and-themes)
  - [Languages and accessibility](#languages-and-accessibility)
  - [Platform integration](#platform-integration)
  - [Updates and security](#updates-and-security)
- [StencilKit](#stencilkit)
  - [Retained DOM](#retained-dom)
  - [CSS](#css)
  - [Layout](#layout)
  - [Text](#text)
  - [GPU renderer](#gpu-renderer)
  - [Effects, glass and motion](#effects-glass-and-motion)
  - [Widgets and the Geist Glass theme](#widgets-and-the-geist-glass-theme)
  - [Input, IME and accessibility](#input-ime-and-accessibility)
  - [The app runtime and system integration](#the-app-runtime-and-system-integration)
  - [Developer tools](#developer-tools)
  - [The headless harness](#the-headless-harness)
  - [Tracing and profiling](#tracing-and-profiling)
  - [Web and mobile](#web-and-mobile)
- [Written for this project](#written-for-this-project)
- [Testing and oracles](#testing-and-oracles)
- [Performance](#performance)

## At a glance

- **No web view behind the interface.** Every window, tab, settings page and chat is a StencilKit document: a retained DOM styled by a CSS engine, laid out, shaped and drawn on the GPU by code in [`crates/`](crates). A system web engine is used only where a web page is the content: browser blocks and pages agents open ([`lib/webview`](lib/webview/src/lib.rs)).
- **Sessions outlive the window.** A per-user session daemon owns every pane's program. Close the window, quit Tern or reboot, and panes come back in their directory over their saved screen and scrollback. On macOS and Linux the daemon upgrades in place without ending a shell ([`app/tern/src/daemon/mod.rs`](app/tern/src/daemon/mod.rs)).
- **One session on every screen.** macOS, Windows and Linux windows, the iPhone, iPad and Android apps and a browser tab attach to the same sessions over QUIC, with post-quantum host keys ([`docs/src/guide/remote.md`](docs/src/guide/remote.md)).
- **Blocks beside the shell.** A git client, a code editor with language servers, a browser, Jupyter notebooks, a SQLite and data-file browser, a Markdown task board, an infinite canvas, a task manager, screen sharing and agent chats all split, tab, float and park like a terminal ([`docs/src/guide/blocks.md`](docs/src/guide/blocks.md)).
- **Programs can draw native UI.** Over the Tern Surface Protocol a program in a pane, local or over ssh, sends a tree of components; Tern lays it out, themes it and animates it. Outside Tern the same program prints text ([`docs/src/protocol/index.md`](docs/src/protocol/index.md)).
- **73 command lenses.** With shell integration, the output of `git`, `cargo`, `docker`, `kubectl`, `terraform plan` and others turns into tables, trees and badges, with the raw output one click away ([`app/tern-lens`](app/tern-lens/src/lib.rs)).
- **A kitty-compatible terminal core.** `TERM=xterm-kitty`, the kitty keyboard and graphics protocols, kitty's text sizing, file transfer and drag-and-drop protocols, and tmux control mode ([`lib/term`](lib/term/src/lib.rs)).
- **Luau plugins and four SDKs.** Plugins add blocks, lenses, commands, keys, routing, styles and themes in a sandboxed Luau VM, compiled to native code in desktop release builds. SDKs for Rust, Python, Go and TypeScript speak the Surface Protocol ([`docs/src/concepts/runtime.md`](docs/src/concepts/runtime.md), [`sdk/`](sdk)).
- **A UI stack you can test without a screen.** StencilKit apps share one headless harness: scenario scripts on a virtual clock, PNG shots with layout dumps, a JSON control protocol for live windows, video recording and Chrome-style devtools ([`lib/harness`](lib/harness/src/lib.rs), [`lib/devtools`](lib/devtools/src/lib.rs)).
- **43 interface languages**, switched without a restart ([`app/tern/locales`](app/tern/locales)).

## Tern

The app crate is [`app/tern`](app/tern/src/lib.rs). The terminal model is [`lib/term`](lib/term/src/lib.rs), its view [`lib/termview`](lib/termview/src/lib.rs).

### Sessions and the session daemon

A window holds sessions, a session holds tabs, and a tab holds blocks laid out in splits ([`docs/src/guide/tabs-panes-sessions.md`](docs/src/guide/tabs-panes-sessions.md)).

- **The daemon owns the programs.** One process per user keeps one authoritative screen per pane, its scrollback compressed in memory. Windows attach to it over a Unix socket (macOS, Linux) or a named pipe (Windows) ([`docs/src/concepts/support-matrix.md`](docs/src/concepts/support-matrix.md)).
- **Crash and reboot recovery.** The daemon writes each pane's program, arguments, size, directory, screen and capped scrollback to a state file. A daemon that crashed, stopped or idled out restarts each pane in its directory under its saved screen. Agent panes run again with `--resume`, and programs that register an OSC 7577 resume record come back verbatim ([`app/tern/src/daemon/mod.rs`](app/tern/src/daemon/mod.rs)).
- **Upgrade in place.** On Unix the daemon `exec`s the new build while keeping its listening socket and every pane's pseudoterminal open; the programs keep running and windows reconnect ([`app/tern/src/daemon/mod.rs`](app/tern/src/daemon/mod.rs)).
- **No window needed.** Settings › Sessions › Daemon › Start at login brings sessions back at login, and Show in the menu bar (macOS) or Show in the system tray (Windows, KDE) lists what is working and what needs you.
- **Parked panes.** ⌃⇧↓ puts a block aside with its program running; the pile deals out by state: needs you, done, failed, working, idle.
- **Picture in picture.** Any block floats over the others (⌃⌘P).
- **Mission Control and tab peek** show your tabs at a glance (⌃⌥↑, ⌃⌥↓).
- **Reopen closed tab** brings back the last closed tab with its splits, name and color.

### Remote hosts, phones and the browser

Guide: [`docs/src/guide/remote.md`](docs/src/guide/remote.md). Transport: [`lib/net`](lib/net/src/lib.rs).

- **Set up over your own ssh.** Add remote host… (⌃⌘N) or `tern remote setup [user@]HOST` logs in with your `~/.ssh/config`, installs Tern in your home folder (never with `sudo`), starts a per-user service and pins the host key.
- **QUIC between devices.** Connections run over UDP port 8376, or through Stencil's relay when that port can't be reached, and move from the relay to a direct path once one answers. Hosts are also reached on Tailscale and Cloudflare Mesh addresses.
- **Post-quantum host keys.** A host proves itself with Ed448 and ML-DSA-44 signatures together; its endpoint id names that key.
- **Post-quantum encryption.** Connections between devices, through the relay and to web services that support it agree on their keys with X25519 and ML-KEM-768 together, so traffic recorded today stays unreadable to a later quantum computer.
- **Attach to what is running.** `tern remote windows HOST` and `tern remote attach HOST` show another machine's running windows in yours.
- **Remote blocks.** Notebooks, SQLite, git, boards and profiling work on remote hosts and in browser tabs ([changelog 0.8.0](app/tern/CHANGELOG.md)). The Files pane works on the host; `tern upload` and `tern download` move files between machines.
- **Diagnostics.** `tern remote doctor [user@]HOST` tests the address, keys, UDP, the relay, the pinned key and login one by one, and prints the fix for whatever fails.
- **Phones and tablets.** The iPhone, iPad and Android apps drive a computer's sessions. Connect from mobile… shows a QR pairing code; `tern remote pair` prints one on a headless machine. An agent waiting on you sends a push notification, and running agents show as a Live Activity on the Lock Screen and Dynamic Island (iOS 17.2 or later) or an ongoing notification (Android) with Allow and Deny ([`docs/src/guides/mobile.md`](docs/src/guides/mobile.md)).
- **In a browser.** `tern web serve` serves a WebAssembly client that draws the terminal on a `<canvas>` with WebGPU ([`app/tern-web`](app/tern-web/src/lib.rs)).
- **Windows as a host.** Connect from mobile, `tern remote serve` and Add remote host work with a Windows PC as the host ([changelog 0.9.7](app/tern/CHANGELOG.md)).
- **Remote live voice.** omp's `/live` on another machine can use the microphone and speaker of the Tern you view it from, with echo cancellation, noise suppression and auto gain ([`docs/src/protocol/live-audio.md`](docs/src/protocol/live-audio.md)).

### Blocks

Every block opens beside the focused one and splits, tabs, floats and parks like a terminal. Guide: [`docs/src/guide/blocks.md`](docs/src/guide/blocks.md).

| Block | What it does | Code |
| --- | --- | --- |
| Terminal | Your shell on a pseudoterminal (ConPTY on Windows) | [`lib/term`](lib/term/src/lib.rs) |
| Agent chat | omp drawn natively; Claude Code, Codex, Copilot, Antigravity and any ACP agent in Tern's own chat | [`lib/acp`](lib/acp/src/lib.rs), [`app/tern-acpchat`](app/tern-acpchat/src/lib.rs) |
| Git | Commit graph, branches, staging by line, review with comments | [`lib/git`](lib/git/src/lib.rs), [`docs/src/guide/git.md`](docs/src/guide/git.md) |
| File | Code editor and viewers for images, PDF, 3D models, media, archives, data files | [`lib/editor`](lib/editor/src/lib.rs), [`lib/code`](lib/code/src/lib.rs) |
| Note | A Markdown note kept with the session, with `[[wikilinks]]` | [`docs/src/guide/files.md`](docs/src/guide/files.md) |
| Browser | Web pages with tabs, profiles, WebExtensions (macOS 15.4 and later) and the page's inspector | [`lib/webview`](lib/webview/src/lib.rs) |
| Notebook | Jupyter `.ipynb` files with a stdlib-only Python kernel; no IPython needed | [`lib/notebook`](lib/notebook/src/lib.rs) |
| Database | SQLite, plus Parquet, CSV, JSON Lines, HAR, JSON arrays, XLSX, ODS, XLS, Arrow IPC, Avro, pcap and subtitles as SQL tables | [`lib/db`](lib/db/src/lib.rs) |
| Board | A `TODO.md` (or Obsidian Kanban file) as lanes of cards, written back byte for byte | [`lib/board`](lib/board/src/lib.rs) |
| Canvas | An infinite whiteboard: shapes, pressure ink, arrows, text, images; pastes from tldraw and Apple Freeform | [`lib/canvas`](lib/canvas/src/lib.rs) |
| Task manager | Processes with CPU, memory, GPU and disk rates; Profile process samples one into a flame graph | [`lib/procs`](lib/procs/src/lib.rs) |
| Screen | Another machine's display, live, with control, sound and shortcut translation between Mac and PC | [`lib/screen`](lib/screen/src/lib.rs) |
| Carly | Tern's assistant as a chat | [`app/tern-carly`](app/tern-carly/src/lib.rs) |
| Plugin blocks | Whatever a Luau plugin draws | [`docs/src/guides/blocks.md`](docs/src/guides/blocks.md) |

Details worth knowing:

- **Screen sharing** captures with ScreenCaptureKit (macOS), DXGI desktop duplication (Windows), MIT-SHM and XDamage (X11) or the desktop portal over PipeWire (Wayland). Tiles go lossless (LZ4) or as JPEG for photographic tiles, under credit-based flow control so a slow link gets fewer, newer frames ([`lib/screen/src/lib.rs`](lib/screen/src/lib.rs)).
- **Browser blocks** use the system engine: `WKWebView` on macOS and iOS, WebView2 on Windows, WPE WebKit or WebKitGTK 4.1 on Linux, and Android WebView on Android ([`lib/platform/src/webview.rs`](lib/platform/src/webview.rs)). On desktop, agents and `tern browser` drive them in a profile of their own. On Android, pages use the phone's network. Embedded pages in agent replies use separate temporary profiles.
- **Canvas records** are the unit of persistence, undo and sync, so replicas merge by record ([`lib/canvas/src/lib.rs`](lib/canvas/src/lib.rs)). Rough strokes snap into clean shapes; Apple Pencil Pro squeeze opens a tool palette.
- **Notebooks** read and write nbformat 4 byte for byte as Jupyter does, and export to Python scripts, Markdown and HTML ([`lib/notebook/src/lib.rs`](lib/notebook/src/lib.rs)).

### Agents

Guide: [`docs/src/guide/agents.md`](docs/src/guide/agents.md).

- **omp, native.** omp, the oh-my-pi coding agent, draws its conversation through the Surface Protocol: folded tool calls and thinking, inline or split edits, subagent and background-job cards, a draft editor, image annotation and run review. Tern can install omp and keep it updated (Install omp in the palette; [`app/tern/src/managed.rs`](app/tern/src/managed.rs)).
- **ACP agents in Tern's chat.** With Settings › Agents › ACP chats on, typing `claude`, `codex`, `copilot`, `agy`, `vibe`, `opencode` or `pi` opens that agent in a native chat over the Agent Client Protocol, flags and all. Settings › Agents › Custom agents adds any ACP command; Settings › Agents › MCP servers gives them tools ([`lib/acp/src/lib.rs`](lib/acp/src/lib.rs)).
- **Subagents.** In Claude Code, Codex and Antigravity chats each subagent gets a card you can follow live.
- **When an agent needs you.** Approvals, questions and failed commands wait as cards at the top right. ⇧⌘I moves the keys to them, and again opens the Notification Center; Peek next waiting (⇧⌘U) brings up the pane that has waited longest; Bring to the middle shows a waiting agent from another tab over the one you are in.
- **Program status.** Tools that speak OSC 7501 (omp, agent chats) show on their pane whether they are working, waiting, finished or failed, also over ssh.
- **Ask from the prompt.** A shell line that starts with `?` asks omp, which reads Tern's own manual and can hand back a command for the next prompt ([`app/tern-ask/src/lib.rs`](app/tern-ask/src/lib.rs)).
- **Carly.** Tern's assistant, opened by tapping ⌘ twice, runs on your omp. She switches tabs, opens files, starts agents, draws on canvas blocks, keeps Markdown memory, runs scheduled tasks and takes dictation ([`app/tern-carly/src/lib.rs`](app/tern-carly/src/lib.rs)).
- **Send selection to agent** (⌥⌘L) puts selected file or diff lines into an agent's prompt with path and line numbers.
- **Desktop pet.** Clawdi, a cat on the desktop, reacts to typing and tracks your Claude Code and omp sessions ([`app/tern-clawdi/src/lib.rs`](app/tern-clawdi/src/lib.rs)).
- **In progress:** Workplane, a pannable plane with one agent per sheet, is in development builds only ([`docs/src/guide/agents.md`](docs/src/guide/agents.md#workplane)).

### The Tern Surface Protocol

Specification: [`docs/src/protocol/`](docs/src/protocol/index.md). Renderer: [`app/tern-surface`](app/tern-surface/src/lib.rs).

- **Semantic, not cells.** A program sends a document of nodes (`card`, `table`, `stats`, `tabs`, `button`, `chart`, `md`, `el` for HTML elements, …) changed by frames of ops. Tern owns layout, theme and animation; spinners and elapsed timers are clocked by Tern and honor Reduce motion.
- **In-band.** Messages are APC escapes on the pty (`ESC _ tsp;…`), so TSP works over ssh, through the daemon and inside tmux.
- **Graceful fallback.** A terminal that doesn't answer the `hello` query never speaks TSP, and the program keeps its ANSI renderer.
- **Three surface modes**: inline, screen and flow, with `main`, `dock` and `layer` regions.
- **Operations.** Flow control by credits, retention budgets, snapshots and limits ([`docs/src/protocol/operations.md`](docs/src/protocol/operations.md)); program stylesheets and icons ([`docs/src/protocol/theme.md`](docs/src/protocol/theme.md)); live audio ([`docs/src/protocol/live-audio.md`](docs/src/protocol/live-audio.md)).
- **Element vocabulary.** Layout, text and code, data, lists and menus, progress and motion, inputs, overlays, and agent, chat and task kinds ([`docs/src/elements/index.md`](docs/src/elements/index.md)). Styling: [`docs/src/styles/index.md`](docs/src/styles/index.md).
- **Recordings.** `.ompcast` recordings of a pane's exact output (VT and TSP) play in a browser through a WebAssembly build of Tern's pane renderer on WebGPU ([`app/tern-player`](app/tern-player/src/lib.rs)).

### Command lenses

When the shell reports a command (OSC 133;C), a lens may divert its output into a native view that keeps the raw bytes beside it ([`app/tern-lens/src/lib.rs`](app/tern-lens/src/lib.rs), [`docs/src/guides/lenses.md`](docs/src/guides/lenses.md)). Settings › Lenses turns each one on or off.

| Family | Commands read |
| --- | --- |
| git and jj | `git status`, `diff`, `log`, `show`, `blame`, `branch`, `tag`, `stash`, `remote -v`, `reflog`, `shortlog`, `ls-files`, `fetch`/`pull`/`push`/`clone`; `jj status`, `log`, `diff --git` |
| Forges | `gh pr`, `issue`, `run`, `repo` and `release` lists and views |
| Containers and cloud | `docker ps`, `images`, `logs`, `build`, `compose`; `kubectl get`, `describe`, `logs`, `top`; `helm list`, `status`; `terraform plan`, `apply`, `destroy`; `aws`, `gcloud`, `az` JSON |
| Files | `ls`, `eza`, `lsd`, `tree`, `find`, `fd`, `du`, `dust`, `stat`, `file`, `wc`, `which` |
| Viewing | `cat`, `bat`, `head`, `tail`, `tail -f`, `diff -u`, `jq`, `yq`, `gron`, `sqlite3`, `psql`, `mysql`, `duckdb`, `column -t`, `csvlook` |
| Search | `rg`, `grep`, `ag`, `ack`, `git grep` |
| Rust, Go, Swift, C | `cargo build`/`check`/`clippy`/`run`, `cargo test`/`nextest`, `cargo tree`; `go build`, `go test`; `swift build`, `xcodebuild`; `rustc`, `clang`, `gcc` diagnostics; `make`, `ninja`, `just` |
| JavaScript | `npm`, `pnpm`, `yarn` and `bun` installs and package queries; `jest`, `vitest`, `bun test`; `tsc`; `eslint`, `oxlint`, `biome` |
| Python | `pytest`; `ruff check`, `mypy`, `pyright`; `pip`, `uv` |
| System | `ps`, `df`, `env`, `history`, `uptime`, `free`, `lsof -i`, `ss`, `brew`, `cal`, `uname -a` |
| Network | `dig`, `curl`, `wget`, `xh`, `ping`, `traceroute`, `mtr` |
| Docs | `--help`, `man`, `tldr`, `systemctl`, `journalctl` |

73 built-in lenses in all ([`app/tern-lens/locales/messages.toml`](app/tern-lens/locales/messages.toml) lists each one's commands); plugins add their own.

### The terminal core

[`lib/term`](lib/term/src/lib.rs) parses into a kitty-compatible screen model. Each protocol below is handled in that crate.

| Protocol | Notes | Code |
| --- | --- | --- |
| kitty keyboard protocol | Progressive enhancement and legacy fallback; shortcuts match on the US-layout key, so `ctrl+c` works on a Cyrillic layout | [`keys.rs`](lib/term/src/keys.rs) |
| kitty graphics protocol | Images, placements, Unicode placeholders, per-buffer storage quota | [`graphics/`](lib/term/src/graphics/mod.rs) |
| OSC 66 text sizing | kitty's multicell text | [`cell.rs`](lib/term/src/cell.rs) |
| OSC 5113 file transfer | kitty's protocol, with rsync deltas; writes wait for your confirmation | [`transfer/`](lib/term/src/transfer/mod.rs) |
| OSC 72 drag and drop | kitty's protocol, both directions | [`dnd.rs`](lib/term/src/dnd.rs) |
| `kitten ssh` | Answered with extra checks, since any output can make a request | [`kitten.rs`](lib/term/src/kitten.rs) |
| OSC 133, 7 | Prompt and command marks, working directory | [`screen/osc.rs`](lib/term/src/screen/osc.rs) |
| OSC 8 | Hyperlinks; Settings › Terminal › Security › Program links | same |
| OSC 9, 99, 777 | Notifications | [`notify.rs`](lib/term/src/notify.rs) |
| OSC 52, mode 5522 | Clipboard writes; programs never read the clipboard, and 5522 delivers pastes as events | [`clipboard.rs`](lib/term/src/clipboard.rs) |
| OSC 1337 `SetUserVar`, OSC 22 | User variables, pointer shape | [`screen/osc.rs`](lib/term/src/screen/osc.rs) |
| OSC 7501, 7577 | Tern's program status and program resume | same |
| Mode 2026 | Synchronized output | [`screen/modes.rs`](lib/term/src/screen/modes.rs) |
| tmux control mode | `tmux -CC` opens each tmux window as a Tern tab, also over ssh | [`docs/src/guides/tmux.md`](docs/src/guides/tmux.md) |

- **terminfo.** `TERM=xterm-kitty`, with the entry compiled in-process rather than by `tic`, and `XTGETTCAP` answered ([`terminfo.rs`](lib/term/src/terminfo.rs)). `tern ssh` carries the entry to the host.
- **Reflow** on resize, scrollback packing, find in scrollback, prompt jumps, long-output folding.
- **Paste safety.** Settings › Terminal › Pasting asks before pastes with control codes or several lines into a program that would run each.
- **Secure Keyboard Entry** on macOS turns on at password prompts (`sudo`, `ssh`) and shows a lock.
- **Cursor effects.** Block, rounded block, bar or underline cursors, with trails and pulses after popular cursor shaders and Neovide ([changelog 0.4.4](app/tern/CHANGELOG.md)).
- **Grid drawing.** Glyphs pinned to the column grid, 256-color and truecolor exact, rows reshaped only when their runs change ([`lib/termview/src/lib.rs`](lib/termview/src/lib.rs)).

### Shell integration and the native prompt

Guide: [`docs/src/guides/shell.md`](docs/src/guides/shell.md).

| Shell | Integrated | Native prompt |
| --- | --- | --- |
| zsh | Yes | Every preset, or your own powerlevel10k config |
| bash | Yes | Every preset |
| fish | Yes | Every preset |
| PowerShell | Yes | Every preset |
| nushell | Yes | Every preset |
| xonsh | Yes | No |
| cmd | Directory only | No |
| WSL | bash or zsh inside | As bash or zsh |

- Integration loads by itself, after your own startup files.
- **Native prompt.** Tern draws the prompt as a bar that never wraps on resize. Segments (directory, git, tool versions, cloud and Kubernetes contexts, battery, …) are computed by Tern off the UI thread ([`app/tern-prompt/src/lib.rs`](app/tern-prompt/src/lib.rs)). Presets include the powerlevel10k and Starship looks.
- **Native Tab completion** in a popover; the shell still decides what completes.
- **Type before the shell is ready**: early keystrokes reach the shell once it starts.

### Files, the editor and file viewers

Guide: [`docs/src/guide/files.md`](docs/src/guide/files.md).

- **Files pane.** A tree that follows the focused block, with git status, fuzzy filter, manual sort, glimpse cards on click, grid and gallery thumbnails, and remote hosts ([`lib/files`](lib/files/src/lib.rs)).
- **Code editor.** A rope text buffer with change sets, multi-selections and undo rebased over remote edits ([`lib/textbuf`](lib/textbuf/src/lib.rs)); Vim mode ([`lib/vim`](lib/vim/src/lib.rs)); folding, sticky scroll, minimap, rulers, blame, ligatures, relative line numbers, project search and replace.
- **Language servers.** An LSP 3.17 client: completion, go to definition, hover, signature help, inlay hints, diagnostics, rename, code actions and format on save, on the host that owns the file ([`lib/lsp`](lib/lsp/src/lib.rs)).
- **Syntax.** Tree-sitter for structure (17 linked grammars, more downloaded as WebAssembly) and syntect with bat's grammars for highlighting; `.sublime-syntax` files add languages ([`lib/ast`](lib/ast/src/lib.rs), [`lib/highlight`](lib/highlight/src/lib.rs)).
- **AI edits.** ⌘I rewrites a selection from a prompt; edit predictions suggest the next change as ghost text ([changelog 0.9.55](app/tern/CHANGELOG.md)).
- **Markdown** opens as formatted text you edit in place, with Mermaid, math, TikZ, callouts and wikilinks.
- **Structured data** (JSON, JSONC, JSON5, JSON Lines, TOML, YAML, INI, Java properties, dotenv) gets an editable outline whose edits keep comments, key order and formatting; BSON, MessagePack and CBOR open read-only; JSON Schema validation with value pickers; jq-style queries over JSON Lines ([`lib/data`](lib/data/src/lib.rs)).
- **Project files.** `package.json`, `Cargo.toml`, justfiles and GitHub workflows open as forms; lockfiles show what changed, why a package is there and what is locked twice ([`lib/deps`](lib/deps/src/lib.rs)).

| Viewer | Formats | Code |
| --- | --- | --- |
| Images | PNG, JPEG, GIF, WebP, BMP, ICO, TIFF, AVIF, PSD; animated GIF, APNG and WebP; GPU textures (TGA, HDR, DDS, KTX, KTX2, Basis) | [`lib/image`](lib/image/src/lib.rs) |
| PDF | Pure-Rust parsing, decryption, text extraction, annotations and outlines, drawn as retained GPU display lists | [`lib/pdf`](lib/pdf/src/lib.rs), [`lib/pdf-gfx`](lib/pdf-gfx/src/lib.rs) |
| SVG | Parsing (SVGZ too), CSS cascade, filters and blend modes on the GPU | [`lib/svg`](lib/svg/src/lib.rs), [`lib/svg-gfx`](lib/svg-gfx/src/lib.rs) |
| 3D models | OBJ, PLY, VRML97 and X3D (live worlds with animation and navigation), STL, glTF 2.0, FBX, USD, 3DS | [`lib/mesh`](lib/mesh/src/lib.rs), [`lib/model`](lib/model/src/lib.rs) |
| Archives | 26 formats, among them ZIP, tar variants, 7z, RAR4/5, CAB, ISO 9660, DEB, RPM, XAR/PKG, with ZipCrypto, WinZip AES, 7z AES and RAR5 AES decryption and zip-bomb limits | [`lib/archive`](lib/archive/src/lib.rs) |
| Audio | MP3, FLAC, WAV, Ogg Vorbis, AAC, ALAC, AIFF, CAF, Opus, with waveforms | [`lib/av`](lib/av/src/lib.rs) |
| Video | AVFoundation (macOS), Media Foundation (Windows), or a pure-Rust engine for MP4, MKV, WebM and AVI with AV1 and MJPEG | [`lib/av`](lib/av/src/lib.rs) |
| Other | Hex, Word documents, a compare view; flame graphs from pprof, Chrome traces, `.cpuprofile`, speedscope, Firefox profiler and `perf script` | [`lib/editor`](lib/editor/src/lib.rs), [changelog 0.9.52](app/tern/CHANGELOG.md) |

### Git

Guide: [`docs/src/guide/git.md`](docs/src/guide/git.md). Code: [`lib/git`](lib/git/src/lib.rs) runs the `git` executable off the UI thread; [`lib/vcs`](lib/vcs/src/lib.rs) reads repositories in-process with gitoxide.

- A git block shows the commit graph, branches, commit details, diffs and working changes, driven from the keyboard (`j`/`k`, `s`/`u` to stage, `x` to discard lines, `c` to commit).
- An undo journal makes repository changes undoable with ⌘Z.
- **Review changes** walks the working tree, the branch since it left the default branch, its pull request (with `gh`) or any commit. Line comments follow their lines as the file changes and survive restarts; Ask agent and Send comments to agent hand them to the repository's agent.
- **AI help** through omp: Explain with AI on a commit, commit messages from staged changes, and Stage with AI… for a described subset.
- Image diffs have a before/after slider; diffs expand context 20 lines at a time.
- Markdown diffs can be read rendered: one document with removed words, lines and blocks struck through beside the added ones, or both versions side by side ([`app/tern/src/view/git/diff/rendered`](app/tern/src/view/git/diff/rendered/mod.rs)).

### Plugins and SDKs

Book: [`docs/src/concepts/`](docs/src/concepts/architecture.md), [`docs/src/guides/`](docs/src/guides/getting-started.md). Code: [`app/tern-plugins`](app/tern-plugins/src/lib.rs).

- **Luau.** Each plugin half runs in its own sandboxed Luau VM, limited to 256 MiB and interrupted past its time budget. Release builds on macOS, Linux and Windows compile every chunk to native code with Luau's code generator; iOS interprets ([`docs/src/concepts/runtime.md`](docs/src/concepts/runtime.md)).
- **Two halves.** A host half runs where the panes run (the daemon, on a remote host too); a window half runs on each window's UI thread ([`docs/src/concepts/architecture.md`](docs/src/concepts/architecture.md)).
- **What plugins add**: block types, command lenses, commands and key binds, open and link routing, chrome and styling, themes, syntaxes, file icon themes, layouts and workspaces, Carly tools, editor hovers and host hooks ([`docs/src/guides/`](docs/src/guides/commands.md)).
- **Install from GitHub.** `tern plugin install github.com/OWNER/REPO/PATH`; `tern plugin types DIR` writes `tern.d.luau` for luau-lsp.
- **Examples** in [`sdk/plugins/examples`](sdk/plugins/examples): Terraform plans, a review queue, a JSON explorer, long-running commands, directory variables, project workspaces ([`docs/src/examples/`](docs/src/examples/index.md)).
- **SDKs** that speak the Surface Protocol and agree byte for byte on the wire ([`docs/src/protocol/sdks.md`](docs/src/protocol/sdks.md)):

| Language | Package | Source |
| --- | --- | --- |
| Rust | crate `tern-sdk` | [`sdk/rust`](sdk/rust) |
| Python | `tern-sdk` on PyPI | [`sdk/python`](sdk/python) |
| Go | `github.com/stencil-hq/tern/sdk/go/tern` | [`sdk/go/tern`](sdk/go/tern) |
| TypeScript | `@stencil-hq/tern`, with TSX | [`sdk/typescript`](sdk/typescript) |

### The `tern` command line

The session commands take `--json` for machine-readable output. Syntax: [`app/tern/src/daemon/cli.rs`](app/tern/src/daemon/cli.rs); plugin commands: [`docs/src/reference/cli.md`](docs/src/reference/cli.md).

| Area | Commands |
| --- | --- |
| Sessions and blocks | `ls`, `inspect`, `new session`, `new tab`, `split`, `run`, `move`, `pip`, `dock`, `rename`, `focus`, `close`, `kill`, `wait --until exit\|prompt\|idle=MS`, `keep-open` |
| Driving programs | `send BLOCK keys\|text\|paste\|mouse …`, `capture BLOCK [--html\|--ansi] [--scrollback] [--surfaces]`, `process`, `events` |
| Opening things | `open PATH[:LINE[:COL]]`, `db PATH`, `browser JSON`, `browser extension add\|list\|remove`, `-e COMMAND` |
| Agents | `acp`, `ask`, `plain COMMAND` |
| Remote | `remote setup\|serve\|install\|update\|pair\|trust\|doctor\|hosts\|discover\|windows\|attach\|forget`, `ssh`, `upload`, `download`, `copy`, `web serve` |
| Tern itself | `restart`, `reopen`, `quick`, `record`, `docs`, `perf`, `themes import`, `whoami`, `plugin …` |
| Development | `shot`, `serve`, `ctl`, `bundle`, `register` |

Tab completion for `tern` ships for zsh, bash, fish, PowerShell and xonsh, down to block ids, sessions, plugins and hosts ([`app/tern/src/completion.rs`](app/tern/src/completion.rs)).

### Windows, tabs, settings and themes

Guide: [`docs/src/guide/settings.md`](docs/src/guide/settings.md).

- **Five layouts** (Settings › Appearance › Layout): Rail, Float, Tiles (the default), Studio and Dock ([`app/tern/src/settings/layout.rs`](app/tern/src/settings/layout.rs)). Tabs on top or down the side.
- **⌘K palette** over every command, and a widget bar with directory, branch, system meters, AI usage limits, agents, language server and plugin widgets.
- **Quick terminal.** A global hotkey brings a terminal over any app, full-screen ones included (macOS and Windows; `tern quick` on Linux).
- **Settings pages**: General, Agents, Appearance, Terminal, Lenses, Databases, Notebooks, Carly, Keyboard, Git, Plugins, Sessions, Hosts, Advanced. `settings.json` holds only what you changed.
- **Keyboard presets** lay Ghostty's, kitty's, cmux's or tmux's keys over Tern's (Settings › Keyboard › Preset); a modifier double tap can be a shortcut.
- **Themes.** CSS themes in the themes folder can build on another theme; Settings › Appearance › Import theme takes a terminalcolors.com page or a Ghostty or Alacritty scheme; color adjustments for brightness, contrast, saturation and warmth ([`docs/src/guides/themes.md`](docs/src/guides/themes.md)).
- **Terminal backgrounds.** Local images, animated GIFs and silent looping videos behind shell and agent panes. Folder slideshows can mix all three, with adjustable opacity, timing, shuffle and crossfade ([`app/tern/src/view/background.rs`](app/tern/src/view/background.rs)).
- **Fonts.** UI and code fonts, sizes, weight, real bold and italic faces, line height, cell width, and a font picker that shows each installed font in its own face.
- **Rendering.** Settings › Advanced › Rendering picks GPU, integrated GPU or CPU (Windows, Linux) and caps the frame rate at 120, 60 or 30 fps.
- **Built-in manual.** `tern docs` and Search Tern manual… read this book offline ([`app/tern-docs`](app/tern-docs/src/lib.rs)).

### Languages and accessibility

- **43 languages**: English, Arabic, Bulgarian, Bengali, Czech, Danish, German, Greek, Spanish, Estonian, Persian, Finnish, Filipino, French, Hebrew, Hindi, Croatian, Hungarian, Indonesian, Italian, Japanese, Kazakh, Korean, Lithuanian, Malay, Norwegian Bokmål, Dutch, Polish, Portuguese (Brazil and Portugal), Romanian, Russian, Sinhala, Slovak, Serbian, Swedish, Thai, Turkish, Ukrainian, Urdu, Vietnamese and Chinese (Simplified and Traditional). Settings › General › Language switches without a restart. Catalogs live in each crate's `locales/` folder ([`app/tern/locales`](app/tern/locales)) and are compiled into the binary by [`lib/i18n-macros`](lib/i18n-macros/src/lib.rs).
- **Reduce motion.** Settings › Appearance › Reduce motion stills spinners and animations and follows the system by default.
- **Screen readers.** VoiceOver on macOS and Narrator and other UI Automation clients on Windows read Tern's interface; see [Input, IME and accessibility](#input-ime-and-accessibility).
- **Spell checking** in text fields with the platform's checker ([`lib/spelling`](lib/spelling/src/lib.rs)).

### Platform integration

| Platform | Builds | Integration |
| --- | --- | --- |
| macOS 11 and later | Apple silicon, Intel | Full menu bar, menu bar icon, Finder Services "Open in Tern", Secure Keyboard Entry, Tern-drawn traffic lights, a permissions guide, global hotkeys, quick terminal |
| Windows | x86-64, ARM64 | Signed installer and portable ZIP, `tern.com` console launcher so `tern ls` prints where it was typed ([`app/tern-console`](app/tern-console/src/main.rs)), Explorer "Open in Tern" and Open with, Acrylic backdrop blur, Snap Layouts from Tern's own window controls, WSL shells |
| Linux | x86-64, ARM64 | Wayland and X11, fractional scaling, primary selection and middle-click paste, KDE tray, "Open Terminal Here" from KDE, Cinnamon, XFCE and `xdg-terminal-exec` |
| iPhone, iPad | TestFlight | Live Activities and Dynamic Island, push notifications, Apple Pencil, share extension, a key row above the keyboard |
| Android | ARM64, x86-64 (Chromebooks, emulators) | Termux-style extra keys, hardware Ctrl and Alt, Live Updates on Android 16, push notifications |
| Web | WebAssembly, WebGPU | `tern web serve` |

Targets: [`tools/build/package-tern.sh`](tools/build/package-tern.sh); per-platform host details: [`lib/platform/src/lib.rs`](lib/platform/src/lib.rs).

### Updates and security

- **Signed delta updates.** A packaged Tern checks a signed build manifest against Stencil's release key, verifies size and SHA-256, and downloads tree patches of only the changed files (HDiffPatch single-stream patches with zstd) ([`app/tern/src/update.rs`](app/tern/src/update.rs), [`app/tern/src/update/tree.rs`](app/tern/src/update/tree.rs), [`lib/hpatch`](lib/hpatch/src/lib.rs)).
- **Secrets** go to the login keychain, Windows Credential Manager or the Secret Service, with an owner-only file fallback ([`lib/secrets`](lib/secrets/src/lib.rs)).
- **Remote access** is governed by `access.toml`, pinned host keys, SSH-key proofs bound to the TLS exporter and a failed-authentication rate limiter ([`lib/net/src/lib.rs`](lib/net/src/lib.rs)).
- **Plugin trust** and what each half can reach: [`docs/src/concepts/security.md`](docs/src/concepts/security.md).

## StencilKit

StencilKit is the UI stack under Tern: a retained DOM, a CSS engine, layout, text and a GPU renderer, with a runtime that turns a document into a native app on every platform Tern ships. Its crates are workspace members (not published to crates.io) and other apps in the repository use them too: Clawdi ([`app/tern-clawdi`](app/tern-clawdi/src/lib.rs)), the devtools window ([`lib/devtools`](lib/devtools/src/lib.rs)) and the kit gallery ([`lib/kit/examples/gallery.rs`](lib/kit/examples/gallery.rs)).

```text
anim::tick ─▶ style::restyle ─▶ layout::layout ─▶ paint::build ─▶ gfx::Scene
```

### Retained DOM

[`lib/ui`](lib/ui/src/lib.rs)

- A `Document` is a tree of element and text nodes (`html > body > …`) built once with the `ui!` macro and then mutated in place: classes, attributes, inline styles, moves. Each frame redoes only the work dirty flags require.
- Event handlers, timers, size observers and actions register on the document. Stateful components keep typed per-node state.
- `Painted` nodes draw custom content (a terminal grid, a canvas) and report their text to assistive technology.
- Virtualized item lists, `content-visibility`, and CSS scroll anchoring that keeps what you read still while content above it changes ([`lib/ui/src/anchor.rs`](lib/ui/src/anchor.rs)).
- Native views (web pages) take a slot in paint order.
- A steady scroll frame allocates nothing; a test enforces it ([`lib/ui/tests/frame_allocs.rs`](lib/ui/tests/frame_allocs.rs)).

### CSS

[`lib/css`](lib/css/src/lib.rs) parses, [`lib/ui/src/style`](lib/ui/src/style) cascades. The engine knows 349 properties ([`lib/css/src/properties.rs`](lib/css/src/properties.rs)). The plugin-facing subset is documented in [`docs/src/styles/css.md`](docs/src/styles/css.md).

| Area | Supported |
| --- | --- |
| At-rules | `@media`, `@container`, `@layer`, `@scope`, `@starting-style`, `@font-face`, `@keyframes` |
| Nesting | CSS Nesting with `&`, relative selectors and nested `@media` |
| Selectors | `:has()`, `:is()`, `:where()`, `:not()`, `:nth-child()` and the `-of-type` family, `:focus-visible`, `:focus-within`, `:checked`, `:disabled`, `:empty`, `:root`, `:scope`, `:host`, `::before`, `::after`, `::marker`, `::placeholder`, `::selection`, `::spelling-error` |
| Custom properties | `var()`, inheritance, properties and functions registered from Rust ([`lib/ui/tests/registered_property.rs`](lib/ui/tests/registered_property.rs)) |
| Color | CSS Color 4 syntax, `oklab()`, `oklch()`, `hsl()`, `color-mix()`, relative colors (`rgb(from var(--accent) r g b / 10%)`), `light-dark()` with `color-scheme` ([`lib/color`](lib/color/src/lib.rs)) |
| Math and units | `calc()`, `min()`, `max()`, `clamp()`; `rem`, `ch`, `ex`, `cap`, `ic`, `lh`, `rlh`, viewport and logical viewport units |
| Text | `text-box`, `text-wrap: balance`, `line-clamp`, `text-overflow`, `font-variation-settings`, `font-variant-*`, `-webkit-text-stroke`, `text-decoration-skip-ink` |
| Boxes | `corner-shape`, `box-shadow`, `outline`, logical properties, `field-sizing`, `resize`, `zoom`, `accent-color`, `scrollbar-color` |
| Effects | `filter`, `backdrop-filter` (with `glass()`), `mask-*`, `clip-path`, `mix-blend-mode`, gradients including conic and repeating |
| Motion | Transitions, `@keyframes`, `@starting-style`, scroll-driven animations (`animation-timeline`, `scroll-timeline`, `animation-range`, `timeline-scope`) and an `animate()` API ([`lib/ui/src/anim`](lib/ui/src/anim)) |
| Scrolling | `scroll-snap-*`, `overscroll-behavior`, `scroll-behavior`, `overflow-anchor` |
| SVG | Presentation properties: `fill`, `stroke-*`, markers, `paint-order`, `vector-effect` and more |
| App chrome | `app-region` (window dragging) |

Values print back to CSS that parses to an equal value. Not implemented: `@supports`, `@import` in the engine, `aspect-ratio`, grid template areas and named lines, and right-to-left `direction` in layout ([`lib/layout/src/lib.rs`](lib/layout/src/lib.rs)).

### Layout

[`lib/layout`](lib/layout/src/lib.rs), with inline and table layout in [`lib/ui/src/layout`](lib/ui/src/layout).

- Block layout with margin collapsing and CSS 2.1 floats, flex, grid (including `repeat(auto-fill | auto-fit, …)` and `fit-content()` tracks), absolute positioning, inline formatting and tables.
- The algorithms began as Taffy 0.15's and are owned and narrowed here.
- Grid and table behavior is checked against Chrome ([`lib/ui/tests/grid_chrome.rs`](lib/ui/tests/grid_chrome.rs), [`lib/ui/tests/table_chrome.rs`](lib/ui/tests/table_chrome.rs)).

### Text

[`lib/text`](lib/text/src/lib.rs). The pipeline mirrors Chrome on macOS.

- CSS font matching over `@font-face` families, system families and the platform's cascade list.
- Shaping with harfrust (HarfBuzz-compatible) on the same font bytes and variation coordinates.
- UAX #14 line breaking with CSS `white-space`, Blink line-box metrics, and `text-wrap: balance`.
- UAX #9 bidirectional text: right-to-left runs, visual reordering, and carets and selections mapped between logical and visual order.
- Emoji by UTS #51 presentation (VS15, VS16); color glyphs from COLR, CBDT, sbix and SVG tables.
- Private-use glyphs fall back to a registered icon face (Nerd Fonts symbols, [`lib/fonts-symbols`](lib/fonts-symbols/src/lib.rs)) instead of an unrelated font.
- Grapheme, word and line segmentation and cell widths in [`lib/textbuf`](lib/textbuf/src/lib.rs).

| Platform | Font access and rasterization |
| --- | --- |
| macOS | CoreText, with Skia's `SkScalerContext_Mac` setup per `-webkit-font-smoothing` |
| Windows | DirectWrite, with light vertical hinting for small TrueType text that lacks hints, and Chrome's mask gamma (the ClearType Text Tuner's when set) |
| Linux, Android, web | Pure Rust: fontconfig and XDG font directories, skrifa outlines filled by tiny-skia |

### GPU renderer

[`lib/gfx`](lib/gfx/src/lib.rs) draws through its own GPU layer on the system's API.

| Platform | API |
| --- | --- |
| macOS, iOS | Metal |
| Windows | Direct3D 11 (feature level 11_0); Vulkan, then OpenGL, where Direct3D 11 lists no adapter |
| Linux, Android | Vulkan or OpenGL (4.3, or OpenGL ES 3.1), whichever the adapter draws better with |
| Web | WebGPU |

- A scene is a display list in CSS px replayed at the device scale; color math happens on sRGB-encoded premultiplied values, the way browsers blend.
- Paths keep their Bézier outlines and evaluate coverage at the final device scale.
- Hardware adapters beat software ones (llvmpipe, lavapipe, WARP); a software adapter draws only when nothing else does. `STENCIL_GPU_API` picks the API outright.
- On Linux, Intel integrated GPUs draw with GL by default: Mesa's Vulkan driver took 100–250 ms of GPU time per frame on a Gen9 Iris Plus 655 where GL took 3 ms.
- On macOS an `IOSurface` from another engine (video, a web page) is drawn without a copy.
- Apps register filters, paints and, with `custom-gpu`, offscreen render nodes such as the 3D model view, without patching the renderer.
- [`lib/shader-bench`](lib/shader-bench/src/main.rs) times shader cases on the local GPU and compares two checkouts.

### Effects, glass and motion

- **Liquid glass.** `filter: glass()` draws a slab over the backdrop in one pass per region: a face that keeps labels legible, a lens band along the edge and a bead of light. Its frost levels are fitted to device captures of iOS glass; the code says it is a reconstruction, not Apple's shader ([`lib/gfx/src/glass.rs`](lib/gfx/src/glass.rs)).
- **Native effects** registered from [`lib/effects`](lib/effects/src/lib.rs): procedural paints (`mesh-gradient()`, `perimeter-gradient()`, `color-field()`), filters (`ripple()`, `variable-blur()`, `snapshot-warp()`, `dissolve()`, `color-matrix()`), analytic shape unions, snapshot transitions and retained glyph motion. Tern registers `retro()` (an 8-bit screen) and `crt()` (a CRT tube) on top ([`docs/src/styles/css.md`](docs/src/styles/css.md)).
- **Motion.** Analytic springs with duration and bounce presets, interruptible follow, shape-correct FLIP, momentum and rubber-banding ([`lib/kit/src/motion.rs`](lib/kit/src/motion.rs)).

### Widgets and the Geist Glass theme

- [`lib/kit`](lib/kit/src/lib.rs): buttons, fields, text areas, checkboxes, switches, sliders, selects, segmented controls, menus and menu bars, popovers, dialogs, toasts, banners, tooltips, tables, trees, list boxes, tabs, breadcrumbs, pagers, split panes, a command palette, a composer, a JSON tree, a color picker, a font picker, an embedded browser view and more, all styled by theme tokens.
- [`lib/theme-geist`](lib/theme-geist/src/lib.rs): Geist Glass, the theme as data: `@font-face` fonts, design tokens, skins and media-query overrides, light and dark.
- Icons: [`lib/icons`](lib/icons/src/lib.rs), mostly Lucide, generated into a typed enum at build time; file-type icons after VS Code's Material icons.

### Input, IME and accessibility

- **Input.** Mouse, trackpad phases and gestures (pinch, rotate, smart magnify, swipe, Force Touch), pen pressure and tilt, touch, and HTML5 drag and drop in and out of windows ([`lib/window/src/lib.rs`](lib/window/src/lib.rs), [`lib/input`](lib/input/src/lib.rs)).
- **Text input.** Every text view is an edit context that receives typing, IME composition, platform editing commands and pastes ([`lib/code/src/lib.rs`](lib/code/src/lib.rs)).

| Platform | IME | Screen reader |
| --- | --- | --- |
| macOS | `NSTextInputClient` | VoiceOver, through an incremental NSAccessibility tree ([`mac/a11y.rs`](lib/platform/src/mac/a11y.rs)) |
| Windows | IMM32, composition drawn inline | Narrator and UI Automation clients through AccessKit |
| Linux | `zwp_text_input_v3` on Wayland, XIM on X11 (IBus, Fcitx, uim, kime) | Not yet (no AT-SPI) |
| iOS | `UITextInput` | Not yet |
| Android | The Java input connection | Not yet |
| Web | Browser input | ARIA mirror of the tree over the canvas ([`web/a11y.rs`](lib/platform/src/web/a11y.rs)) |

The accessibility tree is built the way a browser maps HTML and WAI-ARIA, updated incrementally ([`lib/ui/src/a11y`](lib/ui/src/a11y)).

### The app runtime and system integration

[`lib/window`](lib/window/src/lib.rs) (system integration: [`system`](lib/window/src/system.rs)), [`lib/platform`](lib/platform/src/lib.rs)

- An app is a document plus an `App` impl; `#[app]` on its boot function emits `main`, and on wasm32 an exported `mount` for a `<canvas>`.
- Native menus (menu bar, context, Dock, tray), dialogs, notifications, clipboard flavors, Dock and taskbar badges and progress, recent documents, global shortcuts, power assertions, accent color, share sheets, URL-scheme and file-type registration, privacy permissions and sounds, through one API modeled on Electron's `dialog`, `shell`, `Notification`, `globalShortcut` and `powerSaveBlocker`.
- Window chrome: system title bars, integrated traffic lights, client-drawn controls, frameless, vibrancy, bare click-through windows on every Space.
- Secure storage modeled on Electron's `safeStorage` ([`lib/secrets`](lib/secrets/src/lib.rs)); spell checking with `NSSpellChecker` and `ISpellChecker` ([`lib/spelling`](lib/spelling/src/lib.rs)).
- Every thread the workspace starts names its quality-of-service class, which macOS schedules by ([`lib/thread`](lib/thread/src/lib.rs)).

### Developer tools

⌥⌘I or F12 opens Chrome-style devtools for a StencilKit app that registers the `Devtools` extension (Tern does). The devtools window is itself a StencilKit document, and on desktop its front end runs in its own process ([`lib/devtools/src/lib.rs`](lib/devtools/src/lib.rs)).

| Panel | Does |
| --- | --- |
| Elements | DOM tree, picker, layout overlays, listeners; edit attributes, text and classes |
| Styles / Computed | Matched rules in cascade order, box model, forced states; edit declarations |
| Console | The app's log and a Luau REPL with `$0`, `$()`, `$$()` |
| Sources | Every stylesheet, applied live and saved to disk |
| Performance | Frame timings by phase and Perfetto traces |
| Memory, Layers, Accessibility, Audits | Counts and detached subtrees, compositing layers, the accessibility tree, contrast and performance issues |
| Recorder | Interactions recorded as scenario steps |
| Animations, Rendering, Device | Pause and seek animations, paint flashing, emulated media features, viewport and touch emulation |

### The headless harness

[`lib/harness`](lib/harness/src/lib.rs). Commands: [`docs/src/scripts/harness.md`](docs/src/scripts/harness.md), [`docs/src/scripts/control.md`](docs/src/scripts/control.md).

- **`shot`** runs an app offscreen on a virtual clock and renders scenario scripts to PNGs, each with a layout JSON beside it. Tern has 1,093 scenarios in [`app/tern/goldens`](app/tern/goldens) (`just tern-shots`).
- **`serve`** keeps a headless session open for commands; **`ctl`** sends one line to it or to a live window started with `--control`, and gets one JSON line back.
- **Scenario commands** cover pointer, keys, touch, gestures, IME, drag and drop, menus, dialogs, notifications, push tokens, Live Activity answers, system events, accessibility actions and web view reports, answered deterministically.
- **Time control**: `wait`, `freeze-anims`, `thaw` and `motion-at MS` to capture any frame of an animation.
- **Video**: `record start NAME [fps N] [speed X]` films a document to MP4 (needs ffmpeg).
- **Inspection**: `dump`, `tree`, `pick`, `state`, `stats`, `layers`, `a11y`, `menus`, `system`, `perf`; `audit` checks goldens' accessibility.
- **Live CSS reload**: `css reload` reads every sheet's file again and swaps in those that changed, in a running app.
- Deterministic by design: hash maps iterate in a fixed order ([`lib/hash`](lib/hash/src/lib.rs)), the wall clock can be pinned ([`lib/time`](lib/time/src/lib.rs)), and spelling, screen sharing and dialogs have deterministic headless stand-ins.

### Tracing and profiling

[`lib/trace`](lib/trace/src/lib.rs)

- Every process writes a log file; `STENCIL_TRACE` at launch or `trace start` / `trace stop` over the control protocol writes a Chrome trace for [ui.perfetto.dev](https://ui.perfetto.dev).
- Spans cover style, layout, paint, hit testing, animation, accessibility, the PTY read and parse path and shaping.
- `STENCIL_PERF` prints frame timing; Tern's background profiling (Settings › Advanced, off by default) feeds `tern perf`, and can send a digest to your own endpoint every 12 hours.
- Panics leave a bounded crash report; Tern also reports freezes on desktop.

### Web and mobile

- **Web.** The same app boots in a browser through `#[app]`'s `mount`, drawing with WebGPU on a canvas ([`lib/window`](lib/window/src/lib.rs), [`app/tern-web`](app/tern-web/src/lib.rs)). Syntax highlighting runs in bounded animation-frame slices there.
- **iOS.** A `UIApplicationMain` host with a `CAMetalLayer` view, Apple Pencil (predicted touches, hover, double tap, squeeze), `UITextInput` and a key row above the software keyboard.
- **Android.** An activity host drawing with Vulkan or OpenGL ES, with IME, haptics, camera, sharing and push ([`lib/platform/src/android`](lib/platform/src/android)).
- Build recipes: `just tern-ios`, `just tern-android`, `just tern-web` ([`justfile`](justfile)).

## Written for this project

Much of what Tern shows is drawn by code in this repository rather than by a bundled library or a web view.

| Component | What it is | Code |
| --- | --- | --- |
| TeX math | A hand-written parser and TeX layout driven by the OpenType `MATH` table of Latin Modern Math | [`lib/tex`](lib/tex/src/lib.rs) |
| TikZ | Interprets `tikzpicture`s into SVG, labels typeset by the TeX crate | [`lib/tikz`](lib/tikz/src/lib.rs) |
| Markdown | CommonMark and GFM with two hand-written state machines, no regular expressions | [`lib/markdown`](lib/markdown/src/lib.rs) |
| PDF | A pure-Rust engine modeled on PDF.js | [`lib/pdf`](lib/pdf/src/lib.rs) |
| SVG | XML parsing, CSS cascade, geometry and filters | [`lib/svg`](lib/svg/src/lib.rs) |
| XML | A read-only XML 1.0 tree that never opens external resources | [`lib/xml`](lib/xml/src/lib.rs) |
| Diff | jsdiff-compatible Myers diff, matching jsdiff v9's hunks | [`lib/diff`](lib/diff/src/lib.rs) |
| Archives | 26 archive and compression formats, pure Rust, wasm-clean | [`lib/archive`](lib/archive/src/lib.rs) |
| SSH keys | OpenSSH keys, `authorized_keys`, SSHSIG signatures | [`lib/sshkey`](lib/sshkey/src/lib.rs) |
| Notebook kernel | A stdlib-only Python kernel with IPython syntax, magics and rich display | [`lib/notebook`](lib/notebook/src/lib.rs) |
| Data files | Lossless trees for JSON, TOML, YAML and more, edited by minimal splices | [`lib/data`](lib/data/src/lib.rs) |
| Text buffer | A persistent B-tree rope with OT sequencing | [`lib/textbuf`](lib/textbuf/src/lib.rs) |
| Delta patches | HDiffPatch-compatible patch generation and application | [`lib/hpatch`](lib/hpatch/src/lib.rs) |
| Color | Typed color spaces from sRGB to Display P3, Lab, LCH, Oklab and Oklch | [`lib/color`](lib/color/src/lib.rs) |

Built on maintained libraries, with the integration here: Mermaid layout by merman, patched in [`vendor/merman-render`](vendor/merman-render) ([`lib/diagram`](lib/diagram/src/lib.rs)); image decoding by png, zune-jpeg, gif, image-webp and rav1d ([`lib/image`](lib/image/src/lib.rs)); git through the `git` executable and gitoxide; syntax through syntect and tree-sitter.

## Testing and oracles

- **Chrome as an oracle.** [`tools/oracle/chrome/gen.ts`](tools/oracle/chrome/gen.ts) measures fixtures in headless Chrome over the DevTools protocol and records the boxes and script output that the Rust tests in [`lib/ui/tests`](lib/ui/tests) assert against.
- **Rendering references.** [`tools/oracle/native`](tools/oracle/native) holds Chrome and WebKit reference captures for paint, filters, CSS and text geometry.
- **Markdown oracle.** [`tools/oracle/markdown/gen.ts`](tools/oracle/markdown/gen.ts) records a reference renderer's HTML for [`lib/markdown/tests`](lib/markdown/tests).
- **Goldens.** Scenario shots for Tern, the devtools, Clawdi and the canvas, with an accessibility audit.
- **Fuzzing** for the patch decoder (`just fuzz-hpatch-rust`) and for editing Markdown in a headless Tern (`just tern-md-fuzz`), which minimizes every panic, hang or crash to a replayable scenario.
- `just ci` runs formatting, clippy for macOS and Windows, and the tests; [`AGENTS.md`](AGENTS.md) describes the workflow.

## Performance

[`bench/perf/README.md`](bench/perf/README.md) compares StencilKit, Electron, GPUI and Rune rendering the same pages.

With vsync off, StencilKit had the lowest median CPU time per frame in all five animated cases on both machines. It had the highest median throughput in all five on Linux (RTX 5070) and four on macOS (M4 Max). Electron and GPUI scrolled the virtualized list faster on macOS. Rune launched fastest on both machines and used the least memory on Linux.

The [results](bench/perf/README.md#results) combine the full comparison with later StencilKit measurements for virtual scrolling, text reflow and grid updates. The Mac was under heavier load during those later runs.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="bench/perf/results/charts/cpu-dark.svg">
  <img alt="CPU time per frame and frames per second with vsync off in five animated cases for StencilKit, Electron, GPUI and Rune" src="bench/perf/results/charts/cpu-light.svg">
</picture>

The repository also carries the benchmarks Tern is measured with:

| Benchmark | Measures | Run |
| --- | --- | --- |
| [`tools/tern/vt-bench.ts`](tools/tern/vt-bench.ts) | Terminal throughput against Ghostty over identical inputs (32 MiB, 120×80, 200,000 rows of scrollback by default) | `just tern-vt-bench` |
| [`tools/tern/window-bench.ts`](tools/tern/window-bench.ts) | CPU and GPU time of Tern and Ghostty windows streaming output or running omp | `just tern-window-bench` |
| [`tools/tern/launch-bench.ts`](tools/tern/launch-bench.ts) | Launch to first interactive frame; fails when p95 exceeds 250 ms | `bun tools/tern/launch-bench.ts` |
| [`tools/tern/omp-bench.ts`](tools/tern/omp-bench.ts) | Frame times while real omp sessions stream, scroll and switch tabs on a seeded walk | `just tern-omp-bench` |
| [`lib/ui/examples/pipeline_bench.rs`](lib/ui/examples/pipeline_bench.rs) | Restyle, layout, paint and scene build per frame | `cargo run --release -p stencil-ui --example pipeline_bench` |
| [`lib/shader-bench`](lib/shader-bench/src/main.rs) | Shader cases on the local GPU | `lib/shader-bench/sb` |
