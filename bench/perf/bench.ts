// ui-bench harness: runs the StencilKit, Electron, GPUI and Rune implementations of bench/perf/SPEC.md
// under one X server on Linux, reads their JSONL events, samples each app's whole process tree
// from /proc and writes results/<date>-<host>-<display>[-unthrottled].{json,md}. On macOS the apps
// open on the main display, the tree is sampled through libSystem (darwin.ts) and results go to
// results/<date>-<host>-macos[-unthrottled].{json,md}. README.md explains what each number means
// and why the comparison is fair.
//
//   just ui-bench [--frameworks stencil,electron,gpui,rune] [--cases startup,list,…] [--runs N]
//                 [--warmup N] [--frames N] [--idle-ms MS] [--unthrottled] [--cpus LIST|none]
//                 [--display nvidia|xvfb] [--display-num N]
//                 [--x-cpus LIST] [--harness-cpus LIST] [--timeout S]
//                 [--cooldown-ms MS] [--noise-host CORES] [--noise-cpuset CORES] [--drop-noisy]
//                 [--app NAME=CMD]… [--out DIR]
//
// Defaults: every framework and case, 5 runs (startup 20) after 1 discarded warmup per
// framework×case, apps pinned to physical cores 0-7 (xeon's housekeeping cores: the only ones
// outside nohz_full, where /proc CPU times stay current), the X server on cores 8-9, the harness
// on 10-13 (README.md explains the choice). `--display nvidia` (default) starts Xorg :95 on the
// NVIDIA GPU through `sudo -n` with xorg-nvidia.conf and a generated 1920x1080@60 EDID;
// `--display xvfb` starts Xvfb :94 instead (software rendering, no real refresh).
// `--frames` shortens the animated cases (smoke runs); `--app NAME=CMD` adds or replaces a
// framework's launch command (whitespace-split, relative to the repo root). macOS takes neither
// the cpu options nor the display ones (no affinity API, no X server); `--noise-host` defaults to 3.
import { spawn, spawnSync, type ChildProcess } from 'node:child_process';
import {
	closeSync,
	existsSync,
	lstatSync,
	mkdirSync,
	mkdtempSync,
	openSync,
	readdirSync,
	readFileSync,
	rmSync,
	statSync,
	writeFileSync,
} from 'node:fs';
import { cpus, hostname, loadavg, release, tmpdir, totalmem } from 'node:os';
import { join, relative, resolve } from 'node:path';

import {
	PSS_MS,
	SAMPLE_MS,
	nowMs,
	readStat,
	scanProcs,
	type SamplerMessage,
	type Snap,
	type TreeReport,
} from './sampler.ts';
import { CASES, FRAMES, checksum, gridFinalChecksum } from './shared/data.js';

const ROOT = resolve(import.meta.dir, '../..');
const BENCH = import.meta.dir;
// darwin.ts dlopens libSystem at load, so only macOS may import it.
const darwin = process.platform === 'darwin' ? await import('./darwin.ts') : undefined;
const macos = darwin !== undefined;

// ── options ─────────────────────────────────────────────────────────────────

const VALUED: Record<string, true> = {
	'--frameworks': true,
	'--cases': true,
	'--runs': true,
	'--warmup': true,
	'--frames': true,
	'--idle-ms': true,
	'--cpus': true,
	'--x-cpus': true,
	'--harness-cpus': true,
	'--display': true,
	'--display-num': true,
	'--timeout': true,
	'--cooldown-ms': true,
	'--noise-host': true,
	'--noise-cpuset': true,
	'--app': true,
	'--out': true,
};
const opts = new Map<string, string>();
const apps = new Map<string, string[]>([
	['stencil', ['bench/target/release/ui-bench-stencil']],
	[
		'electron',
		[
			macos
				? 'bench/perf/electron/node_modules/electron/dist/Electron.app/Contents/MacOS/Electron'
				: 'bench/perf/electron/node_modules/electron/dist/electron',
			'bench/perf/electron',
		],
	],
	['gpui', ['bench/perf/gpui/target/release/ui-bench-gpui']],
	['rune', ['bench/perf/rune/target/release/ui-bench-rune']],
]);
let unthrottled = false;
let dropNoisy = false;
{
	const argv = process.argv.slice(2);
	for (let i = 0; i < argv.length; i++) {
		const flag = argv[i];
		if (flag === '--unthrottled') unthrottled = true;
		else if (flag === '--drop-noisy') dropNoisy = true;
		else if (VALUED[flag] && i + 1 < argv.length) {
			const value = argv[++i];
			if (flag === '--app') {
				const eq = value.indexOf('=');
				if (eq < 1) die(`--app wants NAME=CMD, got ${value}`);
				apps.set(
					value.slice(0, eq),
					value
						.slice(eq + 1)
						.trim()
						.split(/\s+/)
				);
			} else opts.set(flag, value);
		} else
			die(`unknown or incomplete option ${flag} (see the header of bench/perf/bench.ts)`);
	}
}
const list = (flag: string, all: readonly string[]) => {
	const picked = opts.get(flag)?.split(',') ?? [...all];
	for (const x of picked)
		if (!all.includes(x)) die(`${flag}: unknown ${x} (have ${all.join(', ')})`);
	return picked;
};
const num = (flag: string, fallback: number) => {
	const raw = opts.get(flag);
	if (raw === undefined) return fallback;
	const n = Number(raw);
	if (!Number.isFinite(n) || n < 0) die(`${flag} wants a non-negative number, got ${raw}`);
	return n;
};
const frameworks = list(
	'--frameworks',
	opts.has('--frameworks') ? [...apps.keys()] : ['stencil', 'electron', 'gpui', 'rune']
);
const cases = list('--cases', CASES);
const runsOverride = opts.has('--runs') ? num('--runs', 5) : undefined;
const warmups = num('--warmup', 1);
const framesOverride = opts.has('--frames') ? num('--frames', 0) : undefined;
const idleMs = num('--idle-ms', 3000);
if (macos)
	for (const flag of [
		'--cpus',
		'--x-cpus',
		'--harness-cpus',
		'--display',
		'--display-num',
		'--noise-cpuset',
	])
		if (opts.has(flag)) die(`${flag} is Linux-only (macOS has no CPU affinity and no X server)`);
const displayMode = macos ? 'macos' : (opts.get('--display') ?? 'nvidia');
if (!macos && displayMode !== 'nvidia' && displayMode !== 'xvfb')
	die(`--display wants nvidia or xvfb, got ${displayMode}`);
const nvidia = displayMode === 'nvidia';
const displayNum = num('--display-num', nvidia ? 95 : 94);
const cooldownMs = num('--cooldown-ms', 1000);
const noiseHost = num('--noise-host', macos ? 3 : 2);
const noiseCpuset = num('--noise-cpuset', 0.1);
const outDir = resolve(opts.get('--out') ?? join(BENCH, 'results'));
const pinned = !macos && opts.get('--cpus') !== 'none';
const appCpus = pinned ? parseCpuList(opts.get('--cpus') ?? '0-7') : [];
const xCpus = parseCpuList(opts.get('--x-cpus') ?? '8-9');
const harnessCpus = parseCpuList(opts.get('--harness-cpus') ?? '10-13');
const GRACE_MS = 3000;

/** A launch command's program: a path relative to the repo root, or a bare name from PATH. */
function executable(cmd: string): string {
	return cmd.includes('/') ? resolve(ROOT, cmd) : (Bun.which(cmd) ?? cmd);
}

function die(message: string): never {
	console.error(`ui-bench: ${message}`);
	process.exit(2);
}

function parseCpuList(text: string): number[] {
	const out: number[] = [];
	for (const part of text.split(',')) {
		const [a, b] = part.split('-').map(Number);
		if (!Number.isInteger(a) || (b !== undefined && !Number.isInteger(b)))
			die(`bad cpu list ${text}`);
		for (let c = a; c <= (b ?? a); c++) out.push(c);
	}
	return out;
}

// ── environment ─────────────────────────────────────────────────────────────

function sh(cmd: string, args: string[], env?: NodeJS.ProcessEnv): string {
	const r = spawnSync(cmd, args, { encoding: 'utf8', env, timeout: 60_000 });
	return `${r.stdout ?? ''}${r.stderr ?? ''}`;
}

function readOr(path: string, fallback = ''): string {
	try {
		return readFileSync(path, 'utf8').trim();
	} catch {
		return fallback;
	}
}

function siblingsOf(cpu: number): number[] {
	const text = readOr(`/sys/devices/system/cpu/cpu${cpu}/topology/thread_siblings_list`);
	if (!text) die(`cpu ${cpu} does not exist`);
	return parseCpuList(text);
}

