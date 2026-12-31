import { expect, test } from 'bun:test';
import { Resvg } from '@resvg/resvg-js';
import { badgedFolder } from './folder-badge';

test('a folder badge stays clear of both outlines', () => {
   const load = () =>
      '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="currentColor">\n  <g transform="matrix(0.5 0 0 0.5 0 0)"><path fill="currentColor" d="M2 6h28v20H2z" fill-opacity="0.45"/><path fill="currentColor" d="M10 14h22v14H10z"/></g>\n</svg>\n';
   const alpha = (pixels: Buffer, x: number, y: number) => pixels[(y * 128 + x) * 4 + 3];
   for (const open of [false, true]) {
      const svg = badgedFolder(open ? 'folder-app-open' : 'folder-app', open, load);
      const { pixels } = new Resvg(svg, { fitTo: { mode: 'zoom', value: 8 } }).render();
      expect(alpha(pixels, 88, 88)).toBe(255);
      expect(alpha(pixels, 51, 106)).toBe(0);
      expect(alpha(pixels, 114, 56)).toBe(0);
      expect(alpha(pixels, 14, 66)).toBe(255);
      expect(alpha(pixels, 40, 60)).toBe(open ? 255 : 0);
   }
});
