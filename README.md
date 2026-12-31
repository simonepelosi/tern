<p align="center">
  <img src="https://stencil.so/og/tern.jpg" alt="Tern: a neoterminal for the Electron-weary. A Tern window shows omp drawing a Mermaid diagram, a diff, typeset math and a web page.">
</p>

<p align="center">
  <strong>A Rust native workspace that will go anywhere you do.</strong>
  <strong><a href="https://stencil.so/tern">stencil.so/tern</a></strong>
</p>

<p align="center">
  <a href="https://build.stencil.so/tern"><img src="https://img.shields.io/badge/download-build.stencil.so-34E4C9?style=flat&colorA=222222" alt="Download"></a>
  <a href="https://docs.stencil.so/tern/"><img src="https://img.shields.io/badge/docs-docs.stencil.so-8F9BFF?style=flat&colorA=222222" alt="Docs"></a>
  <a href="app/tern/CHANGELOG.md"><img src="https://img.shields.io/badge/changelog-keep-E05735?style=flat&colorA=222222" alt="Changelog"></a>
  <a href="https://github.com/stencil-hq/tern/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/stencil-hq/tern/ci.yml?branch=main&style=flat&colorA=222222" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/stencil-hq/tern?style=flat&colorA=222222&colorB=58A6FF" alt="License"></a>
  <a href="https://www.rust-lang.org"><img src="https://img.shields.io/badge/Rust-DEA584?style=flat&colorA=222222&logo=rust&logoColor=white" alt="Rust"></a>
  <a href="https://discord.gg/xKRYqhyHZ4"><img src="https://img.shields.io/badge/Discord-5865F2?style=flat&colorA=222222&logo=discord&logoColor=white" alt="Discord"></a>
</p>

<p align="center">
  Built by <a href="https://stencil.so">Stencil Labs</a>, the team behind <a href="https://omp.sh">omp</a>
</p>

A neoterminal for the Electron-weary. Tern is a multiplexing terminal on Stencil's own native UI stack — a retained DOM, a CSS engine, text shaping and a GPU renderer, all in Rust — with no web view or bundled Chromium behind the interface. Sessions outlive the window, follow you to every screen, and keep the apps you ⌘-Tab to beside your shell.

**7** platforms · **13** built-in blocks · **73** command lenses · **5** GPU backends · **4** SDKs · **43** languages.

## Install

**macOS · Linux**

```sh
curl -fsSL https://stencil.so/tern.sh | sh
```

**Windows** (PowerShell)

```powershell
irm https://stencil.so/tern.ps1 | iex
```

The installers ([`install.sh`](install.sh), [`install.ps1`](install.ps1)) check each download against the release's signed manifest, and Tern then keeps itself up to date. Installers and archives for every platform, phones included, are on [build.stencil.so/tern](https://build.stencil.so/tern); [Getting Started](https://docs.stencil.so/tern/guide/getting-started.html) covers installing and the first launch.