/**
 * Checks that the app cpus are distinct physical cores outside nohz_full whose SMT siblings none
 * of the X server's or harness's cpus share; returns the app cores' idle SMT siblings.
 *
 * nohz_full matters because a task that runs on a tickless cpu without entering the kernel has its
 * utime/stime (and sum_exec_runtime) brought up to date only by the residual 1 Hz tick: /proc then
 * shows a spinning thread's CPU in one-second steps, and an exiting one loses its last second.
 */
function checkTopology(): number[] {
	if (!pinned) return [];
	const nohzText = readOr('/sys/devices/system/cpu/nohz_full');
	const nohz = new Set(/^\d/.test(nohzText) ? parseCpuList(nohzText) : []);
	for (const c of appCpus)
		if (nohz.has(c))
			die(
				`cpu ${c} is nohz_full: /proc CPU times lag there by up to 1 s; pick --cpus outside it`
			);
	const cores = new Map<string, number>();
	const siblings: number[] = [];
	for (const c of appCpus) {
		const sib = siblingsOf(c);
		const key = sib.join(',');
		if (cores.has(key)) die(`--cpus ${c} and ${cores.get(key)} are SMT siblings of one core`);
		cores.set(key, c);
		for (const s of sib) if (s !== c) siblings.push(s);
	}
	const taken = new Set([...appCpus, ...siblings]);
	for (const c of [...xCpus, ...harnessCpus])
		for (const s of siblingsOf(c))
			if (taken.has(s))
				die(`cpu ${c} (X server or harness) shares a physical core with the app cpus`);
	return siblings;
}

function cargoLockVersion(lock: string, name: string): string | undefined {
	const text = readOr(lock);
	const m = new RegExp(
		`\\[\\[package\\]\\]\\nname = "${name}"\\nversion = "([^"]+)"(?:\\nsource = "([^"]+)")?`
	).exec(text);
	return m ? `${m[1]}${m[2] ? ` (${m[2]})` : ''}` : undefined;
}

/** Framework and toolchain versions, recorded on both platforms. */
interface Versions {
	electron: string;
	gpui: string;
	rune: string;
	stencil: string;
	bun: string;
	rustc: string;
}

/** The machine, display stack and framework versions a result was measured on. */
type Environment = LinuxEnvironment | DarwinEnvironment;

/** Linux: the bench box with its X server, pinning and NVIDIA state. */
interface LinuxEnvironment extends Versions {
	platform: 'linux';
	/** The RandR mode's refresh (0 when unknown, as on Xvfb). */
	refreshHz: number;
	host: string;
	cpu?: string;
	logicalCpus: number;
	memGiB: number;
	kernel: string;
	cmdline: string;
	governor: string;
	energyPerformancePreference: string;
	pstate: string;
	noTurbo: string;
	thp: string;
	loadavg: string;
	xServer: string;
	xrandr?: string;
	vulkan: string[];
	glRenderer?: string;
	glVersion?: string;
	mesa: string[];
	qemu: string[];
	appCpus: number[] | 'unpinned';
	appCpuSiblings: string[];
	xCpus: number[];
	harnessCpus: number[];
	nohzFull: string;
	display: string;
	softwareEnv: Record<string, string>;
	gpu: string;
	nvidiaPackages: string[];
}

/** macOS: the workstation, its main display and power state. */
interface DarwinEnvironment extends Versions {
	platform: 'darwin';
	/** The main display's refresh, which every app paces to. */
	refreshHz: number;
	/** The main display's device pixels per point, which every window must report. */
	scale: number;
	host: string;
	os: string;
	cpu: string;
	/** Performance and efficiency logical cpus (`hw.perflevel0/1.logicalcpu`). */
	cores: string;
	logicalCpus: number;
	memGiB: number;
	kernel: string;
	loadavg: string;
	power: string;
	/** `model, N-core GPU, Metal family`. */
	gpu: string;
	mainDisplay: string;
	displays: string[];
	xcode: string;
}

function versions(): Versions {
	const electronBin = executable((apps.get('electron') as string[])[0]);
	let chromium: string | undefined;
	if (existsSync(electronBin)) {
		const out = sh(electronBin, ['-p', 'JSON.stringify(process.versions)'], {
			...process.env,
			ELECTRON_RUN_AS_NODE: '1',
		});
		try {
			const v = JSON.parse(out.trim().split('\n').at(-1) ?? '{}');
			chromium = `electron ${v.electron}, chromium ${v.chrome}, node ${v.node}, v8 ${v.v8}`;
		} catch {
			chromium = out.trim();
		}
	}
	const revFile = join(BENCH, 'REV');
	const stencilRev = existsSync(revFile)
		? readOr(revFile)
		: existsSync(join(ROOT, '.git'))
			? `${sh('git', ['-C', ROOT, 'rev-parse', 'HEAD']).trim()}${sh('git', ['-C', ROOT, 'status', '--porcelain']).trim() ? ' dirty' : ''}`
			: 'unknown';
	return {
		electron: chromium ?? 'not installed',
		gpui: cargoLockVersion(join(BENCH, 'gpui/Cargo.lock'), 'gpui') ?? 'not found',
		rune: cargoLockVersion(join(BENCH, 'rune/Cargo.lock'), 'rune') ?? 'not found',
		stencil: stencilRev,
		bun: Bun.version,
		rustc: sh('rustc', ['-V']).trim(),
	};
}

/** One display from `system_profiler SPDisplaysDataType -json`. */
interface SpDisplay {
	_name?: string;
	_spdisplays_pixels?: string;
	_spdisplays_resolution?: string;
	spdisplays_main?: string;
}

function darwinEnvironment(): DarwinEnvironment {
	const sysctl = (name: string) => sh('sysctl', ['-n', name]).trim();
	let gpu = 'unknown';
	let displays: SpDisplay[] = [];
	try {
		const sp = JSON.parse(sh('system_profiler', ['SPDisplaysDataType', '-json']))
			.SPDisplaysDataType[0];
		gpu = `${sp.sppci_model}, ${sp.sppci_cores}-core GPU, ${String(sp.spdisplays_mtlgpufamilysupport).replace('spdisplays_', '')}`;
		displays = sp.spdisplays_ndrvs ?? [];
	} catch {
		// system_profiler failed: the displays stay empty and the scale check below throws.
	}
	const describe = (d: SpDisplay) =>
		`${d._name}: ${d._spdisplays_resolution} (${d._spdisplays_pixels} pixels)`;
	const main = displays.find(d => d.spdisplays_main === 'spdisplays_yes');
	const width = (size: string | undefined) => Number(/^(\d+)/.exec(size ?? '')?.[1] ?? 0);
	const scale = width(main?._spdisplays_pixels) / width(main?._spdisplays_resolution);
	if (!Number.isFinite(scale) || scale <= 0) {
		throw new Error(
			"cannot read the main display's scale from system_profiler SPDisplaysDataType, which every run is checked against"
		);
	}
	const lowPower = /lowpowermode\s+(\d)/.exec(sh('pmset', ['-g']))?.[1] ?? '?';
	return {
		platform: 'darwin',
		refreshHz: Number(/@ ([\d.]+)\s*Hz/.exec(main?._spdisplays_resolution ?? '')?.[1] ?? 0),
		scale,
		host: hostname(),
		os: ['productName', 'productVersion', 'buildVersion']
			.map(k => sh('sw_vers', [`-${k}`]).trim())
			.join(' ')
			.replace(/ (\S+)$/, ' ($1)'),
		cpu: sysctl('machdep.cpu.brand_string'),
		cores: `${sysctl('hw.perflevel0.logicalcpu')}P + ${sysctl('hw.perflevel1.logicalcpu')}E`,
		logicalCpus: cpus().length,
		memGiB: round(totalmem() / 2 ** 30, 1),
		kernel: release(),
		loadavg: loadavg()
			.map(x => x.toFixed(2))
			.join(' '),
		power: `${/'([^']+)'/.exec(sh('pmset', ['-g', 'batt']))?.[1] ?? '?'}, low power mode ${lowPower}`,
		gpu,
		mainDisplay: main ? describe(main) : 'unknown',
		displays: displays.map(describe),
		xcode: `${sh('xcode-select', ['-p']).trim()}, SDK ${sh('xcrun', ['--show-sdk-version']).trim()}`,
		...versions(),
	};
}

