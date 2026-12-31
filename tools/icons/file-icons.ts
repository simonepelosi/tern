// Imports a VS Code file icon theme into Stencil's icon set as one-color glyphs: every icon the
// theme uses as `lib/icons/svg/mi-<id>.svg`, and the tables `Icon::for_entry`
// (`lib/icons/src/files.rs`) resolves file and folder names with as
// `lib/icons/src/files/table.rs`.
//
//   bun tools/icons/file-icons.ts [theme-extension-dir] [vscode-extensions-dir]
//
// The theme defaults to the newest Celestial Icons in ~/.vscode/extensions (Material Icon Theme
// with Stencil's own folder and file associations). A theme's `languageIds` reach files through
// the extensions and file names VS Code's built-in extensions give each language (a `.babelrc`
// is JSON there); those default to the macOS app's.
//
// One color: every color an icon paints with becomes `currentColor`, the one painted last solid
// and those under it fainter (down to MIN), so a badge over a folder and a face over a disc
// still show. Each glyph is refit to the set's 16-unit grid; a recolored clone (`*.clone.svg`)
// that comes out the same as an icon of its own is that icon.
//
// Languages (`Icon::for_language`): the theme's `languageIds`, VS Code's aliases of them and
// LANGS. `language_color` is the color GitHub gives each, from github-linguist's
// `languages.yml` (downloaded at LINGUIST).
import { YAML } from 'bun';
import {
   existsSync,
   mkdirSync,
   readdirSync,
   readFileSync,
   rmSync,
   writeFileSync,
} from 'node:fs';
import { homedir } from 'node:os';
import { dirname, join } from 'node:path';

import { badgedFolder } from './folder-badge';

const ROOT = join(import.meta.dir, '..', '..');
const SVG = join(ROOT, 'lib', 'icons', 'svg');
const TABLE = join(ROOT, 'lib', 'icons', 'src', 'files', 'table.rs');
const VSCODE = '/Applications/Visual Studio Code.app/Contents/Resources/app/extensions';
/** The icons' family prefix in the set. */
const PREFIX = 'mi-';
/** What an executable gets when nothing names it: Stencil's own association. */
const EXEC = 'console';
/**
 * Extensions the theme leaves unnamed and Stencil gives an icon (by theme icon id): sklang's
 * `.sk`, a GPU kernel language, reads as a shader like WGSL and Slang.
 */
const EXTS: Names = { sk: 'shader' };
/**
 * Names code fences give a language that VS Code, its aliases and the extensions leave out (by
 * theme icon id).
 */
const LANGS: Names = {
   console: 'console',
   golang: 'go',
   kotlin: 'kotlin',
   shell: 'console',
   text: 'document',
   zig: 'zig',
};
/** The github-linguist release the language colors come from. */
const LINGUIST = 'v9.8.2';
/** Fence names linguist gives no color, by the language whose color they wear. */
const COLORED_AS: Names = { console: 'shell' };
/** The opacity of the color painted first (the last is solid). */
const MIN = 0.45;
/** The paint properties made one color. */
const PAINT = ['fill', 'stroke', 'fill-opacity', 'stroke-opacity'];
/** Presentation attributes a root `<svg>` passes on to what it holds. */
const INHERITED = [
   'fill',
   'stroke',
   'stroke-width',
   'stroke-linecap',
   'stroke-linejoin',
   'fill-rule',
   'clip-rule',
   'opacity',
];

/** A theme association map: name, extension, folder or language id → icon id. */
type Names = Record<string, string>;
type Theme = {
   iconDefinitions: Record<string, { iconPath?: string }>;
   file: string;
   folder: string;
   folderExpanded: string;
   fileExtensions?: Names;
   fileNames?: Names;
   folderNames?: Names;
   folderNamesExpanded?: Names;
   languageIds?: Names;
};
type Language = { id: string; aliases?: string[]; extensions?: string[]; filenames?: string[] };
/** A language of linguist's `languages.yml`, keyed by its name there. */
type Linguist = { color?: string; group?: string; aliases?: string[]; extensions?: string[] };

const themeDir =
   process.argv[2] ?? newest(join(homedir(), '.vscode', 'extensions'), 'can.celestial-icons-');
const vscodeDir = process.argv[3] ?? VSCODE;

