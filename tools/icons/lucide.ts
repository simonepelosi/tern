// Imports Lucide's icons (https://lucide.dev) into Stencil's icon set: each glyph ICONS names
// becomes `lib/icons/svg/<name>.svg`, Lucide's drawing on the set's 16-unit grid.
//
//   bun tools/icons/lucide.ts [lucide-static-package-dir]
//
// The drawings default to lucide-static VERSION, fetched from npm. Glyphs keep the set's names
// (`<i:gear/>` draws Lucide's `settings`), so no caller changes with the pack. Lucide draws on a
// 24-unit grid; its geometry is scaled to 16 units and stroked at the set's 1.45 (the kit's
// `.ico` weight, about 2.2 of Lucide's 2-unit strokes), the weight the hand-drawn glyphs Lucide
// has no counterpart for share. OPTICAL moves the few whose ink sits off the centre Lucide
// gives their outline.
import { mkdtempSync, readFileSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const ROOT = join(import.meta.dir, '..', '..');
const SVG = join(ROOT, 'lib', 'icons', 'svg');
/** The lucide-static release the set draws from (`lib/icons/NOTICE.md` names it too). */
const VERSION = '1.91.0';
/** Lucide's grid to the set's. */
const SCALE = 16 / 24;
/** The set's glyphs Lucide draws: `name` where the names agree, `name=lucide-name` where not. */
const ICONS = [
   'activity', 'align-center=text-align-center', 'align-justify=text-align-justify',
   'align-left=text-align-start', 'align-right=text-align-end', 'arrow-diag=arrow-up-right',
   'arrow-down', 'arrow-left', 'arrow-right', 'arrow-up', 'asterisk', 'back=chevron-left', 'backspace=delete',
   'bell', 'bell-off', 'binary', 'blend', 'blur=sun-dim', 'bold', 'bolt=zap', 'box', 'braces', 'brain',
   'branch=git-branch', 'broadcast=radio', 'bug', 'calendar', 'camera', 'cart=shopping-cart',
   'chart=chart-column', 'check', 'cherry', 'chev=chevron-down', 'chev-r=chevron-right',
   'chev-up=chevron-up', 'clipboard', 'clock', 'code', 'columns=columns-3',
   'commit=git-commit-horizontal', 'compass', 'contrast', 'copy', 'corner-down-left', 'corner-down-right',
   'circle-dashed', 'circle-stop', 'cpu', 'crop', 'crosshair', 'cube=cuboid',
   'cursor=mouse-pointer-2', 'cylinder', 'database',
   'diagram=workflow', 'diamond', 'diff', 'doc=file-text', 'dock-down=panel-bottom-close',
   'dock-left=panel-left-close', 'dock-right=panel-right-close', 'dock-up=panel-top-close',
   'download', 'droplet', 'ellipse', 'eraser', 'ethernet=ethernet-port', 'expand=maximize-2', 'eye',
   'eye-off', 'fast-forward', 'fetch=refresh-cw', 'file', 'file-code', 'file-image', 'file-plus',
   'files', 'fit=scan', 'flame', 'flow=git-fork', 'folder', 'folder-go=folder-input',
   'folder-minus', 'folder-open', 'folder-plus', 'footprints', 'forward',
   'frame-next=skip-forward', 'frame-prev=skip-back', 'full-screen=fullscreen', 'funnel',
   'funnel-x', 'gauge', 'gear=settings', 'globe', 'grid=layout-grid', 'grip=grip-horizontal',
   'hand', 'hash', 'heading-1', 'heading-2', 'heading-3', 'help=circle-question-mark', 'hexagon',
   'highlighter', 'history', 'home=house', 'image', 'inbox', 'info', 'issue=circle-dot',
   'issue-closed=circle-check', 'issue-skip=circle-slash', 'ink=pencil-line', 'italic',
   'kanban=square-kanban', 'key', 'key-round', 'keyboard', 'laptop', 'lasso', 'layers',
   'lightbulb', 'line=slash', 'link', 'list', 'list-checks', 'list-ordered', 'list-tree', 'lock',
   'log-in', 'log-out', 'map', 'merge=git-merge', 'milestone', 'message=message-square',
   'message-alert=message-square-warning', 'message-off=message-square-off', 'mic', 'minus',
   'monitor', 'moon', 'more=ellipsis', 'newspaper', 'note=notepad-text', 'octagon-alert',
   'open=arrow-up-right', 'package', 'page-menu=text-align-start', 'palette', 'pause', 'pen',
   'pilcrow', 'pin', 'play', 'plug', 'plus', 'polygon=pentagon', 'power', 'prompt=terminal',
   'pull=download', 'pull-request=git-pull-request',
   'pull-request-closed=git-pull-request-closed', 'pull-request-draft=git-pull-request-draft',
   'push=upload', 'puzzle', 'ram=memory-stick', 'rebase=spline',
   'record=circle-dot', 'rect=square', 'redo=redo-2', 'refresh=rotate-cw', 'repeat',
   'revert=rotate-ccw', 'rewind', 'rocket', 'run=activity', 'save', 'scale',
   'scan-qr=scan-qr-code', 'scissors', 'search', 'send', 'server', 'share=share-2', 'shield',
   'shield-alert', 'shrink=minimize-2', 'sidebar=panel-left', 'sigma', 'sketch=shapes', 'slash',
   'slash-circle=ban', 'sliders=sliders-horizontal', 'smartphone', 'sort-x=list-x', 'sparkle',
   'split=columns-2', 'split-down=rows-2', 'stack=gallery-vertical-end', 'star', 'stash=archive',
   'stethoscope', 'sticky-note', 'strikethrough', 'sun', 'swap=arrow-right-left',
   'tab-stack=copy', 'table', 'tag', 'terminal=square-terminal', 'text-quote', 'thermometer', 'timer',
   'trash=trash-2', 'tree=folder-tree', 'triangle', 'type', 'underline', 'undo=undo-2',
   'unfold=unfold-vertical', 'unified=square-menu', 'unlock=lock-open', 'user', 'users',
   'valign-bottom=arrow-down-to-line', 'valign-middle=fold-vertical',
   'valign-top=arrow-up-to-line', 'vector=pen-tool', 'vibrate', 'video', 'volume=volume-2',
   'volume-x', 'wand', 'warn=triangle-alert', 'wifi', 'workflow=circle-play', 'wrap=text-wrap',
   'wrench', 'x', 'x-circle=circle-x', 'zoom-in', 'zoom-out'
];
/**
 * Moves (set units, down and right positive) for glyphs whose weight sits off the centre of
 * their outline: a bell's dome outweighs its clapper, so centred by its outline it reads high.
 */
const OPTICAL: Record<string, [number, number]> = {
   bell: [0, 0.5],
   'bell-off': [0, 0.5],
};

/**
 * The parameters of each path command: `x`/`y` a coordinate, `l` a length, `r` kept as written
 * (an arc's rotation), `f` an arc flag (one digit, with or without a separator).
 */
const PARAMS: Record<string, string> = {
   m: 'xy',
   l: 'xy',
   t: 'xy',
   h: 'x',
   v: 'y',
   c: 'xyxyxy',
   s: 'xyxy',
   q: 'xyxy',
   a: 'llrffxy',
   z: '',
};
/** Each element's coordinate pairs and lengths. */
const POINTS: Record<string, [string, string][]> = {
   circle: [['cx', 'cy']],
   ellipse: [['cx', 'cy']],
   rect: [['x', 'y']],
   line: [
      ['x1', 'y1'],
      ['x2', 'y2'],
   ],
};
const LENGTHS: Record<string, string[]> = {
   circle: ['r'],
   ellipse: ['rx', 'ry'],
   rect: ['width', 'height', 'rx', 'ry'],
};
const NUMBER = /^[-+]?(?:\d+\.?\d*|\.\d+)(?:e[-+]?\d+)?/i;

type Move = [number, number];

const pkg = process.argv[2] ?? (await fetchLucide());
const version = JSON.parse(readFileSync(join(pkg, 'package.json'), 'utf8')).version;
if (version !== VERSION) {
   throw new Error(`${pkg} is lucide-static ${version}; VERSION (and NOTICE.md) name ${VERSION}`);
}
for (const entry of ICONS) {
   const [name, lucide = name] = entry.split('=');
   const file = join(pkg, 'icons', `${lucide}.svg`);
   writeFileSync(join(SVG, `${name}.svg`), glyph(file, OPTICAL[name] ?? [0, 0]));
}
console.log(`${ICONS.length} glyphs from lucide-static ${VERSION}`);

/** Downloads and unpacks lucide-static VERSION; returns its package directory. */
async function fetchLucide(): Promise<string> {
   const url = `https://registry.npmjs.org/lucide-static/-/lucide-static-${VERSION}.tgz`;
   const res = await fetch(url);
   if (!res.ok) throw new Error(`${url}: ${res.status} ${res.statusText}`);
   const dir = mkdtempSync(join(tmpdir(), 'lucide-'));
   const tgz = join(dir, 'lucide-static.tgz');
   await Bun.write(tgz, res);
   const tar = Bun.spawnSync(['tar', 'xzf', tgz, '-C', dir]);
   if (tar.exitCode !== 0) throw new Error(`tar xzf ${tgz}: ${tar.stderr}`);
   return join(dir, 'package');
}

/** Lucide's `file` redrawn on the set's grid, moved by `move`. */
function glyph(file: string, move: Move): string {
   const source = readFileSync(file, 'utf8');
   const open = source.indexOf('>', source.indexOf('<svg')) + 1;
   const body = source.slice(open, source.lastIndexOf('</svg>'));
   const shapes: string[] = [];
   for (const m of body.matchAll(/<(\w+)\b([^>]*?)\/?>/g)) {
      const [, tag, attrs] = m;
      const attr = new Map([...attrs.matchAll(/([\w-]+)="([^"]*)"/g)].map(a => [a[1], a[2]]));
      if (tag === 'path') {
         attr.set('d', path(attr.get('d') ?? '', move));
      } else if (tag === 'polyline' || tag === 'polygon') {
         attr.set('points', points(attr.get('points') ?? '', move));
      } else if (tag in POINTS) {
         for (const [x, y] of POINTS[tag]) {
            if (attr.has(x)) attr.set(x, num(Number(attr.get(x)) * SCALE + move[0]));
            if (attr.has(y)) attr.set(y, num(Number(attr.get(y)) * SCALE + move[1]));
         }
         for (const l of LENGTHS[tag] ?? []) {
            if (attr.has(l)) attr.set(l, num(Number(attr.get(l)) * SCALE));
         }
      } else {
         throw new Error(`${file}: <${tag}> is not a shape this import redraws`);
      }
      shapes.push(`  <${tag} ${[...attr].map(([k, v]) => `${k}="${v}"`).join(' ')}/>`);
   }
   if (shapes.length === 0) throw new Error(`${file}: no shapes`);
   return (
      '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none" stroke="currentColor" ' +
      `stroke-width="1.45" stroke-linecap="round" stroke-linejoin="round">\n${shapes.join('\n')}\n</svg>\n`
   );
}

/** Path data `d` scaled to the set's grid; absolute coordinates also moved by `move`. */
function path(d: string, move: Move): string {
   let out = '';
   let cmd = '';
   let at = 0;
   let commands = 0;
   let rest = d.trim();
   // A path's first moveto takes its first pair as absolute even when written relative.
   const leadingM = rest.startsWith('m');
   while (rest) {
      const c = rest[0];
      if (/[\s,]/.test(c)) {
         rest = rest.slice(1);
         continue;
      }
      if (/[a-z]/i.test(c)) {
         if (!(c.toLowerCase() in PARAMS)) throw new Error(`path command ${c} in ${d}`);
         at = 0;
         commands++;
         cmd = c;
         out += c;
         rest = rest.slice(1);
         continue;
      }
      const params = PARAMS[cmd.toLowerCase()];
      if (!params) throw new Error(`a number outside a command in ${d}`);
      const role = params[at % params.length];
      const token = role === 'f' ? /^[01]/.exec(rest) : NUMBER.exec(rest);
      if (!token) throw new Error(`bad path data at "${rest.slice(0, 12)}" in ${d}`);
      rest = rest.slice(token[0].length);
      const absolute = cmd === cmd.toUpperCase() || (leadingM && commands === 1 && at < 2);
      let v = Number(token[0]);
      if (role !== 'r' && role !== 'f') v *= SCALE;
      if (absolute && role === 'x') v += move[0];
      if (absolute && role === 'y') v += move[1];
      out += `${/[a-z]$/i.test(out) ? '' : ' '}${num(v)}`;
      at++;
   }
   return out;
}

/** A `points` list scaled to the set's grid and moved by `move`. */
function points(list: string, move: Move): string {
   const v = list.trim().split(/[\s,]+/).map(Number);
   const pairs: string[] = [];
   for (let i = 0; i + 1 < v.length; i += 2) {
      pairs.push(`${num(v[i] * SCALE + move[0])} ${num(v[i + 1] * SCALE + move[1])}`);
   }
   return pairs.join(' ');
}

/** `v` to three decimals, without trailing zeros or a negative zero. */
function num(v: number): string {
   return String(Math.round(v * 1000) / 1000 + 0);
}
