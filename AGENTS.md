# Repository Guidelines

Commands live in `justfile` (`just --list`). Repo layout and overview live in `README.md`.

## Tooling & Builds

- **JS/TS**: Bun only — never `npm`, `pnpm`, or `yarn`. **Python**: `uv run` only — never `pip`.
- **CDN assets**: test fixtures, reference images, and doc figures live on CDN (`tools/assets/manifest.tsv`), not in Git. Builds need none of them; tests, clippy, shots, and docs need `just assets` (their `just` recipes run it).
- **Build cache**: iterate in dev profile (`cargo check -p <crate>`, `cargo nextest run -p <crate>`). Don't use `--release` for tests, don't add `--all-features` or extra `--features` unless needed, and never set a custom `CARGO_TARGET_DIR` (all bypass the warm `target/` directory and trigger full workspace rebuilds).
- **Build locks**: `Blocking waiting for file lock on build directory` (or silent waiting) means queued, not stuck — wait. Only cancel builds you started through the tool that started them, never by pattern (`pkill -f nextest`, `pkill -f "cargo build"`): pattern kills hit other sessions and orphan `cargo test --no-run` holding the lock.
- **Framework boundary**: `lib/` holds the reusable crates, `app/` Tern's (folders prefixed `tern-`); a `lib/` crate must not depend on an `app/` crate or mention app names (`just boundary`).

## Code Rules