function environment(): LinuxEnvironment {
	const xenv = { ...process.env, DISPLAY: display, ...SOFTWARE_ENV };
	const firstLine = (text: string, re: RegExp) => re.exec(text)?.[1]?.trim();
	const governors = new Set<string>();
	const epps = new Set<string>();
	for (const c of pinned ? appCpus : [0]) {
		governors.add(readOr(`/sys/devices/system/cpu/cpu${c}/cpufreq/scaling_governor`, '?'));
		epps.add(
			readOr(`/sys/devices/system/cpu/cpu${c}/cpufreq/energy_performance_preference`, '?')
		);
	}
	const vk = sh('vulkaninfo', ['--summary'], xenv);
	const glx = sh('glxinfo', ['-B'], xenv);
	const xrandr = refresh();
	return {
		platform: 'linux',
		refreshHz: Number(/([\d.]+) Hz$/.exec(xrandr)?.[1] ?? /\s([\d.]+)\*/.exec(xrandr)?.[1] ?? 0),
		host: hostname(),
		cpu: cpus()[0]?.model,
		logicalCpus: cpus().length,
		memGiB: round(totalmem() / 2 ** 30, 1),
		kernel: release(),
		cmdline: readOr('/proc/cmdline'),
		governor: [...governors].join(','),
		energyPerformancePreference: [...epps].join(','),
		pstate: readOr('/sys/devices/system/cpu/intel_pstate/status', 'n/a'),
		noTurbo: readOr('/sys/devices/system/cpu/intel_pstate/no_turbo', 'n/a'),
		thp: readOr('/sys/kernel/mm/transparent_hugepage/enabled'),
		loadavg: readOr('/proc/loadavg'),
		display: displayMode,
		// Fedora's Xorg wrapper refuses non-console users, even for -version.
		xServer: nvidia
			? `Xorg ${firstLine(sh('sudo', ['-n', 'Xorg', '-version']), /X\.Org X Server ([^\n]+)/) ?? '?'}`
			: sh('rpm', ['-q', 'xorg-x11-server-Xvfb']).trim(),
		softwareEnv: SOFTWARE_ENV,
		xrandr,
		gpu: nvidia ? nvidiaSmi() : 'none (Xvfb: software rendering)',
		vulkan: [
			...vk.matchAll(/^\s*(deviceName|driverName|driverInfo|apiVersion)\s*=\s*(.+)$/gm),
		].map(m => `${m[1]}=${m[2].trim()}`),
		glRenderer: firstLine(glx, /OpenGL renderer string:([^\n]+)/),
		glVersion: firstLine(glx, /OpenGL core profile version string:([^\n]+)/),
		mesa: sh('rpm', ['-q', 'mesa-vulkan-drivers', 'mesa-dri-drivers']).trim().split('\n'),
		nvidiaPackages: nvidia ? sh('rpm', ['-qa', '*nvidia*']).trim().split('\n').toSorted() : [],
		...versions(),
		qemu: [...scanProcs().values()]
			.filter(s => s.comm.startsWith('qemu'))
			.map(s => `${s.pid} ${s.comm}`),
		appCpus: pinned ? appCpus : 'unpinned',
		appCpuSiblings: pinned
			? appCpus.map(c => readOr(`/sys/devices/system/cpu/cpu${c}/topology/thread_siblings_list`))
			: [],
		xCpus,
		harnessCpus,
		nohzFull: readOr('/sys/devices/system/cpu/nohz_full', 'n/a'),
	};
}

// ── footprint ───────────────────────────────────────────────────────────────

function treeBytes(path: string, skip?: string): number {
	const st = lstatSync(path);
	if (!st.isDirectory()) return st.size;
	let total = 0;
	for (const name of readdirSync(path))
		if (name !== skip) total += treeBytes(join(path, name), skip);
	return total;
}

/** On-disk size of what one framework needs to run. */
interface Footprint {
	bytes: number;
	binaryBytes: number;
	binaryStrippedBytes?: number;
	parts: { path: string; bytes: number }[];
}

function footprint(fw: string): Footprint | undefined {
	const argv = apps.get(fw) as string[];
	const bin = executable(argv[0]);
	if (!existsSync(bin)) return undefined;
	const parts: { path: string; bytes: number }[] = [];
	// On macOS the launcher in Contents/MacOS is a stub; Chromium and Node live in the framework.
	let main = bin;
	if (fw === 'electron') {
		// Linux: dist/; macOS: dist/Electron.app (Contents/MacOS/Electron is three levels down).
		const dist = resolve(bin, macos ? '../../..' : '..');
		if (macos)
			main = join(
				dist,
				'Contents/Frameworks/Electron Framework.framework/Versions/A/Electron Framework'
			);
		parts.push({ path: relative(ROOT, dist), bytes: treeBytes(dist) });
		const app = resolve(ROOT, argv[1]);
		parts.push({
			path: `${relative(ROOT, app)} (without node_modules)`,
			bytes: treeBytes(app, 'node_modules'),
		});
		// The Rust apps embed these two in their binaries; the Electron page loads them from here.
		for (const font of ['GeistVariable.ttf', 'GeistItalicVariable.ttf']) {
			const path = join(ROOT, 'lib/theme-geist/fonts', font);
			parts.push({ path: relative(ROOT, path), bytes: statSync(path).size });
		}
	} else parts.push({ path: relative(ROOT, bin), bytes: statSync(bin).size });
	const tmp = mkdtempSync(join(tmpdir(), 'ui-bench-strip-'));
	const stripped = join(tmp, 'bin');
	// A dylib keeps its exported symbols (`-x`: locals only); an executable loses them all.
	spawnSync('strip', [...(main === bin ? [] : ['-x']), '-o', stripped, main]);
	const strippedBytes = existsSync(stripped) ? statSync(stripped).size : undefined;
	rmSync(tmp, { recursive: true, force: true });
	return {
		bytes: parts.reduce((a, p) => a + p.bytes, 0),
		binaryBytes: statSync(main).size,
		binaryStrippedBytes: strippedBytes,
		parts,
	};
}

// ── X server ────────────────────────────────────────────────────────────────

const display = `:${displayNum}`;
let xServer: ChildProcess | undefined;
/**
 * On Xvfb, the driver-loader variables (Vulkan loader, GLVND) that keep every app on Mesa's
 * software drivers: with the NVIDIA driver installed, Vulkan apps would otherwise render on the GPU
 * and copy into Xvfb while Chromium rasterizes in software. They name no framework and apply to
 * every app alike; the GPU display sets nothing.
 */
const SOFTWARE_ENV: Record<string, string> =
	nvidia || macos
		? {}
		: {
				VK_DRIVER_FILES: '/usr/share/vulkan/icd.d/lvp_icd.x86_64.json',
				VK_ICD_FILENAMES: '/usr/share/vulkan/icd.d/lvp_icd.x86_64.json',
				__GLX_VENDOR_LIBRARY_NAME: 'mesa',
				__EGL_VENDOR_LIBRARY_FILENAMES: '/usr/share/glvnd/egl_vendor.d/50_mesa.json',
			};
/** The X server process itself (Xorg runs under sudo, so not `xServer.pid`). */
let xPid = 0;

/**
 * A 128-byte EDID 1.3 block for a 1920x1080 display whose only (preferred) timing is CEA-861's
 * 1080p60: 148.5 MHz dot clock, 2200x1125 total = 60.000 Hz. `edid-decode` reads it cleanly.
 */
function edid1080p60(): Uint8Array {
	const e = new Uint8Array(128);
	e.set([0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00], 0);
	// Manufacturer "UIB", product 1, no serial, week 1 of 2026, EDID 1.3.
	e.set([0x55, 0x22, 0x01, 0x00, 0, 0, 0, 0, 1, 2026 - 1990, 1, 3], 8);
	// Digital input, 53x30 cm, gamma 2.2, RGB, first detailed timing preferred.
	e.set([0x80, 53, 30, 120, 0x0a], 20);
	e.set([0xee, 0x91, 0xa3, 0x54, 0x4c, 0x99, 0x26, 0x0f, 0x50, 0x54], 25);
	// No established timings; eight unused standard timings.
	e.fill(0x01, 38, 54);
	// 1080p60: 1920+88+44+148 x 1080+4+5+36, +hsync +vsync, 531x299 mm.
	e.set(
		[
			0x02, 0x3a, 0x80, 0x18, 0x71, 0x38, 0x2d, 0x40, 0x58, 0x2c, 0x45, 0x00, 0x13, 0x2b, 0x21,
			0x00, 0x00, 0x1e,
		],
		54
	);
	// Range limits 56-76 Hz, 30-81 kHz, 170 MHz; product name; dummy descriptor.
	e.set(
		[0, 0, 0, 0xfd, 0, 56, 76, 30, 81, 17, 0x00, 0x0a, 0x20, 0x20, 0x20, 0x20, 0x20, 0x20],
		72
	);
	e.set([0, 0, 0, 0xfc, 0, ...new TextEncoder().encode('ui-bench\n    ')], 90);
	e.set([0, 0, 0, 0x10, 0], 108);
	e[127] = (256 - (e.reduce((a, b) => a + b, 0) % 256)) % 256;
	return e;
}

