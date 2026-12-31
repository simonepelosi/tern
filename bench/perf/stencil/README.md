# ui-bench: StencilKit

The six pages of [`../SPEC.md`](../SPEC.md) on this repo's stack: `stencil-ui`'s retained DOM and CSS engine, laid out by `stencil-layout`, shaped by `stencil-text`, drawn by `stencil-gfx` and run by `stencil-window`. It is a normal windowed app booted through `#[stencil_window::app]` (`src/main.rs`), with no kit components and no Geist Glass theme: `sheet!` compiles `../shared/bench.css` as the only stylesheet, and every string and per-frame state comes from `../shared/data.rs` (`#[path]` include).

## Build and run

```sh
cd bench && cargo build --release          # bench/'s workspace, the root's [profile.release] mirrored
DISPLAY=:91 target/release/ui-bench-stencil --case list [--frames N] [--idle-ms MS] [--unthrottled]
target/release/ui-bench-stencil --case text --shot /tmp/text.png
```

On macOS the same binary runs on Metal; build with `CARGO_PROFILE_RELEASE_LTO=thin CARGO_INCREMENTAL=0` in front when `~/.cargo/config.toml` overrides the release profile, and run it without `DISPLAY`. See "macOS" below.

- Window: 1280×800 content at (0, 0), not resizable, titled `ui-bench stencil <case>`, the system's own frame (`Chrome::System`; under Xvfb there is no window manager, so no frame at all).
- Fonts: `GeistVariable.ttf` and `GeistItalicVariable.ttf` from `lib/theme-geist/fonts`, compiled in and registered as family `Geist` (weights 100–900, upright and italic) on the document's font system.
- Scale: the X11 host reads the device scale from the `Xft.dpi` resource (`Xft.dpi / 96`, else 1), with no command-line or environment override. Under a bare Xvfb that resource is unset, so the scale is 1. Run the harness on an X server without `Xft.dpi` (or with `Xft.dpi: 96`).
- `--shot PATH` runs the harness's headless `shot`: the same document, booted at frame 0's state and drawn offscreen by the same renderer at 1280×800, scale 1, light appearance. It writes `<dir of PATH>/<stem>.png` (`PATH` should end in `.png`), plus `<stem>.layout.json` (the layout dump the harness always writes next to a shot). The one-line scenario it plays (`shot <stem>`) goes to `$TMPDIR/ui-bench-stencil-<stem>.txt`.
- SIGTERM: the runtime installs no handler, so the default action ends the process at once (exit status 143).
- `first_frame` carries the document's `scale` and viewport `width`/`height`, which the runtime sets from the live window's size and scale on every resize (`Document::set_viewport`).
- Shader cache: like every app the runtime launches on Linux, it keeps what it compiled (naga's SPIR-V, the driver's Vulkan pipeline cache) in `$XDG_CACHE_HOME/ui-bench-stencil/shaders` (`~/.cache/…`), written once a launch stops building pipelines. The harness's warmup run fills it, as it fills Chromium's GPU shader cache for Electron; a launch without it compiles everything (about 100 ms more before the first frame on the NVIDIA box).

## Protocol mapping

- `ready`: printed at the end of boot, after the whole tree is built and attached and before the window opens. `checksum` is `data::checksum(case)`. For every case but `list-idiomatic`, boot also walks the built DOM's text nodes and checks that their FNV-1a equals that checksum, reporting a mismatch on stderr. `nodes` counts the elements under `.app` at that point: for `list-idiomatic` that is 3, because the rows mount at the first layout (about 30 of them for the first frame).
- `first_frame` comes from the runtime's own launch milestone `interactive` (`stencil_window::perf::interactive()`): the first frame was submitted to the swapchain (`frame`) and the main thread came back to its run loop afterwards. On Linux/Vulkan this is the latest point the app can observe. It does not mean the X server showed the frame.
- Frame callback: `Doc::tick`, the runtime's once-per-app-frame hook. It runs before the document's update, so a change made there is laid out and drawn in the same frame. While a case runs, the callback returns `true`, so the next frame is requested: at the next refresh, or with `--unthrottled` as soon as this one returns. The first callback that sees `interactive` (a wake, `Doc::refresh`, or a tick) prints `first_frame`; the first tick from then on (the same one, if a tick printed it), for animated cases, applies frame 0 and prints `start`. Each later tick applies the next frame. The tick after frame N-1 prints `done` and requests no more frames.
- Timings: `wall_ms` and `intervals_ms` come from `std::time::Instant::now()` at the start of each callback, the same thing Electron's `performance.now()` in a rAF callback measures. They are rounded to the µs. A case's state depends only on the frame index `k`, never on time.
- `startup`: after `first_frame`, the app schedules a wake at `ui.now + idle_ms` (`Document::wake_at`) and draws nothing until then. `done` (`frames: 0`, `intervals_ms: []`) comes from the tick at that wake.
- `grid`'s `final` is `fnv1a` over the 640 cells' text nodes as they stand in the DOM after the last frame.
- After `done` the app requests no frames and idles until SIGTERM.

## Cases

