# stencil native command runner — the source of truth for workspace commands.
# `just` or `just --list` shows every recipe; `just <recipe>` runs one.

set shell := ["bash", "-euo", "pipefail", "-c"]

# List available recipes.
default:
    @just --list

# ---------------------------------------------------------------------------
# Assets
# ---------------------------------------------------------------------------

# What the crates' tests and Tern's scenarios read (tools/oracle/native: svg-gfx's Chrome
# references).
test_assets := "lib app tools/oracle/native"

# Test fixtures, reference images and the docs' figures live on cdn.stencil.so by SHA-256, not in
# Git: tools/assets/manifest.tsv names them, .gitignore keeps them out. Builds need none of them
# (what they embed stays in Git); recipes that compile tests, play scenarios or build the docs
# depend on this, which only hashes the files when every one is in place.
# Fetch the assets missing or changed under the given paths (default: all), e.g. `just assets docs`.
[group('assets')]
assets *prefixes:
    python3 tools/assets/assets.py fetch {{ prefixes }}

# Add or change an asset: write the file, `python3 tools/assets/assets.py record PATH...`, upload,
# then commit tools/assets/manifest.tsv. Needs the `stencil-cdn` rclone remote (R2 write access).
# Upload the recorded assets cdn.stencil.so lacks.
[group('assets')]
assets-upload:
    python3 tools/assets/assets.py upload

# ---------------------------------------------------------------------------
# Format & lint
# ---------------------------------------------------------------------------

# Every workspace member's Rust file on disk, tracked or new; rustfmt.toml's `ignore` skips
# fixtures and generated tables.
rust_sources := "git ls-files -co --exclude-standard -- 'lib/*.rs' 'app/*.rs' 'sdk/rust/*.rs' | grep -vxFf <(git ls-files -d)"

# rustfmt over batches of `rust_sources` on every core, each file on its own (`skip_children`:
# a file's `mod` children are in the list too). `cargo fmt` runs one rustfmt per crate root, in
# turn, on one core: 67 s against 5 s.
rustfmt := "xargs -P " + num_cpus() + " -n 32 rustfmt --config skip_children=true"

# Format every Rust source in place (hard tabs, see rustfmt.toml).
[group('format & lint')]
fmt:
    {{ rust_sources }} | {{ rustfmt }}

# Check formatting without writing (CI gate).
[group('format & lint')]
fmt-check:
    #!/usr/bin/env bash
    set -euo pipefail
    # The parallel pass only names the files that would change: diffs from
    # concurrent rustfmts would interleave. Parse errors are on stderr already.
    if ! files=$({{ rust_sources }} | {{ rustfmt }} --check -l); then
        if [[ -n $files ]]; then xargs rustfmt --check --config skip_children=true <<<"$files"; fi
        exit 1
    fi

# Shares ./target: clippy and check/build artifacts coexist without rebuilds;
# a separate target dir would only re-check every dependency.
# Lint with clippy.
[group('format & lint')]
clippy: (assets test_assets)
    cargo clippy --workspace --all-targets --locked

# Lint changed packages and their dependents, e.g. `just clippy-changed origin/main`.
[group('format & lint')]
clippy-changed base="HEAD": (_changed "clippy" base)

# Check Rust formatting and run clippy (CI's gate). `bun run lint` covers the
# SDK's TypeScript and the stylesheets.
[group('format & lint')]
lint: fmt-check clippy

# ---------------------------------------------------------------------------
# Build & check
# ---------------------------------------------------------------------------

# Typecheck the whole workspace.
[group('build & check')]
check: (assets test_assets)
    cargo check --workspace --all-targets --locked

# Lint the workspace for Windows (x86_64-pc-windows-msvc) without a Windows toolchain.
[group('build & check')]
check-windows: (assets test_assets)
    cargo clippy --workspace --all-targets --locked --target x86_64-pc-windows-msvc

# Lint the workspace for macOS (aarch64-apple-darwin) from any host (off a Mac: the macOS SDK at $SDKROOT or $TERN_MACOS_SDK, clang and llvm-ar).
[group('build & check')]
check-macos: (assets test_assets)
    #!/usr/bin/env bash
    set -euo pipefail
    # On the target itself this is `just clippy`: a --target build would keep
    # its own directory under target/ and check every dependency again.
    if [[ $(uname -s) == Darwin && $(uname -m) == arm64 ]]; then
        exec cargo clippy --workspace --all-targets --locked
    fi
    exec "{{ just_executable() }}" _cross-macos "clippy --workspace --all-targets --locked"

# Run a cargo command for aarch64-apple-darwin off a Mac.
[private]
_cross-macos command:
    #!/usr/bin/env bash
    set -euo pipefail
    sdk=${SDKROOT:-${TERN_MACOS_SDK:-}}
    if [[ -z $sdk || ! -d $sdk ]]; then
        echo "set SDKROOT or TERN_MACOS_SDK to a macOS SDK (tools/build/package-tern.sh pins the one CI uses)" >&2
        exit 1
    fi
    # Debian and Ubuntu link only some of LLVM's tools into /usr/bin.
    command -v llvm-config >/dev/null && PATH=$PATH:$(llvm-config --bindir)
    ld=$(command -v ld64.lld) || { echo "no ld64.lld on PATH (LLVM's lld)" >&2; exit 1; }
    rustup target add aarch64-apple-darwin
    # As package-tern.sh's macOS legs: the C and C++ the build scripts hold
    # (ring, zstd-sys, Luau, ...) compile with clang for the target, cc-rs
    # takes the SDK from SDKROOT instead of asking xcrun for it, and clang
    # links with ld64.lld, passing it `-platform_version` for that linker
    # version.
    export SDKROOT=$sdk CC_aarch64_apple_darwin=clang CXX_aarch64_apple_darwin=clang++ AR_aarch64_apple_darwin=llvm-ar
    export CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER=clang
    export CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS="-Clink-arg=--target=aarch64-apple-darwin -Clink-arg=-mlinker-version=907 -Clink-arg=--ld-path=$ld"
    cargo {{ command }} --target aarch64-apple-darwin