function nvidiaSmi(): string {
	return sh('nvidia-smi', [
		'--query-gpu=name,driver_version,vbios_version,pstate,clocks.gr,clocks.mem,power.draw,temperature.gpu,persistence_mode,pcie.link.gen.current,pcie.link.width.current',
		'--format=csv,noheader',
	]).trim();
}

/** The current RandR mode as `WxH dotclock MHz, refresh Hz` (`xrandr --verbose`). */
function refresh(): string {
	const out = sh('xrandr', ['--verbose'], { ...process.env, DISPLAY: display });
	const m =
		/^\s+(\d+x\d+) \(0x[0-9a-f]+\)\s+([\d.]+)MHz[^\n]*\*current[^\n]*\n[^\n]*\n\s+v:[^\n]*clock\s+([\d.]+)Hz/m.exec(
			out
		);
	if (m) return `${m[1]} ${m[2]} MHz dot clock, ${m[3]} Hz`;
	return firstMode(sh('xrandr', ['--current'], { ...process.env, DISPLAY: display }));
}

function firstMode(text: string): string {
	return /^\s+(\d+x\d+\s+[\d.]+\*.*)$/m.exec(text)?.[1]?.trim() ?? 'unknown';
}

async function startX() {
	if (existsSync(`/tmp/.X${displayNum}-lock`) || existsSync(`/tmp/.X11-unix/X${displayNum}`))
		die(
			`display ${display} is in use (/tmp/.X${displayNum}-lock); pick another with --display-num`
		);
	mkdirSync(logDir, { recursive: true });
	const logPath = join(logDir, nvidia ? 'xorg.log' : 'xvfb.log');
	const pin = ['taskset', '-c', xCpus.join(',')];
	if (nvidia) {
		if (spawnSync('nvidia-smi', ['-L'], { stdio: 'ignore' }).status !== 0)
			die('--display nvidia: nvidia-smi fails (driver not loaded?); use --display xvfb');
		if (spawnSync('sudo', ['-n', 'true'], { stdio: 'ignore' }).status !== 0)
			die('--display nvidia starts Xorg through `sudo -n`, which asks for a password here');
		const edid = join(logDir, 'edid-1080p60.bin');
		writeFileSync(edid, edid1080p60());
		const conf = join(logDir, 'xorg-nvidia.conf');
		writeFileSync(
			conf,
			readFileSync(join(BENCH, 'xorg-nvidia.conf'), 'utf8').replaceAll('@EDID@', edid)
		);
		const out = openSync(join(logDir, 'xorg.out'), 'w');
		xServer = spawn(
			'sudo',
			[
				'-n',
				...pin,
				'Xorg',
				display,
				'-config',
				conf,
				'-noreset',
				'-nolisten',
				'tcp',
				'-ac',
				'-logfile',
				logPath,
			],
			{ detached: true, stdio: ['ignore', out, out] }
		);
		closeSync(out);
	} else {
		const log = openSync(logPath, 'w');
		xServer = spawn(
			pin[0],
			[...pin.slice(1), 'Xvfb', display, '-screen', '0', '1920x1080x24', '-nolisten', 'tcp'],
			{ detached: true, stdio: ['ignore', log, log] }
		);
		closeSync(log);
	}
	for (let i = 0; i < 150; i++) {
		await Bun.sleep(100);
		if (xServer.exitCode !== null) die(`X server exited (${xServer.exitCode}); see ${logPath}`);
		if (spawnSync('xdpyinfo', ['-display', display], { stdio: 'ignore' }).status !== 0) continue;
		if (!nvidia) {
			xPid = xServer.pid as number;
			return;
		}
		// sudo (and its pty monitor, if sudoers says use_pty) sit between us and Xorg.
		const procs = scanProcs();
		const ours = new Set([xServer.pid]);
		for (let grew = true; grew;) {
			grew = false;
			for (const s of procs.values())
				if (ours.has(s.ppid) && !ours.has(s.pid)) {
					ours.add(s.pid);
					grew = true;
				}
		}
		xPid = [...procs.values()].find(s => ours.has(s.pid) && s.comm === 'Xorg')?.pid ?? 0;
		if (!xPid) {
			stopX();
			die('Xorg answers but is not among the sudo process’s descendants');
		}
		const rate = refresh();
		if (!/ 60\.0\d Hz$/.test(rate) || / 0\.0+ MHz/.test(rate))
			console.error(`ui-bench: warning: ${display} runs at ${rate}, not a 60 Hz mode`);
		return;
	}
	stopX();
	die(`the X server did not come up in 15 s; see ${logPath}`);
}

function stopX() {
	if (!xServer?.pid || xServer.exitCode !== null) return;
	if (nvidia && xPid) {
		spawnSync('sudo', ['-n', 'kill', '-TERM', String(xPid)], { stdio: 'ignore' });
		for (let i = 0; i < 50 && readStat(xPid); i++) Bun.sleepSync(100);
		if (readStat(xPid))
			spawnSync('sudo', ['-n', 'kill', '-KILL', String(xPid)], { stdio: 'ignore' });
		return;
	}
	try {
		process.kill(-xServer.pid, 'SIGTERM');
	} catch {
		// Already gone.
	}
}

// ── GPU ─────────────────────────────────────────────────────────────────────

/** One `nvidia-smi` reading, stamped on receipt (absolute ms, as `nowMs`). */
interface GpuSample {
	t: number;
	util: number;
	memUtil: number;
	grMHz: number;
	memMHz: number;
	watts: number;
	pstate: string;
}

const gpuSamples: GpuSample[] = [];
let gpuMonitor: ChildProcess | undefined;

/** Polls the GPU every 500 ms (NVML through nvidia-smi, on the harness's cores) while runs go. */
function startGpuMonitor() {
	gpuMonitor = spawn(
		'nvidia-smi',
		[
			'--query-gpu=utilization.gpu,utilization.memory,clocks.gr,clocks.mem,power.draw,pstate',
			'--format=csv,noheader,nounits',
			'-lms',
			'500',
		],
		{ stdio: ['ignore', 'pipe', 'ignore'] }
	);
	let pending = '';
	gpuMonitor.stdout?.on('data', (chunk: Buffer) => {
		const t = nowMs();
		pending += chunk.toString('utf8');
		const lines = pending.split('\n');
		pending = lines.pop() ?? '';
		for (const line of lines) {
			const f = line.split(',').map(x => x.trim());
			if (f.length < 6) continue;
			gpuSamples.push({
				t,
				util: Number(f[0]),
				memUtil: Number(f[1]),
				grMHz: Number(f[2]),
				memMHz: Number(f[3]),
				watts: Number(f[4]),
				pstate: f[5],
			});
		}
	});
}

/** One IOAccelerator `PerformanceStatistics` reading on macOS (whole GPU, every client). */
interface MacGpuSample {
	t: number;
	device: number;
	renderer: number;
	tiler: number;
}

const macGpuSamples: MacGpuSample[] = [];

/**
 * Reads the GPU's utilization counters from the IORegistry once a second (`ioreg`, no root, ~20
 * ms each, at utility QoS). They cover the whole GPU, WindowServer's compositing and other apps
 * included, so like nvidia-smi's they are a sanity signal, not a per-app cost.
 */
function startMacGpuMonitor() {
	gpuMonitor = spawn(
		'taskpolicy',
		[
			'-c',
			'utility',
			'/bin/sh',
			'-c',
			`while :; do ioreg -r -d 1 -c IOAccelerator | grep -oE '"(Device|Renderer|Tiler) Utilization %"=[0-9]+' | tr '\\n' ' '; echo; sleep 1; done`,
		],
		{ detached: true, stdio: ['ignore', 'pipe', 'ignore'] }
	);
	let pending = '';
	gpuMonitor.stdout?.on('data', (chunk: Buffer) => {
		const t = nowMs();
		pending += chunk.toString('utf8');
		const lines = pending.split('\n');
		pending = lines.pop() ?? '';
		for (const line of lines) {
			const get = (name: string) =>
				Number(new RegExp(`"${name} Utilization %"=(\\d+)`).exec(line)?.[1]);
			const device = get('Device');
			if (Number.isFinite(device))
				macGpuSamples.push({ t, device, renderer: get('Renderer'), tiler: get('Tiler') });
		}
	});
}

function stopGpuMonitor() {
	if (macos && gpuMonitor?.pid) killGroup(gpuMonitor.pid, 'SIGTERM');
	else gpuMonitor?.kill();
}

