# ui-bench spec

The contract four implementations of the same pages follow, so the harness can measure StencilKit (this repo's UI stack), Electron, GPUI and Rune on equal work. The executable half of the contract is `shared/`: `data.js` generates every string and every per-frame state (`data.rs` is its byte-identical Rust port; the harness checks each app's checksum against `data.js`), and `bench.css` is the one stylesheet.

## Layout

```
bench/perf/
  SPEC.md            this file
  README.md          methodology and results
  bench.ts           harness (Linux, macOS): spawns the apps, samples them, writes results/
  shared/            data.js, data.rs, bench.css
  stencil/           package `ui-bench` (binary `ui-bench-stencil`), the member of bench/'s workspace
  electron/          plain Electron app, no framework, no bundler
  gpui/              package `ui-bench-gpui` with its own `[workspace]` (own Cargo.lock and target/)
  rune/              package `ui-bench-rune` with its own `[workspace]` (own Cargo.lock and target/)
  results/           harness output (JSON + Markdown)
```

## Rules for equivalence

1. Same pixels: window content 1280×800 logical px at device scale 1 (on macOS the main display's), the markup below, `bench.css`, Geist (`lib/theme-geist/fonts/GeistVariable.ttf`, `GeistItalicVariable.ttf`). No title bar or menus inside the content.
2. Same work per frame: frame `k`'s state comes only from `data.*` (`listScroll(k)`, `textWidth(k)`, `gridStep(state, k)`, `animPose(i, k)`). Every animated case runs exactly `FRAMES[case]` frames however fast the app is: a slow app takes longer, it never skips states.
3. Best foot forward: each app may use its framework's performance idioms (Electron: vanilla DOM, `transform`, `will-change`, row recycling; GPUI: `uniform_list`, `cached` views; StencilKit: typed styles, virtual containers; Rune: `Live` bindings, `virtual_rows`) when they leave the pixels unchanged. No caching of rendered output across frames beyond what the framework itself does. Note every idiom used in the implementation's README.
4. `list` keeps all 10,000 rows in the tree (no virtualization by any means). `list-idiomatic` keeps the same data and scroll extent but mounts only a window of rows (Electron: recycled DOM rows; GPUI: `uniform_list`; StencilKit: a virtual container with row rebinding; Rune: `virtual_rows`). Its `ready` checksum covers all 10,000 rows, not just the mounted window.
5. Release builds only: `cargo build --release` (for StencilKit, `bench/`'s `[profile.release]`, the root workspace's mirrored; GPUI's and Rune's own release profiles with `opt-level = 3`, `lto = "thin"`, `codegen-units = 16` to match), Electron without DevTools, `NODE_ENV=production`.
6. Two pacings. By default each framework paces as it normally does (vsync / display refresh). `--unthrottled` turns vsync and frame caps off in all four: each app starts its next frame as soon as the last one is submitted, so frames per second measure throughput. The published numbers come from `--unthrottled` runs; the two kinds are never mixed in one table.

## Command line

```
<app> --case <startup|list|list-idiomatic|text|grid|anim> [--frames N] [--idle-ms MS] [--unthrottled] [--shot PATH]
```

- `--frames N` overrides `FRAMES[case]` (smoke tests); `--idle-ms` is `startup`'s idle time after the first frame (default 3000).
- `--unthrottled`: vsync and frame caps off; every frame is still drawn in full. Electron: `--disable-frame-rate-limit --disable-gpu-vsync`. StencilKit: `RenderOptions { vsync: false, paced: false }`, which the app runtime turns into unpaced frames on macOS and X11. GPUI has no such mode: `gpui/unthrottle.patch` adds one behind `GPUI_UNTHROTTLED=1` (see `gpui/README.md`). Rune: `App::vsync(false)`, and each frame's hook asks for the next frame through `AppHandle::wake` instead of waiting for the refresh. On macOS `rune/unthrottle.patch` also drops the display-link gate and renders offscreen behind `RUNE_UNTHROTTLED=1` (see `rune/README.md`).
- `--shot PATH` (optional): write a PNG of frame 0 (`startup`: the page) through the framework's own capture path, if it has one, and exit.
- Electron: `electron <dir> --case …` (extra Chromium switches belong in `main.js`, not the harness).
- Window title `ui-bench <framework> <case>`, content 1280×800 at (0, 0), not resizable.
- Scale is forced to 1 where the framework reads DPI (Electron `--force-device-scale-factor=1`, not on macOS, GPUI `GPUI_X11_SCALE_FACTOR=1`, Rune `WINIT_X11_SCALE_FACTOR=1`, StencilKit's equivalent). On macOS the display decides (see "macOS").

## Protocol

JSON Lines on stdout, one object per line, flushed at each newline (logs go to stderr; the harness ignores stdout lines that are not these events). The harness timestamps each line when it reads it, so apps print no clocks except `done`'s own frame timings.

| Event | When | Fields |
| --- | --- | --- |
| `{"ev":"ready","case":…,"checksum":…,"nodes":N}` | content built, before its first frame | `checksum`: `checksum(case)` from the data module; `nodes`: elements/views created (informational) |
| `{"ev":"first_frame","scale":S,"width":W,"height":H}` | the first frame showing the case's content was presented (or submitted for presentation, if that is the latest observable point; say which in the README) | measured from the live window: `scale` its device pixel ratio, `width`/`height` its content size in logical px (expected `1`, on macOS the main display's scale, then `1280`, `800`) |
| `{"ev":"start"}` | animated cases: in the frame callback that applies frame 0 | |
| `{"ev":"done","frames":N,"wall_ms":…,"intervals_ms":[…],"final":…}` | animated cases: in the callback after the one that applied frame N-1; `startup`: after `--idle-ms` | `wall_ms`: from frame 0's callback to this one; `intervals_ms`: the N gaps between consecutive callbacks; `final`: grid only, `gridFinalChecksum(N)` recomputed from the app's own state |

Frame callback: the framework's once-per-produced-frame hook (Electron `requestAnimationFrame`; GPUI `Window::request_animation_frame` / `on_next_frame`; StencilKit's per-frame animation hook; Rune `AppSpec::poll`). After `done` the app stays open and idle until SIGTERM, then exits promptly.