| Case | Tree | Per frame |
| --- | --- | --- |
| `startup` | as SPEC; `.nav.active` on the first entry, `.toggle.on` per `setting.on` | nothing |
| `list` | `.list` holding all 10,000 `.row`s (badge only when present) | `Document::set_scroll(.list, 0, listScroll(k))` |
| `list-idiomatic` | `.list` > virtual container > mounted `.row`s | the same `set_scroll` |
| `text` | `.doc-scroll > .doc`, plain runs as bare text nodes, words as `span.bold/.italic/.code` | `.doc`'s inline `width` set to `textWidth(k)` (typed inline slot) |
| `grid` | head row + 40 rows × 16 `.cell`s, each cell holding one text node | `Grid::step(k)`, then for each touched index (repeats included, in order): the text node's text, then `toggle_class(up/down)` |
| `anim` | `.stage` with 1,000 `.card.c{i%8}` | each card's inline `transform: translate(x, y)` and `opacity` (typed inline slots, no CSS text parsed) |

## Idioms used

- **Typed inline style writes** (`Document::style(node).set(Property::…, value)`): `width`, `transform` and `opacity` are stored as numbers, with no CSS text formatted or parsed per frame. This is the engine's documented per-frame path (`lib/ui/src/style/inline.rs`), the counterpart of setting `el.style.transform` in Electron.
- **Engine virtual container** (`list-idiomatic` only), StencilKit's own long-list mechanism (`lib/ui/src/items.rs`, the same one kit's `VirtualList` mounts):
  - `set_uniform_items_css(items, ItemSelection::Widget, 10_000, 56.0)` on a `div` (`position: relative; width: 100%`) inside `.list`. The engine sets the scroll height to 10,000 × 56 px and places each mounted row at `i × 56`.
  - `set_item_overscan(items, 2)` keeps a two-row buffer on each side, plus room for a partial row. The window stays mounted while it covers the viewport and refills before paint.
  - `set_rebinding_items`: a row that scrolls out is rewritten in place for one scrolling in (texts, avatar color class, badge added or removed) rather than rebuilt.
  - Frame 0's shot is byte-identical to `list`'s.
- **Direct text node writes** in `grid`: `set_text` on the cell's text node, which is a no-op when the text is unchanged.
- Nothing else: no caching of rendered output, no app-side dirty tracking beyond what the DOM does, and default pacing (vsync on, every refresh).

## `--unthrottled`

`--unthrottled` turns vsync and pacing off (`RenderOptions { vsync: false, paced: false }` through `Doc::gpu`). Frames then run unpaced: the host runs the next wanted frame as soon as the previous one returns, with no wait for a refresh timer, display link or frame callback, and presenting does not wait for vblank.

- Linux: the swapchain presents `IMMEDIATE` (else `MAILBOX`), and the X11 host's loop starts the next frame without its refresh timer. On Wayland, frames stay paced on the compositor's frame callbacks, because they are the only sign that a window is covered. The swapchain there still presents without vsync.
- macOS: frames come from the main queue instead of the view's display link. The window always presents by setting an IOSurface as a sublayer's `contents` (`lib/gfx/src/gpu/metal/pool.rs`), so it never waits for vblank: the window server shows the newest frame at each composite. The window has 5 surfaces.
- A frame that cannot draw yet holds its tick, so the app does not advance a frame nobody sees. Input is still handled while it holds. On macOS a frame cannot draw while the GPU is still running the frame before the last one, or while all 5 surfaces are on screen or held by the window server. The held frame checks again on a 0.3 ms main-queue timer (in practice it fires about every 0.8 ms) until it can draw. A held frame does not count against `max_fps`. If a frame comes 1/60 s or more after the hold began, it ticks anyway, so timers and animations keep running. On Linux, Vulkan never reports a full swapchain: an `IMMEDIATE`/`MAILBOX` acquire returns an image without waiting. 600-frame runs on xeon show no undrawn tick (`deferred` 0).
- Except for that 1/60 s fallback, every tick draws its frame (`STENCIL_PERF` reports `drawnShare` 1.0 during runs). Tearing is possible.

## Deltas: how StencilKit reads `bench.css`

- `sheet!` checks `bench.css` at build time. The engine supports every property it uses, including `* { box-sizing: border-box }`, `scrollbar-width: none`, `text-overflow: ellipsis`, `font-variant-numeric: tabular-nums`, `box-shadow` and `overflow-y: scroll`.
- Looking at the frame-0 shots of all six pages turned up no visual deltas. They have not been pixel-diffed against Chrome.
- Structural delta, `list-idiomatic` only: one extra wrapper element (the virtual container) sits between `.list` and the rows, and the engine places the rows instead of block flow. It is pixel-identical at frame 0.

## macOS

- Rendering: Metal (`stencil-window: rendering on Apple M4 Max (Metal)` on stderr), frames on the view's display link at the display's refresh: `STENCIL_PERF=60` reports `"refreshHz":165.0` on a 165 Hz display.
- Window: `position (0, 0)` is the top-left of the primary screen (AppKit keeps the frame below the menu bar), so the window opens on the main display and takes its scale; nothing forces scale 1. The runtime shows the window with `makeKeyAndOrderFront` + `activateIgnoringOtherApps` once its first frame is submitted, so the app is frontmost without app code.
- `first_frame`: `interactive` is the same milestone as on Linux (frame submitted, back in the run loop), and the window is ordered front by then.
- `--unthrottled`: frames run unpaced from the main queue (see `--unthrottled` above).
- `--shot` works unchanged (headless, offscreen Metal).
- SIGTERM: default action, exit status 143.

## What to keep in mind when comparing

- `first_frame` is "submitted, then back in the run loop" (see above), not "on screen".