const manifest = JSON.parse(readFileSync(join(themeDir, 'package.json'), 'utf8'));
const themeFile = manifest.contributes?.iconThemes?.[0]?.path;
if (typeof themeFile !== 'string') {
   throw new Error(`${themeDir}: no contributes.iconThemes[0].path`);
}
const themePath = join(themeDir, themeFile);
const theme: Theme = JSON.parse(readFileSync(themePath, 'utf8'));
const vscodeVersion = JSON.parse(
   readFileSync(join(vscodeDir, '..', 'package.json'), 'utf8')
).version;

const fileNames = lower(theme.fileNames, 'fileNames');
const fileExts = lower({ ...theme.fileExtensions, ...EXTS }, 'fileExtensions');
const folders = lower(theme.folderNames, 'folderNames');
const opens = lower(theme.folderNamesExpanded, 'folderNamesExpanded');
const languageIds = lower(theme.languageIds, 'languageIds');
if (Object.keys(folders).sort().join('/') !== Object.keys(opens).sort().join('/')) {
   throw new Error('folderNames and folderNamesExpanded name different folders (table.rs pairs them)');
}

// Languages: a name or extension of one the theme has an icon for, unless the theme's own
// names and extensions always decide first.
const langNames = new Map<string, string>();
const langExts = new Map<string, string>();
const langs: Names = { ...languageIds, ...LANGS };
// Every name VS Code has for the language a name is of, for the colors.
const kin = new Map<string, string[]>();
for (const ext of readdirSync(vscodeDir).sort()) {
   const pkg = join(vscodeDir, ext, 'package.json');
   if (!existsSync(pkg)) continue;
   const languages: Language[] = JSON.parse(readFileSync(pkg, 'utf8')).contributes?.languages ?? [];
   for (const lang of languages) {
      if (!(lang.id in languageIds)) continue;
      // A fence's language is one word.
      const aliases = (lang.aliases ?? []).map(a => a.toLowerCase()).filter(a => !/\s/.test(a));
      for (const alias of aliases) {
         if (!(alias in langs)) langs[alias] = languageIds[lang.id];
      }
      const names = [...aliases, ...(lang.extensions ?? []).map(e => e.toLowerCase().slice(1))];
      for (const name of [lang.id, ...aliases]) kin.set(name, names);
      // An extension is a suffix of the name: one with a leading dot is the text after one of
      // its dots, the few without one (`language-configuration.json`) whole names; globs aside.
      for (const raw of lang.extensions ?? []) {
         const e = raw.toLowerCase();
         if (/[*?]/.test(e)) continue;
         if (e.startsWith('.')) {
            const key = e.slice(1);
            if (![key, ...extensions(key)].some(x => x in fileExts) && !langExts.has(key)) {
               langExts.set(key, lang.id);
            }
         } else if (!themeNames(e) && !langNames.has(e)) {
            langNames.set(e, lang.id);
         }
      }
      for (const raw of lang.filenames ?? []) {
         const name = raw.toLowerCase();
         if (!themeNames(name) && !langNames.has(name)) langNames.set(name, lang.id);
      }
   }
}

// Icons: every one an association, a default or EXEC uses, converted; equal glyphs are one.
const used = new Set<string>([theme.file, theme.folder, theme.folderExpanded, EXEC]);
for (const map of [fileNames, fileExts, folders, opens, languageIds]) {
   for (const k in map) used.add(map[k]);
}
const paths = new Map<string, string>();
for (const id of used) {
   const path = theme.iconDefinitions[id]?.iconPath;
   if (!path) throw new Error(`${themePath}: icon ${id} is not defined`);
   if (!path.endsWith('.svg')) throw new Error(`${themePath}: icon ${id} is not an SVG (${path})`);
   paths.set(id, path);
}
const isClone = (id: string) => paths.get(id)?.endsWith('.clone.svg') === true;
// Icons of their own first, so a clone finds the icon it equals.
const ids = [...used].sort((a, b) => Number(isClone(a)) - Number(isClone(b)) || byBytes(a, b));
const byGlyph = new Map<string, string>();
const glyphs = new Map<string, string>();
const stems = new Map<string, string>();
// Only Celestial's named folders share the two-layer artwork. Its link has a dedicated glyph.
const badges = new Map<string, boolean>();
if (manifest.name === 'celestial-icons' || manifest.displayName === 'Celestial Icons') {
   for (const id of Object.values(folders)) badges.set(id, false);
   for (const id of Object.values(opens)) badges.set(id, true);
   for (const id of [theme.folder, theme.folderExpanded, 'folder-link', 'folder-link-open']) {
      badges.delete(id);
   }
}
function load(id: string): string {
   const path = paths.get(id);
   if (!path) throw new Error(`icon ${id} is not defined`);
   return monochrome(readFileSync(join(dirname(themePath), path), 'utf8'), id);
}
for (const id of ids) {
   const open = badges.get(id);
   const glyph = open === undefined ? load(id) : badgedFolder(id, open, load);
   const same = isClone(id) ? byGlyph.get(glyph) : undefined;
   const stem = same ?? PREFIX + id.toLowerCase().replace(/[^a-z0-9]+/g, '-');
   if (!/^[a-z0-9]+(-[a-z0-9]+)*$/.test(stem)) throw new Error(`icon ${id}: no kebab-case name`);
   if (!same) {
      if (glyphs.has(stem)) throw new Error(`icon ${id}: ${stem} is taken`);
      glyphs.set(stem, glyph);
      if (!byGlyph.has(glyph)) byGlyph.set(glyph, stem);
   }
   stems.set(id, stem);
}
const colors = languageColors(await fetchLinguist());

