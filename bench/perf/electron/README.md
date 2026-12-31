# ui-bench: Electron

The six ui-bench cases (`../SPEC.md`) as a plain Electron app: vanilla DOM and JavaScript, no framework, no bundler, no build step. Electron **45.7.0** (Chromium 156.0.8078.129, Node 22 in the main process).

| File | Role |
| --- | --- |
| `main.js` | CLI, Chromium switches, the window, prints the JSONL protocol on stdout, `--shot` capture |
| `preload.js` | exposes `bench.emit(event)` and `bench.shot()` over IPC (context isolation on) |
| `index.html` | links `../shared/bench.css` verbatim, registers Geist, loads `renderer.js` as an ES module |
| `renderer.js` | imports `../shared/data.js`, builds the case, reports `ready`/`first_frame`, runs the frames |

## Build and run

```sh
cd bench/perf/electron
bun install          # standalone (own bun.lock); postinstall downloads the Electron binary
DISPLAY=:92 node_modules/electron/dist/electron . --case list --frames 60
```

Electron 45's npm package no longer downloads its binary in a postinstall hook of its own; this package's `postinstall` runs Electron's `install-electron` so `bun install` leaves a runnable `node_modules/electron/dist/electron`. The version is pinned exactly; 45.7.0 rather than the newest 45.8.1 because the machine's bun config refuses packages younger than a day.

macOS (darwin-arm64 binary, same `bun.lock`), from the repo root:

```sh
(cd bench/perf/electron && bun install --frozen-lockfile)
bench/perf/electron/node_modules/electron/dist/Electron.app/Contents/MacOS/Electron bench/perf/electron --case list --frames 60
```

Run the binary directly (as above) rather than `bunx electron`: the `electron` npm CLI is a Node wrapper process that would sit between the harness and the app.

## Window and switches