- **Banned std/common APIs** (enforced by `clippy.toml` — use these upfront): `parking_lot::Mutex`, `flume` channels (`Selector`, `recv_async`/`send_async`), `thiserror`, `jiff`, `stencil-thread` / `stencil-os` (QoS classes: `Interactive`, `User`, `Utility`, `Background`; no `std::thread::spawn`, `rayon::ThreadPoolBuilder`, `tokio::task::spawn_blocking`, `tokio::net::lookup_host`), and `stencil-hash`.
- **Hashing**: `stencil_hash::{HashMap, HashSet}` uses a fixed seed (deterministic order); keep `std::collections::{HashMap, HashSet}` for maps keyed by untrusted network input. Use `hash`/`hasher` in memory, `stable_hash`/`StableHasher` (XXH3) when stored or sent, and `fnv1a_*` only for existing names.
- **Unsafe**: every `unsafe` block must have a preceding `// SAFETY:` comment stating its invariants.
- **Source paths**: no `env!("CARGO_MANIFEST_DIR")` outside build scripts — it makes every checkout compile its own copy of the crate. Use `stencil_checkout::crate_dir!()` (tests, examples) or a relative `include_*!`.
- **Logging**: `tracing` only — no `eprintln!` or ad-hoc loggers (`STENCIL_TRACE=1` or `ctl` `trace start`/`trace stop` writes Perfetto traces).
- **UI code**: use typed colors from `stencil-color` (no raw triples or hand-parsed hex) and semantic `light-dark()` tokens. Animations and timers must read `ui.now`, never `Instant::now`.
- **WGSL loops**: use hand-stepped `while` loops, never `for` (Naga's gated MSL loop hangs legacy AMD Metal); add new shader modules to `lib/gfx/tests/msl.rs`.

## UI & CSS

For any view, stylesheet, motion, or interaction work, read `.omp/skills/native-app-design/SKILL.md` and `.omp/skills/design-rulebook/SKILL.md` (scoped auto-triggered rules live in `.omp/rules/`). For non-trivial UI changes, propose 3–6 structurally distinct inline SVG mockups before editing code, propagate the chosen direction virally across owned pickers/popovers/sub-views, inspect rendered light/dark/mobile output before yielding, and never mutate user-visible UI just to appease a test.

- **No pixel nudges**: never use `top: ±1px`, 1–2px `translate`, 1–3px `margin-top`/`padding-top`, `vertical-align: ±1px`, or `height == line-height` centering. Use `text-box: trim-both cap alphabetic` on the text's own element and `align-content: center`. If a pixel is still off, fix `lib/ui` or `lib/text`.
- **Floating chrome**: always use `glass()` via tokens (`--pop-fill`/`--pop-filter`, `--modal-fill`/`--modal-filter`, `glass(clear|frosted)`), never hand-rolled `blur()`/`saturate()` stacks or rims.
- **Banned UI patterns** (never add in native CSS, views, plugins, or docs; replace any you touch; cross-stack rulebook: `skill://design-rulebook`):
  - *Side stripes on rounded boxes*: no colored leading/trailing edge bar (`inset 2px 0 0`, `border-left: 2px solid`, edge `::before`/`<i>` strips, half-rounded callouts). Straight bars on square full-bleed rows (marked code lines, diff gutters) and blockquote rules are fine. Enforced by `bun run lint:stripes`.
  - *Accent for selection & focus rings on feed cards*: no accent bar, tint, or ring on selected rows — use neutral plates (`--row-cur`/`--row-cur-idle`), lifted cards (`--sel-bg`/`--sel-shadow`) in sidebars, or a check glyph; `--row-focus` is keyboard focus on lists only, never notification/feed cards (`--plat-hl` neutral tint only).
  - *Card-in-card nesting & words in bubbles*: one surface per container (divide inside with `1px` `--l1` hairlines; inner terminals/code run flush); no text actions or status notices inside capsule pills (`bun run lint:controls`).
  - *Two markers for one fact & dead chrome*: pick one carrier (chip, icon, or tint) and delete duplicates across parent/child layers; collapse empty/done chrome with `display: none` (never `visibility: hidden` holding gaps); suppress `+1` collapse stubs; omit `Cancel | Select` / `Close | Use` footers on keyboard-dismissible popovers; attach hover tooltips **only** to unnamed icon buttons (or overflow-truncated text), never labeled controls or file rows.
  - *Generic dimmed modals for contextual prompts*: keep blocking chat prompts (`/btw`, `ask`, secret/paste/approval) inline or composer-morphing (iOS-27 style) rather than dimming the transcript behind centered modals; no separate "Agent Hub" pages.
  - *Decorative hue / glows*: idle chrome is ink (`--t2`, `--t3`), derived from the theme's background OKLCH hue only (`bun run lint:colors`); no `--grad` outside hero marks; shadows are black at low alpha (`bun run lint:shadows`); only `--live` presence, Carly turns, and omp's thinking level may glow.
  - *ALL-CAPS & web defaults*: no `text-transform: uppercase`, no underlined links, no default scrollbars (`scrollbar-width: thin|none`), no browser-blue focus rings, no Tailwind slate-blue darks (`#1e293b`/`#334155`).
  - *Explained fields*: no titled box around one text field, no accent ring or halo on it, no `↵ save · esc cancel` legend. Naming and renaming is an implicit field row (the skill's §5 Modal composition, `menus.rs` `open_rename`): the field as a menu's first row, its blank value as placeholder, offers as rows under it.

## GUI Inspection & Live CSS Reload

- **Never use OS tools** (`screencapture`, Quartz/`CGWindowListCopyWindowInfo`, `osascript`, OS accessibility) to screenshot or drive native apps. Use the control protocol (`tern help dev` lists commands).
- **Default to headless**: run `tern serve --control SOCK --out DIR` in the background and drive with `tern ctl --control SOCK "<cmd>"` (or `gui_*` tools). Headless uses virtual time, in-memory secrets, and synthetic procs (`STENCIL_PROCS_SOURCE=synthetic` forced; set `STENCIL_SCREEN_SOURCE=synthetic` for screen capture). Key commands: `shot NAME` (PNG + layout JSON), `dump SEL`, `tree SEL`, `pick X Y`, `state`, `a11y`, `record start/stop` (headless `.mp4`), `quit`.
- **Real window** (`tern --control SOCK`) only for native web views (browser, PDF/video/audio blocks) or OS window chrome. `shot` never captures native web views — use `webcall SEL {"op":"capture"}` or `{"op":"eval",...}` (`lib/webview/src/call.rs`).
- **Live CSS iteration (no rebuild)**: start `tern serve --control SOCK --out DIR` from the repo root on an existing binary, edit the real `.css` file, send `css reload` (fix every reported parse error; bare `css` lists loaded sheets; `css patch PATH` loads a throwaway override), inspect with `shot`/`dump`/`tree`/`pick`, then rebuild once at the end.
  - Whole scenarios with edited CSS and exact pixel reproducibility: `tern shot SCENARIO... --css .` (`serve` advances real time between commands; `shot` uses pure virtual time).
  - Restyling a running dev Tern (`just tern`) from one of its panes: `tern ctl "css reload"` from the checkout needs no `--control`.

## Testing & QA

- **Single-binary integration tests**: `tern`, `tern-surface`, `stencil-gfx`, `stencil-css`, and `stencil-ui` use `autotests = false` with `tests/it.rs`. Add new integration tests as a `mod` in `it.rs`. Inherent `impl` methods on shared types are visible across all modules in that binary — put shared helpers in the shared module and give file-local ones unique names.
- **Zero retries** (`retries = 0`): a flaky test is broken code.
- **Headless scenario waits**: virtual time freezes during `Settle::Until` / `Settle::Retry`. Waits that need app clock time (animations, `ui.after`) must return `Settle::Await` (`Awaiting::Work` vs `Awaiting::Clock`).
- **Test observable behavior, not plumbing**: keep wire formats, edge cases, state-transition invariants, and regression proofs. Never add (and purge): assertion-less tests, static constant/metadata baking, fragile prose assertions, tautologies / bare does-not-panic checks, unparsed formatting assertions, or mock-mirroring tests.

## Changelog (`app/tern/CHANGELOG.md`)

Baked into Tern ("What's new") and posted to Discord — write for Tern users (including plugin authors), not developers.

- Add entries in the same commit under `## Unreleased` (`### Added`, `### Changed`, `### Fixed`, `### Removed`, `### Breaking Changes`). Never add bullets to released `## <version>` sections unless asked (rewording in place is fine). Fixing an unreleased feature edits its existing Unreleased bullet — no `Fixed` bullet for bugs no release shipped.
- One bullet per user-visible change (merge related ones). Group shared areas under `#### <area>` (`omp & agent chats`, `Tabs`, `Carly`, `macOS`, `Windows`, `iOS & Android`, `iPad`), ungrouped bullets first.
- Style: one concise sentence (~150 chars), no leading "Added"/"Fixed", headline features first as `**Name**: ...`, `Fixed` names the user symptom (not cause or code path), name things as the UI does (`Settings › Page › Item`, chords, platform scope), backticks only for user-typed strings (`settings.json`, CLI flags, env vars).
- Omit: implementation details (crates, modules, types, file paths, algorithms), dev-only changes (refactors, tests, goldens, headless/ctl, CI, dep bumps), config keys when a Settings path names the same thing, issue numbers, and commit hashes.
