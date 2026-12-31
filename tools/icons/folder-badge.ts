import { Resvg } from '@resvg/resvg-js';

const CLOSED = 'M14.25 5.75a1 1 0 0 0-1-1h-6l-1.4-1.5h-3.1a1 1 0 0 0-1 1v8a1 1 0 0 0 1 1H5';
const OPEN =
   'M13.25 5.75a1 1 0 0 0-1-1h-5l-1.4-1.5h-3.1a1 1 0 0 0-1 1v8a1 1 0 0 0 1 1H5M2.75 13.25l1.5-5a1 1 0 0 1 1-.75h.5';
const ROOT = '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="currentColor">';

/** Celestial paints the folder first. Strip it after recoloring so the badge keeps its tones. */
function badge(id: string, load: (id: string) => string): string {
   const name = id.slice('folder-'.length).replace(/-open$/, '');
   // CSS uses a referenced cutout; Storybook's bookmark is part of the folder tab.
   // Use their self-contained file marks. Cloud Functions needs a standalone bracket pair.
   if (name === 'cloud-functions') {
      return '<g transform="matrix(0.5 0 0 0.5 0 0)"><path fill="none" stroke="currentColor" stroke-width="2.5" d="M19 12h-4v14h4m8-14h4v14h-4"/><path fill="currentColor" d="M18 18h2v2h-2zm4 0h2v2h-2zm4 0h2v2h-2z"/></g>';
   }
   const file = name === 'css' || name === 'storybook';
   const svg = load(file ? name : id);
   const group = svg.match(/^<svg[^>]*>\s*(<g transform="matrix\([\s\S]*<\/g>)\s*<\/svg>\s*$/)?.[1];
   if (!group) throw new Error(`icon ${id}: expected monochrome artwork`);
   if (file) return group;
   const mark = group.replace(
      /^(<g [^>]*>\s*(?:<defs[^>]*><\/defs>\s*)?)<path [^>]*fill-opacity="0\.45"[^>]*\/>/,
      '$1'
   );
   if (mark === group) throw new Error(`icon ${id}: expected a folder path before the badge`);
   return mark;
}

/** Fit painted ink, including strokes and nested transforms, into [7, 15] on both axes. */
export function badgedFolder(id: string, open: boolean, load: (id: string) => string): string {
   const mark = badge(id, load);
   const { pixels, width, height } = new Resvg(ROOT + mark + '</svg>', {
      fitTo: { mode: 'zoom', value: 16 },
      font: { loadSystemFonts: false },
   }).render();
   let left = width,
      top = height,
      right = 0,
      bottom = 0;
   for (let y = 0; y < height; y++) {
      for (let x = 0; x < width; x++) {
         if (!pixels[(y * width + x) * 4 + 3]) continue;
         left = Math.min(left, x);
         top = Math.min(top, y);
         right = Math.max(right, x + 1);
         bottom = Math.max(bottom, y + 1);
      }
   }
   if (!right) throw new Error(`icon ${id}: empty folder badge`);
   const scale = 8 / Math.max(right - left, bottom - top);
   const dx = Number((11 - ((left + right) * scale) / 2).toFixed(3));
   const dy = Number((11 - ((top + bottom) * scale) / 2).toFixed(3));
   // Fold the fit into monochrome's outer matrix, leaving the mark's own coordinates intact.
   const fitted = mark.replace(/matrix\(([^)]+)\)/, (_, matrix: string) => {
      const [k, , , , x, y] = matrix.split(' ').map(Number);
      const s = Number((k * 16 * scale).toFixed(6));
      return `matrix(${s} 0 0 ${s} ${dx + x * 16 * scale} ${dy + y * 16 * scale})`;
   });
   const outline = `<path d="${open ? OPEN : CLOSED}" fill="none" stroke="currentColor" stroke-width="1.45" stroke-linecap="round" stroke-linejoin="round"/>`;
   return `${ROOT}\n  ${outline}\n  ${fitted}\n</svg>\n`;
}