## Cases

Markup is shown as HTML; GPUI, Rune and StencilKit build the same tree. Classes are `bench.css`'s.

### `startup`: a settings page

Measures launch to first frame, memory, idle CPU.

```html
<div class="app">
  <div class="titlebar">Settings</div>
  <div class="body">
    <div class="sidebar"><div class="nav active">General</div> … 12 × .nav (NAV) </div>
    <div class="content">
      … per section (SECTIONS):
      <div class="section-title">Window</div>
      … 6 ×
      <div class="setting">
        <div class="setting-text"><div class="setting-label">Window option 1</div><div class="setting-desc">…</div></div>
        <div class="toggle on"><div class="knob"></div></div>   <!-- .on per setting.on -->
      </div>
    </div>
  </div>
</div>
```

### `list` and `list-idiomatic`: 10,000 rows, scrolled 120 px per frame

```html
<div class="app">
  <div class="list">                      <!-- scrollTop = listScroll(k) -->
    … 10,000 ×
    <div class="row">
      <div class="avatar c3">HK</div>       <!-- c{row.color} -->
      <div class="row-main"><div class="row-title">Hazel Kernel</div><div class="row-sub">…</div></div>
      <div class="badge">review</div>       <!-- only when row.badge -->
      <div class="time">09:41</div>
    </div>
  </div>
</div>
```

### `text`: ~18,000 words reflowed every frame

The document's width follows `textWidth(k)` (480 → 800 → 480 px every 120 frames), so every frame re-breaks every line. The viewport stays at the top.

```html
<div class="app">
  <div class="doc-scroll">
    <div class="doc" style="width: 480px">
      … per section: <div class="doc-h">1. Heading words</div>
      … 5 × <div class="doc-p">plain text <span class="bold">word</span> <span class="italic">word</span> <span class="code">word</span>.</div>
    </div>
  </div>
</div>
```

