import { describe, expect, test } from 'bun:test';
import { KeyDecoder, type Key } from '../src/keys.js';

function decode(seq: string): Key[] {
   const d = new KeyDecoder();
   const bytes = new TextEncoder().encode(seq);
   return [...d.feed(bytes), ...d.flush()];
}

function assertSplits(seq: string, want: Key[]): void {
   const bytes = new TextEncoder().encode(seq);
   expect(decode(seq)).toEqual(want);
   for (let split = 1; split < bytes.length; split++) {
      const d = new KeyDecoder();
      expect([
         ...d.feed(bytes.subarray(0, split)),
         ...d.feed(bytes.subarray(split)),
         ...d.flush(),
      ]).toEqual(want);
   }
}

function k(
   name: string,
   text?: string,
   mods: Partial<Pick<Key, 'ctrl' | 'alt' | 'shift' | 'meta'>> = {}
): Key {
   return {
      name,
      ...(text === undefined ? {} : { text }),
      ctrl: mods.ctrl ?? false,
      alt: mods.alt ?? false,
      shift: mods.shift ?? false,
      meta: mods.meta ?? false,
   };
}

describe('KeyDecoder kitty CSI u', () => {
   test('uses the shifted subparameter and US shift table for digits and punctuation', () => {
      for (const [seq, want] of [
         ['\x1b[49;2u', k('!', '!', { shift: true })] as const,
         ['\x1b[49:33;2u', k('!', '!', { shift: true })] as const,
         ['\x1b[49:38;2u', k('&', '&', { shift: true })] as const,
         ['\x1b[47;2u', k('?', '?', { shift: true })] as const,
         ['\x1b[97;2u', k('a', 'A', { shift: true })] as const,
         ['\x1b[97:65;2u', k('a', 'A', { shift: true })] as const,
         ['\x1b[65;2u', k('a', 'A', { shift: true })] as const,
         ['\x1b[65u', k('a', 'A')] as const,
      ] as const) {
         assertSplits(seq, [want]);
      }
   });

   test('prefers associated text, including on named keys, and ignores empty fields', () => {
      for (const [seq, want] of [
         ['\x1b[97;1;98u', k('b', 'b')] as const,
         ['\x1b[97;1;104:105u', k('a', 'hi')] as const,
         ['\x1b[97;1;u', k('a', 'a')] as const,
         ['\x1b[13;5;13u', k('enter', undefined, { ctrl: true })] as const,
         ['\x1b[127;1;127u', k('backspace')] as const,
         ['\x1b[97;5;1u', k('a', undefined, { ctrl: true })] as const,
         ['\x1b[97;1;0u', k('a', 'a')] as const,
         ['\x1b[97;3;229u', k('å', 'å', { alt: true })] as const,
         ['\x1b[97;65;65u', k('a', 'A')] as const,
         ['\x1b[97;1:2u', k('a', 'a')] as const,
      ] as const) {
         assertSplits(seq, [want]);
      }
   });

   test('suppresses derived text for control, alt, meta, super and hyper but not locks', () => {
      for (const [seq, want] of [
         ['\x1b[97;5u', k('a', undefined, { ctrl: true })] as const,
         ['\x1b[97;3u', k('a', undefined, { alt: true })] as const,
         ['\x1b[97;9u', k('a', undefined, { meta: true })] as const,
         ['\x1b[97;17u', k('a')] as const,
         ['\x1b[97;33u', k('a', undefined, { meta: true })] as const,
         ['\x1b[97;65u', k('a', 'a')] as const,
         ['\x1b[97;129u', k('a', 'a')] as const,
      ] as const) {
         assertSplits(seq, [want]);
      }
   });

   test('maps keypad characters, named functional keys and f13 through f35', () => {
      for (const [seq, want] of [
         ['\x1b[57399u', k('0', '0')] as const,
         ['\x1b[57400;5u', k('1', undefined, { ctrl: true })] as const,
         ['\x1b[57409u', k('.', '.')] as const,
         ['\x1b[57414u', k('enter')] as const,
         ['\x1b[57415u', k('=', '=')] as const,
         ['\x1b[57416u', k(',', ',')] as const,
         ['\x1b[57399;2u', k('0', '0', { shift: true })] as const,
         ['\x1b[57409;2u', k('.', '.', { shift: true })] as const,
         ['\x1b[57415;2u', k('=', '=', { shift: true })] as const,
         ['\x1b[57416;2u', k(',', ',', { shift: true })] as const,
         ['\x1b[57417u', k('left')] as const,
         ['\x1b[27u', k('escape')] as const,
         ['\x1b[13u', k('enter')] as const,
         ['\x1b[9u', k('tab')] as const,
         ['\x1b[127u', k('backspace')] as const,
         ['\x1b[8u', k('backspace')] as const,
         ['\x1b[57358u', k('caps_lock')] as const,
         ['\x1b[57376u', k('f13')] as const,
         ['\x1b[57398u', k('f35')] as const,
         ['\x1b[57376;1;120u', k('f13', 'x')] as const,
      ] as const) {
         assertSplits(seq, [want]);
      }
   });

   test('decodes keyless IME associated text and drops keyless reports without it', () => {
      assertSplits('\x1b[0;;228u', [k('ä', 'ä')]);
      assertSplits('\x1b[0;;20320:22909u', [k('你', '你好')]);
      assertSplits('\x1b[0u', []);
      assertSplits('\x1b[0;1u', []);
   });

   test('drops release events and non-text codepoints and falls back on invalid subparameters', () => {
      for (const seq of [
         '\x1b[97;1:3u',
         '\x1b[97;1:3:1u',
         '\x1b[1;1:03A',
         '\x1b[1;1:3:1A',
         '\x1b[97;1:03u',
         '\x1b[97;1:3:1u',
         '\x1b[1;2:3u',
         '\x1b[57344u',
         '\x1b[55296u',
         '\x1b[1114112u',
         '\x1b[128u',
      ]) {
         assertSplits(seq, []);
      }
      assertSplits('\x1b[97:55296;2u', [k('a', 'A', { shift: true })]);
      assertSplits('\x1b[97;1;55296u', [k('a', 'a')]);
      assertSplits('\x1b[97;1:2u', [k('a', 'a')]);
      for (const code of [27, 127, 133]) {
         assertSplits(`\x1b[49:${code};2u`, [k('!', '!', { shift: true })]);
      }
      assertSplits('\x1b[97:3u', [k('a', 'a')]);
   });

   test('folds single-character lowercase only and names space with its text', () => {
      assertSplits('\x1b[223u', [k('ß', 'ß')]);
      assertSplits('\x1b[223;2u', [k('ß', 'ß', { shift: true })]);
      assertSplits('\x1b[233:201;2u', [k('é', 'É', { shift: true })]);
      assertSplits('\x1b[233;2u', [k('é', 'É', { shift: true })]);
      assertSplits('\x1b[1092;2u', [k('ф', 'Ф', { shift: true })]);
      assertSplits('\x1b[32u', [k('space', ' ')]);
      assertSplits('\x1b[32;2u', [k('space', ' ', { shift: true })]);
   });
});