/** Which renderer libraries the app's processes mapped: tells the GPU from a software fallback. */
function rendererLibs(pids: Iterable<number>): string[] {
	const found = new Set<string>();
	const kinds: [RegExp, string][] = [
		[/libnvidia-(glcore|eglcore|gpucomp)|libGLX_nvidia|libEGL_nvidia/, 'nvidia'],
		[/libvulkan_lvp|swrast_dri|libgallium/, 'mesa (llvmpipe/gallium)'],
		[/libvk_swiftshader|libswiftshader/, 'swiftshader'],
	];
	for (const pid of pids) {
		let maps: string;
		try {
			maps = readFileSync(`/proc/${pid}/maps`, 'latin1');
		} catch {
			continue;
		}
		for (const [re, name] of kinds) if (re.test(maps)) found.add(name);
	}
	return [...found].toSorted();
}

// ── one run ─────────────────────────────────────────────────────────────────

interface Event {
	ev: string;
	t: number;
	[key: string]: unknown;
}

interface Run {
	framework: string;
	case: string;
	rep: number;
	warmup: boolean;
	argv: string[];
	at: string;
	loadavg: string;
	log: string;
	events: { ev: string; t: number }[];
	ready?: { checksum: unknown; nodes: unknown };
	done?: { frames: unknown; wall_ms: unknown; intervals_ms: unknown; final?: unknown };
	window?: { width: number; height: number; x: number; y: number };
	/** What `first_frame` reported of the live window: device scale and content size (logical px). */
	content?: { scale: unknown; width: unknown; height: unknown };
	exit?: { code: number | null; signal: string | null; ms: number; killed: boolean };
	metrics: Record<string, number>;
	noise?: Record<string, number | boolean>;
	/** nvidia-smi over the measured window: mean/max utilization %, mean clocks and power. */
	gpu?: Record<string, number | string>;
	/** Renderer libraries mapped by the app's processes at `done` (nvidia, mesa, swiftshader). */
	renderer?: string[];
	samples: (number | null)[][];
	errors: string[];
	warnings: string[];
	valid: boolean;
	noisy: boolean;
}

let current: number | undefined;
let runIndex = 0;
const sampler = new Worker(new URL('./sampler.ts', import.meta.url).href);
const tell = (msg: SamplerMessage) => sampler.postMessage(msg);

function killGroup(pid: number, signal: NodeJS.Signals) {
	try {
		process.kill(-pid, signal);
	} catch {
		// Group already empty.
	}
}