Plain runs are bare text nodes (GPUI: one styled text per paragraph with highlight ranges; Rune: one `rich` text per paragraph with spans).

### `grid`: 640 ticker cells, 160 updates per frame

```html
<div class="app">
  <div class="grid">
    <div class="grid-row grid-head"> 16 × <div class="cell">A</div> </div>
    … 40 × <div class="grid-row"> 16 × <div class="cell up">612.48</div> </div>   <!-- .up / .down per dirs -->
  </div>
</div>
```

Each frame applies `gridStep(state, k)` and updates only the touched cells (text and `up`/`down` class); GPUI re-renders as it normally would after `cx.notify()`.

### `anim`: 1,000 cards on Lissajous paths

```html
<div class="app">
  <div class="stage">
    … 1,000 × <div class="card c5" style="transform: translate(x, y); opacity: o">#17</div>   <!-- c{i % 8} -->
  </div>
</div>
```

Pose from `animPose(i, k)`. GPUI has no transforms on divs: it positions cards with `left`/`top`. Rune moves and fades each card through `Live` bindings (`live_offset`, `live_opacity`). `.card` carries `will-change: transform, opacity` in `bench.css`, the web idiom both Chromium and StencilKit turn into one compositor layer per card.

## Remote workflow (xeon.internal)

- Source of truth is the local checkout; edit locally, then rsync only your own directories to `xeon.internal:ui-bench/tern/` (a copy of this repo without `.git`, `target/` and `node_modules/`). Build and run there. Never edit the remote copy directly.
- Each implementation smoke-tests on its own Xvfb display (`Xvfb :N -screen 0 1920x1080x24 -nolisten tcp`): StencilKit `:91`, Electron `:92`, GPUI `:93`, harness `:94`–`:99`. Kill your X server when done.
- Smoke runs only (`--frames 60`); the final numbers come from one quiet run of the harness after all four are done.

## macOS

The same CLI and events; the apps run natively (StencilKit on Metal through its app runtime, GPUI on its AppKit + Metal backend, Rune on its native Metal backend, Electron's darwin build).

- Launch, from the repo root:
  - StencilKit: `bench/target/release/ui-bench-stencil`
  - GPUI: `bench/perf/gpui/target/release/ui-bench-gpui`
  - Rune: `bench/perf/rune/target/release/ui-bench-rune`
  - Electron: `bench/perf/electron/node_modules/electron/dist/Electron.app/Contents/MacOS/Electron bench/perf/electron`
- Build: `CARGO_PROFILE_RELEASE_LTO=thin CARGO_INCREMENTAL=0 cargo build --release` in `bench`. GPUI: the same plus `DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer` in `bench/perf/gpui` (its build script compiles its Metal shaders with `xcrun metal`, which Command Line Tools lack; see `gpui/README.md`). Rune: `./unthrottle.sh && CARGO_PROFILE_RELEASE_LTO=thin CARGO_INCREMENTAL=0 cargo build --release --config target/patched/config.toml` in `bench/perf/rune` (no Xcode needed). Electron: `bun install --frozen-lockfile` in `bench/perf/electron`.
- Scale: no app overrides it. Windows open at (0, 0), which is on the main display, so every app runs at the main display's scale; `first_frame`'s `scale`/`width`/`height` prove it. Results at different scales are not comparable. macOS keeps the window below the menu bar, so its content is not at the screen's very top.
- Pacing: each framework's default, on the display's refresh (a 165 Hz display gives ~6.06 ms intervals). `--unthrottled` unpaces all four (see the CLI section); a window still shows at most one new frame per refresh, the rest are drawn in full and replaced.
- Activation: an app launched from a terminal is not frontmost, and macOS throttles occluded windows, so each app activates itself and brings its window to the front at launch. Do not touch the machine while a run is going.
- Inspection: the harness validates windows only through `first_frame`; it never uses OS window inspection (osascript, Quartz, CGWindowList, accessibility).
