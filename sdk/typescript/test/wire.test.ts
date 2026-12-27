import { describe, expect, test } from 'bun:test';
import {
   chunks,
   DEFAULT_APC,
   DEFAULT_CREDITS,
   decodeReply,
   encodeBlob,
   encodeMessage,
   splitMessage,
   type Param,
} from '../src/wire.js';

const bytes = new TextEncoder().encode('hi');
const BAD_VALUES = [
   'image/png\x1b\\\x1b]52;c;ZGF0YQ==\x07',
   'text/plain; charset=utf-8',
   'a;b',
   'a b',
   'a\nb',
   'a\x7f',
   'é',
];

describe('framing', () => {
   test.each(BAD_VALUES)('refuses %j, which breaks the framing', bad => {
      expect(() => encodeBlob(bytes, bad)).toThrow(RangeError);
      expect(() => encodeMessage('b', '', { params: [['mime', bad]] })).toThrow(RangeError);
      expect(() => encodeMessage(bad, '')).toThrow(RangeError);
      expect(() => encodeMessage('f', '0123456789', { limit: 5, chunk: () => bad })).toThrow(
         RangeError
      );
   });

   test.each(['', 'a=b', 'a.b', 'a\x1b'])('refuses the parameter key %j', key => {
      expect(() => encodeMessage('b', '', { params: [[key, 'v']] })).toThrow(RangeError);
   });

   test.each([0, -1, 1.5])('a hello with a limit of %d keeps the defaults', bad => {
      expect(decodeReply({ r: 'hello', apc: bad, credits: bad })).toMatchObject({
         apc: DEFAULT_APC,
         credits: DEFAULT_CREDITS,
      });
      expect(decodeReply({ r: 'hello', apc: 1, credits: 1 })).toMatchObject({ apc: 1, credits: 1 });
   });

   test('chunks cuts where no piece leads with a parameter', () => {
      const cut = (text: string, limit: number): string[] =>
         chunks(new TextEncoder().encode(text), limit).map(part => new TextDecoder().decode(part));
      expect(cut('abcdef', 4)).toEqual(['abcd', 'ef']);
      expect(cut('"ab=c;d', 3)).toEqual(['"ab', '=c;', 'd']);
      expect(cut('"ab=c;d', 2)).toEqual(['"ab', '=c', ';d']);
      expect(cut('x é=1;b=2;c', 3)).toEqual(['x ', 'é=', '1;b', '=2;', 'c']);
   });

   test.each([
      ['a long key', `${'a'.repeat(4000)}=b;`],
      ['a long word', 'a'.repeat(4000)],
      ['a long value', `${'a='.repeat(2000)};`],
   ])('chunks reads %s a few times at most', (_, text) => {
      const body = new TextEncoder().encode(text);
      let reads = 0;
      const counted = new Proxy(body, {
         get(target, key) {
            const value: unknown = Reflect.get(target, key, target);
            if (typeof key === 'string' && /^\d+$/.test(key)) reads++;
            return typeof value === 'function' ? value.bind(target) : value;
         },
      });
      expect(chunks(counted, 16).reduce((sum, part) => sum + part.length, 0)).toBe(body.length);
      expect(reads).toBeLessThan(body.length * 10);
   });

   test('refuses an empty verb', () => {
      expect(() => encodeMessage('', '')).toThrow(RangeError);
   });

   test('reads encoded parameters back', () => {
      const params: Param[] = [
         ['mime', 'image/svg+xml'],
         ['x-1_Y', 'a=b'],
         ['empty', ''],
      ];
      const out = encodeMessage('b', 'aGk=', { params });
      const inner = out.subarray('\x1b_tsp;'.length, out.length - 2);
      expect(splitMessage(inner)).toEqual({
         verb: 'b',
         params,
         body: new TextEncoder().encode('aGk='),
      });
   });
});
