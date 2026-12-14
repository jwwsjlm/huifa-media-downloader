import { expect, it, vi } from 'vitest';
import fc from 'fast-check';
import { newRequestId } from './requestId';

it('sets only version and variant bits when plain HTTP does not expose randomUUID', () => {
  const original = globalThis.crypto;
  try {
    fc.assert(fc.property(fc.uint8Array({ minLength: 16, maxLength: 16 }), bytes => {
      const getRandomValues = vi.fn((target: Uint8Array) => { target.set(bytes); return target; });
      vi.stubGlobal('crypto', { getRandomValues });
      const id = newRequestId();
      expect(id).toMatch(/^[\da-f]{8}-[\da-f]{4}-4[\da-f]{3}-[89ab][\da-f]{3}-[\da-f]{12}$/);
      expect(getRandomValues).toHaveBeenCalledOnce();
      const value = BigInt('0x' + id.replaceAll('-', ''));
      const input = bytes.reduce((total, byte) => total * 256n + BigInt(byte), 0n);
      expect((value ^ input) & ~((15n << 76n) | (3n << 62n))).toBe(0n);
    }), { examples: [[new Uint8Array(16)], [new Uint8Array(16).fill(255)]] });
  } finally { vi.stubGlobal('crypto', original); }
});
