// ui-bench Electron main process: CLI, Chromium switches, the window, and the stdout protocol.
// The renderer (renderer.js) builds and animates the case and sends protocol events over IPC;
// this process prints them as JSON Lines. See ../SPEC.md and README.md.
'use strict';

const { app, BrowserWindow, Menu, ipcMain } = require('electron');
const fs = require('node:fs');
const path = require('node:path');

const CASES = ['startup', 'list', 'list-idiomatic', 'text', 'grid', 'anim'];

function fail(message) {
   process.stderr.write(`ui-bench-electron: ${message}\n`);
   process.exit(2);
}

/** Parses this app's flags; anything else (Chromium switches, the app dir) is ignored. */
function parseArgs(argv) {
   const opts = { case: null, frames: null, idleMs: 3000, unthrottled: false, shot: null };
   const value = (i, flag) => {
      if (i + 1 >= argv.length) fail(`${flag} needs a value`);
      return argv[i + 1];
   };
   const int = (s, flag) => {
      const n = Number(s);
      if (!Number.isInteger(n) || n < 0) fail(`${flag} must be a non-negative integer, got ${s}`);
      return n;
   };
   for (let i = 0; i < argv.length; i++) {
      switch (argv[i]) {
         case '--case':
            opts.case = value(i, '--case');
            i++;
            break;
         case '--frames':
            opts.frames = int(value(i, '--frames'), '--frames');
            i++;
            break;
         case '--idle-ms':
            opts.idleMs = int(value(i, '--idle-ms'), '--idle-ms');
            i++;
            break;
         case '--unthrottled':
            opts.unthrottled = true;
            break;
         case '--shot':
            opts.shot = path.resolve(value(i, '--shot'));
            i++;
            break;
         default:
      }
   }
   if (!CASES.includes(opts.case)) fail(`--case must be one of ${CASES.join(', ')}`);
   return opts;
}

const opts = parseArgs(process.argv.slice(1));

process.env.NODE_ENV = 'production';
// On macOS the display decides the scale, as for the other apps.
if (process.platform !== 'darwin') app.commandLine.appendSwitch('force-device-scale-factor', '1');
// Linux: no `ozone-platform` here: Chromium picks the platform before this script runs, so the
// switch would be ignored. With DISPLAY set and no WAYLAND_DISPLAY (Xvfb) it selects X11 on its own.
if (opts.unthrottled) {
   app.commandLine.appendSwitch('disable-frame-rate-limit');
   app.commandLine.appendSwitch('disable-gpu-vsync');
}

const exit = () => app.exit(0);
process.on('SIGTERM', exit);
process.on('SIGINT', exit);

const print = ev => process.stdout.write(`${JSON.stringify(ev)}\n`);

/** Records once, on stderr, how Chromium ended up rasterizing and compositing. */
async function logGpu() {
   process.stderr.write(
      `ui-bench-electron: electron ${process.versions.electron}, chrome ${process.versions.chrome}\n` +
         `ui-bench-electron: gpu feature status ${JSON.stringify(app.getGPUFeatureStatus())}\n`
   );
   // Rejects when Chromium has no GPU process to ask (software compositing).
   const info = await app.getGPUInfo('basic').catch(error => error.message);
   process.stderr.write(`ui-bench-electron: gpu info ${JSON.stringify(info)}\n`);
}

let win = null;

ipcMain.on('ev', (_event, ev) => {
   print(ev);
   if (ev.ev === 'first_frame') logGpu();
});

ipcMain.handle('shot', async () => {
   const image = await win.webContents.capturePage();
   fs.writeFileSync(opts.shot, image.toPNG());
   process.stderr.write(
      `ui-bench-electron: wrote ${opts.shot} (${JSON.stringify(image.getSize())})\n`
   );
   app.exit(0);
});

Menu.setApplicationMenu(null);

app.whenReady().then(() => {
   win = new BrowserWindow({
      x: 0,
      y: 0,
      width: 1280,
      height: 800,
      useContentSize: true,
      resizable: false,
      title: `ui-bench electron ${opts.case}`,
      backgroundColor: '#0f1115',
      webPreferences: {
         preload: path.join(__dirname, 'preload.js'),
         contextIsolation: true,
         nodeIntegration: false,
         sandbox: true,
         backgroundThrottling: false,
         devTools: false,
         spellcheck: false,
      },
   });
   // macOS: a process launched from a terminal is not the active app; bring it and its window to
   // the front so the window is never occluded (and so never throttled by the OS).
   if (process.platform === 'darwin') app.focus({ steal: true });
   win.on('page-title-updated', event => event.preventDefault());
   win.webContents.on('console-message', event => {
      if (event.level === 'warning' || event.level === 'error')
         process.stderr.write(`ui-bench-electron: renderer ${event.level}: ${event.message}\n`);
   });
   win.webContents.on('render-process-gone', (_event, details) => {
      process.stderr.write(`ui-bench-electron: renderer gone: ${JSON.stringify(details)}\n`);
   });
   const query = { case: opts.case, idleMs: String(opts.idleMs) };
   if (opts.frames !== null) query.frames = String(opts.frames);
   if (opts.shot) query.shot = '1';
   win.loadFile(path.join(__dirname, 'index.html'), { query });
});

app.on('window-all-closed', exit);