# Typecheck Tern's Linux (Wayland and X11) client from any host (C deps need a Linux C toolchain: see tools/linux).
[group('build & check')]
check-linux: (assets test_assets)
    cargo check -p stencil-platform -p stencil-gfx -p stencil-window -p tern --all-targets --target x86_64-unknown-linux-gnu

# Build Tern in a Linux container, shoot goldens headless and a two-tab window on a headless Weston, then check the X11 client on Xvfb + Openbox (PASS/FAIL in x11-checks.txt), into target/linux-verify. Options: --wayland-only, --x11-only, OUT_DIR.
[group('build & check')]
linux-verify *args: (assets test_assets)
    tools/linux/verify.sh {{ args }}

# Typecheck a single crate, e.g. `just check-pkg tern`.
[group('build & check')]
check-pkg pkg: (assets test_assets)
    cargo check -p {{ pkg }} --all-targets --locked

# Report lib/app boundary violations (lib/ crates depending on app/ ones, app names in lib/ sources). Options: --strict, --json.
[group('build & check')]
boundary *args:
    uv run tools/framework-boundary.py {{ args }}

# ---------------------------------------------------------------------------
# Test
# ---------------------------------------------------------------------------

# Run every workspace test (nextest + doctests).
[group('test')]
test: (assets test_assets) && doctest
    # --tests keeps unit and integration tests without linking ordinary examples
    # (including Tern's remote_bench). Clippy checks them with --all-targets.
    cargo nextest run --workspace --tests --locked --no-tests=pass

# Proc macros' tests are left out: they build for the host, not for macOS.
# Cross-build the workspace's macOS tests into a nextest archive, off a Mac (needs what check-macos does, and lld).
[group('test')]
archive-macos-tests archive: (assets test_assets) (_cross-macos "nextest archive --workspace --tests --locked -E 'platform(target)' --archive-file " + quote(archive))

# Run tests for a single crate, e.g. `just test-pkg stencil-term`.
[group('test')]
test-pkg pkg: (assets test_assets) && (doctest pkg)
    cargo nextest run -p {{ pkg }} --tests --locked --no-tests=pass

# Test stencil-os on native Windows: clippy from another host checks its folder watches, Recycle Bin and processes but runs none.
[windows]
[group('test')]
test-windows-os:
    cargo nextest run --profile ci -p stencil-os --tests --locked

# Exercise the renderer and shader compiler on native Windows.
[windows]
[group('test')]
test-windows-gpu:
    # Git Bash on Windows does not guarantee a python3.exe on PATH.
    python3() { uv run --no-project python "$@"; }; export -f python3; just assets lib tools/oracle/native
    # Compile shared FXC stages once before separate test processes start drawing.
    export STENCIL_GPU_API=d3d11 STENCIL_GFX_TEST_SHADER_CACHE="$(pwd -W)/target/test-shaders"; \
        cargo nextest run --profile ci -p stencil-gfx -p stencil-svg-gfx --tests --locked --success-output final -E 'test(=renderer::tests::every_renderer_pipeline_builds_on_the_active_backend)' && \
        cargo nextest run --profile ci -p stencil-gfx -p stencil-svg-gfx --tests --locked -E 'not test(=renderer::tests::every_renderer_pipeline_builds_on_the_active_backend)'

# Run nextest and doctests for changed packages and their dependents, against HEAD by default.
[group('test')]
test-changed base="HEAD": (_changed "test" base)

[private]
[positional-arguments]
_changed mode base:
    #!/usr/bin/env bash
    set -euo pipefail
    mode=$1 base=$2
    selected=$(uv run tools/build/changed-packages.py "$base")
    if [[ -z $selected ]]; then
        printf 'No workspace changes since %s.\n' "$base"
        exit 0
    fi
    if [[ $selected == all ]]; then
        exec "{{ just_executable() }}" "$mode"
    fi
    "{{ just_executable() }}" assets {{ test_assets }}

    packages=()
    flags=()
    while IFS= read -r pkg; do
        packages+=("$pkg")
        flags+=(-p "$pkg")
    done <<< "$selected"
    printf 'Affected packages: %s\n' "${packages[*]}"
    if [[ $mode == clippy ]]; then
        exec cargo clippy "${flags[@]}" --all-targets --locked
    fi
    cargo nextest run "${flags[@]}" --tests --locked --no-tests=pass
    exec "{{ just_executable() }}" doctest "${packages[@]}"