async function runOnce(fw: string, name: string, rep: number, warmup: boolean): Promise<Run> {
	const animated = name !== 'startup';
	const frames = animated ? (framesOverride ?? FRAMES[name as keyof typeof FRAMES]) : 0;
	const appArgs = ['--case', name];
	if (animated && framesOverride !== undefined) appArgs.push('--frames', String(frames));
	if (!animated && opts.has('--idle-ms')) appArgs.push('--idle-ms', String(idleMs));
	if (unthrottled) appArgs.push('--unthrottled');
	const base = apps.get(fw) as string[];
	const argv = [
		executable(base[0]),
		...base.slice(1).map(a => (existsSync(resolve(ROOT, a)) ? resolve(ROOT, a) : a)),
		...appArgs,
	];
	const full = pinned ? ['taskset', '-c', appCpus.join(','), ...argv] : argv;
	const logName = `${String(++runIndex).padStart(3, '0')}-${name}-${fw}${warmup ? '-warmup' : ''}.log`;
	const logPath = join(logDir, logName);
	const run: Run = {
		framework: fw,
		case: name,
		rep,
		warmup,
		argv: [base.join(' '), ...appArgs],
		at: new Date().toISOString(),
		loadavg: macos
			? loadavg()
					.map(x => x.toFixed(2))
					.join(' ')
			: readOr('/proc/loadavg'),
		log: relative(ROOT, logPath),
		events: [],
		metrics: {},
		samples: [],
		errors: [],
		warnings: [],
		valid: false,
		noisy: false,
	};
	const timeoutMs =
		num('--timeout', 0) * 1000 || (animated ? 60_000 + frames * 500 : 30_000 + idleMs);
	const env: NodeJS.ProcessEnv = macos
		? { ...process.env, NODE_ENV: 'production' }
		: { ...process.env, DISPLAY: display, NODE_ENV: 'production', ...SOFTWARE_ENV };
	delete env.WAYLAND_DISPLAY;
	const log = openSync(logPath, 'w');
	const t0 = nowMs();
	const child = spawn(full[0], full.slice(1), {
		cwd: ROOT,
		env,
		detached: true,
		stdio: ['ignore', 'pipe', log],
	});
	closeSync(log);
	const pid = child.pid as number;
	current = pid;
	tell({
		type: 'begin',
		root: pid,
		t0,
		config: { appCpus, siblingCpus: appSiblings, xPid },
	});
	const events = new Map<string, Event>();
	let exited: { code: number | null; signal: string | null; t: number } | undefined;

	const { promise: finished, resolve: finish } = Promise.withResolvers<string>();
	const deadline = setTimeout(() => finish('timeout'), timeoutMs);
	child.on('exit', (code, signal) => {
		exited = { code, signal, t: nowMs() - t0 };
		// Let stdout drain first: a `done` written just before exiting still counts.
		setTimeout(() => finish('exit'), 100);
	});
	let pending = '';
	child.stdout?.on('data', (chunk: Buffer) => {
		const t = nowMs() - t0;
		pending += chunk.toString('utf8');
		let nl = pending.indexOf('\n');
		while (nl >= 0) {
			const line = pending.slice(0, nl).trim();
			pending = pending.slice(nl + 1);
			nl = pending.indexOf('\n');
			if (!line.startsWith('{')) continue;
			let msg: Event;
			try {
				msg = { ...JSON.parse(line), t };
			} catch {
				continue;
			}
			if (typeof msg.ev !== 'string') continue;
			if (events.has(msg.ev)) run.errors.push(`duplicate ${msg.ev}`);
			events.set(msg.ev, msg);
			run.events.push({ ev: msg.ev, t: round(t, 2) });
			if (msg.ev === 'first_frame' || msg.ev === 'start' || msg.ev === 'done')
				tell({ type: 'mark', name: msg.ev });
			if (msg.ev === 'done') finish('done');
		}
	});

	const how = await finished;
	clearTimeout(deadline);
	const reported = Promise.withResolvers<TreeReport>();
	sampler.onmessage = (e: MessageEvent<TreeReport>) => reported.resolve(e.data);
	tell({ type: 'end' });
	const tree = await reported.promise;
	const members = new Set(tree.members);
	if (!macos) {
		run.renderer = rendererLibs(members);
		if (nvidia && !run.renderer.includes('nvidia'))
			run.errors.push(`no NVIDIA driver library mapped (${run.renderer.join(', ') || 'none'})`);
		if (!nvidia && run.renderer.includes('nvidia'))
			run.errors.push('an NVIDIA driver library is mapped on the software-rendering display');
	}
	const snaps = tree.snaps;
	if (how === 'timeout') run.errors.push(`timed out after ${timeoutMs} ms`);
	if (how === 'exit')
		run.errors.push(`exited before done (code ${exited?.code}, signal ${exited?.signal})`);

	// Window geometry while the app is still up, outside every measured window.
	const title = `ui-bench ${fw} ${name}`;
	if (how === 'done' && !macos) {
		const id = sh('xdotool', ['search', '--onlyvisible', '--name', `^${title}$`], {
			...process.env,
			DISPLAY: display,
		})
			.trim()
			.split('\n')[0];
		const geo =
			id && /^\d+$/.test(id)
				? sh('xdotool', ['getwindowgeometry', '--shell', id], {
						...process.env,
						DISPLAY: display,
					})
				: '';
		const g = (k: string) => Number(new RegExp(`^${k}=(-?\\d+)`, 'm').exec(geo)?.[1]);
		if (geo) {
			run.window = { width: g('WIDTH'), height: g('HEIGHT'), x: g('X'), y: g('Y') };
			if (run.window.width !== 1280 || run.window.height !== 800)
				run.errors.push(`window is ${run.window.width}x${run.window.height}, not 1280x800`);
		} else run.warnings.push(`no visible window titled "${title}"`);
	}
	// The app's own report of its live window: required on macOS (the harness inspects no native
	// windows there), checked when present on Linux.
	const ffEvent = events.get('first_frame');
	if (ffEvent) {
		const { scale, width, height } = ffEvent;
		if (scale !== undefined || width !== undefined || height !== undefined || macos) {
			run.content = { scale, width, height };
			if (scale !== displayScale || width !== 1280 || height !== 800)
				run.errors.push(
					`first_frame reports ${width}x${height} at scale ${scale}, not 1280x800 at ${displayScale}`
				);
		}
	}

	// Stop: SIGTERM the app (its root process: Chromium's browser process takes its helpers down
	// itself, and treats a zygote or GPU process killed under it as a crash), then SIGKILL the
	// group and whatever else of the tree is left after the grace period.
	const tStop = performance.now();
	let killed = false;
	const leftover = () =>
		darwin
			? darwin.leftover(pid, members)
			: [...scanProcs().values()]
					.filter(s => s.sid === pid || members.has(s.pid))
					.map(s => s.pid);
	if (!exited) {
		try {
			process.kill(pid, 'SIGTERM');
		} catch {
			// Exited meanwhile.
		}
		const gone = Promise.withResolvers<void>();
		child.once('exit', () => gone.resolve());
		const grace = setTimeout(() => gone.resolve(), GRACE_MS);
		await gone.promise;
		clearTimeout(grace);
	}
	while (performance.now() - tStop < GRACE_MS && leftover().length) await Bun.sleep(50);
	if (leftover().length) {
		killed = true;
		killGroup(pid, 'SIGKILL');
		for (const p of leftover()) {
			try {
				process.kill(p, 'SIGKILL');
			} catch {
				// Raced its own exit.
			}
		}
		for (let i = 0; i < 40 && leftover().length; i++) await Bun.sleep(50);
	}
	run.exit = {
		code: exited?.code ?? child.exitCode,
		signal: exited?.signal ?? child.signalCode,
		ms: round(performance.now() - tStop, 1),
		killed,
	};
	if (killed) run.warnings.push(`needed SIGKILL ${GRACE_MS} ms after SIGTERM`);
	else if (how === 'done' && run.exit.code !== 0 && run.exit.signal !== 'SIGTERM')
		run.warnings.push(`exited with code ${run.exit.code}, signal ${run.exit.signal} on SIGTERM`);
	current = undefined;
	run.samples = tree.samples;
	// Event times are the harness's receipt times; the snapshots keep their own for CPU windows.
	const ff = events.has('first_frame') ? snaps.first_frame : undefined;

	// Validate against the data contract.
	const ready = events.get('ready');
	const done = events.get('done');
	if (!ready) run.errors.push('no ready');
	else {
		run.ready = { checksum: ready.checksum, nodes: ready.nodes };
		if (ready.case !== name) run.errors.push(`ready.case ${ready.case}`);
		if (ready.checksum !== expectedChecksum.get(name))
			run.errors.push(`checksum ${ready.checksum} != ${expectedChecksum.get(name)}`);
	}
	if (!events.has('first_frame')) run.errors.push('no first_frame');
	else if (ready && ready.t > (events.get('first_frame') as Event).t)
		run.errors.push('first_frame before ready');
	if (animated && !events.has('start')) run.errors.push('no start');
	const intervals = Array.isArray(done?.intervals_ms) ? (done.intervals_ms as number[]) : [];
	if (done) {
		run.done = {
			frames: done.frames,
			wall_ms: done.wall_ms,
			intervals_ms: done.intervals_ms,
			final: done.final,
		};
		if (animated) {
			if (done.frames !== frames) run.errors.push(`done.frames ${done.frames} != ${frames}`);
			if (intervals.length !== frames)
				run.errors.push(`${intervals.length} intervals_ms, want ${frames}`);
			if (typeof done.wall_ms !== 'number' || !(done.wall_ms > 0))
				run.errors.push('bad wall_ms');
			if (name === 'grid' && done.final !== gridFinalChecksum(frames))
				run.errors.push(`grid final ${done.final} != ${gridFinalChecksum(frames)}`);
		}
	}

	// Metrics.
	const m = run.metrics;
	if (ready) m.ready_ms = ready.t;
	if (ff) {
		m.launch_ms = (events.get('first_frame') as Event).t;
		m.launch_cpu_ms = ff.tree;
	}
	const end = snaps.done;
	if (end) {
		m.peak_pss_mib = tree.peakPss / 1024;
		m.end_pss_mib = (end.pss ?? 0) / 1024;
		m.procs = tree.peakProcs;
		m.threads = tree.peakThreads;
		if (tree.pssMissing)
			run.errors.push(`PSS unreadable for ${tree.pssMissing} process(es) (RSS counted instead)`);
	}
	let from: Snap | undefined;
	if (!animated && ff && end) {
		const s = (end.t - ff.t) / 1000;
		m.idle_cpu_pct = ((end.tree - ff.tree) / 1000 / s) * 100;
		if (!macos) m.idle_x_cpu_pct = ((end.x - ff.x) / 1000 / s) * 100;
		m.idle_pss_mib = (end.pss ?? 0) / 1024;
		from = snaps.spawn;
	}
	const start = snaps.start;
	if (animated && start && end && done && intervals.length) {
		const cpu = end.tree - start.tree;
		const s = (end.t - start.t) / 1000;
		const sorted = intervals.toSorted((a, b) => a - b);
		const p50 = quantile(sorted, 0.5);
		m.fps = frames / ((done.wall_ms as number) / 1000);
		m.cpu_ms_per_frame = cpu / frames;
		m.cpu_pct = (cpu / 1000 / s) * 100;
		if (!macos) m.x_cpu_ms_per_frame = (end.x - start.x) / frames;
		m.p50_ms = p50;
		m.p95_ms = quantile(sorted, 0.95);
		m.p99_ms = quantile(sorted, 0.99);
		m.max_ms = sorted.at(-1) as number;
		m.jank_pct = (intervals.filter(x => x > 1.5 * p50).length / frames) * 100;
		m.over_25ms_pct = (intervals.filter(x => x > 25).length / frames) * 100;
		// The real display's refresh on macOS (165 Hz here): 25 ms would hide most missed frames.
		if (macos && refreshHz > 0)
			m.missed_refresh_pct = (intervals.filter(x => x > 1500 / refreshHz).length / frames) * 100;
		from = start;
	}
	if (from && end && macos) {
		const s = (end.t - from.t) / 1000;
		const cores = (v: number) => round(v / 1000 / s, 3);
		// No X server, no pinning: everything busy outside the app tree and the harness, the
		// WindowServer compositing the app's frames included (it is not readable without root).
		const hostOther = cores(
			end.host - from.host - (end.tree - from.tree) - (end.harness - from.harness)
		);
		run.noise = {
			window_s: round(s, 3),
			host_other_cores: hostOther,
			harness_cores: cores(end.harness - from.harness),
		};
		run.noisy = hostOther > noiseHost;
		run.noise.noisy = run.noisy;
		const inWindow = macGpuSamples.filter(g => g.t >= t0 + from.t && g.t <= t0 + end.t);
		if (inWindow.length) {
			const mean = (f: (g: MacGpuSample) => number) =>
				round(inWindow.reduce((a, g) => a + f(g), 0) / inWindow.length, 1);
			run.gpu = {
				samples: inWindow.length,
				util_mean_pct: mean(g => g.device),
				util_max_pct: Math.max(...inWindow.map(g => g.device)),
				renderer_mean_pct: mean(g => g.renderer),
				tiler_mean_pct: mean(g => g.tiler),
			};
			m[animated ? 'gpu_util_pct' : 'idle_gpu_util_pct'] = run.gpu.util_mean_pct as number;
		}
	} else if (from && end) {
		const s = (end.t - from.t) / 1000;
		const cores = (v: number) => round(v / 1000 / s, 3);
		const hostOther = cores(
			end.host -
				from.host -
				(end.tree - from.tree) -
				(end.x - from.x) -
				(end.harness - from.harness)
		);
		const cpusetOther = pinned ? cores(end.cpuset - from.cpuset - (end.tree - from.tree)) : 0;
		const siblings = cores(end.siblings - from.siblings);
		run.noise = {
			window_s: round(s, 3),
			host_other_cores: hostOther,
			cpuset_other_cores: cpusetOther,
			siblings_cores: siblings,
			qemu_cores: cores(end.qemu - from.qemu),
			x_cores: cores(end.x - from.x),
			harness_cores: cores(end.harness - from.harness),
		};
		run.noisy = hostOther > noiseHost || cpusetOther + siblings > noiseCpuset;
		run.noise.noisy = run.noisy;
		const inWindow = gpuSamples.filter(g => g.t >= t0 + from.t && g.t <= t0 + end.t);
		if (inWindow.length) {
			const mean = (f: (g: GpuSample) => number) =>
				round(inWindow.reduce((a, g) => a + f(g), 0) / inWindow.length, 1);
			run.gpu = {
				samples: inWindow.length,
				util_mean_pct: mean(g => g.util),
				util_max_pct: Math.max(...inWindow.map(g => g.util)),
				mem_util_mean_pct: mean(g => g.memUtil),
				gr_mean_mhz: mean(g => g.grMHz),
				mem_mean_mhz: mean(g => g.memMHz),
				power_mean_w: mean(g => g.watts),
				pstates: [...new Set(inWindow.map(g => g.pstate))].join(','),
			};
			m[animated ? 'gpu_util_pct' : 'idle_gpu_util_pct'] = run.gpu.util_mean_pct as number;
		}
	}
	run.valid = run.errors.length === 0;
	return run;
}

