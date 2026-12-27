// bun tools/smoke/launch.ts PACKAGE_OR_BINARY [LOG_DIRECTORY]
import { copyFileSync, cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { createConnection, createServer } from 'node:net';
import type { Subprocess } from 'bun';
import { tmpdir } from 'node:os';
import { delimiter, dirname, join, resolve } from 'node:path';

const windows = process.platform === 'win32';
const mac = process.platform === 'darwin';
const duration = 60_000;
const poll = 5_000;
const commandTimeout = 12_000;
const firstDrawTimeout = 90_000;
const fatal = [
   /panicked at|\bpanic(?:ked)?\s*:|\b(?:abort trap|sigabrt|fatal runtime error|terminate called|aborted|access violation)\b/i,
   /(?:wayland|x11|xcb|xlib|display).*?(?:protocol error|fatal (?:io |i\/o )?error|connection (?:broke|broken|closed))/i,
   /\b(?:wl_(?:display|surface)[@#]\d+: error|X (?:Error of failed request|connection broke)|Missing buffer|error in client communication)\b/i,
];
const expectedGpu = process.env.SMOKE_EXPECT_GPU && new RegExp(process.env.SMOKE_EXPECT_GPU, 'i');
const input = Bun.argv[2] ?? (mac && existsSync('/Applications/Tern.app') ? '/Applications/Tern.app' : 'target/debug/tern');
const root = resolve(input);
const candidates = windows ? ['tern/tern.exe', 'tern.exe'] : mac
   ? ['Tern.app/Contents/MacOS/tern', 'Contents/MacOS/tern'] : ['tern/tern', 'tern'];
const bin = statSync(root).isDirectory() ? candidates.map(p => join(root, p)).find(p => existsSync(p) && statSync(p).isFile()) : root;
if (!bin) throw new Error(`Tern executable not found in ${root}`);
const exe = bin;
const consoleBin = windows && existsSync(join(dirname(exe), 'tern.com')) ? join(dirname(exe), 'tern.com') : exe;
const logs = Bun.argv[3] ? resolve(Bun.argv[3]) : mkdtempSync(join(tmpdir(), 'tern-smoke-logs-'));
mkdirSync(logs, { recursive: true });
// Unix-domain daemon sockets have a short path limit, particularly on macOS.
const profile = mkdtempSync(join(windows ? tmpdir() : '/tmp', 'tsm-'));
const home = join(profile, 'home');
const work = join(profile, 'work');
const local = join(profile, 'local');
const state = join(profile, 'state');
const config = join(profile, 'config');
const daemon = windows ? `\\\\.\\pipe\\tern-${process.pid}-${Date.now()}` : join(profile, 'd.sock');
const env = { ...process.env };
let pathKey = 'PATH';
for (const key in env) {
   if (/^(?:TERN_|STENCIL_CONTROL|WAYLAND_SOCKET)/i.test(key)) delete env[key];
   if (key.toLowerCase() === 'path') pathKey = key;
}
env[pathKey] = `${dirname(process.execPath)}${delimiter}${env[pathKey] ?? ''}`;
Object.assign(env, {
   HOME: home, USERPROFILE: home, APPDATA: config, LOCALAPPDATA: local,
   XDG_CONFIG_HOME: config, XDG_STATE_HOME: state, XDG_DATA_HOME: join(profile, 'data'), XDG_CACHE_HOME: join(profile, 'cache'),
   ZDOTDIR: home, TERN_CONFIG_DIR: config, TERN_DAEMON_SOCKET: daemon,
   TERN_AUTH_URL: 'http://127.0.0.1:1', TERN_BUILD_URL: 'http://127.0.0.1:1', STENCIL_LOG: 'info',
});
const stateDir = windows ? join(local, 'Tern') : mac ? join(home, 'Library', 'Application Support', 'Tern') : join(state, 'tern');
const logDir = windows ? join(stateDir, 'Logs') : mac ? join(home, 'Library', 'Logs', 'Tern') : join(stateDir, 'logs');
const crashLog = join(stateDir, 'crash.log');
const appLog = join(logDir, 'tern.log');
const daemonLog = join(logDir, 'tern-daemon.log');
const displayLogs = ['weston.log', 'sway.log', 'xvfb.log', 'openbox.log'].map(file => join(logs, file));
const note = join(work, 'smoke-note.md');
const image = join(work, 'smoke-image.svg');
const fixture = join(work, 'smoke-fixture.ts');
const terminalLine = 'tern-smoke-terminal-history';
const chatTitle = 'Smoke empty tool';
const markdownHeading = 'Smoke rendered Markdown';
const layout = [['Smoke Terminal', 3], ['Smoke Files', 2], ['Smoke Chat', 1]];

interface Stats { frames: number; viewport: [number, number, number] }
interface State {
   tabs: { title: string; panes: number; active: boolean }[];
   focused: { id: number; label: string; prompt: boolean; exited: number | null } | null;
   file_blocks: { path: string; kind: string; mode: string; load: string }[];
}
interface Tree { tree: unknown[] }
type Child = Subprocess<'ignore', undefined, undefined>;

function check(condition: unknown, detail: string): asserts condition {
   if (!condition) throw new Error(detail);
}

function spawn(exe: string, args: string[], log: string) {
   return Bun.spawn([exe, ...args], {
      cwd: work, env, stdin: 'ignore',
      stdout: Bun.file(join(logs, `${log}.stdout.log`)),
      stderr: Bun.file(join(logs, `${log}.log`)),
   });
}

async function exit(child: Pick<Child, 'exited' | 'signalCode'>, label: string, ms = commandTimeout) {
   const timeout = Promise.withResolvers<never>();
   const timer = setTimeout(() => timeout.reject(new Error(`${label}: did not exit within ${ms} ms`)), ms);
   try {
      const code = await Promise.race([child.exited, timeout.promise]);
      check(code === 0, `${label}: exited with ${child.signalCode ?? code}`);
   } finally {
      clearTimeout(timer);
   }
}

async function reap(child: Pick<Child, 'exitCode' | 'signalCode' | 'kill' | 'exited'>) {
   if (child.exitCode === null && child.signalCode === null) child.kill('SIGKILL');
   await child.exited;
}

// Same one-command/one-JSON-line protocol as `tern ctl`. Use it directly to
// observe the exact GUI process on Windows, not the detaching tern.com shim.
function ctl<T = Record<string, unknown>>(port: number, line: string, ms = commandTimeout) {
   const { promise, resolve, reject } = Promise.withResolvers<T>();
   const conn = createConnection({ port, host: '127.0.0.1' });
   let reply = '';
   const fail = (error: Error) => { conn.destroy(); reject(error); };
   conn.setEncoding('utf8');
   conn.on('error', fail);
   conn.on('end', () => fail(new Error(`${line}: control socket closed without reply`)));
   conn.setTimeout(ms, () => fail(new Error(`${line}: control timed out`)));
   conn.on('connect', () => conn.write(`${line}\n`));
   conn.on('data', chunk => {
      reply += chunk;
      const end = reply.indexOf('\n');
      if (end < 0) return;
      conn.destroy();
      try {
         const value = JSON.parse(reply.slice(0, end));
         check(value.ok, `${line}: ${value.error ?? reply}`);
         resolve(value as T);
      } catch (error) { reject(error); }
   });
   return promise;
}

function portForLaunch() {
   const server = createServer();
   const { promise, resolve, reject } = Promise.withResolvers<number>();
   server.once('error', reject);
   server.listen(0, '127.0.0.1', () => {
      const address = server.address();
      check(address && typeof address === 'object', 'no control port');
      server.close(error => error ? reject(error) : resolve(address.port));
   });
   return promise;
}

function logText(path: string) {
   return existsSync(path) ? readFileSync(path, 'utf8') : '';
}

function healthy(label: string) {
   for (const path of [join(logs, `${label}.log`), join(logs, `${label}.stdout.log`), appLog, daemonLog, crashLog, ...displayLogs]) {
      const text = logText(path);
      const failure = path === crashLog ? text.trim().split('\n')[0] : text.split('\n').find(line => fatal.some(pattern => pattern.test(line)));
      check(!failure, `${path}: ${failure}`);
   }
}

async function waitFor<T>(description: string, read: (remaining: number) => Promise<T | undefined>, ms = commandTimeout): Promise<T> {
   const deadline = performance.now() + ms;
   for (let remaining = ms; remaining > 0; remaining = deadline - performance.now()) {
      const value = await read(Math.ceil(remaining));
      if (value !== undefined) return value;
      await Bun.sleep(200);
   }
   throw new Error(`${description}: timed out`);
}

async function firstFrame(label: string, port: number, child: Child) {
   return waitFor('first frame', async remaining => {
      healthy(label);
      check(child.exitCode === null && child.signalCode === null, `${label}: Tern exited before quit (${child.signalCode ?? child.exitCode})`);
      try {
         // The socket listens before the window can answer, while the
         // first launch compiles the GPU pipelines (notably FXC on WARP).
         const stats = await ctl<Stats>(port, 'stats', remaining);
         if (stats.frames > 0 && stats.viewport[0] > 0 && stats.viewport[1] > 0) return stats;
      } catch (error) {
         if ((error as NodeJS.ErrnoException).code !== 'ECONNREFUSED') throw error;
      }
   }, firstDrawTimeout);
}

async function alive(label: string, port: number, start: Stats) {
   const since = performance.now();
   let frames = start.frames;
   while (performance.now() - since < duration) {
      await Bun.sleep(Math.min(poll, duration - (performance.now() - since)));
      // An idle document may stop drawing. `shot` invalidates the live
      // surface, so subsequent `stats` must observe another live frame.
      await ctl(port, `shot ${label}-heartbeat`);
      frames = await waitFor(`${label}: frame after ${frames}`, async () => {
         healthy(label);
         const stats = await ctl<Stats>(port, 'stats');
         if (stats.frames > frames) return stats.frames;
      });
      await ctl<State>(port, 'state');
   }
   console.log(`PASS ${label}: alive for ${Math.floor((performance.now() - since) / 1000)} s, frames ${start.frames} -> ${frames}`);
}

// The compositor can present a frame before the newly focused tab paints.
// On software GL even a tree or state read can queue behind that first draw.
async function treeContains(port: number, marker: string) {
   await waitFor(`visible content ${JSON.stringify(marker)}`, async remaining => {
      const tree = await ctl<Tree>(port, 'tree', remaining);
      if (JSON.stringify(tree.tree).includes(marker)) return true;
   }, firstDrawTimeout);
}

async function cli(...args: string[]) {
   const child = Bun.spawn([consoleBin, ...args], { cwd: work, env, stdin: 'ignore', stdout: 'pipe', stderr: 'pipe' });
   const stdout = child.stdout.text();
   const stderr = child.stderr.text();
   try {
      await exit(child, `tern ${args.join(' ')}`);
      return (await stdout).trim();
   } catch (error) {
      await reap(child);
      throw new Error(`${error}: ${(await stderr).trim()}`);
   }
}

async function terminalContains(id: string) {
   await waitFor('terminal output', async () => {
      const capture = await cli('capture', id, '--scrollback');
      if (capture.split(/\r?\n/).some(line => line.trim() === terminalLine)) return true;
   });
}

// State and tree can be ready while a software driver is still compiling
// the first draw. Read the pixels back before switching tabs or quitting:
// that work belongs to the draw, not the next command or the exit watchdog.
async function draw(port: number, name: string) {
   await ctl(port, `shot ${name}`, firstDrawTimeout);
}

async function verifyFiles(port: number, label: string) {
   await treeContains(port, markdownHeading);
   await waitFor(`${label}: Markdown and image files`, async remaining => {
      const { file_blocks: blocks } = await ctl<State>(port, 'state', remaining);
      const opened = blocks.filter(block => block.load === 'ready');
      if (opened.some(block => block.path.endsWith('smoke-note.md') && block.kind === 'markdown' && block.mode === 'rendered') &&
          opened.some(block => block.path.endsWith('smoke-image.svg') && block.kind === 'vector' && block.mode === 'image')) return true;
   }, firstDrawTimeout);
   await draw(port, `${label}-files`);
}

async function populate(port: number) {
   await ctl(port, 'account signed-in');
   const terminal = await waitFor('terminal prompt', async () => {
      const { focused } = await ctl<State>(port, 'state');
      if (focused?.prompt) return String(focused.id);
   });
   await cli('rename', terminal, 'Smoke Terminal');
   await cli('run', terminal, `echo ${terminalLine}`);
   await terminalContains(terminal);
   const right = await cli('split', terminal, 'right');
   await cli('split', right, 'down');
   await cli('open', '--tab', note);
   await waitFor('focused Markdown block', async () => {
      if ((await ctl<State>(port, 'state')).focused?.label === 'smoke-note.md') return true;
   });
   await cli('open', '--split', 'right', image);
   const files = await waitFor('focused image block', async () => {
      const { focused } = await ctl<State>(port, 'state');
      if (focused?.label === 'smoke-image.svg') return String(focused.id);
   });
   await cli('rename', files, 'Smoke Files');
   await verifyFiles(port, 'fresh');
   const chat = await cli('new', 'tab', '--cwd', work, '--keep-open', '--', process.execPath, fixture);
   await cli('rename', chat, 'Smoke Chat');
   await cli('focus', chat);
   await waitFor('chat fixture finished', async () => {
      const { focused } = await ctl<State>(port, 'state');
      if (focused?.exited === 0) return true;
   });
   await treeContains(port, chatTitle);
   await draw(port, 'fresh-chat');
   return { terminal, files, chat };
}

async function verifyLayout(label: string, port: number) {
   let snapshot: State | undefined;
   try {
      // A first frame can precede the daemon attach, especially when
      // software-rendered startup presents its splash quickly.
      await waitFor(`${label}: restored layout`, async remaining => {
         snapshot = await ctl<State>(port, 'state', remaining);
         const tabs = snapshot.tabs.map(tab => [tab.title, tab.panes]);
         if (JSON.stringify(tabs) === JSON.stringify(layout) && snapshot.tabs[2]?.active) return true;
      }, firstDrawTimeout);
   } catch (error) {
      const tabs = snapshot?.tabs.map(tab => [tab.title, tab.panes, tab.active ? 'active' : 'inactive']);
      throw new Error(`${error}; expected tabs and splits ${JSON.stringify(layout)} with chat active, got ${JSON.stringify(tabs)}`);
   } finally {
      if (snapshot) writeFileSync(join(logs, `${label}-state.json`), `${JSON.stringify(snapshot, null, 2)}\n`);
   }
}

// The scenario `tab` command waits for every visible shell to redraw its
// prompt. A restored program can show its transcript without a prompt.
// Exercise the same CLI as setup and wait for the window to follow it.
async function focusRestored(port: number, pane: string, title: string) {
   await cli('focus', pane);
   await waitFor(`restored focus on ${title}`, async remaining => {
      const { tabs, focused } = await ctl<State>(port, 'state', remaining);
      if (focused && String(focused.id) === pane && tabs.some(tab => tab.active && tab.title === title)) return true;
   }, firstDrawTimeout);
}

interface Workspace { terminal: string; files: string; chat: string }

// SMOKE_GTK_TRANSITIONS=1 just smoke on Linux with WebKitGTK 2.52.6.
async function verifyGtkTransitions(port: number) {
   await ctl(port, 'account signed-in');
   let result: string | undefined;
   using server = Bun.serve({
      hostname: '127.0.0.1',
      port: 0,
      async fetch(request) {
         if (request.method === 'POST') {
            result = await request.text();
            return new Response(null);
         }
         return new Response(`<body><main>pending</main><script>
            const output = document.querySelector("main");
            if (document.startViewTransition === undefined) output.textContent = "updated";
            fetch("/", { method: 'POST', body: typeof document.startViewTransition + ":" + output.textContent });
         </script>`, { headers: { 'Content-Type': 'text/html' } });
      },
   });
   await ctl(port, `browser open ${server.url}`);
   const report = await waitFor('WebKitGTK page report', async () => result);
   check(report === 'undefined:updated', `Expected no startViewTransition and a completed fallback, got ${report}`);
   console.log('PASS WebKitGTK: view transitions disabled and fallback completed');
}

async function verifyRestored(port: number, { terminal, files, chat }: Workspace) {
   await verifyLayout('restored', port);
   // Check the opened chat before selecting any other tab: the previously
   // focused chat should be the first workspace drawn on the new launch.
   await treeContains(port, chatTitle);
   await terminalContains(terminal);
   await focusRestored(port, files, 'Smoke Files');
   await verifyFiles(port, 'restored');
   await focusRestored(port, chat, 'Smoke Chat');
   await treeContains(port, chatTitle);
   await draw(port, 'restored-chat');
   console.log('PASS restored: tabs, split terminals, terminal history, Markdown, image and empty-result omp chat');
}

async function windowRun<T>(label: string, run: (port: number, first: Stats) => Promise<T>) {
   const port = await portForLaunch();
   const output = join(logs, `${label}.log`);
   const child = spawn(exe, ['--control', String(port), '--out', logs, '--dir', work], label);
   let quitting = false;
   try {
      const first = await firstFrame(label, port, child);
      let gpu = logText(output).match(/\brendering gpu=(.+)/)?.[1];
      if (!gpu) {
         for (const match of logText(appLog).matchAll(/\brendering gpu=(.+)/g)) gpu = match[1];
      }
      check(!expectedGpu || (gpu && expectedGpu.test(gpu)), `${label}: expected GPU ${expectedGpu}, got ${gpu ?? 'no rendering log'}`);
      console.log(`PASS ${label}: first frame (${first.frames}, ${first.viewport.join(' x ')}, ${gpu ?? 'GPU not logged'})`);
      const result = await run(port, first);
      check(child.exitCode === null && child.signalCode === null, `${label}: Tern exited before quit (${child.signalCode ?? child.exitCode})`);
      await ctl(port, 'quit');
      quitting = true;
      await exit(child, label);
      healthy(label);
      console.log(`PASS ${label}: clean exit`);
      return result;
   } catch (error) {
      if (!quitting && (child.exitCode !== null || child.signalCode !== null)) {
         throw new Error(`${label}: Tern exited before quit (${child.signalCode ?? child.exitCode})`, { cause: error });
      }
      throw error;
   } finally {
      await reap(child);
      if (existsSync(appLog)) copyFileSync(appLog, join(logs, `${label}-tern.log`));
   }
}

async function stopDaemon(label: string) {
   const child = spawn(consoleBin, ['daemon', 'stop', '--socket', daemon], `${label}-daemon-stop`);
   try { await exit(child, `${label} daemon stop`); }
   finally { await reap(child); }
}

async function smokeWorkspace() {
   copyFileSync(join(import.meta.dir, 'fixture.ts'), fixture);
   writeFileSync(note, `# ${markdownHeading}\n\nRestored from the smoke workspace.\n`);
   writeFileSync(image, '<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64"><rect width="64" height="64" fill="royalblue"/><circle cx="32" cy="32" r="18" fill="orange"/></svg>');
   const workspace = await windowRun('fresh', async (port, first) => {
      await alive('fresh', port, first);
      const seeded = await populate(port);
      await verifyLayout('seeded', port);
      return seeded;
   });
   await stopDaemon('fresh');
   healthy('fresh');
   await windowRun('restored', async (port, first) => {
      await verifyRestored(port, workspace);
      await alive('restored', port, first);
   });
   await stopDaemon('restored');
   healthy('restored');
}

console.log(`Smoke: ${bin}\nLogs: ${logs}`);
try {
   for (const dir of [home, work, config, local, state]) mkdirSync(dir);
   // The first-run "Install omp?" alert is modal on macOS: it stalls the
   // window's frames and is not what the smoke checks. Mark it offered.
   mkdirSync(join(config, 'omp'));
   writeFileSync(join(config, 'omp', 'state.json'), '{"offered":true}\n');
   if (process.env.SMOKE_GTK_TRANSITIONS === '1') {
      check(process.platform === 'linux', 'WebKitGTK smoke requires Linux');
      env.STENCIL_WEBKIT = 'gtk';
      await windowRun('gtk', verifyGtkTransitions);
      await stopDaemon('gtk');
      healthy('gtk');
   } else {
      await smokeWorkspace();
   }
} catch (error) {
   console.error(`FAIL ${error instanceof Error ? error.message : error}\nLogs: ${logs}`);
   for (const label of ['fresh', 'restored', 'gtk']) {
      const text = logText(join(logs, `${label}.log`)).trim();
      if (text) console.error(`${label}.log (tail):\n${text.split('\n').slice(-14).join('\n')}`);
   }
   try { await stopDaemon('cleanup'); } catch (cleanup) { console.error(cleanup); }
   const reports = join(logDir, 'crashes');
   if (existsSync(reports)) cpSync(reports, join(logs, 'crashes'), { recursive: true });
   process.exitCode = 1;
} finally {
   if (existsSync(daemonLog)) copyFileSync(daemonLog, join(logs, 'tern-daemon.log'));
   if (existsSync(crashLog)) copyFileSync(crashLog, join(logs, 'crash.log'));
   rmSync(profile, { recursive: true, force: true, maxRetries: 3 });
}