With Nix, on Linux and Apple silicon macOS, `nix profile install github:stencil-hq/tern/v<version>` compiles a release on your machine; [Getting Started](https://docs.stencil.so/tern/guide/getting-started.html#nix) has the flake input.

Tern's official desktop sources are [stencil.so/tern](https://stencil.so/tern), [build.stencil.so/tern](https://build.stencil.so/tern) and [github.com/stencil-hq/tern](https://github.com/stencil-hq/tern). The app at tern.build is an unrelated project that also installs a `Tern.app` and a `tern` command. Stencil's macOS builds are signed with an Apple Developer ID and notarized, so you never need **Open Anyway** to run them; if macOS warns about malware, [check your copy](https://docs.stencil.so/tern/guide/getting-started.html#check-your-copy).

| Platform | Builds |
| --- | --- |
| macOS | Apple silicon and Intel |
| Windows | x86-64 and ARM64 |
| Linux | x86-64 and ARM64; Wayland and X11 |
| iPhone, iPad, Android | Apps that drive your computer's sessions |
| Browser | WebAssembly and WebGPU, served by `tern web serve` |

## Your shell, with the _workspace wired in_.

### 01 · Quit it. Reboot it. _You never lose work._

Panes run in a per-user session daemon, not in the window. Close the window, quit Tern or reboot, and every pane comes back in its directory over its saved screen and scrollback, with omp picking up mid-conversation. On macOS and Linux the daemon upgrades in place without ending a shell. `tern remote serve` does the same for a server, over QUIC.

### 02 · Desktop, phone, browser tab. _One session, exactly the same._

macOS, Windows and Linux windows, the iPhone, iPad and Android apps and a browser tab attach to the same session: type on one, the others follow. `tern remote setup user@host` installs Tern on a server over your own ssh, never with `sudo`. Connections run over QUIC, through Stencil's relay until a direct path answers, and hosts prove themselves with post-quantum keys.

### 03 · Diagrams, math, web pages. _Faster than a TUI draws text._

Mermaid, TeX math, diffs and live pages, without the web stack's baggage: programs describe their UI over the Tern Surface Protocol, locally or over ssh, and Tern lays it out, themes it and draws it natively. Outside Tern the same program prints plain text. With shell integration, 73 command lenses turn the output of `git`, `cargo`, `docker`, `kubectl`, `terraform plan` and the rest into tables, trees and badges, with the raw output one click away. Underneath is a kitty-compatible core: `TERM=xterm-kitty`, the kitty keyboard and graphics protocols, and tmux control mode.

### 04 · Open anything. _Never leave the terminal._

Markdown edits like a document, with Mermaid, math, callouts and wikilinks. Code opens in an editor with language servers, Vim mode and git changes in the gutter. Images, PDFs, 3D models, media and archives preview beside the shell, and the Files pane follows the focused block on local and remote hosts alike.

### 05 · Every app you ⌘-Tab to, _a block beside your shell._

A git client, a browser, Jupyter notebooks, a SQLite and data-file browser, a kanban board over your `TODO.md`, an infinite canvas, a task manager and screen sharing. Agent chats too: omp drawn natively, and Claude Code, Codex, Copilot, Antigravity or any ACP agent in Tern's own chat. Each block is native, a ⌘K away, and splits, tabs, floats and parks like any pane.

### 06 · If you can click it, _you can script it._

`tern split`, `tern run` and `tern capture` drive the daemon, and every window follows live. Luau plugins add blocks, lenses, commands, key binds, styles and themes in a sandboxed VM, and the [SDK](#plugin-sdk) lets any program in a pane draw native UI from Rust, Python, Go or TypeScript.

### 07 · Terminal and UI benchmarks

In the [terminal engine benchmark](tools/tern/vt-bench.ts), with no window open, Tern had higher throughput than Ghostty on six of eight input streams and used less peak memory on all eight. Ghostty used less total CPU time on six.

![Terminal engine benchmark: Tern and Ghostty throughput, total CPU time, and peak memory across eight input streams](https://cdn.stencil.so/tern/benchmarks/terminal-engine-2026-12-20.png)

In the [UI benchmark](bench/perf/README.md#results), StencilKit used the least CPU time per frame in all five workloads on both Linux and macOS, with vsync off.

![CPU time per frame for StencilKit, Electron, GPUI, and Rune across five workloads on Linux and macOS](https://cdn.stencil.so/tern/benchmarks/cpu-per-frame-2026-12-19.png)

### 08 · Five layouts, every omp theme. _Your prompt, drawn natively._

Rail, Float, Tiles, Studio or Dock: pick the layout that fits how you work. Tern wears your omp theme, imports Ghostty, Alacritty and terminalcolors.com schemes, and draws your powerlevel10k prompt as a native bar that never wraps on resize. The interface speaks 43 languages, switched without a restart.

Every feature, with a pointer to its code, is in [FEATURES.md](FEATURES.md); release notes are in the [changelog](app/tern/CHANGELOG.md).

## Plugin SDK

[`sdk/`](sdk) holds Tern's SDK: libraries that let a program in a pane draw native UI over the Tern Surface Protocol, for Rust (`tern-sdk` on crates.io), Python (`tern-sdk` on PyPI), Go (`github.com/stencil-hq/tern/sdk/go/tern`) and TypeScript, plus example Luau plugins in [`sdk/plugins/examples`](sdk/plugins/examples), which type-check against the plugin API's types (`app/tern-plugins/types/tern.d.luau`). Plugins install straight from this repository:

```sh
tern plugin install github.com/stencil-hq/tern/sdk/plugins/examples/jsonx
```

## Documentation

The user guide and the plugin SDK book are published at [docs.stencil.so/tern](https://docs.stencil.so/tern/) and built into Tern itself. The source is [`docs/src`](docs/src). To read it locally with live reload (needs [mdBook](https://rust-lang.github.io/mdBook/)):

```sh
just tern-sdk-docs
```

`just tern-sdk-site` builds the published site into `target/tern-sdk-site`.

## Building from source

You need [rustup](https://rustup.rs) and [just](https://github.com/casey/just) (or enter the Nix dev shell with `nix develop`). The pinned nightly toolchain in `rust-toolchain.toml` installs itself on the first build.

```sh
just tern     # build and run Tern (release) with one tab in the current directory
```

Test fixtures, reference images and the docs' figures aren't stored in Git: `just assets` (Python 3.11 or later) fetches them from cdn.stencil.so, and the recipes that need them (tests, clippy, scenario shots, the docs) run it first. `just` alone lists every recipe. Some you will want:

```sh
just tern ~/src            # open Tern with one tab in ~/src
just tern-install          # macOS: build, sign and install /Applications/Tern.app
just check                 # typecheck the workspace
just test                  # every Rust test (cargo-nextest) and doctest
just lint                  # rustfmt check and clippy
just tern-shots            # render Tern's headless scenarios to target/shots/tern/
```

Mobile builds: `just tern-ios`, `just tern-android`; the browser client: `just tern-web`. Linux builds need the Vulkan, Wayland and xkbcommon libraries; `tools/linux/Dockerfile` lists a full environment and `just linux-verify` builds and checks Tern in it.

## Repository layout

```
lib/       the native stack Tern runs on: reusable crates that never depend on app/
app/       Tern's own crates: the app, its CLI, web and tray clients, plugins, agents
sdk/       the Tern SDK: Surface Protocol libraries and example plugins
docs/      Tern's user guide and plugin SDK book (mdBook)
bench/     benchmarks: perf (StencilKit vs Electron, GPUI, Rune), friend (agent tokens); a Cargo workspace of their own
tools/     build, packaging, release and test-oracle scripts
vendor/    patched third-party crates
```

Main crates:

| Crate | Path | What it is |
| --- | --- | --- |
| `tern` | `app/tern` | Tern: windows, the session daemon, blocks, settings, the `tern` CLI |
| `stencil-term` | `lib/term` | The terminal core: PTY, VT parsing into a kitty-compatible screen model |
| `stencil-termview` | `lib/termview` | Terminal grids drawn as retained UI |
| `tern-surface` | `app/tern-surface` | The Tern Surface Protocol, rendered natively |
| `tern-plugins` | `app/tern-plugins` | Luau plugins: packages, VMs and the `tern` API |
| `stencil-ui` | `lib/ui` | Retained UI toolkit: document tree, CSS cascade, layout, paint, events, animation |
| `stencil-layout`, `stencil-css`, `stencil-text` | `lib/layout`, `lib/css`, `lib/text` | Box layout (block, flex, grid); CSS; font matching, shaping and line breaking |
| `stencil-gfx` | `lib/gfx` | GPU renderer and compositor on Metal, Direct3D 11, Vulkan, OpenGL and WebGPU |
| `stencil-window`, `stencil-platform` | `lib/window`, `lib/platform` | App runtime and window hosts for every platform |
| `stencil-harness` | `lib/harness` | Headless sessions, scenario scripts and the control protocol behind `tern shot` / `serve` / `ctl` |
| `stencil-kit`, `stencil-theme-geist` | `lib/kit`, `lib/theme-geist` | Widgets and motion; the Geist Glass theme |
| `stencil-git`, `stencil-vcs` | `lib/git`, `lib/vcs` | The git client behind git blocks; in-process gitoxide reads |
| `stencil-textbuf`, `stencil-code`, `stencil-editor` | `lib/textbuf`, `lib/code`, `lib/editor` | Rope text buffer; the code view; file views |

## Contributing

- Read [AGENTS.md](AGENTS.md): conventions (hard tabs, `thiserror`, `parking_lot`, `flume`, `jiff`, threads through `stencil-thread`, logging through `tracing`), the test and scenario workflow, and how to inspect the running app.
- Before sending a change, run `just ci` (formatting, clippy for macOS and Windows, tests); for UI changes, render the affected scenarios with `just tern-shots`.
- User-visible changes get an entry under `## Unreleased` in [`app/tern/CHANGELOG.md`](app/tern/CHANGELOG.md), written for people using Tern.
- Report bugs and send pull requests at [github.com/stencil-hq/tern](https://github.com/stencil-hq/tern).

## License

Tern is released under the [MIT License](LICENSE). The software, fonts, icons, grammars and ported code of others that Tern includes keep their own licenses, noted beside them. [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt) gathers all their notices and license texts, with the Rust crates Tern builds from and what the Windows and Android packages carry; every package ships it beside `LICENSE`. Maintain it when dependencies or notices change.