# Check plugin event types with the new solver (requires luau-lsp, tested with 1.71.0).
[group('test')]
test-plugin-types:
    #!/usr/bin/env bash
    set -euo pipefail
    dir=$(mktemp -d)
    trap 'rm -rf "$dir"' EXIT
    analyze() {
        luau-lsp analyze --platform=standard --flag:LuauSolverV2=true \
            --definitions=@tern=app/tern-plugins/types/tern.d.luau "$1"
    }
    cat > "$dir/valid.luau" <<'LUA'
    --!strict
    local function start(_cx: WindowCx) end
    tern.on("window_start", start)
    tern.on("canvas_action", function(_ev: CanvasAction, _cx: WindowCx) end)
    tern.on("canvas_action", function(_ev: CanvasAction, _cx: WindowCx) return true end)
    tern.on("spawn", function(spec: SpawnSpec) return spec end)
    tern.on("spawn", function(_spec: SpawnSpec): SpawnResult? return { program = "fish" } end)
    LUA
    analyze "$dir/valid.luau"
    reject() {
        cat > "$dir/$1.luau"
        if analyze "$dir/$1.luau" > "$dir/errors" 2>&1 || ! grep -Eq "$1\.luau\(.*\): TypeError:" "$dir/errors"; then
            cat "$dir/errors" >&2
            echo "Expected a type error in $1.luau" >&2
            exit 1
        fi
    }
    reject wrong_window_start <<'LUA'
    --!strict
    local function start(_cx: string) end
    tern.on("window_start", start)
    LUA
    reject unguarded_cwd <<'LUA'
    --!strict
    tern.on("spawn", function(spec: SpawnSpec) local _cwd: string = spec.cwd end)
    LUA

# Fuzz Rust patch decoding or generation with ASan (apply, roundtrip).
[group('test')]
fuzz-hpatch-rust target="apply" seconds="60":
    mkdir -p lib/hpatch/fuzz/corpus/{{ target }}
    ASAN_OPTIONS="${ASAN_OPTIONS:-}:allocator_may_return_null=1" cango fuzz run {{ target }} --fuzz-dir lib/hpatch/fuzz lib/hpatch/fuzz/corpus/{{ target }} lib/hpatch/fuzz/seeds/{{ target }} -- -max_total_time={{ seconds }} -timeout=10 -rss_limit_mb=2048 -max_len=1048576

# Run the Tern Surface Protocol SDKs' suites (sdk/{rust,python,go,typescript}).
[group('test')]
sdk-test: (test-pkg "tern-sdk")
    cd sdk/python && uv run pytest -q
    cd sdk/go/tern && go test ./...
    cd sdk/typescript && bun test