for (const f of readdirSync(SVG)) {
   if (f.startsWith(PREFIX)) rmSync(join(SVG, f));
}
for (const [stem, glyph] of glyphs) writeFileSync(join(SVG, `${stem}.svg`), glyph);

const out = `// @generated by tools/icons/file-icons.ts from ${manifest.displayName ?? manifest.name} ${manifest.version},
// VS Code ${vscodeVersion}'s language associations and github-linguist ${LINGUIST}'s colors; do not edit.

use stencil_color::Rgb8;

use crate::Icon;

/// A file nothing names (\`file\`).
pub const FILE: Icon = ${variant(theme.file)};
/// An executable nothing names.
pub const EXEC: Icon = ${variant(EXEC)};
/// A folder nothing names (\`folder\`).
pub const FOLDER: Icon = ${variant(theme.folder)};
/// An open folder nothing names (\`folderExpanded\`).
pub const FOLDER_OPEN: Icon = ${variant(theme.folderExpanded)};

${table('/// `fileNames`, by lowercased name.', 'FILE_NAMES', 'Icon', themeRows(fileNames))}
${table('/// `fileExtensions`, by lowercased extension (no leading dot).', 'FILE_EXTS', 'Icon', themeRows(fileExts))}
${table('/// Names VS Code gives a language the theme has an icon for (`languageIds`).', 'LANG_NAMES', 'Icon', langRows(langNames))}
${table('/// Extensions (no leading dot) VS Code gives a language the theme has an icon for.', 'LANG_EXTS', 'Icon', langRows(langExts))}
${table('/// `languageIds`, their VS Code aliases and the names only code fences use, lowercased.', 'LANGS', 'Icon', themeRows(langs))}
${table('/// GitHub colors of the languages `LANGS`, `FILE_EXTS` and `LANG_EXTS` name.', 'COLORS', 'Rgb8', colors)}
${table('/// `folderNames` and `folderNamesExpanded`, by lowercased name: closed, open.', 'FOLDERS', '(Icon, Icon)', folderRows())}`;
mkdirSync(dirname(TABLE), { recursive: true });
writeFileSync(TABLE, out);

console.log(
   `${glyphs.size} icons (${ids.length} theme ids), ${Object.keys(fileNames).length} names, ` +
      `${Object.keys(fileExts).length} extensions, ${langNames.size + langExts.size} by language, ` +
      `${Object.keys(langs).length} languages, ${colors.size} colors, ` +
      `${Object.keys(folders).length} folders`
);

/** Theme map `names` with its keys lowercased, as VS Code matches them. */
function lower(names: Names | undefined, what: string): Names {
   const out: Names = {};
   for (const k in names) {
      const lc = k.toLowerCase();
      if (lc in out && out[lc] !== names[k]) throw new Error(`${what}: ${lc} names two icons`);
      out[lc] = names[k];
   }
   return out;
}

/** The text after each of `name`'s dots, longest first: VS Code's extensions of a name. */
function extensions(name: string): string[] {
   return [...name.matchAll(/\./g)].map(m => name.slice(m.index + 1)).filter(ext => ext !== '');
}

/** Whether the theme's own `fileNames` or `fileExtensions` decide `name`'s icon. */
function themeNames(name: string): boolean {
   return name in fileNames || extensions(name).some(ext => ext in fileExts);
}

/**
 * Icon `id`'s SVG in one color on the 16-unit grid (module comment). Masks keep their colors:
 * a mask paints with its luminance.
 */