// ── statistics and output ───────────────────────────────────────────────────

function round(x: number, digits: number) {
	const f = 10 ** digits;
	return Math.round(x * f) / f;
}

/** Linear-interpolated quantile (R type 7) of an ascending array. */
function quantile(sorted: readonly number[], q: number): number {
	if (!sorted.length) return Number.NaN;
	const pos = (sorted.length - 1) * q;
	const lo = Math.floor(pos);
	const hi = Math.ceil(pos);
	return sorted[lo] + (sorted[hi] - sorted[lo]) * (pos - lo);
}

interface Column {
	key: string;
	label: string;
}

const STARTUP_COLUMNS: Column[] = [
	{ key: 'launch_ms', label: 'launch → first frame (ms)' },
	{ key: 'ready_ms', label: 'launch → ready (ms)' },
	{ key: 'launch_cpu_ms', label: 'CPU to first frame (ms)' },
	{ key: 'idle_cpu_pct', label: 'idle CPU (% of a core)' },
	{ key: 'idle_x_cpu_pct', label: 'idle X server CPU (% of a core)' },
	{ key: 'idle_pss_mib', label: 'idle PSS (MiB)' },
	{ key: 'peak_pss_mib', label: 'peak PSS (MiB)' },
	{ key: 'procs', label: 'processes' },
	{ key: 'threads', label: 'threads' },
	{ key: 'idle_gpu_util_pct', label: 'GPU busy, launch + idle (%)' },
];
const ANIMATED_COLUMNS: Column[] = [
	{ key: 'fps', label: 'fps' },
	{ key: 'cpu_ms_per_frame', label: 'CPU / frame (ms)' },
	{ key: 'cpu_pct', label: 'CPU (% of a core)' },
	{ key: 'x_cpu_ms_per_frame', label: 'X server CPU / frame (ms)' },
	{ key: 'p50_ms', label: 'interval p50 (ms)' },
	{ key: 'p95_ms', label: 'p95 (ms)' },
	{ key: 'p99_ms', label: 'p99 (ms)' },
	{ key: 'max_ms', label: 'max (ms)' },
	{ key: 'gpu_util_pct', label: 'GPU busy (%)' },
	{ key: 'jank_pct', label: '> 1.5× p50 (%)' },
	{ key: 'over_25ms_pct', label: '> 25 ms (%)' },
	{ key: 'peak_pss_mib', label: 'peak PSS (MiB)' },
	{ key: 'launch_ms', label: 'launch → first frame (ms)' },
	{ key: 'procs', label: 'processes' },
	{ key: 'threads', label: 'threads' },
];

/**
 * One case's columns. macOS drops the X server's and adds missed refreshes; its memory columns
 * keep the `*_pss_mib` keys (charts.ts reads them) but hold summed phys_footprint.
 */
function columnsOf(name: string): Column[] {
	const base = name === 'startup' ? STARTUP_COLUMNS : ANIMATED_COLUMNS;
	if (!macos) return base;
	const out = base
		.filter(c => !c.key.includes('x_cpu'))
		.map(c => ({ ...c, label: c.label.replace('PSS', 'phys_footprint') }));
	if (name !== 'startup')
		out.splice(out.findIndex(c => c.key === 'over_25ms_pct') + 1, 0, {
			key: 'missed_refresh_pct',
			label: `> ${fmt(1500 / refreshHz)} ms, 1.5 refreshes (%)`,
		});
	return out;
}

type Summary = Record<string, { median: number; p25: number; p75: number; n: number }>;

function summarize(runs: Run[], columns: Column[]): Summary {
	const out: Summary = {};
	for (const { key } of columns) {
		const xs = runs
			.map(r => r.metrics[key])
			.filter(x => Number.isFinite(x))
			.toSorted((a, b) => a - b);
		if (xs.length)
			out[key] = {
				median: quantile(xs, 0.5),
				p25: quantile(xs, 0.25),
				p75: quantile(xs, 0.75),
				n: xs.length,
			};
	}
	return out;
}

function fmt(x: number) {
	const a = Math.abs(x);
	return x.toFixed(a >= 100 || Number.isInteger(x) ? 0 : a >= 10 ? 1 : 2);
}

const fmtMiB = (bytes: number) => (bytes / 2 ** 20).toFixed(1);

/** How the Markdown names each framework; `--app` additions show their id. */
const NAMES: Record<string, string> = {
	stencil: 'StencilKit',
	electron: 'Electron',
	gpui: 'GPUI',
	rune: 'Rune',
};

/** The Markdown's title and machine lines on macOS. */
function darwinHeader(result: Result, e: DarwinEnvironment): string[] {
	return [
		`# ui-bench ${result.started.slice(0, 10)} on ${e.host}: macOS, ${e.cpu.replace(/^Apple /, '')}, ${e.refreshHz} Hz${unthrottled ? ' (unthrottled)' : ''}`,
		'',
		'Median [p25–p75] over the valid measured runs; warmups excluded' +
			`${dropNoisy ? ', noisy runs excluded' : ''}. Memory is phys_footprint summed over the process tree. See README.md (macOS) for definitions.`,
		'',
		`- Machine: ${e.cpu} (${e.cores}), ${e.memGiB} GiB, ${e.os}, kernel ${e.kernel}; power: ${e.power}`,
		`- Apps unpinned (macOS has no CPU affinity) at default QoS; the harness's sampler at utility QoS`,
		unthrottled
			? `- Display: main ${e.mainDisplay}; unthrottled: every app was asked to render without vsync, so fps is throughput, not pacing`
			: `- Display: main ${e.mainDisplay}; every app paces to its ${e.refreshHz} Hz`,
		`- GPU: ${e.gpu}`,
		`- StencilKit: ${e.stencil}; GPUI: ${e.gpui}; Rune: ${e.rune}; Electron: ${e.electron}`,
		`- Load before: ${e.loadavg}; runs: ${result.options.runs}, startup ${result.options.startupRuns}, warmup ${result.options.warmup}${result.options.frames === undefined ? '' : `, frames ${result.options.frames}`}`,
		'',
	];
}

function markdown(result: Result): string {
	const e = result.environment;
	const lines =
		e.platform === 'darwin'
			? darwinHeader(result, e)
			: [
					`# ui-bench ${result.started.slice(0, 10)} on ${e.host}${unthrottled ? ' (unthrottled)' : ''}`,
					'',
					'Median [p25–p75] over the valid measured runs; warmups excluded' +
						`${dropNoisy ? ', noisy runs excluded' : ''}. See README.md for definitions.`,
					'',
					`- CPU: ${e.cpu}, governor ${e.governor}, EPP ${e.energyPerformancePreference}; kernel ${e.kernel}`,
					`- Apps pinned to cpus ${Array.isArray(e.appCpus) ? e.appCpus.join(',') : e.appCpus}, X server to ${e.xCpus.join(',')}, harness to ${e.harnessCpus.join(',')}`,
					`- Display: ${e.xServer} ${display}, ${e.xrandr}${nvidia ? '' : ' (Xvfb: software rendering, no vblank)'}`,
					`- GPU: ${e.gpu}`,
					`- Vulkan: ${e.vulkan.filter(v => v.startsWith('deviceName') || v.startsWith('driverInfo')).join('; ') || 'none'}`,
					`- GL: ${e.glRenderer ?? 'none'}, ${e.glVersion ?? ''}`,
					`- Mesa: ${e.mesa.join(', ')}`,
					`- StencilKit: ${e.stencil}; GPUI: ${e.gpui}; Rune: ${e.rune}; Electron: ${e.electron}`,
					`- Load before: ${e.loadavg}; runs: ${result.options.runs}, startup ${result.options.startupRuns}, warmup ${result.options.warmup}${result.options.frames === undefined ? '' : `, frames ${result.options.frames}`}`,
					'',
				];
	for (const name of cases) {
		// Missed refreshes mean nothing without vsync; the JSON keeps them.
		const columns = columnsOf(name).filter(
			c =>
				(nvidia || macos || !c.key.includes('gpu')) &&
				!(unthrottled && c.key === 'missed_refresh_pct')
		);
		lines.push(`## ${name}`, '');
		lines.push(`| framework | ${columns.map(c => c.label).join(' | ')} | valid / runs | noisy |`);
		lines.push(`| --- |${columns.map(() => ' ---: |').join('')} ---: | ---: |`);
		for (const fw of frameworks) {
			const runs = result.runs.filter(r => r.case === name && r.framework === fw && !r.warmup);
			const s = result.summary[name]?.[fw] ?? {};
			const cells = columns.map(c => {
				const v = s[c.key];
				if (!v) return '–';
				return v.n > 1 ? `${fmt(v.median)} [${fmt(v.p25)}–${fmt(v.p75)}]` : fmt(v.median);
			});
			lines.push(
				`| ${NAMES[fw] ?? fw} | ${cells.join(' | ')} | ${runs.filter(r => r.valid).length} / ${runs.length} | ${runs.filter(r => r.noisy).length} |`
			);
		}
		const problems = result.runs.filter(
			r => r.case === name && !r.warmup && (!r.valid || r.warnings.length)
		);
		for (const r of problems)
			lines.push(
				'',
				`- ${NAMES[r.framework] ?? r.framework} rep ${r.rep}: ${[...r.errors, ...r.warnings].join('; ')}`
			);
		lines.push('');
	}
	lines.push(
		'## Footprint',
		'',
		'| framework | on disk (MiB) | main binary (MiB) | stripped (MiB) | contents |',
		'| --- | ---: | ---: | ---: | --- |'
	);
	for (const fw of frameworks) {
		const f = result.footprint[fw];
		if (f)
			lines.push(
				`| ${NAMES[fw] ?? fw} | ${fmtMiB(f.bytes)} | ${fmtMiB(f.binaryBytes)} | ${f.binaryStrippedBytes === undefined ? '–' : fmtMiB(f.binaryStrippedBytes)} | ${f.parts.map(p => `${p.path} ${fmtMiB(p.bytes)}`).join(', ')} |`
			);
	}
	return `${lines.join('\n')}\n`;
}