# Doctests, which nextest skips. cargo rejects `--doc` for a selection without
# library targets, so bin-only selections run none.
[private]
[positional-arguments]
doctest *packages:
    #!/usr/bin/env bash
    set -euo pipefail
    if (( $# == 0 )); then
        exec cargo test --doc --workspace --locked
    fi
    selected=$(cargo metadata --no-deps --format-version 1 --locked | jq -r --args \
        '$ARGS.positional as $packages | .packages[] | select(any(.targets[]; .doctest)) |
         .name | select(. as $name | $packages | index($name))' "$@")
    if [[ -z $selected ]]; then exit 0; fi
    set --
    while IFS= read -r pkg; do set -- "$@" -p "$pkg"; done <<< "$selected"
    exec cargo test --doc "$@" --locked

# ---------------------------------------------------------------------------
# Clawdi
# ---------------------------------------------------------------------------

# Render Clawdi's goldens (app/tern-clawdi/goldens/<name>.txt; all without scenarios) into
# `CLAWDI_SHOT_OUT` (default target/shots/clawdi), e.g. `just clawdi-shots pet-agents`.
[group('clawdi')]
clawdi-shots *scenarios:
    cargo run -p tern-clawdi --locked --example goldens -- shot {{ scenarios }} --out {{ absolute_path(env("CLAWDI_SHOT_OUT", "target/shots/clawdi")) }}

# Preview a reaction on the running desktop pet from a Tern pane. No arguments plays the reel.
[group('clawdi')]
[positional-arguments]
clawdi-demo *args:
    tern ctl clawdi demo "${@:-all}"

# ---------------------------------------------------------------------------
# Tern
# ---------------------------------------------------------------------------

# What a release build of Tern adds to a dev one: Luau's native code generator for plugins
# (`luau-jit`), as tools/build/package-tern.sh ships it.
tern_release := "--release --locked --features luau-jit"

# Extra flags pass through, e.g. `just tern . --control 0` for the automation endpoint.
# Open Tern, the multiplexing terminal, with one tab in `dir` (default: the cwd).
[group('tern')]
tern dir=invocation_directory() *flags:
    cargo run -p tern {{ tern_release }} -- {{ dir }} {{ flags }}

# Build Tern (release, the menu bar icon's `tern-tray` as its helper app) as a dev bundle and install
# it as /Applications/Tern.app, replacing the one there, then restart a running Tern into it (`tern
# restart`: every window opens again, and the session daemon becomes the new build in place, every
# program running on). Signed as `MACOS_SIGN_IDENTITY`, default your `Apple Development`
# certificate (`security find-identity -v -p codesigning`): macOS keys privacy grants
# (Accessibility, Screen Recording, …) and keychain access to a signer, which outlives a rebuild,
# but to an ad-hoc signature's hash, which does not.
# `MACOS_SIGN_IDENTITY=-` signs ad hoc (secrets then live in files, not the keychain). It carries no
# build commit, so it never updates itself from build.stencil.so.
# `just tern-install prebuilt` skips the build and installs the binaries already in the target dir.
[group('tern')]
[macos]
tern-install prebuilt="": (_tern-bundle-install prebuilt)
    /Applications/Tern.app/Contents/MacOS/tern restart

# `tern-install` without the restart: a running Tern keeps the build it has until you restart it
# yourself (`tern restart`), or quit and reopen it.
[group('tern')]
[macos]
tern-install-defer prebuilt="": (_tern-bundle-install prebuilt)

# Build, sign and install /Applications/Tern.app; shared by `tern-install` and `tern-install-defer`.
# `prebuilt` set to `prebuilt` installs the binaries already in the target dir, with no `cargo build`.
[private]
[macos]
_tern-bundle-install prebuilt="":
    #!/usr/bin/env bash
    set -euo pipefail
    release=${CARGO_TARGET_DIR:-target}/release
    if [ "{{ prebuilt }}" != prebuilt ]; then
        cargo build -p tern -p tern-tray {{ tern_release }}
    fi
    for binary in tern tern-tray; do
        if [ ! -x "$release/$binary" ]; then
            echo "no $release/$binary: build it first or drop the 'prebuilt' argument" >&2
            exit 1
        fi
    done
    stage=$(mktemp -d)
    trap 'rm -rf "$stage"' EXIT
    "$release/tern" bundle --helper "$release/tern-tray" --out "$stage"
    codesign --force --deep --sign "${MACOS_SIGN_IDENTITY:-Apple Development}" \
        --entitlements app/tern/assets/macos-entitlements.plist "$stage/Tern.app"
    rm -rf /Applications/Tern.app
    ditto "$stage/Tern.app" /Applications/Tern.app
    echo "installed /Applications/Tern.app"

# Scenarios (app/tern/goldens/<name>.txt) default to a standard set; shells start in `TERN_SHOT_DIR`
# (default: the cwd), captures go to `TERN_SHOT_OUT` (default: target/shots/tern), e.g.
# `just tern-shots split find --theme dark`.
[group('tern')]
tern-shots *scenarios: (assets test_assets)
    cargo run -p tern --locked -- shot {{ scenarios }} --dir {{ env("TERN_SHOT_DIR", invocation_directory()) }} --out {{ absolute_path(env("TERN_SHOT_OUT", "target/shots/tern")) }}

# Smoke an existing Tern binary or unpacked package through fresh launch and session restore. Optional arguments: PACKAGE [LOG_DIRECTORY].
[group('tern')]
[positional-arguments]
smoke *args:
    bun tools/smoke/launch.ts "$@"

# Render the DevTools goldens (lib/devtools/goldens/<name>.txt; all without scenarios) with Tern into
# `DEVTOOLS_SHOT_OUT` (default target/shots/devtools), e.g. `just devtools-shots devtools-elements`.
[group('tern')]
devtools-shots *scenarios:
    cargo run -p tern --locked -- shot {{ if scenarios == "" { "lib/devtools/goldens" } else { replace_regex(scenarios, '(\S+)', 'lib/devtools/goldens/${1}.txt') } }} --dir {{ env("TERN_SHOT_DIR", invocation_directory()) }} --out {{ absolute_path(env("DEVTOOLS_SHOT_OUT", "target/shots/devtools")) }}

# Touch audit of Tern's goldens on an iPhone (390×844 at 3×, the phone shell): every shot gets
# `<shot>.touch.png` outlining covered, cut-off, tiny and invisible controls, colliding and tiny text;
# `target/audit/tern-phone/touch.txt` ranks them. No scenarios: every golden, e.g.
# `just tern-audit git-diff files-git --jobs 4`.
[group('tern')]
tern-audit *scenarios: (assets test_assets)
    cargo run -p tern {{ tern_release }} -- audit --size 390x844@3 --theme dark --prelude app/tern/audit/phone.txt --dir {{ env("TERN_SHOT_DIR", invocation_directory()) }} --out {{ absolute_path("target/audit/tern-phone") }} {{ scenarios }}

# Benchmark Tern's VT core (stencil-term's `examples/bench.rs`) against Ghostty's `ghostty-bench` over
# the same generated corpora: MB/s per corpus and Tern's ratio (tools/tern/vt-bench.ts; Ghostty
# checkout in `GHOSTTY_SRC`, default /work/ghostty), e.g. `just tern-vt-bench --corpus ascii --save base`.
[group('tern')]
tern-vt-bench *args:
    cargo build --release --locked -p stencil-term --features bench --example bench
    bun tools/tern/vt-bench.ts {{ args }}

# Benchmark Tern against Ghostty, kitty and iTerm2 as apps (`--apps ghostty,kitty,iterm2` picks
# them), each in a window on the same grid: CPU and GPU time while the vt-bench corpora stream in
# (`stream`), and over one omp turn with omp's ANSI renderer in each and the Tern Surface Protocol
# in Tern, with the bytes omp sent and read (`omp`). iTerm2 must not be running: its preferences
# are set aside and put back. See tools/tern/window-bench.ts, e.g.
# `just tern-window-bench stream --corpus ascii,gitlog --apps kitty`.
[group('tern')]
tern-window-bench scenario *args:
    cargo build -p tern {{ tern_release }}
    bun tools/tern/window-bench.ts {{ scenario }} {{ args }}

# Film Tern and Ghostty side by side running `time cat` on the same `mixed` corpus at once, on the
# second display (tools/tern/race-video.ts), e.g. `just tern-race-video --size 64`.
[group('tern')]
tern-race-video *args:
    cargo build -p tern {{ tern_release }}
    bun tools/tern/race-video.ts {{ args }}

# Film a time-lapse of real omp sessions answering side by side in Tern: record each session file's
# last turn, then film them (tools/tern/timelapse-video.ts), e.g.
# `just tern-timelapse-video record ~/.omp/agent/sessions/…/a.jsonl …/b.jsonl`, then
# `just tern-timelapse-video film --seconds 16`.
[group('tern')]
tern-timelapse-video *args:
    cargo build -p tern {{ tern_release }}
    bun tools/tern/timelapse-video.ts {{ args }}

# Film Tern's feature showcase: one fix followed from omp's TUI to a pushed tag, in takes scripted
# on a beat grid and cut as lit slabs to a score made from the same beats
# (lib/film/examples/launch-video/film.lua), e.g. `just tern-showcase-video`, a quick look with
# `just tern-showcase-video --draft`, or one take laid out flat: `just tern-showcase-video take agent --sheet`.
[group('tern')]
tern-showcase-video *args:
    cargo build -p tern {{ tern_release }}
    target/release/tern film --run lib/film/examples/launch-video/film.lua {{ args }}

# Fuzz editing Markdown in Rendered mode on a headless Tern (debug build): random typing, editing
# keys, clicks and Source/Rendered switches; every panic, hang or crash is minimized into a
# replayable scenario under target/md-fuzz (tools/tern/md-fuzz.ts), e.g.
# `just tern-md-fuzz --sessions 200 --seed 1` or `just tern-md-fuzz --replay target/md-fuzz/<file>.txt`.
[group('tern')]
tern-md-fuzz *args:
    cargo build -p tern --locked
    bun tools/tern/md-fuzz.ts {{ args }}

# Serve the Tern plugin SDK docs (docs, an mdBook) with live reload.
[group('tern')]
tern-sdk-docs: (assets "docs")
    mdbook serve docs

# Render TSP views written as HTML + CSS, or `.tsp` transcripts, exactly as Tern draws them, to
# light and dark PNGs (`just tern-render --help` for the input language).
[group('tern')]
tern-render *args:
    cargo run -p tern-surface --example surface-render --locked -- {{ args }}

# Re-render the SDK book's figures, docs/figures/*.{html,tsp} → docs/src/figures/*.png
# (all of them, or the given sources).
[group('tern')]
tern-sdk-figures *files:
    #!/usr/bin/env bash
    set -euo pipefail
    shopt -s nullglob
    files=({{ files }})
    [ ${#files[@]} -gt 0 ] || files=(docs/figures/*.html docs/figures/*.tsp)
    cargo run -p tern-surface --example surface-render --locked -- --out docs/src/figures "${files[@]}"

# Build the published Tern plugin SDK site (docs.stencil.so/tern/, deployed by the platform
# repo's `deploy/publish.py docs`) into `out`: the docs mdBook with each page's Markdown beside its HTML
# (`<page>.md`, for agents).
[group('tern')]
tern-sdk-site out="target/tern-sdk-site": (assets "docs")
    #!/usr/bin/env bash
    set -euo pipefail
    out={{ quote(absolute_path(out)) }}
    book=$(mktemp -d)
    trap 'rm -rf "$book"' EXIT
    mdbook build docs --dest-dir "$book"
    rm -rf "$out"
    mkdir -p "$out"
    cp -R "$book/html/." "$book/markdown/." "$out/"

# Re-vendor omp's built-in themes into app/tern/themes/omp.json from the pi checkout
# (`OMP_SRC`, default /work/pi).
[group('tern')]
tern-omp-themes:
    bun tools/tern/omp-themes.ts

# Re-import the file and folder icons (lib/icons/svg/mi-*.svg and the names they go by,
# lib/icons/src/files/table.rs) from a VS Code icon theme extension (default: the newest
# Celestial Icons in ~/.vscode/extensions) and VS Code's built-in language associations.
[group('housekeeping')]
file-icons *args:
    bun tools/icons/file-icons.ts {{ args }}

# Re-record omp's TSP fixtures (app/tern/goldens/fixtures/<name>.jsonl: omp-tools, omp-picker-tree,
# omp-app-git, omp-chat; default all) from the omp on PATH, driven in a headless Tern against a
# scripted local model. omp-chat resumes the session file in `OMP_CHAT_SESSION`, e.g.
# `OMP_CHAT_SESSION=~/.omp/agent/sessions/…/x.jsonl just tern-omp-fixtures omp-chat`.
[group('tern')]
tern-omp-fixtures *names:
    cargo build -p tern --locked
    bun tools/tern/record-omp.ts {{ names }}

# Benchmark Tern's frames over a recorded session ($TERN_BENCH/session: `tern record` of 19 panes
# in 6 tabs, omp chats streaming, tab switches and scrolls, replayed headless with its input);
# `--scenario $TERN_BENCH/omp/bench.txt` plays a dozen recorded omp sessions on a seeded walk
# instead. The recordings are private: TERN_BENCH defaults to ../tern-wip/bench/tern.
# tools/tern/omp-bench.ts records and regenerates them. Headless by default; `--live` in a window.
[group('tern')]
tern-omp-bench *args:
    cargo build -p tern {{ tern_release }}
    bun tools/tern/omp-bench.ts run {{ args }}

# Benchmark a remote session over a phone-like link: a real `tern remote serve --user` with its own
# daemon, a dozen panes (omp surfaces, MB of scrollback, shells, a cat pane typed into), reached
# through a shaped UDP proxy (`default`: 5/2 Mbit/s, 40 ms, 1 s buffer; `bad`: 1.5/0.5 Mbit/s,
# 80 ms, 2 s; `all`): load and reconnect times, bytes, echo (app/tern/examples/remote_bench.rs;
# its omp surfaces from $TERN_BENCH/omp, default ../tern-wip/bench/tern),
# e.g. `just remote-bench all` or `just remote-bench --down 10 --delay 20`.
[group('tern')]
remote-bench *args:
    cargo build -p tern --locked --bin tern --example remote_bench
    target/debug/examples/remote_bench {{ args }}

# Re-render Tern's app icon (app/tern/assets/icon) from its art (tern.svg, tern-small.svg for
# 16–32 px, tern-full.svg, web/favicon.svg): png/tern-N.png, tern.icns, tern.ico, web/ and ios/;
# and the tray's 36 px template mark (app/tern/assets/tray.png) from the tern icon.
[group('tern')]
tern-icons:
    cargo run -p stencil-window --example app-icon --locked -- app/tern/assets/icon tern
    cargo run -p stencil-window --example mask --locked -- app/tern-icons/svg/tern.svg 36 app/tern/assets/tray.png

# Rewrite the macOS bundle's checked-in files (app/tern/assets/macos/Tern.app), which package-tern.sh
# fills with the executables, icons and version, after a change to what `tern bundle` declares.
[group('tern')]
tern-bundle:
    #!/usr/bin/env bash
    set -euo pipefail
    exe=$(mktemp -d)/tern
    touch "$exe"
    out=app/tern/assets/macos
    cargo run -p tern --bin tern --locked -- bundle --exe "$exe" --helper "$exe" \
        --icns app/tern/assets/icon/tern.icns --version @VERSION@ --out "$out"
    find "$out" -type d \( -name MacOS -o -name Resources \) -prune -exec rm -r {} +

# ---------------------------------------------------------------------------
# UI bench
# ---------------------------------------------------------------------------

# Release-build the four ui-bench apps (bench/perf: StencilKit, GPUI, Rune, Electron) on Linux.
# The environment overrides outrank a machine's ~/.cargo/config.toml (xeon's sets release
# `lto = false` and `incremental = true`), so the Rust apps build with thin LTO and no incremental;
# the repo's .cargo/config.toml adds force-frame-pointers to all three.
[group('bench')]
[linux]
ui-bench-build:
    cd bench && CARGO_PROFILE_RELEASE_LTO=thin CARGO_INCREMENTAL=0 cargo build --release
    cd bench/perf/gpui && ./unthrottle.sh && CARGO_PROFILE_RELEASE_LTO=thin CARGO_INCREMENTAL=0 cargo build --release
    cd bench/perf/rune && CARGO_PROFILE_RELEASE_LTO=thin CARGO_INCREMENTAL=0 cargo build --release
    cd bench/perf/electron && bun install --frozen-lockfile

# Benchmark StencilKit against Electron, GPUI and Rune on the same pages (bench/perf/SPEC.md): launch
# time, memory, CPU and frame pacing of each app's whole process tree, on the NVIDIA GPU under a
# headless 60 Hz Xorg (`--display xvfb` for software rendering). Writes
# bench/perf/results/<date>-<host>-<display>.{json,md}; methodology in bench/perf/README.md.
# Run on the Linux bench box after bench/perf/sync.sh, e.g. `just ui-bench --cases startup`.
[group('bench')]
[linux]
ui-bench *args: ui-bench-build
    bun bench/perf/bench.ts {{ args }}

# Release-build the four ui-bench apps on macOS: the same profile overrides as on Linux (this
# Mac's ~/.cargo/config.toml also overrides release lto and incremental), for GPUI a DEVELOPER_DIR
# at Xcode, whose Metal compiler its build script needs (Command Line Tools have none), and for Rune
# its pinned sources with bench/perf/rune/unthrottle.patch (macOS only; Linux builds pristine).
[group('bench')]
[macos]
ui-bench-build:
    cd bench && CARGO_PROFILE_RELEASE_LTO=thin CARGO_INCREMENTAL=0 cargo build --release
    cd bench/perf/gpui && ./unthrottle.sh && DEVELOPER_DIR="${DEVELOPER_DIR:-/Applications/Xcode.app/Contents/Developer}" CARGO_PROFILE_RELEASE_LTO=thin CARGO_INCREMENTAL=0 cargo build --release
    cd bench/perf/rune && ./unthrottle.sh && CARGO_PROFILE_RELEASE_LTO=thin CARGO_INCREMENTAL=0 cargo build --release --config target/patched/config.toml
    cd bench/perf/electron && bun install --frozen-lockfile

# Benchmark StencilKit against Electron, GPUI and Rune on this Mac (bench/perf/SPEC.md): each app opens
# 1280x800 on the main display, at its scale, and paces to its refresh; the harness samples each app's
# process tree through libSystem. Windows appear on screen: leave the machine alone while it runs.
# Writes bench/perf/results/<date>-<host>-macos.{json,md}; methodology in bench/perf/README.md.
[group('bench')]
[macos]
ui-bench *args: ui-bench-build
    bun bench/perf/bench.ts {{ args }}

# Tokens an LLM agent (pi's omp, from ../pi) spends building the same designs (a still dashboard, an
# animation) in StencilKit, Electron and GPUI (bench/friend/README.md), e.g.
# `just ui-agent-bench --model anthropic/claude-sonnet-5-5 --tasks motion`.
# Writes bench/friend/results/<label>/{result.json,report.md}. macOS only (GPUI's offscreen shot).
[group('bench')]
[macos]
ui-agent-bench *args:
    bun bench/friend/bench.ts {{ args }}

# Delete the benchmarks' build outputs, all rebuilt on the next run: bench/'s, GPUI's and
# Rune's target/ (the unthrottle-patched sources with them), Electron's node_modules/, and
# ui-agent-bench's cache (its Cargo build dir, StencilKit snapshot, templates and installs).
# Results stay.
[group('bench')]
clean-bench:
    rm -rf bench/target bench/perf/gpui/target bench/perf/rune/target bench/perf/electron/node_modules
    rm -rf "$HOME/.cache/ui-agent-bench"

# ---------------------------------------------------------------------------
# Web
# ---------------------------------------------------------------------------

# Build Tern's web client (`tern-web`), its page, web manifest and icons
# (app/tern/assets/icon/web) into target/tern-web, which
# `tern web serve` serves (open the address it prints; needs a WebGPU browser).
[group('web')]
tern-web:
    wasm-pack build app/tern-web --profile wasm-player --target web --no-pack --out-name stencil_tern_web --out-dir ../../target/tern-web/pkg
    cp app/tern-web/index.html app/tern-web/manifest.webmanifest app/tern-web/bootstrap.js app/tern-web/bootstrap.json app/tern/assets/icon/web/* target/tern-web/

# Build Tern's pane player (`tern-player`: `.ompcast` v2 recordings
# on a WebGPU canvas; the live clip viewer serves it) into target/tern-player/pkg.
[group('web')]
tern-player:
    wasm-pack build app/tern-player --profile wasm-player --target web --no-pack --out-name tern_player --out-dir ../../target/tern-player/pkg

# Bundle Twemoji for every platform and rebuild the web's Inter and DejaVu Sans text fallbacks.
[group('web')]
web-fonts:
    uv run lib/theme-geist/tools/web-fonts.py

# Typecheck Tern's web client for wasm32 (the tern library and its web entry).
[group('web')]
check-tern-web:
    cargo check -p tern-web -p tern --lib --locked --target wasm32-unknown-unknown

# ---------------------------------------------------------------------------
# iOS
# ---------------------------------------------------------------------------

# Build Tern.app for an iOS device into target/ios/device (signed with TERN_IOS_IDENTITY + TERN_IOS_PROFILE).
[group('ios')]
tern-ios *args:
    tools/ios/build.sh device {{ args }}

# TERN_IOS_IDENTITY defaults to Can's development certificate. Each TERN_IOS_PROFILE* defaults to
# the newest of Xcode's `iOS Team Provisioning Profile: <bundle id>` for its bundle, which
# `tern-ios-profiles` makes and which grant push, the app group and the extensions. Without the
# app's, the app is signed with Xcode's `iOS Team Provisioning Profile: *` (regenerated, under a new
# file name, whenever Xcode registers a device), which grants neither push nor the app group;
# build.sh leaves out each extension without a profile. args go to build.sh. Prints cargo's
# `Finished` line, build.sh's warnings and the app path, or on failure the compiler errors (else the
# log's last 20 lines: actool, codesign, …). A locked login keychain (as over SSH, where codesign
# can't ask for it and fails with errSecInternalComponent) is unlocked first, asking for its password.
# Build a signed Tern.app for an iOS device and verify its signature (`signed-ok`), e.g. `just tern-ios-signed --release`.
[group('ios')]
tern-ios-signed *args:
    #!/usr/bin/env bash
    set -euo pipefail
    export TERN_IOS_IDENTITY="${TERN_IOS_IDENTITY:-86C0142AEA0EEC36A960B468125EBA61C1C3CCDF}"
    # Name<TAB>file of each profile in Xcode's directory, newest first.
    profiles=$(ls -t "$HOME/Library/Developer/Xcode/UserData/Provisioning Profiles/"*.mobileprovision |
        while IFS= read -r file; do
            printf '%s\t%s\n' "$(security cms -D -i "$file" 2>/dev/null | plutil -extract Name raw -o - -)" "$file"
        done)
    pick() { awk -F'\t' -v name="$1" '$1 == name { print $2; exit }' <<<"$profiles"; }
    if [[ -z ${TERN_IOS_PROFILE:-} ]]; then
        TERN_IOS_PROFILE=$(pick 'iOS Team Provisioning Profile: so.stencil.tern')
        if [[ -z $TERN_IOS_PROFILE ]]; then
            echo "tern-ios-signed: no profile for so.stencil.tern (just tern-ios-profiles makes it):" \
                "signing with the team's wildcard one, without push" >&2
            TERN_IOS_PROFILE=$(pick 'iOS Team Provisioning Profile: *')
        fi
    fi
    export TERN_IOS_PROFILE="${TERN_IOS_PROFILE:?no 'iOS Team Provisioning Profile: *' in Xcode}"
    export TERN_IOS_PROFILE_NOTIFY="${TERN_IOS_PROFILE_NOTIFY:-$(pick 'iOS Team Provisioning Profile: so.stencil.tern.TernNotify')}"
    export TERN_IOS_PROFILE_ACTIVITY="${TERN_IOS_PROFILE_ACTIVITY:-$(pick 'iOS Team Provisioning Profile: so.stencil.tern.TernActivity')}"
    export TERN_IOS_PROFILE_SHARE="${TERN_IOS_PROFILE_SHARE:-$(pick 'iOS Team Provisioning Profile: so.stencil.tern.TernShare')}"
    if ! security show-keychain-info >/dev/null 2>&1; then
        security unlock-keychain
    fi
    log=$(mktemp)
    trap 'rm -f "$log"' EXIT
    if ! tools/ios/build.sh device {{ args }} >"$log" 2>&1; then
        grep -A1 '^error' "$log" || tail -n 20 "$log"
        exit 1
    fi
    grep -E 'Finished `|^build\.sh: |Tern.app$' "$log"
    codesign --verify --strict target/ios/device/Tern.app && echo signed-ok

# Make or renew, through Xcode's account, the development profiles `tern-ios-signed` signs with
# (push, app group, extensions); again after adding a device.
[group('ios')]
tern-ios-profiles:
    tools/ios/dev-profiles.sh

# DEVICE is a name or id from `xcrun devicectl list devices`, or `iphone`/`ipad`: the one paired
# device of that kind. Runs share target/ios/device/Tern.app, which each rebuilds from scratch, so
# concurrent ones (`tern-ipad-run` beside `tern-ios-run`) take turns: build, install and launch.
# Build a signed release Tern.app (`tern-ios-signed`), install it on DEVICE and launch it.
[group('ios')]
tern-ios-run device="iphone":
    mkdir -p target/ios
    lockf -k target/ios/device.lock "{{ just_executable() }}" _tern-ios-install '{{ device }}'

# tern-ios-run's work, under its lock.
[private]
_tern-ios-install device: (tern-ios-signed "--release")
    #!/usr/bin/env bash
    set -euo pipefail
    export DEVELOPER_DIR="${DEVELOPER_DIR:-/Applications/Xcode.app/Contents/Developer}"
    device='{{ device }}'
    if [[ $device == iphone || $device == ipad ]]; then
        json=$(mktemp)
        trap 'rm -f "$json"' EXIT
        xcrun devicectl list devices --quiet --json-output "$json"
        ids=$(jq -r --arg kind "$device" '.result.devices[] | select(.hardwareProperties.reality == "physical"
            and (.hardwareProperties.deviceType | ascii_downcase) == $kind
            and .connectionProperties.pairingState == "paired")
            | .hardwareProperties.udid' "$json")
        if [[ $(grep -c . <<<"$ids") != 1 ]]; then
            echo "tern-ios-run: pass DEVICE; paired $device devices: ${ids:-none}" >&2
            exit 1
        fi
        device=$ids
    fi
    app=target/ios/device/Tern.app
    xcrun devicectl device install app --quiet --device "$device" "$app"
    bundle=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$app/Info.plist")
    xcrun devicectl device process launch --quiet --device "$device" --terminate-existing "$bundle"
    echo "launched $bundle on $device"

# Build a signed release Tern.app and run it on the one paired iPad (`tern-ios-run ipad`).
[group('ios')]
tern-ipad-run: (tern-ios-run "ipad")

# Build Tern.app for the simulator, install, launch it (args after `--` go to Tern) and screenshot.
[group('ios')]
tern-ios-sim *args:
    tools/ios/run-sim.sh {{ args }}

# ---------------------------------------------------------------------------
# Android
# ---------------------------------------------------------------------------

# Build target/android/Tern.apk (arm64; debug-signed unless TERN_ANDROID_KEYSTORE is set), e.g. `just tern-android --release`.
[group('android')]
tern-android *args:
    tools/android/build.sh {{ args }}

# Build Tern.apk, boot an emulator (the first AVD), install, launch and screenshot to target/android/shot.png.
[group('android')]
tern-android-emu *args:
    tools/android/run-emu.sh {{ args }}

# Typecheck Tern for Android.
[group('android')]
check-tern-android:
    #!/usr/bin/env bash
    set -euo pipefail
    source tools/android/env.sh
    cargo check -p tern --locked --target aarch64-linux-android
    cargo check -p tern --locked --target x86_64-linux-android

# ---------------------------------------------------------------------------
# Housekeeping
# ---------------------------------------------------------------------------

# Translate new UI strings and repair broken ones in {lib,app}/**/locales/*.toml through the model proxy on :4000. Options: --dry-run, --langs de,fr, --files app/tern/, --seed (see tools/i18n/translate.py).
[group('housekeeping')]
translate *args:
    uv run tools/i18n/translate.py {{ args }}

alias i18n := translate

[group('housekeeping')]
clean:
    cargo clean

# Reproduce CI locally before pushing.
[group('housekeeping')]
ci: fmt-check clippy check-macos check-windows test