function monochrome(svg: string, id: string): string {
   const root = svg.match(/<svg\b[^>]*>/);
   const end = svg.lastIndexOf('</svg>');
   if (!root || root.index === undefined || end < 0) throw new Error(`icon ${id}: no <svg> root`);
   const attrs = attributes(root[0]);
   let [x, y, w, h] = [0, 0, Number.parseFloat(attrs.width ?? ''), Number.parseFloat(attrs.height ?? '')];
   if (attrs.viewBox) [x, y, w, h] = attrs.viewBox.trim().split(/[\s,]+/).map(Number);
   if (!(w > 0 && h > 0)) throw new Error(`icon ${id}: no size`);
   const k = 16 / Math.max(w, h);
   const fit = `matrix(${num(k)} 0 0 ${num(k)} ${num(-x * k + (16 - w * k) / 2)} ${num(-y * k + (16 - h * k) / 2)})`;
   const paint = INHERITED.filter(a => a in attrs).map(a => ` ${a}="${attrs[a]}"`).join('');
   let body = `<g transform="${fit}"${paint}>${svg.slice(root.index + root[0].length, end).trim()}</g>`;

   // Colors in paint order, masks aside.
   const parts = body.split(/(<mask\b[\s\S]*?<\/mask>)/);
   const order: string[] = [];
   const colorOf = (value: string | undefined) => {
      const v = value?.trim().toLowerCase();
      if (!v || ['none', 'transparent', 'currentcolor', 'inherit'].includes(v)) return undefined;
      const short = v.match(/^#([0-9a-f])([0-9a-f])([0-9a-f])$/);
      return short ? `#${short[1]}${short[1]}${short[2]}${short[2]}${short[3]}${short[3]}` : v;
   };
   const tags = /<([a-zA-Z][\w:-]*)(\s[^<>]*?)?(\/?)>/g;
   const recolor = (part: string, rewrite: boolean) =>
      part.replace(tags, (tag, name: string, rest: string | undefined, close: string) => {
         if (!rest) return tag;
         const a = attributes(rest);
         if (a.style) {
            // Paint in `style` becomes attributes (it beats them); the rest stays.
            const kept: string[] = [];
            for (const decl of a.style.split(';')) {
               const [key = '', ...value] = decl.split(':');
               const k = key.trim();
               if (PAINT.includes(k) && value.length) a[k] = value.join(':').trim();
               else if (k) kept.push(decl.trim());
            }
            if (kept.length) a.style = kept.join(';');
            else delete a.style;
         }
         for (const p of ['fill', 'stroke']) {
            const c = colorOf(a[p]);
            if (!c) continue;
            if (!rewrite) {
               if (!order.includes(c)) order.push(c);
               continue;
            }
            const alpha = order.length < 2 ? 1 : MIN + ((1 - MIN) * order.indexOf(c)) / (order.length - 1);
            a[p] = 'currentColor';
            const opacity = Number.parseFloat(a[`${p}-opacity`] ?? '1') * alpha;
            if (opacity < 0.995) a[`${p}-opacity`] = num(opacity);
            else delete a[`${p}-opacity`];
         }
         const serialized = Object.entries(a)
            .map(([key, value]) => ` ${key}="${value}"`)
            .join('');
         return `<${name}${serialized}${close}>`;
      });
   parts.forEach((part, i) => i % 2 === 0 && recolor(part, false));
   body = parts.map((part, i) => (i % 2 === 0 ? recolor(part, true) : part)).join('');
   // Gradients nothing paints with now.
   body = body
      .replace(/<(linearGradient|radialGradient)\b[\s\S]*?<\/\1>/g, '')
      .replace(/<(linearGradient|radialGradient)\b[^>]*\/>/g, '')
      .replace(/<defs>\s*<\/defs>/g, '');
   const namespaces = Object.keys(attrs)
      .filter(a => a.startsWith('xmlns:'))
      .map(a => ` ${a}="${attrs[a]}"`)
      .join('');
   return `<svg xmlns="http://www.w3.org/2000/svg"${namespaces} viewBox="0 0 16 16" fill="currentColor">\n  ${body}\n</svg>\n`;
}

/** Downloads linguist's languages at LINGUIST. */
async function fetchLinguist(): Promise<Record<string, Linguist>> {
   const url = `https://raw.githubusercontent.com/github-linguist/linguist/${LINGUIST}/lib/linguist/languages.yml`;
   const res = await fetch(url);
   if (!res.ok) throw new Error(`${url}: ${res.status} ${res.statusText}`);
   return YAML.parse(await res.text()) as Record<string, Linguist>;
}

/**
 * The color of every fence name with an icon, as Rust: its language's in `linguist`, else its
 * group's. The language the name's icon is of wins (`.m` is Objective-C's), then the only one with
 * the strongest claim: its own name, an alias, its main extension, another. A name several claim
 * alike (`.h`) has no color.
 */
function languageColors(linguist: Record<string, Linguist>): Map<string, string> {
   const icons: Names = {};
   for (const [ext, id] of langExts) icons[ext] = languageIds[id];
   Object.assign(icons, fileExts, langs);
   // The languages claiming each name, the strongest claims first.
   const tiers = Array.from({ length: 4 }, () => new Map<string, string[]>());
   const claim = (tier: number, raw: string, language: string) => {
      const name = raw.toLowerCase();
      const by = tiers[tier].get(name);
      if (by) by.push(language);
      else tiers[tier].set(name, [language]);
   };
   for (const language in linguist) {
      const { aliases = [], extensions = [] } = linguist[language];
      claim(0, language, language);
      for (const alias of aliases) claim(1, alias, language);
      extensions.forEach((ext, i) => claim(i === 0 ? 2 : 3, ext.slice(1), language));
   }
   const colorOf = (name: string): string | undefined => {
      const claims = tiers.map(tier => tier.get(name) ?? []);
      const drawn = claims.flat().find(language => {
         const id = language.toLowerCase();
         return icons[name] === id || icons[name] === langs[id];
      });
      const strongest = claims.find(by => by.length > 0) ?? [];
      const language = drawn ?? (strongest.length === 1 ? strongest[0] : undefined);
      if (!language) return undefined;
      const { color, group } = linguist[language];
      return color ?? (group ? linguist[group].color : undefined);
   };
   const out = new Map<string, string>();
   for (const name in icons) {
      const color = [COLORED_AS[name] ?? name, ...(kin.get(name) ?? [])].map(colorOf).find(Boolean);
      if (color) out.set(name, `Rgb8::from_u32(0x${color.slice(1).toLowerCase()})`);
   }
   return out;
}

/** A start tag's attributes. */
function attributes(tag: string): Record<string, string> {
   const out: Record<string, string> = {};
   for (const m of tag.matchAll(/([\w:-]+)\s*=\s*(?:"([^"]*)"|'([^']*)')/g)) {
      out[m[1]] = m[2] ?? m[3] ?? '';
   }
   return out;
}

/** `n` with at most 4 decimals. */
function num(n: number): string {
   return String(Math.round(n * 1e4) / 1e4);
}

/** Theme icon `id` as the Rust `Icon` variant of its glyph. */
function variant(id: string): string {
   const stem = stems.get(id);
   if (!stem) throw new Error(`icon ${id} was not collected`);
   return `Icon::${stem
      .split('-')
      .map(p => p[0].toUpperCase() + p.slice(1))
      .join('')}`;
}

function* themeRows(map: Names): Generator<[string, string]> {
   for (const k in map) yield [k, variant(map[k])];
}

function* langRows(langs: Map<string, string>): Generator<[string, string]> {
   for (const [k, lang] of langs) yield [k, variant(languageIds[lang])];
}

function* folderRows(): Generator<[string, string]> {
   for (const k in folders) yield [k, `(${variant(folders[k])}, ${variant(opens[k])})`];
}

/** A Rust static `name: [(&str, type); N]` of `rows` (key, value), sorted by key. */
function table(doc: string, name: string, type: string, rows: Iterable<[string, string]>): string {
   const sorted = [...rows].sort(([a], [b]) => byBytes(a, b));
   const lines = sorted.map(([key, value]) => `\t(${rustStr(key)}, ${value}),\n`).join('');
   return `${doc}\npub static ${name}: [(&str, ${type}); ${sorted.length}] = [\n${lines}];\n`;
}

function rustStr(s: string): string {
   if (/[\u0000-\u001f\u007f]/.test(s)) {
      throw new Error(`control character in ${JSON.stringify(s)}`);
   }
   return `"${s.replaceAll('\\', '\\\\').replaceAll('"', '\\"')}"`;
}

/** The newest `prefix*` extension directory in `dir`. */
function newest(dir: string, prefix: string): string {
   const found = readdirSync(dir)
      .filter(name => name.startsWith(prefix))
      .sort((a, b) => a.localeCompare(b, undefined, { numeric: true }));
   const last = found.at(-1);
   if (!last) throw new Error(`no ${prefix}* in ${dir}: pass the theme extension's directory`);
   return join(dir, last);
}

/** Rust's `str` order (bytes), which the tables' binary searches rely on. */
function byBytes(a: string, b: string): number {
   return Buffer.compare(Buffer.from(a), Buffer.from(b));
}
