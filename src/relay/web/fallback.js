// A dependency-free fallback for the browser crypto in crypto.js, used only
// when `crypto.subtle` is missing: browsers expose WebCrypto solely on secure
// contexts (https://, or http://localhost), so a phone that opens the relay
// over plain LAN HTTP would otherwise have no cryptography at all. This file
// implements exactly what the relay needs, nothing more: SHA-256, HMAC-SHA-256,
// HKDF-SHA-256, and AES-256-GCM with 12-byte nonces and a 16-byte tag.
//
// The primitives follow FIPS 197 / 180-4 / 198-1 / SP 800-38D directly and are
// checked two ways in crypto.test.js: against WebCrypto on random round trips
// and against the envelopes Rust sealed in tests/fixtures/relay/vectors.json.
// Lookups are table-based like most software AES; the page's threat model is a
// network observer, not a same-device timing attacker, and the key never
// leaves this tab.

(() => {
  const rotr = (x, n) => (x >>> n) | (x << (32 - n));
  const HAS_BIGINT = typeof BigInt !== "undefined";

  // ---------------------------------------------------------------- SHA-256
  const K = new Uint32Array([
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
  ]);

  function sha256(bytes) {
    const bitLength = bytes.length * 8;
    const padded = new Uint8Array((((bytes.length + 9) + 63) >> 6) << 6);
    padded.set(bytes);
    padded[bytes.length] = 0x80;
    const view = new DataView(padded.buffer);
    view.setUint32(padded.length - 8, Math.floor(bitLength / 0x100000000));
    view.setUint32(padded.length - 4, bitLength >>> 0);
    const h = new Uint32Array([0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19]);
    const w = new Uint32Array(64);
    for (let offset = 0; offset < padded.length; offset += 64) {
      for (let i = 0; i < 16; i += 1) w[i] = view.getUint32(offset + i * 4);
      for (let i = 16; i < 64; i += 1) {
        const x = w[i - 15];
        const y = w[i - 2];
        const s0 = rotr(x, 7) ^ rotr(x, 18) ^ (x >>> 3);
        const s1 = rotr(y, 17) ^ rotr(y, 19) ^ (y >>> 10);
        w[i] = (w[i - 16] + s0 + w[i - 7] + s1) >>> 0;
      }
      let [a, b, c, d, e, f, g, hh] = h;
      for (let i = 0; i < 64; i += 1) {
        const bigS1 = rotr(e, 6) ^ rotr(e, 11) ^ rotr(e, 25);
        const choose = (e & f) ^ (~e & g);
        const t1 = (hh + bigS1 + choose + K[i] + w[i]) >>> 0;
        const bigS0 = rotr(a, 2) ^ rotr(a, 13) ^ rotr(a, 22);
        const majority = (a & b) ^ (a & c) ^ (b & c);
        const t2 = (bigS0 + majority) >>> 0;
        hh = g;
        g = f;
        f = e;
        e = (d + t1) >>> 0;
        d = c;
        c = b;
        b = a;
        a = (t1 + t2) >>> 0;
      }
      h[0] = (h[0] + a) >>> 0;
      h[1] = (h[1] + b) >>> 0;
      h[2] = (h[2] + c) >>> 0;
      h[3] = (h[3] + d) >>> 0;
      h[4] = (h[4] + e) >>> 0;
      h[5] = (h[5] + f) >>> 0;
      h[6] = (h[6] + g) >>> 0;
      h[7] = (h[7] + hh) >>> 0;
    }
    const out = new Uint8Array(32);
    const outView = new DataView(out.buffer);
    for (let i = 0; i < 8; i += 1) outView.setUint32(i * 4, h[i]);
    return out;
  }

  // ------------------------------------------------------------- HMAC-SHA-256
  function hmacSha256(key, message) {
    const block = key.length > 64 ? sha256(key) : key;
    const paddedKey = new Uint8Array(64);
    paddedKey.set(block);
    const inner = new Uint8Array(64 + message.length);
    const outerInput = new Uint8Array(64 + 32);
    for (let i = 0; i < 64; i += 1) {
      inner[i] = paddedKey[i] ^ 0x36;
      outerInput[i] = paddedKey[i] ^ 0x5c;
    }
    inner.set(message, 64);
    outerInput.set(sha256(inner), 64);
    return sha256(outerInput);
  }

  // ------------------------------------------------------------ HKDF-SHA-256
  function hkdfSha256(ikm, salt, info, length) {
    const prk = hmacSha256(salt.length ? salt : new Uint8Array(32), ikm);
    const out = new Uint8Array(length);
    let previous = new Uint8Array(0);
    for (let counter = 1, offset = 0; offset < length; counter += 1) {
      const input = new Uint8Array(previous.length + info.length + 1);
      input.set(previous, 0);
      input.set(info, previous.length);
      input[input.length - 1] = counter;
      previous = hmacSha256(prk, input);
      out.set(previous.subarray(0, Math.min(32, length - offset)), offset);
      offset += 32;
    }
    return out;
  }

  // ---------------------------------------------------------------- AES-256
  const SBOX = buildSbox();
  const RCON = [0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40];

  // The S-box from the GF(2^8) inverse and the affine map, so no 256-entry
  // literal can carry a typo.
  function buildSbox() {
    const sbox = new Uint8Array(256);
    const rotl8 = (x, n) => ((x << n) | (x >> (8 - n))) & 0xff;
    let p = 1;
    let q = 1;
    do {
      p = p ^ ((p << 1) & 0xff) ^ (p & 0x80 ? 0x1b : 0);
      q ^= q << 1;
      q ^= q << 2;
      q ^= q << 4;
      q &= 0xff;
      if (q & 0x80) q ^= 0x09;
      const x = q ^ rotl8(q, 1) ^ rotl8(q, 2) ^ rotl8(q, 3) ^ rotl8(q, 4);
      sbox[p] = (x ^ 0x63) & 0xff;
    } while (p !== 1);
    sbox[0] = 0x63;
    return sbox;
  }

  function xtime(a) {
    return ((a << 1) ^ (a & 0x80 ? 0x1b : 0)) & 0xff;
  }

  // AES-256: 14 rounds, 60 words of expanded key, laid out round by round in
  // the state's own order so AddRoundKey is one XOR loop.
  function expandKey(key) {
    const roundKeys = new Uint8Array(240);
    roundKeys.set(key);
    for (let i = 8; i < 60; i += 1) {
      let t0 = roundKeys[(i - 1) * 4];
      let t1 = roundKeys[(i - 1) * 4 + 1];
      let t2 = roundKeys[(i - 1) * 4 + 2];
      let t3 = roundKeys[(i - 1) * 4 + 3];
      if (i % 8 === 0) {
        // RotWord then SubWord, with the round constant in the first byte.
        const rotated = [SBOX[t1] ^ RCON[i / 8 - 1], SBOX[t2], SBOX[t3], SBOX[t0]];
        t0 = rotated[0];
        t1 = rotated[1];
        t2 = rotated[2];
        t3 = rotated[3];
      } else if (i % 8 === 4) {
        t0 = SBOX[t0];
        t1 = SBOX[t1];
        t2 = SBOX[t2];
        t3 = SBOX[t3];
      }
      roundKeys[i * 4] = roundKeys[(i - 8) * 4] ^ t0;
      roundKeys[i * 4 + 1] = roundKeys[(i - 8) * 4 + 1] ^ t1;
      roundKeys[i * 4 + 2] = roundKeys[(i - 8) * 4 + 2] ^ t2;
      roundKeys[i * 4 + 3] = roundKeys[(i - 8) * 4 + 3] ^ t3;
    }
    return roundKeys;
  }

  function encryptBlock(roundKeys, input) {
    const st = new Uint8Array(16);
    for (let i = 0; i < 16; i += 1) st[i] = input[i] ^ roundKeys[i];
    for (let round = 1; round <= 14; round += 1) {
      for (let i = 0; i < 16; i += 1) st[i] = SBOX[st[i]];
      // ShiftRows: row r moves left by r, in a state indexed by row + 4 * column.
      let t = st[1];
      st[1] = st[5];
      st[5] = st[9];
      st[9] = st[13];
      st[13] = t;
      t = st[2];
      st[2] = st[10];
      st[10] = t;
      t = st[6];
      st[6] = st[14];
      st[14] = t;
      t = st[3];
      st[3] = st[15];
      st[15] = st[11];
      st[11] = st[7];
      st[7] = t;
      if (round !== 14) {
        for (let c = 0; c < 16; c += 4) {
          const a0 = st[c];
          const a1 = st[c + 1];
          const a2 = st[c + 2];
          const a3 = st[c + 3];
          st[c] = xtime(a0) ^ (xtime(a1) ^ a1) ^ a2 ^ a3;
          st[c + 1] = a0 ^ xtime(a1) ^ (xtime(a2) ^ a2) ^ a3;
          st[c + 2] = a0 ^ a1 ^ xtime(a2) ^ (xtime(a3) ^ a3);
          st[c + 3] = (xtime(a0) ^ a0) ^ a1 ^ a2 ^ xtime(a3);
        }
      }
      const base = round * 16;
      for (let i = 0; i < 16; i += 1) st[i] ^= roundKeys[base + i];
    }
    return st;
  }

  // -------------------------------------------------------------- AES-256-GCM
  // GF(2^128) with the GCM bit order: blocks as 128-bit big-endian integers,
  // the reduction constant R = 11100001 || 0^120, one bit per step.
  const R = HAS_BIGINT ? 0xe1000000000000000000000000000000n : 0n;

  function toBigInt(block) {
    let value = 0n;
    for (let i = 0; i < block.length; i += 1) value = (value << 8n) | BigInt(block[i]);
    return value << BigInt(8 * (16 - block.length));
  }

  function gmul(x, y) {
    let z = 0n;
    let v = x;
    for (let i = 0; i < 128; i += 1) {
      // Bit i of y counts from the left, as SP 800-38D numbers block bits.
      if ((y >> BigInt(127 - i)) & 1n) z ^= v;
      v = (v >> 1n) ^ (v & 1n ? R : 0n);
    }
    return z;
  }

  function ghash(h, aad, ciphertext, ciphertextLength) {
    let y = 0n;
    const absorb = (bytes, length) => {
      for (let offset = 0; offset < length; offset += 16) {
        y = gmul(y ^ toBigInt(bytes.subarray(offset, Math.min(offset + 16, length))), h);
      }
    };
    absorb(aad, aad.length);
    absorb(ciphertext, ciphertextLength);
    const lengths = new Uint8Array(16);
    const view = new DataView(lengths.buffer);
    view.setUint32(0, Math.floor((aad.length * 8) / 0x100000000));
    view.setUint32(4, (aad.length * 8) >>> 0);
    view.setUint32(8, Math.floor((ciphertextLength * 8) / 0x100000000));
    view.setUint32(12, (ciphertextLength * 8) >>> 0);
    return gmul(y ^ toBigInt(lengths), h);
  }

  function fromBigInt(value) {
    const block = new Uint8Array(16);
    for (let i = 15; i >= 0; i -= 1) {
      block[i] = Number(value & 0xffn);
      value >>= 8n;
    }
    return block;
  }

  // The tag over `aad` and the first `ciphertextLength` bytes of `ciphertext`.
  function tag(roundKeys, h, j0, aad, ciphertext, ciphertextLength) {
    const s = ghash(h, aad, ciphertext, ciphertextLength);
    const mask = encryptBlock(roundKeys, j0);
    const tagBytes = fromBigInt(s);
    for (let i = 0; i < 16; i += 1) tagBytes[i] ^= mask[i];
    return tagBytes;
  }

  // Counter mode from inc32(J0): the keystream is XORed into the first
  // `length` bytes of `buffer`.
  function ctr(roundKeys, j0, buffer, length) {
    const counter = new Uint8Array(16);
    counter.set(j0);
    for (let offset = 0; offset < length; offset += 16) {
      for (let i = 15; i >= 12; i -= 1) {
        counter[i] = (counter[i] + 1) & 0xff;
        if (counter[i] !== 0) break;
      }
      const stream = encryptBlock(roundKeys, counter);
      const end = Math.min(offset + 16, length);
      for (let i = offset; i < end; i += 1) buffer[i] ^= stream[i - offset];
    }
  }

  // C || T for a 12-byte nonce.
  function aesGcmSeal(key, nonce, aad, plaintext) {
    const roundKeys = expandKey(key);
    const h = toBigInt(encryptBlock(roundKeys, new Uint8Array(16)));
    const j0 = new Uint8Array(16);
    j0.set(nonce);
    j0[15] = 1;
    const ciphertext = new Uint8Array(plaintext);
    ctr(roundKeys, j0, ciphertext, plaintext.length);
    const tagBytes = tag(roundKeys, h, j0, aad, ciphertext, plaintext.length);
    const sealed = new Uint8Array(ciphertext.length + 16);
    sealed.set(ciphertext);
    sealed.set(tagBytes, ciphertext.length);
    return sealed;
  }

  // The plaintext for `sealed` = C || T, or throws when the tag does not
  // verify. The comparison runs over every byte before it decides.
  function aesGcmOpen(key, nonce, aad, sealed) {
    if (sealed.length < 16) throw new Error("sealed data shorter than the tag");
    const length = sealed.length - 16;
    const roundKeys = expandKey(key);
    const h = toBigInt(encryptBlock(roundKeys, new Uint8Array(16)));
    const j0 = new Uint8Array(16);
    j0.set(nonce);
    j0[15] = 1;
    const expected = tag(roundKeys, h, j0, aad, sealed, length);
    let difference = 0;
    for (let i = 0; i < 16; i += 1) difference |= expected[i] ^ sealed[length + i];
    if (difference !== 0) throw new Error("the envelope did not authenticate");
    const plaintext = sealed.slice(0, length);
    ctr(roundKeys, j0, plaintext, length);
    return plaintext;
  }

  if (!HAS_BIGINT) {
    // BigInt is in every browser that runs the rest of this page; the throw
    // keeps a stale one from failing silently inside GHASH.
    globalThis.orbixRelayFallback = {
      available: false,
      sha256,
      hmacSha256,
      hkdfSha256,
      aesGcmSeal: () => {
        throw new Error("this browser has no BigInt, so no AES-GCM");
      },
      aesGcmOpen: () => {
        throw new Error("this browser has no BigInt, so no AES-GCM");
      },
    };
    return;
  }

  globalThis.orbixRelayFallback = {
    available: true,
    sha256,
    hmacSha256,
    hkdfSha256,
    aesGcmSeal,
    aesGcmOpen,
    // Exposed for the known-answer tests; the page never needs a bare block.
    aesEncryptBlock: (key, block) => encryptBlock(expandKey(key), block),
  };
})();