- `BrowserWindow` 1280×800 with `useContentSize`, at (0, 0), `resizable: false`, title `ui-bench electron <case>` (the page cannot change it), no application menu (`Menu.setApplicationMenu(null)`), background `#0f1115` (the page's own color, so no white flash).
- `webPreferences`: `contextIsolation: true`, `nodeIntegration: false`, `sandbox: true`, `backgroundThrottling: false`, `devTools: false`, `spellcheck: false`. `NODE_ENV=production`.
- `--force-device-scale-factor=1`, except on macOS (appended in `main.js`; checked to take effect from there).
- X11: Chromium chooses its Ozone platform before `main.js` runs, so an `ozone-platform` switch appended there is ignored (verified: with a `WAYLAND_DISPLAY` set it still tries Wayland). Under the harness's Xvfb (DISPLAY set, no `WAYLAND_DISPLAY`) Chromium's auto-detection picks X11. If a Wayland session variable leaks into the environment, pass `--ozone-platform=x11` on the command line.
- macOS: `main.js` calls `app.focus({ steal: true })` right after creating the window, so the app (launched from a terminal) is frontmost and its window never occluded. The window is shown at creation as on Linux. `Menu.setApplicationMenu(null)` leaves the menu bar without an app menu; the Dock icon is Electron's. The window takes the main display's scale.
- `--unthrottled` → `--disable-frame-rate-limit` and `--disable-gpu-vsync` (on macOS too: 60 `grid` frames took 129 ms, ~465 fps, on a 165 Hz display).
- Nothing else. In particular no `--ignore-gpu-blocklist`, no `--enable-gpu-rasterization`, no `--disable-gpu`: Chromium decides its own rendering path.

## Rendering path

`main.js` logs `app.getGPUFeatureStatus()` and `app.getGPUInfo('basic')` to stderr once, at the first frame. On the harness's default display (Xorg on the RTX 5070, NVIDIA 620.85.02) Chromium runs on the GPU with its defaults: `gpu_compositing: enabled`, `rasterization: enabled`, `opengl: enabled_on`. The sandboxed GPU process logs `MESA-LOADER: failed to open dri: /usr/lib64/gbm/dri_gbm.so … Permission denied` at startup; GBM is not on Chromium's X11 path and the feature status above is unaffected.

Under the Xvfb fallback (Mesa llvmpipe only) Chromium blocklists llvmpipe and runs **fully software**: `gpu_compositing: disabled_software`, `rasterization: disabled_software` (Skia CPU raster in the renderer's raster workers, the viz display compositor drawing with Skia into shared memory and presenting through X11), `getGPUInfo` refusing with "GPU access not allowed" because there is no hardware GPU process. No SwiftShader is involved.

On macOS (M4 Max) Chromium runs on the GPU with its defaults: `gpu_compositing: enabled`, `rasterization: enabled`, `skia_graphite: enabled_on`, `opengl: enabled_on`. A one-off `getGPUInfo('complete')` (not logged by the app) showed Skia `GraphiteDawnMetal` (Graphite over Dawn on Metal) and GL through ANGLE's Metal backend (`gl=egl-angle,angle=metal`, `ANGLE Metal Renderer: Apple M4 Max`), in a sandboxed GPU process. `getGPUInfo('basic')`, which the app logs, reports little there (`gl=none,angle=none`). The browser process logs `task_policy_set TASK_SUPPRESSION_POLICY: (os/kern) invalid argument` on stderr; runs are unaffected by it.

## Protocol signals

- `ready`: after the tree is built and attached, in the same task (no frame can come between). The tree is built detached while the Geist faces load (`document.fonts.load`), and attached once they are in, so the first frame already uses Geist. `checksum` hashes every text node in document order except in `list-idiomatic`, where it hashes the full row model in the same order. `nodes` counts mounted elements (including `.app`).
- `first_frame` carries `window.devicePixelRatio` as `scale` and `window.innerWidth`/`innerHeight` as `width`/`height`.
- `first_frame`: a `PerformanceObserver` on the `first-contentful-paint` entry. Every case's content has text and nothing before it does, so FCP is the first frame showing the case. Chromium adds the paint-timing entry only once the compositor reports that frame's presentation time, so the event fires after the frame was **presented** (to the X server, software path above), not merely painted or committed. The window is shown at creation (no `show: false` + `ready-to-show`), so the presented frame is the visible one.
- Frames: `requestAnimationFrame`. The loop starts after `first_frame`. Callback `k` (0 ≤ k < N) applies frame `k` (`start` is emitted in callback 0); callback `N` emits `done`. `intervals_ms` are `performance.now()` deltas between consecutive callbacks, rounded to µs (Chromium coarsens `performance.now()` to 100 µs for a non-isolated page); `wall_ms` is callback 0 to callback N.
- `startup`: `done` is `{"ev":"done","frames":0,"wall_ms":<idle measured>,"intervals_ms":[]}` once `--idle-ms` has passed after `first_frame`.
- Events go renderer → main over async IPC (`ipcRenderer.send`); main writes each as one line to stdout (synchronous for pipes on Linux). The IPC hop adds well under a millisecond to the harness's read timestamps.
- SIGTERM/SIGINT → `app.exit(0)`: measured 33–55 ms from signal to the process exiting (macOS: 140–320 ms).
- `--shot PATH`: after `first_frame`, one rAF applies frame 0, two more rAFs let it reach the compositor, then `webContents.capturePage()` writes the PNG and the app exits. No `start`/`done` in this mode.

## Cases and idioms

- `startup`: `createElement` + `textContent`, one `append` of the finished tree.
- `list`: 10,000 `.row`s, all in the DOM; frame `k` sets `.list.scrollTop = listScroll(k)`. Chromium composites the scroller on its own (threaded scrolling; the scroll offset is set from the main thread, the raster of newly exposed tiles happens in raster workers).
- `list-idiomatic`: the same `scrollTop` on a 560,000 px scroll range. A full-height wrapper holds 45 rows (the viewport plus one viewport of overscan on each side, rounded up). As the window advances, top padding accounts for the rows before it, and outgoing rows move to the end with new text, avatar color and badge. Scroll anchoring is off so recycling cannot adjust the requested offset.
- `text`: headings and paragraphs as `div`s, plain runs as bare text nodes, styled runs as `span.bold` / `span.italic` / `span.code`; frame `k` sets `.doc`'s inline `width` to `textWidth(k)` px, which re-breaks every line. Chromium keeps each paragraph's shaped text across frames and redoes line breaking and layout; frames where `textWidth` repeats the previous value are cheaper, as in every implementation.
- `grid`: frame `k` runs `gridStep` on the app's own state and, for each touched cell (once per frame even if touched twice), sets its text node's `data` and its `className` (`cell up` / `cell down`). `final` hashes the 640 cell text nodes read back from the DOM.
- `anim`: frame `k` sets each card's `style.transform = translate(x px, y px)` and `style.opacity` from `animPose(i, k)`. `bench.css` gives `.card` `will-change: transform, opacity`, so every card has its own compositor layer.
  - On the GPU this is the difference between keeping up and not: 300 frames took 5.0 s with `will-change` and 31.0–31.2 s (9.7 fps) without, two runs each on the RTX 5070 display. Without it, every frame repaints 1,000 translucent shadowed cards, each needing its own offscreen group for `opacity`. Compositor layers resample text and edges at fractional offsets: under Xvfb 3,175 of the frame's 1,024,000 pixels differed from the repainted version.
- Fonts: `@font-face` `Geist` on `lib/theme-geist/fonts/GeistVariable.ttf` (weights 100–900, `font-style: normal`) and `GeistItalicVariable.ttf` (`font-style: italic`), loaded from `file://`. Glyph rasterization (hinting, anti-aliasing, subpixel positioning) is Chromium's Linux default through FreeType/fontconfig, not configured further.

## Deltas from the spec's pixels

`list-idiomatic` adds a wrapper inside `.list` for the scroll extent; the mounted rows use the same markup and stylesheet as `list`. `anim`'s layers move text and edges by fractional pixels (see above).
