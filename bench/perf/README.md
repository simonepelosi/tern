# ui-bench

StencilKit (this repo's UI stack: `lib/ui`, `layout`, `text`, `gfx`, `window`) against Electron, GPUI (Zed's UI framework) and Rune (Anomaly's GPU-rendered Rust UI framework) on the same six pages, measured from outside each app by one harness. [SPEC.md](SPEC.md) is the contract the four implementations follow: the markup of every case, the one stylesheet (`shared/bench.css`), the data module every string and every frame's state comes from (`shared/data.js`, byte-identical Rust port `shared/data.rs`), the command line and the stdout protocol. Each implementation's README lists the framework idioms it uses and what its `first_frame` event means.

| case | what it measures |
| --- | --- |
| `startup` | a settings page: launch to first frame, memory, CPU while idle |
| `list` | 10,000 rows, all in the tree, scrolled 120 px per frame for 600 frames |
| `list-idiomatic` | the same with only a window of rows mounted (Electron recycled DOM rows, GPUI `uniform_list`, Rune `virtual_rows`, StencilKit's virtual list) |
| `text` | ~18,000 words of styled prose re-wrapped to a new width every frame, 360 frames |
| `grid` | 640 ticker cells, 160 text and class updates per frame, 600 frames |
| `anim` | 1,000 cards moved and faded every frame, 600 frames |

Every animated case runs exactly its number of frames whatever the speed: a slow app takes longer, it never skips a state.

## Running

Edit locally, then mirror the checkout to the bench box and run there:

```sh
bench/perf/sync.sh                 # rsync to xeon.internal:ui-bench/tern, writes bench/perf/REV there
ssh xeon.internal
cd ui-bench/tern && just ui-bench      # builds the four apps, then runs bun bench/perf/bench.ts
```

`just ui-bench-build` builds the apps (Linux only):

```sh
cd bench && CARGO_PROFILE_RELEASE_LTO=thin CARGO_INCREMENTAL=0 cargo build --release
cd bench/perf/gpui && ./unthrottle.sh && CARGO_PROFILE_RELEASE_LTO=thin CARGO_INCREMENTAL=0 cargo build --release
cd bench/perf/rune && CARGO_PROFILE_RELEASE_LTO=thin CARGO_INCREMENTAL=0 cargo build --release
cd bench/perf/electron && bun install --frozen-lockfile
```

The environment overrides matter: xeon's `~/.cargo/config.toml` sets release `lto = false` and `incremental = true`, which outrank `Cargo.toml`; the overrides give the three Rust apps the same thin LTO, `opt-level = 3`, `codegen-units = 16` and no incremental compilation. The repo's `.cargo/config.toml` adds `-C force-frame-pointers=yes` on Linux to all three (the GPUI and Rune apps live under the repo, so Cargo reads that file too). Electron is the prebuilt release binary from npm.

Options (the header of `bench.ts` lists them too):

| option | default | |
| --- | --- | --- |
| `--frameworks` | `stencil,electron,gpui,rune` | |
| `--cases` | all six | |
| `--runs N` | 5, `startup` 20 | measured runs per framework × case |
| `--warmup N` | 1 | discarded runs per framework × case before the measured ones |
| `--frames N` | per SPEC | shortens the animated cases (smoke runs only) |
| `--idle-ms MS` | 3000 | `startup`'s idle period |
| `--unthrottled` | off | passed to the apps; results go to a separate `-unthrottled` file |
| `--display` | `nvidia` | `nvidia`: headless Xorg on the GPU; `xvfb`: software rendering |
| `--display-num` | 95 (`nvidia`), 94 (`xvfb`) | |
| `--cpus` / `--x-cpus` / `--harness-cpus` | `0-7` / `8-9` / `10-13` | `--cpus none` disables pinning |
| `--noise-host` / `--noise-cpuset` | 2 / 0.1 cores (macOS: 3 / –) | thresholds that flag a run as noisy |
| `--drop-noisy` | off | leave noisy runs out of the medians |
| `--app NAME=CMD` | | adds or replaces a launch command (testing the harness) |
| `--out DIR` | `bench/perf/results` | |

Output: `results/<date>-<host>-<display>[-unthrottled].json` (macOS: `<date>-<host>-macos`) holds every raw run (events, the 50 ms sample series, every metric, noise, GPU and validation results) plus the environment; the `.md` next to it has one table per case. Each run's stderr goes to `target/ui-bench/<stem>/`.

## Display and GPU

The default display is a headless Xorg on an NVIDIA GeForce RTX 5070 (proprietary driver, open kernel module; the driver version is in each result), started by the harness through `sudo -n` with [xorg-nvidia.conf](xorg-nvidia.conf). No monitor is attached, so the configuration tells the driver one is (`ConnectedMonitor DFP-0`) and gives it an EDID the harness generates (`edid1080p60` in `bench.ts`, one CEA-861 1080p60 timing: 148.5 MHz dot clock, 2200 × 1125 total). The GPU then scans out a real 1920 × 1080 mode at 60.00 Hz and RandR reports it, so every framework paces to the same hardware vblank; the harness checks `xrandr --verbose` at start and records the mode (dot clock and refresh) in the results. All four apps render on the GPU: StencilKit, GPUI and Rune (through wgpu) on Vulkan, Chromium through its GPU process. After each run the harness reads `/proc/<pid>/maps` of every process in the app's tree and marks the run invalid if no NVIDIA driver library is mapped, which catches a silent fall-back to software rendering (the Vulkan loader also maps Mesa's llvmpipe while enumerating devices, so its presence alone means nothing).

There is no window manager and no compositor: windows are 1280 × 800 at (0, 0), each app presents straight to the X server. A desktop compositor would add its own latency and copy for every app alike; Wayland is not measured.

`nvidia-smi` is read before and after each case (P-state, clocks, power, temperature) and polled every 500 ms during runs; each run records mean and peak utilization, mean clocks and power over its measured window. GPU clocks are not locked (the driver's default boost behaviour), and `utilization.gpu` is the driver's coarse "a kernel was running" ratio, not a per-app GPU time, so it is a sanity signal rather than a cost metric.

`--display xvfb` is the fallback when no GPU is available: Xvfb on `:94`, software rendering throughout (StencilKit, GPUI and Rune through Vulkan on Mesa llvmpipe, Chromium through Mesa's software GL). With the NVIDIA driver installed, Vulkan apps would otherwise render on the GPU and copy into Xvfb while Chromium rasterizes in software, so in this mode only the harness points the driver loaders at Mesa for every app alike (`VK_DRIVER_FILES`/`VK_ICD_FILENAMES` = `lvp_icd.x86_64.json`, `__GLX_VENDOR_LIBRARY_NAME=mesa`, `__EGL_VENDOR_LIBRARY_FILENAMES` = Mesa's), and a run that maps an NVIDIA library anyway is invalid. Its numbers are not comparable with the GPU ones and say more about each software rasterizer than about the frameworks. Xvfb has no vblank and its RandR mode reports 0 Hz, so each framework falls back to its own timer: GPUI to a 16 ms timer (62.5 Hz), StencilKit and Rune to 60 Hz, Chromium assumes 60 Hz.

## CPU placement

The bench box is a Xeon w9-3495X (56 cores, 112 threads, one socket, one NUMA node; `lscpu` shows cpu N and N + 56 as the two hyperthreads of core N). Its kernel runs `nohz_full=8-55,64-111 rcu_nocbs=8-55,64-111`, which leaves cores 0-7 (threads 0-7 and 56-63) as housekeeping cores.

- Each app run is pinned with `taskset` to cpus 0-7: eight distinct physical cores, one hyperthread each; their siblings 56-63 are left idle (the harness checks the topology in sysfs and refuses SMT siblings or overlap). Eight cores is a laptop-class budget, the same for every app; without pinning, a multi-threaded renderer would scale with this machine's 112 threads and the results would describe the box rather than the framework.
- The housekeeping cores are chosen deliberately although they take interrupts (`/proc/irq/default_smp_affinity` is 0-7) and kernel housekeeping: on a `nohz_full` cpu, a thread that runs without entering the kernel has its CPU time (utime, stime and `sum_exec_runtime`) brought up to date only by the residual 1 Hz tick, so `/proc` shows it in one-second steps and loses up to a second when a process exits. Measured with a spinning test process, the error was hundreds of milliseconds per sample; on the housekeeping cores the same process tracked exactly. Correct CPU accounting beats the lower jitter of a tickless core, and the interference that lands on cores 0-7 is measured per run (see Noise). The harness refuses app cpus inside `nohz_full`.
- The X server runs on cpus 8-9 and the harness (its main thread, its sampler thread and `nvidia-smi`) on 10-13, so neither competes with the app.
- The CPU frequency is not fixed: the `intel_pstate` driver with the `powersave` governor and `balance_performance` energy preference (recorded per result), turbo up to 4.8 GHz. Every app sees the same policy; runs are interleaved so that drift spreads evenly.

## One run

1. Wait `--cooldown-ms` (1 s), read `/proc/loadavg`.
2. Spawn the app detached (own session and process group) under `taskset`, from the repo root, with the harness's environment plus `DISPLAY` and `NODE_ENV=production`, minus `WAYLAND_DISPLAY` (so Chromium and the Rust apps pick X11 on their own), plus on `--display xvfb` the driver-loader variables above. Nothing framework-specific is set: scale factor, GPU selection, vsync and Chromium switches are each app's own business (see their READMEs). Electron launches the real binary `node_modules/electron/dist/electron` with the app directory, not the Node wrapper script.
3. Read stdout as JSON Lines and stamp each line with `performance.now()` when it arrives. The harness's main thread does nothing else during a run (sampling runs in a worker thread), so a stamp is late only by pipe and event-loop latency, the same for every app. Other stdout lines are ignored; stderr goes to the run's log.
4. On `done`, read the window's geometry with `xdotool` (outside every measured window), SIGTERM the app's root process, wait up to 3 s for its whole tree to exit, then SIGKILL the process group and any remaining tree member. Only the root is sent SIGTERM because Chromium's browser process shuts its helpers down itself and treats a zygote or GPU process killed under it as a crash. A run that exceeds its timeout (60 s + 0.5 s per frame; `startup` 30 s + idle) is killed and invalid.

## Sampling

A worker thread samples the app's process tree every 50 ms and at the moment each `first_frame`, `start` and `done` line arrives:

- **Tree.** Every sample scans all of `/proc/*/stat` (~1,400 processes, ~6 ms, on the harness's cores). The tree is the root, its descendants by ppid, and every process in the root's session (a double-forked helper reparented to init stays in); membership is sticky until a process exits. Electron typically shows 8 processes, the Rust apps 1.
- **CPU time** of the tree is the sum over live members of utime + stime + cutime + cstime. When a member exits, its CPU moves into its parent's cutime/cstime if the parent reaps it; otherwise (an orphan) its last-seen total is kept, so CPU never vanishes from the sum and never counts twice. `/proc` reports these in 10 ms ticks per process. Verified with a fake app that spins one core in a child for the whole run and spends 400 ms in a reaped child plus 400 ms in an orphaned grandchild: the measured tree CPU matched wall time + 800 ms + its own.
- **Memory** is PSS from `/proc/<pid>/smaps_rollup`, summed over the tree: shared pages (Chromium's libraries shared between its processes, for instance) are split between the processes that map them, so the sum counts each page once. Read every 200 ms (it walks page tables) and at `done`; peak and end values are reported. A process whose `smaps_rollup` is unreadable makes the run invalid rather than silently undercounted. VRAM is not counted.
- **Processes and threads**: peak counts over the run.
- **X server CPU** (Xorg or Xvfb, read the same way) is reported separately: presenting a frame costs CPU there too, differently per framework.

## Validation

A run is valid only if: `ready` arrived before `first_frame` with `case` and `checksum` equal to `checksum(case)` from `shared/data.js` (startup `b444f2aa`, list and list-idiomatic `36c0eb66`, text `9790dbe9`, grid `12bf99f2`, anim `468fb0a5`); animated cases sent `start` and a `done` with `frames` equal to the frames requested, exactly that many `intervals_ms` and a positive `wall_ms`; grid's `final` equals `gridFinalChecksum(frames)` (`fc7378c9` for 600); the visible window titled `ui-bench <framework> <case>` is 1280 × 800; the app did not exit before `done` or time out; on the GPU display, an NVIDIA library is mapped; PSS was readable. Invalid runs stay in the JSON with their reasons and are left out of every median. The checksums cover text, not pixels. For `list-idiomatic` the checksum covers all 10,000 rows in the model, while `nodes` counts only the elements built at `ready`.

## Metrics

| metric | definition |
| --- | --- |
| launch → first frame (ms) | spawn to the arrival of `first_frame` (warm page cache: the warmup run loaded the binaries) |
| launch → ready (ms) | spawn to `ready` |
| CPU to first frame (ms) | tree CPU at `first_frame` |
| idle CPU (% of a core) | tree CPU from `first_frame` to `done` (`startup`'s idle period) over that wall time |
| idle PSS (MiB) | tree PSS at `done`, after the idle period |
| fps | `frames / wall_ms` as the app reports it (frame 0's callback to the one after frame N-1) |
| CPU / frame (ms), CPU (% of a core) | tree CPU from `start` to `done`, per frame and over that wall time |
| X server CPU / frame (ms) | the X server's CPU over the same window, per frame |
| interval p50 / p95 / p99 / max (ms) | over the app's `intervals_ms` (linear interpolation) |
| > 1.5× p50 (%) | share of intervals longer than 1.5 × the run's median interval (hitches against the app's own cadence) |
| > 25 ms (%) | share of intervals longer than 1.5 × 16.67 ms (missed 60 Hz frames) |
| GPU busy (%) | mean `nvidia-smi` utilization over the measured window |
| peak PSS (MiB), processes, threads | maxima over the run |
| footprint (MiB) | on disk: the release binary for StencilKit, GPUI and Rune (they embed the Geist fonts); Electron's `dist/` plus its app directory plus the two Geist files its page loads. The stripped size of the main binary is shown too. System libraries (Vulkan loader, X11, fontconfig, glibc) are excluded for every app. |

## Statistics

Runs are interleaved: for each case, the warmups and then the measured repetitions go round the frameworks, rotating which one goes first on every repetition, so slow drift (thermal, background load, frequency) spreads across all of them instead of landing on one. Each table cell is the median over the valid runs with the 25th–75th percentiles in brackets (linear interpolation; with 5 runs the quartiles are the 2nd and 4th values). Differences inside the brackets are not meaningful. The JSON keeps every raw run, the sample series and the frame intervals, so any other statistic can be recomputed.

## Noise

The box is shared (a Windows VM with 48 unpinned vCPUs, other users' builds). For each run's measured window (spawn to `done` for `startup`, `start` to `done` otherwise) the harness records, from `/proc/stat` and process times:

- `host_other_cores`: busy CPU on the whole host minus the app tree, the X server and the harness, in cores;
- `cpuset_other_cores`: busy CPU on the app's cpus minus the app tree (anything else that ran on its cores; `/proc/stat` is tick-sampled, so values near zero can come out slightly negative);
- `siblings_cores`: busy CPU on the app cores' idle hyperthreads (contention through SMT);
- `qemu_cores`, `x_cores`, `harness_cores`.

A run is flagged noisy when `host_other_cores` exceeds 2 or `cpuset_other_cores + siblings_cores` exceeds 0.1. Noisy runs are counted in the tables and kept in the medians unless `--drop-noisy` is given; publishable results come from a run with no flagged runs.

## Environment

Each result records the CPU model, governor, energy preference, `intel_pstate` state, kernel and command line, THP mode, memory, load average, the X server version and RandR mode, `vulkaninfo --summary` and `glxinfo -B` from the bench display, the Mesa and NVIDIA packages, `nvidia-smi` state, Electron/Chromium/Node/V8 versions (from the Electron binary), the GPUI version (from `gpui/Cargo.lock`), the StencilKit revision (`REV`, written by `sync.sh`: the local `HEAD` and whether the tree was dirty), Bun and rustc versions, the qemu processes present and the cpu assignment.

## Threats to validity

- **Warm starts only.** The warmup run puts every binary in the page cache; cold start (Electron reads ~270 MB) is not measured.
- **Event timing is the app's word.** Frame intervals are measured inside each app at its per-frame callback, not at scanout. `first_frame` means "presented" or "submitted for presentation" depending on what the framework exposes; each implementation's README says which.
- **Different process models.** Electron's numbers include its browser, GPU, renderer, zygote and utility processes; StencilKit, GPUI and Rune are one process. That is the cost a user pays, but per-process attribution is not reported.
- **No compositor, no window manager, one 60 Hz display at scale 1.** HiDPI, Wayland, multi-monitor and compositor interactions are out of scope.
- **The machine is not a laptop.** A workstation Xeon with a 105 MB L3 and a desktop GPU; pinning to eight cores bounds parallelism but not cache size or memory bandwidth. Frequency is not fixed.
- **Shared box.** Background load is measured and flagged, not prevented; interrupts and kernel housekeeping land on the app's cores by design (see CPU placement).
- **Measurement resolution.** Process CPU times come in 10 ms ticks per process per reading; over a 3 s idle period an eight-process tree can be off by a few percent of a core, over animated runs (≥ 6 s) the error is well under 1 %. A short-lived orphan's CPU since the last 50 ms sample is lost. PSS peaks are sampled every 200 ms.
- **The harness costs CPU** (about 0.3 of a core for `/proc` scanning, plus `nvidia-smi` polling), on its own cores and the same for every app.
- **Idioms.** "Best foot forward" allows each framework's documented performance idioms; what each implementation used is in its README, and `list` versus `list-idiomatic` separates the brute-force tree from the idiomatic one.
- **Software fallback.** Results from `--display xvfb` measure software rasterizers (llvmpipe, Chromium's software path) and must not be mixed with GPU results.

## macOS

`just ui-bench` also runs on a Mac (measured on an M4 Max: 12 performance + 4 efficiency cores, 40-core GPU, 128 GB). `just ui-bench-build` builds with the same profile overrides as on Linux plus `DEVELOPER_DIR` pointing at Xcode for GPUI, whose build script compiles its Metal shaders with `xcrun metal` (Command Line Tools have no Metal compiler). Rune is built from its pinned sources with `rune/unthrottle.patch` applied, which on macOS alone makes `--unthrottled` unpaced (see `rune/README.md`). Results go to `results/<date>-<host>-macos[-unthrottled].{json,md}`, whose header names macOS, the chip and the refresh rate. The cpu and display options are Linux-only and are refused. What differs from Linux:

- **A real display and a compositor.** There is no X server. Each app opens its 1280 × 800 window at (0, 0), which is on the main display (here 5120 × 2160 at 165 Hz, scale 1). Each app activates itself and brings its window to the front, so the window is never occluded or throttled. Each app paces at the display's 165 Hz, a 6.06 ms frame budget. WindowServer composites every window, which Linux, with no compositor, does not. Its CPU and GPU cost is not readable without root and is not attributed to the app. The extra column `> 9.09 ms, 1.5 refreshes (%)` (`missed_refresh_pct`, 1.5 × 1000 / refresh) counts missed refreshes; `> 25 ms` keeps its Linux definition. With `--unthrottled` the apps render without vsync, so fps measures throughput. The results go to `-macos-unthrottled`, the header says so, and the Markdown leaves out the missed-refresh column, which the JSON still records. The harness inspects no native windows, so the window check uses `first_frame`'s own `scale`, `width` and `height`, which must be the main display's scale (1 on the M4 Max's display, 2 on a Retina one), 1280 and 800. Results at different scales are not comparable: a 2× window has four times the pixels, and its surfaces count toward the footprint. A run whose `first_frame` lacks them is invalid. On Linux the same fields are checked when present, next to `xdotool`. All four render through Metal: StencilKit and GPUI directly, Rune through wgpu, Chromium in its GPU process. No software-fallback check is made.
- **No pinning.** macOS has no CPU affinity API: affinity tags are hints, and Apple Silicon ignores them. Every app may use all 16 cores, so a parallel renderer can scale further than on Linux's 8 pinned cores. The apps run at default QoS, which the scheduler places on performance cores first. The harness's sampler thread sets itself to utility QoS (`pthread_set_qos_class_self_np`), and the GPU poller runs under `taskpolicy -c utility`. The main thread, which stamps the apps' stdout lines, stays at default. The marker samples still land within 0.2 ms of the line that triggers them.
- **Sampling through libSystem** (`darwin.ts`, `bun:ffi`, no root):
  - **Tree.** The tree is the root, its descendants by `proc_listchildpids` (unreaped zombies included) and everything in the root's process group. libproc has no session filter. Apps are spawned in their own session and group, so the group is what Linux's session catches. Membership is sticky until a process is reaped; `ri_proc_start_abstime` tells a reused pid apart.
  - **CPU.** CPU is `proc_pid_rusage(RUSAGE_INFO_V4)`: `ri_user_time + ri_system_time` plus the reaped children's `ri_child_user_time + ri_child_system_time`. Departed members are handled as on Linux. On Apple Silicon these are Mach absolute time units, 125/3 ns on the M4 Max, converted with `mach_timebase_info`. They are exact, not ticks.
  - **Verification.** A fake app checked the accounting. One child spun for the whole run, a reaped child burned 400 ms and an orphaned grandchild burned 400 ms during the measured window. The app also reported its own tree CPU (`CLOCK_PROCESS_CPUTIME_ID` of every member, through shared memory). Launch, idle and animated CPU matched within 1–5 ms, except that the orphan's CPU since the last 50 ms sample is lost (≈ 25 ms on average), as on Linux.
  - **Threads.** Thread counts come from `proc_pidinfo(PROC_PIDTASKINFO)`.
- **Memory is `phys_footprint`, not PSS.** `ri_phys_footprint` is Activity Monitor's "Memory" column. The harness sums it over the tree at every 50 ms sample (it is cheap here) and reports the peak and the value at `done`. The JSON keeps the Linux keys (`idle_pss_mib`, `peak_pss_mib`, `end_pss_mib`) so `charts.ts` reads both platforms, while the Markdown says phys_footprint. A footprint counts a process's dirty private memory, its compressed and swapped pages, and the IOKit and Metal memory it owns. On unified memory that memory includes GPU buffers, textures and drawable IOSurfaces. Clean pages of shared libraries are not counted, and shared memory is not split between processes the way PSS splits it. macOS numbers therefore include GPU memory, which the Linux PSS left out (VRAM), and are not comparable with them. A known allocation checks out: 96 MiB in the fake app plus 32 MiB in its child read 130.6 MiB, about 2.6 MiB of it baseline.
- **Noise.** Host CPU comes from the per-cpu counters of `host_processor_info(PROCESSOR_CPU_LOAD_INFO)`, which count in 10 ms ticks. `host_statistics(HOST_CPU_LOAD_INFO)` is not used because it advances in bursts about a second apart. `host_other_cores` is the host's busy CPU minus the app tree and the harness, including WindowServer compositing the app's own frames. `harness_cores` is recorded too. There is no cpuset, SMT sibling, qemu or X server figure. The Mac is the user's workstation, with chat apps, a browser, other agents' builds and two displays, so a run is flagged noisy above 3 other cores. That leaves at least 9 of the 12 performance cores to the app, which uses up to ~1.6 cores (Electron), and to WindowServer. Above that, P-cluster contention and the shared memory bandwidth begin to show in CPU per frame. Even an idle desktop of this kind uses 0.5–1.5 cores. Publishable numbers need a quiet machine: no builds, other apps quit, and no noisy runs.
- **GPU** utilization is read from `ioreg -r -d 1 -c IOAccelerator` (`PerformanceStatistics`: `Device`, `Renderer` and `Tiler Utilization %`) once a second, without root. It covers the whole GPU, WindowServer and other apps included, so like `nvidia-smi`'s figure it is a sanity signal, not a cost.
- **Footprint.** The byte sum of logical file sizes is used as on Linux (`lstat`, symlinks not followed). Electron's figure is `dist/Electron.app`, holding Chromium, Node, the helper apps and the frameworks, plus the app directory and the two fonts. Its "main binary" is `Electron Framework.framework/Versions/A/Electron Framework`, because the `Contents/MacOS/Electron` launcher is a 33 KB stub; that dylib is stripped with `strip -x`, which keeps its exports. The Rust binaries are stripped with plain `strip`.
- **Environment.** Each result records the platform, the macOS version and build, the CPU with its P/E split, memory, the kernel, the load average, the power source and low-power mode, the GPU (model, cores, Metal family), every display with the main one's resolution and `refreshHz`, the Xcode directory and SDK, and the versions recorded on Linux. Linux results now record `platform` and `refreshHz` too.

## Results

2026-12-19, two machines, `--unthrottled` (vsync off in all four, so frames per second measure throughput); Electron 45.7.0 (Chromium 156); GPUI 0.3.0 with `gpui/unthrottle.patch`; Rune at `fd7aa09` without its `partial-damage` feature, with `rune/unthrottle.patch` on macOS.

Each row uses the latest measurements for that framework and case. StencilKit’s `list-idiomatic`, `text`, `grid` and binary size come from a later build with the scrolling and text optimizations. Those three cases use 5 measured runs each; all other rows use 3. Each group discarded one warmup. All runs were valid, but the sessions differed in background load, especially on macOS.

- **Linux:** xeon.internal, Xeon w9-3495X (apps on 8 cores), RTX 5070 with NVIDIA 620.85.02, Xorg at 1920×1080, Fedora 44. Full tables: [`results/2026-12-19-xeon-nvidia-unthrottled.md`](results/2026-12-19-xeon-nvidia-unthrottled.md).
- **macOS:** M4 Max (12 performance + 4 efficiency cores, 40-core GPU), macOS 27.2, the main display at scale 1. Memory is the physical footprint (Activity Monitor's figure), not PSS. Full tables: [`results/2026-12-19-studio-macos-unthrottled.md`](results/2026-12-19-studio-macos-unthrottled.md).

The `.json` beside each table contains the raw `runs` behind the comparison, interquartile ranges, frame-interval percentiles and thread counts. `sessions` records each build and its settings; `otherRuns` keeps controls and superseded measurements out of the reported medians.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="results/charts/cpu-dark.svg">
  <img alt="CPU time per frame and frames per second with vsync off in five animated cases for StencilKit, Electron, GPUI and Rune" src="results/charts/cpu-light.svg">
</picture>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="results/charts/memory-dark.svg">
  <img alt="Peak memory in six cases for StencilKit, Electron, GPUI and Rune" src="results/charts/memory-light.svg">
</picture>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="results/charts/launch-dark.svg">
  <img alt="Launch to first frame, CPU until first frame and size on disk for StencilKit, Electron, GPUI and Rune" src="results/charts/launch-light.svg">
</picture>

`bun bench/perf/charts.ts <linux.json> <macos.json>` draws these from the results files; each framework has one bar per machine, Linux above macOS.

### Linux

| Case | Metric | StencilKit | Electron | GPUI | Rune |
| --- | --- | ---: | ---: | ---: | ---: |
| `startup` | launch → first frame (ms) | 273 | 424 | 380 | **201** |
|  | CPU to first frame (ms) | 320 | 530 | 350 | **220** |
|  | idle memory, PSS (MiB) | 123 | 328 | 160 | **97.8** |
| `list` | frames per second | **2,973** | 369 | 5.92 | 62.8 |
|  | CPU per frame (ms) | **0.28** | 3.68 | 169 | 15.7 |
|  | peak memory, PSS (MiB) | 642 | 549 | 651 | **267** |
| `list-idiomatic` | frames per second | **2,004** | 767 | 891 | 265 |
|  | CPU per frame (ms) | **0.47** | 2.13 | 1.08 | 3.72 |
|  | peak memory, PSS (MiB) | 134 | 416 | 168 | **133** |
| `text` | frames per second | **268** | 87.2 | 123 | 252 |
|  | CPU per frame (ms) | **3.69** | 13.6 | 8.00 | 3.92 |
|  | peak memory, PSS (MiB) | 169 | 440 | 174 | **110** |
| `grid` | frames per second | **396** | 246 | 285 | 323 |
|  | CPU per frame (ms) | **2.52** | 6.77 | 3.47 | 3.05 |
|  | peak memory, PSS (MiB) | 142 | 456 | 171 | **115** |
| `anim` | frames per second | **242** | 90.4 | 128 | 71.8 |
|  | CPU per frame (ms) | **4.10** | 17.1 | 7.77 | 13.9 |
|  | peak memory, PSS (MiB) | 163 | 469 | 179 | **154** |
| footprint | on disk (MiB) | 44.3 | 274 | **37.2** | 47.1 |

Frames per second are frames over wall time with every frame drawn in full; CPU per frame is the whole process tree's CPU time over those frames; launch times are from spawn to the first presented frame of a warm start. The harness flagged 21 of 78 measured runs as noisy. StencilKit had the highest median throughput and lowest CPU per frame in all five animated cases.

Where StencilKit does not win on Linux:
- Launch: Rune reaches its first frame in 201 ms against 273, with 220 ms of CPU against 320, and idles at 97.8 MiB against 123.
- Memory: Rune is lower in every case, most in `list` (267 MiB against 642, where Electron's 549 is also lower); in `list-idiomatic` the two are within 1 MiB.
- Size on disk: GPUI's binary is 37.2 MiB against 44.3.

### macOS

| Case | Metric | StencilKit | Electron | GPUI | Rune |
| --- | --- | ---: | ---: | ---: | ---: |
| `startup` | launch → first frame (ms) | 264 | 449 | 310 | **216** |
|  | CPU to first frame (ms) | 238 | 508 | 167 | **130** |
|  | idle memory (MiB) | 73.2 | 100 | 43.9 | **43.1** |
| `list` | frames per second | **1,528** | 516 | 15.2 | 105 |
|  | CPU per frame (ms) | **0.47** | 2.91 | 65.5 | 9.79 |
|  | peak memory (MiB) | 1,041 | 1,029 | 846 | **774** |
| `list-idiomatic` | frames per second | 1,715 | **2,153** | 2,008 | 559 |
|  | CPU per frame (ms) | **0.46** | 0.89 | 0.56 | 1.92 |
|  | peak memory (MiB) | 507 | 605 | **445** | 490 |
| `text` | frames per second | **495** | 163 | 287 | 448 |
|  | CPU per frame (ms) | **2.20** | 8.13 | 3.60 | 2.30 |
|  | peak memory (MiB) | **370** | 862 | 445 | 465 |
| `grid` | frames per second | **874** | 503 | 519 | 696 |
|  | CPU per frame (ms) | **1.46** | 3.59 | 2.01 | 1.51 |
|  | peak memory (MiB) | **354** | 642 | 440 | 477 |
| `anim` | frames per second | **568** | 201 | 221 | 39.6 |
|  | CPU per frame (ms) | **2.45** | 9.53 | 4.68 | 26.4 |
|  | peak memory (MiB) | 564 | 816 | **453** | 643 |
| footprint | on disk (MiB) | 30.3 | 253 | **11.2** | 35.0 |

The harness flagged 69 of 78 measured runs as noisy, including all 15 StencilKit measurements from the later session. The one-minute load average before that session was 38, up from 9 before the full comparison. macOS has no CPU pinning to shield the apps from that load. Peak memory includes the Metal driver's own pools.

Where StencilKit does not win on macOS:
- `list-idiomatic`: Electron reached 2,153 fps and GPUI 2,008 against StencilKit's 1,715. StencilKit used the least CPU per frame, but the load difference makes the throughput gap hard to interpret.
- Launch: Rune reaches its first frame in 216 ms against 264, with 130 ms of CPU against 238 (GPUI 167).
- Memory: Rune and GPUI idle at about 43 MiB against 73; Rune is lower at peak in `list`, GPUI in `list-idiomatic` and `anim`.
- Size on disk: GPUI's binary is 11.2 MiB against 30.3.