// ── main ────────────────────────────────────────────────────────────────────

if (process.platform !== 'linux' && !macos) die('runs on Linux and macOS only');
const expectedChecksum = new Map(cases.map(c => [c, checksum(c)]));
for (const fw of frameworks) {
	const bin = executable((apps.get(fw) as string[])[0]);
	if (!existsSync(bin))
		die(`${fw}: ${bin} is missing; build it first (just ui-bench builds every app)`);
}
const appSiblings = checkTopology();
// Pins the harness's threads, the sampler worker included, away from the app and the X server.
if (!macos)
	spawnSync('taskset', ['-a', '-pc', harnessCpus.join(','), String(process.pid)], {
		stdio: 'ignore',
	});

const started = new Date();
const stamp = started.toISOString().slice(0, 10);
const host = hostname().split('.')[0];
let stem = `${stamp}-${host}-${displayMode}${unthrottled ? '-unthrottled' : ''}`;
for (let i = 2; existsSync(join(outDir, `${stem}.json`)); i++)
	stem = `${stamp}-${host}-${displayMode}${unthrottled ? '-unthrottled' : ''}-${i}`;
const logDir = join(ROOT, 'target/ui-bench', stem);
const runs: Run[] = [];
let environmentInfo: Environment | undefined;
/** Device pixels per point every window must report: 1 on Linux, the main display's on macOS. */
let displayScale = 1;
/** The display refresh every app paces to (macOS: the main display's). */
let refreshHz = 0;
const footprints: Record<string, Footprint> = {};

/** Everything a results JSON holds. */
interface Result {
	started: string;
	finished: string;
	interrupted: boolean;
	options: Record<string, unknown> & {
		runs: number;
		startupRuns: number;
		warmup: number;
		frames?: number;
	};
	expected: { checksums: Record<string, string>; gridFinal?: string };
	environment: Environment;
	footprint: Record<string, Footprint>;
	/** `nvidia-smi` state before and after each case's runs. */
	gpuStates: { case: string; when: 'before' | 'after'; state: string }[];
	summary: Record<string, Record<string, Summary>>;
	runs: Run[];
}

function buildResult(interrupted: boolean): Result {
	const summary: Record<string, Record<string, Summary>> = {};
	for (const name of cases) {
		summary[name] = {};
		for (const fw of frameworks) {
			const kept = runs.filter(
				r =>
					r.case === name &&
					r.framework === fw &&
					!r.warmup &&
					r.valid &&
					!(dropNoisy && r.noisy)
			);
			summary[name][fw] = summarize(kept, columnsOf(name));
		}
	}
	return {
		started: started.toISOString(),
		finished: new Date().toISOString(),
		interrupted,
		options: {
			frameworks,
			cases,
			runs: runsOverride ?? 5,
			startupRuns: runsOverride ?? 20,
			warmup: warmups,
			frames: framesOverride,
			idleMs,
			unthrottled,
			dropNoisy,
			noiseHostCores: noiseHost,
			noiseCpusetCores: noiseCpuset,
			sampleMs: SAMPLE_MS,
			pssMs: macos ? SAMPLE_MS : PSS_MS,
			display: macos ? 'main' : display,
			appSiblings,
			commands: Object.fromEntries(
				frameworks.map(fw => [fw, (apps.get(fw) as string[]).join(' ')])
			),
		},
		expected: {
			checksums: Object.fromEntries(expectedChecksum),
			gridFinal: cases.includes('grid')
				? gridFinalChecksum(framesOverride ?? FRAMES.grid)
				: undefined,
		},
		environment: environmentInfo as Environment,
		footprint: footprints,
		gpuStates,
		summary,
		runs,
	};
}

function save(interrupted: boolean) {
	mkdirSync(outDir, { recursive: true });
	const result = buildResult(interrupted);
	writeFileSync(join(outDir, `${stem}.json`), `${JSON.stringify(result, null, 1)}\n`);
	writeFileSync(join(outDir, `${stem}.md`), markdown(result));
}

function abort() {
	if (current) killGroup(current, 'SIGKILL');
	stopGpuMonitor();
	stopX();
	if (environmentInfo) save(true);
	process.exit(130);
}
process.on('SIGINT', abort);
process.on('SIGTERM', abort);

const gpuStates: Result['gpuStates'] = [];
mkdirSync(logDir, { recursive: true });
if (!macos) await startX();
try {
	if (nvidia) startGpuMonitor();
	else if (macos) startMacGpuMonitor();
	environmentInfo = macos ? darwinEnvironment() : environment();
	refreshHz = environmentInfo.refreshHz;
	if (environmentInfo.platform === 'darwin') displayScale = environmentInfo.scale;
	for (const fw of frameworks) {
		const f = footprint(fw);
		if (f) footprints[fw] = f;
	}
	const total = cases.reduce(
		(a, c) => a + frameworks.length * (warmups + (runsOverride ?? (c === 'startup' ? 20 : 5))),
		0
	);
	let done = 0;
	for (const name of cases) {
		const reps = runsOverride ?? (name === 'startup' ? 20 : 5);
		const order: [number, boolean][] = [];
		for (let w = 0; w < warmups; w++) order.push([w, true]);
		for (let r = 0; r < reps; r++) order.push([r, false]);
		if (nvidia) gpuStates.push({ case: name, when: 'before', state: nvidiaSmi() });
		for (const [rep, warmup] of order) {
			for (let k = 0; k < frameworks.length; k++) {
				const fw = frameworks[(k + rep) % frameworks.length];
				await Bun.sleep(cooldownMs);
				const run = await runOnce(fw, name, rep, warmup);
				runs.push(run);
				const m = run.metrics;
				const headline =
					name === 'startup'
						? `launch ${fmt(m.launch_ms ?? Number.NaN)} ms, idle ${fmt(m.idle_pss_mib ?? Number.NaN)} MiB`
						: `${fmt(m.fps ?? Number.NaN)} fps, ${fmt(m.cpu_ms_per_frame ?? Number.NaN)} ms CPU/frame`;
				console.error(
					`[${++done}/${total}] ${name} ${fw}${warmup ? ' (warmup)' : ` #${rep + 1}`}: ${headline}` +
						`${run.valid ? '' : ` INVALID: ${run.errors.join('; ')}`}${run.noisy ? ' (noisy)' : ''}`
				);
			}
		}
		if (nvidia) gpuStates.push({ case: name, when: 'after', state: nvidiaSmi() });
		save(false);
	}
} finally {
	stopGpuMonitor();
	stopX();
	sampler.terminate();
}
console.error(
	`wrote ${relative(ROOT, join(outDir, stem))}.{json,md}; logs in ${relative(ROOT, logDir)}`
);
