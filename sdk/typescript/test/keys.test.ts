import { describe, expect, spyOn, test } from 'bun:test';
import { KeyDecoder, type Key } from '../src/index.js';

const encoder = new TextEncoder();

function decode(text: string): Key[] {
   const decoder = new KeyDecoder();
   return [...decoder.feed(encoder.encode(text)), ...decoder.flush()];
}

describe('KeyDecoder modifiers', () => {
   test('kitty meta modifier sets meta on cursor and character keys', () => {
      expect(decode('\x1b[1;33D')).toEqual([
         { name: 'left', shift: false, alt: false, ctrl: false, meta: true },
      ]);
      expect(decode('\x1b[97;33u')).toEqual([
         { name: 'a', shift: false, alt: false, ctrl: false, meta: true },
      ]);
   });

   test('kitty meta combines with shift and with the other modifier bits', () => {
      expect(decode('\x1b[97;34u')).toEqual([
         { name: 'a', shift: true, alt: false, ctrl: false, meta: true },
      ]);
      expect(decode('\x1b[97;40u')).toEqual([
         { name: 'a', shift: true, alt: true, ctrl: true, meta: true },
      ]);
   });

   test.each([
      ['CSI', '\x1b[', '1', '1u'],
      ['OSC', '\x1b]', 'x', '\x1b\\'],
      ['APC', '\x1b_', 'x', '\x07'],
   ])(
      'a long %s in pieces is copied about once and ends where it should',
      (_, start, fill, end) => {
         const set = spyOn(Uint8Array.prototype, 'set');
         let copied = 0;
         try {
            const decoder = new KeyDecoder();
            expect(decoder.feed(encoder.encode(start))).toEqual([]);
            for (let i = 0; i < 1000; i++) {
               expect(decoder.feed(encoder.encode(fill.repeat(16)))).toEqual([]);
            }
            const last = [...encoder.encode(`${end}a`)].flatMap(b =>
               decoder.feed(Uint8Array.of(b))
            );
            expect(last.map(key => key.name)).toEqual(['a']);
            expect(decoder.pending).toBe(false);
            for (const [source] of set.mock.calls) copied += source.length;
         } finally {
            set.mockRestore();
         }
         expect(copied).toBeLessThan(16_000 * 6);
      }
   );

   test('a flushed long sequence leaves nothing behind', () => {
      const decoder = new KeyDecoder();
      decoder.feed(encoder.encode(`\x1b[${'1'.repeat(100)}`));
      expect(decoder.flush()).toEqual([]);
      expect(decoder.feed(encoder.encode('\x1b[1;5C')).map(key => key.name)).toEqual(['right']);
   });

   test('kitty super modifier and unmodified keys are unchanged', () => {
      expect(decode('\x1b[1;9D')).toEqual([
         { name: 'left', shift: false, alt: false, ctrl: false, meta: true },
      ]);
      expect(decode('\x1b[97u')).toEqual([
         { name: 'a', text: 'a', shift: false, alt: false, ctrl: false, meta: false },
      ]);
   });
});
