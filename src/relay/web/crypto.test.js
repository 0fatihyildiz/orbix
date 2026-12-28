// The browser crypto module against the vectors Rust derives
// (tests/fixtures/relay/vectors.json): what Rust sealed, the browser opens;
// what the browser seals, Rust opens — pinned in the fixture's `browser`
// section, which this file writes when RELAY_UPDATE_VECTORS is set.
import { describe, expect, test } from "bun:test";
import { readFileSync, writeFileSync } from "node:fs";
import * as file from "node:url";
import "./fallback.js";

import {
  DIR_CLIENT_TO_SERVER,
  DIR_SERVER_TO_CLIENT,
  DIR_SERVER_TO_REPLY,
  RELAY_PROTOCOL,
  b64,
  createSession,
  following,
  followingReply,
  oneAtATime,
  pairingKeyFromFragment,
  pairingToken,
  proof,
  sessionKey,
  unb64,
  webCryptoAvailable,
} from "./crypto.js";

const FIXTURE = file.fileURLToPath(new URL("../../../tests/fixtures/relay/vectors.json", import.meta.url));
const vectors = JSON.parse(readFileSync(FIXTURE, "utf8"));

const random = (length) => crypto.getRandomValues(new Uint8Array(length));
const fallback = () => globalThis.orbixRelayFallback;
const webAes = (key, usages) => crypto.subtle.importKey("raw", key, { name: "AES-GCM" }, false, usages);
const gcm = (nonce, aad) => ({ name: "AES-GCM", iv: nonce, additionalData: aad, tagLength: 128 });

describe("the fallback for a browser without WebCrypto", () => {
  test("AES-256 and GCM known answers (FIPS 197 C.3, NIST GCM)", () => {
    const key = Uint8Array.from({ length: 32 }, (_, i) => i);
    const block = Uint8Array.from([0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]);
    expect(b64(fallback().aesEncryptBlock(key, block))).toBe(b64(Uint8Array.from(Buffer.from("8ea2b7ca516745bfeafc49904b496089", "hex"))));
    // All-zero key and IV with an empty plaintext: the tag is 530f8afb...738b.
    const sealed = fallback().aesGcmSeal(new Uint8Array(32), new Uint8Array(12), new Uint8Array(0), new Uint8Array(0));
    expect(Buffer.from(sealed).toString("hex")).toBe("530f8afbc74536b9a963b4f1c4cb738b");
    // SHA-256 of the empty string and of "abc".
    expect(Buffer.from(fallback().sha256(new Uint8Array(0))).toString("hex")).toBe("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    expect(Buffer.from(fallback().sha256(new TextEncoder().encode("abc"))).toString("hex")).toBe("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
  });

  test("matches WebCrypto on random round trips, both directions", async () => {
    for (const [aadLength, length] of [[0, 1], [13, 16], [0, 32], [16, 16], [31, 79], [100, 500], [7, 1200]]) {
      const key = random(32);
      const nonce = random(12);
      const aad = random(aadLength);
      const plaintext = random(length);
      const viaWeb = new Uint8Array(await crypto.subtle.encrypt(gcm(nonce, aad), await webAes(key, ["encrypt"]), plaintext));
      const viaFallback = fallback().aesGcmSeal(key, nonce, aad, plaintext);
      expect(viaFallback).toEqual(viaWeb);
      expect(fallback().aesGcmOpen(key, nonce, aad, viaWeb)).toEqual(plaintext);
      expect(new Uint8Array(await crypto.subtle.decrypt(gcm(nonce, aad), await webAes(key, ["decrypt"]), viaFallback))).toEqual(plaintext);
    }
    const key = random(100);
    const message = random(777);
    const mac = new Uint8Array(await crypto.subtle.sign("HMAC", await crypto.subtle.importKey("raw", key, { name: "HMAC", hash: "SHA-256" }, false, ["sign"]), message));
    expect(fallback().hmacSha256(key, message)).toEqual(mac);
    expect(fallback().sha256(message)).toEqual(new Uint8Array(await crypto.subtle.digest("SHA-256", message)));
    const salt = random(16);
    const info = random(9);
    const ikm = random(32);
    const bits = new Uint8Array(await crypto.subtle.deriveBits({ name: "HKDF", hash: "SHA-256", salt, info }, await crypto.subtle.importKey("raw", ikm, "HKDF", false, ["deriveBits"]), 256));
    expect(fallback().hkdfSha256(ikm, salt, info, 32)).toEqual(bits);
  });

  test("rejects a flipped tag or ciphertext bit", () => {
    const key = random(32);
    const nonce = random(12);
    const aad = random(20);
    const sealed = fallback().aesGcmSeal(key, nonce, aad, random(40));
    for (const index of [0, 39, 40, 55]) {
      const flipped = sealed.slice();
      flipped[index] ^= 0x01;
      expect(() => fallback().aesGcmOpen(key, nonce, aad, flipped)).toThrow("authenticate");
    }
    expect(() => fallback().aesGcmOpen(key, nonce, random(20), sealed)).toThrow("authenticate");
    expect(() => fallback().aesGcmOpen(key, random(12), aad, sealed)).toThrow("authenticate");
    expect(() => fallback().aesGcmOpen(key, nonce, aad, sealed.slice(0, 10))).toThrow("shorter");
  });

  test("decrypts the Rust envelopes byte for byte and reproduces them", async () => {
    const key = unb64(vectors.pairing.key);
    const salt = unb64(vectors.session.salt);
    const sid = unb64(vectors.session.sid);
    const derived = fallback().hkdfSha256(key, salt, new TextEncoder().encode(vectors.hkdf_info), 32);
    expect(b64(derived)).toBe(b64(await sessionKey(key, salt)));
    const aad = (direction) => {
      const bytes = new TextEncoder().encode(vectors.aad_prefix);
      const out = new Uint8Array(bytes.length + sid.length + 1);
      out.set(bytes);
      out.set(sid, bytes.length);
      out[out.length - 1] = direction;
      return out;
    };
    const nonce = (direction, seq) => {
      const bytes = new Uint8Array(12);
      bytes[3] = direction;
      new DataView(bytes.buffer).setBigUint64(4, BigInt(seq));
      return bytes;
    };
    for (const [direction, entries] of [
      [DIR_CLIENT_TO_SERVER, vectors.session.client_to_server],
      [DIR_SERVER_TO_CLIENT, vectors.session.server_to_client],
      [DIR_SERVER_TO_REPLY, vectors.session.server_to_reply],
    ]) {
      for (const entry of entries) {
        const opened = fallback().aesGcmOpen(derived, nonce(direction, entry.seq), aad(direction), unb64(entry.envelope.ct));
        expect(new TextDecoder().decode(opened)).toBe(entry.plaintext);
        const sealed = fallback().aesGcmSeal(derived, nonce(direction, entry.seq), aad(direction), new TextEncoder().encode(entry.plaintext));
        expect(b64(sealed)).toBe(entry.envelope.ct);
      }
    }
    const rotation = vectors.session.rotation;
    expect(b64(fallback().aesGcmOpen(derived, nonce(DIR_SERVER_TO_REPLY, 0), aad(DIR_SERVER_TO_REPLY), unb64(rotation.envelope.ct)))).toBe(rotation.key);
  });

  test("the session in crypto.js runs on the fallback when WebCrypto is hidden", async () => {
    const real = globalThis.crypto;
    const subtleless = { getRandomValues: (bytes) => real.getRandomValues(bytes) };
    globalThis.crypto = subtleless;
    try {
      expect(webCryptoAvailable()).toBe(false);
      expect(await pairingToken(unb64(vectors.pairing.key))).toBe(vectors.pairing.token);
      expect(await proof(unb64(vectors.pairing.key), unb64(vectors.pairing.nonce))).toBe(vectors.pairing.proof);
      const session = createSession(unb64(vectors.pairing.key), unb64(vectors.session.salt), unb64(vectors.session.sid));
      for (const entry of vectors.session.client_to_server) {
        expect(await session.seal(DIR_CLIENT_TO_SERVER, entry.seq, entry.plaintext)).toEqual(entry.envelope);
        expect(await session.open(DIR_CLIENT_TO_SERVER, entry.seq, entry.envelope)).toBe(entry.plaintext);
      }
      const reply = vectors.session.server_to_reply[0];
      expect(await session.open(DIR_SERVER_TO_REPLY, reply.seq, reply.envelope)).toBe(reply.plaintext);
    } finally {
      globalThis.crypto = real;
    }
    expect(webCryptoAvailable()).toBe(true);
  });
});

const key = unb64(vectors.pairing.key);
const session = createSession(key, unb64(vectors.session.salt), unb64(vectors.session.sid));

describe("relay browser crypto against the Rust vectors", () => {
  test("the pairing token and the proof are the Rust ones", async () => {
    expect(await pairingToken(key)).toBe(vectors.pairing.token);
    expect(await proof(key, unb64(vectors.pairing.nonce))).toBe(vectors.pairing.proof);
    const otherKey = new Uint8Array(32).fill(7);
    expect(await proof(otherKey, unb64(vectors.pairing.nonce))).not.toBe(vectors.pairing.proof);
  });

  test("opens every envelope Rust sealed, in each direction", async () => {
    const cases = [
      [DIR_CLIENT_TO_SERVER, vectors.session.client_to_server],
      [DIR_SERVER_TO_CLIENT, vectors.session.server_to_client],
      [DIR_SERVER_TO_REPLY, vectors.session.server_to_reply],
    ];
    for (const [direction, entries] of cases) {
      for (const entry of entries) {
        expect(await session.open(direction, entry.seq, entry.envelope)).toBe(entry.plaintext);
      }
    }
  });

  test("seals the bytes Rust sealed, so Rust accepts them", async () => {
    for (const [direction, entries] of [
      [DIR_CLIENT_TO_SERVER, vectors.session.client_to_server],
      [DIR_SERVER_TO_CLIENT, vectors.session.server_to_client],
    ]) {
      for (const entry of entries) {
        expect(await session.seal(direction, entry.seq, entry.plaintext)).toEqual(entry.envelope);
      }
    }
  });

  test("the rotation hands back the raw key", async () => {
    const fresh = await session.openRaw(DIR_SERVER_TO_REPLY, 0, vectors.session.rotation.envelope);
    expect(b64(fresh)).toBe(vectors.session.rotation.key);
  });

  test("a wrong sequence, direction, or tampered body refuses", async () => {
    const entry = vectors.session.server_to_client[0];
    await expect(session.open(DIR_SERVER_TO_CLIENT, entry.seq + 1, entry.envelope)).rejects.toThrow();
    await expect(session.open(DIR_SERVER_TO_REPLY, entry.seq, entry.envelope)).rejects.toThrow();
    await expect(session.open(DIR_CLIENT_TO_SERVER, entry.seq, entry.envelope)).rejects.toThrow();
    const tampered = { ...entry.envelope, ct: `${entry.envelope.ct.slice(0, -2)}AA` };
    await expect(session.open(DIR_SERVER_TO_CLIENT, entry.seq, tampered)).rejects.toThrow();
    await expect(session.open(DIR_SERVER_TO_CLIENT, entry.seq, { v: 2, seq: entry.seq, ct: entry.envelope.ct })).rejects.toThrow();
  });

  test("base64url round-trips every byte and rejects other alphabets", () => {
    const bytes = new Uint8Array(256);
    for (let i = 0; i < 256; i += 1) bytes[i] = i;
    expect(unb64(b64(bytes))).toEqual(bytes);
    expect(b64(new Uint8Array([0xfb, 0xff]))).toBe("-_8");
    expect(() => unb64("a+b/")).toThrow();
    expect(unb64("AA")).toEqual(new Uint8Array([0]));
    expect(b64(unb64(vectors.pairing.key))).toBe(vectors.pairing.key);
  });

  test("the key is read from the url fragment only when it is a key", () => {
    expect(pairingKeyFromFragment(`#k=${vectors.pairing.key}`)).toEqual(key);
    expect(pairingKeyFromFragment(`#x=1&k=${vectors.pairing.key}&y=2`)).toEqual(key);
    expect(pairingKeyFromFragment("")).toBeNull();
    expect(pairingKeyFromFragment("#k=not%20base64")).toBeNull();
    expect(pairingKeyFromFragment(`#k=${b64(new Uint8Array(31).fill(1))}`)).toBeNull();
  });

  test("an envelope must advance the sequence by exactly one", () => {
    expect(following(0, { seq: 1 })).toBe(1);
    expect(following(41, { seq: 42 })).toBe(42);
    for (const envelope of [{ seq: 0 }, { seq: 1 }, { seq: 3 }, { seq: 41 }, {}, null, { seq: "2" }]) {
      expect(() => following(1, envelope)).toThrow();
    }
  });

  // A reply is answered by its own request: one that skips ahead means the one
  // before it was lost with a dropped connection, and must not desync the page.
  test("a reply may skip ahead but never repeat", () => {
    expect(followingReply(0, { seq: 1 })).toBe(1);
    expect(followingReply(4, { seq: 9 })).toBe(9);
    expect(followingReply(9, { seq: 10 })).toBe(10);
    for (const envelope of [{ seq: 0 }, { seq: 9 }, { seq: 4 }, {}, null, { seq: "10" }]) {
      expect(() => followingReply(9, envelope)).toThrow();
    }
  });

  // The relay numbers replies in the order it answers, which need not be the
  // order two requests were sent in: a queue keeps each reply the next expected.
  test("reply-awaiting requests run one at a time in the order asked", async () => {
    const run = oneAtATime();
    const order = [];
    let release;
    const first = run(() => {
      order.push("first:start");
      return new Promise((resolve) => {
        release = () => {
          order.push("first:end");
          resolve("first");
        };
      });
    });
    const second = run(async () => {
      order.push("second:start");
      await new Promise((resolve) => setTimeout(resolve, 5));
      order.push("second:end");
      return "second";
    });
    // The second request does not start while the first waits for its reply.
    await new Promise((resolve) => setTimeout(resolve, 20));
    expect(order).toEqual(["first:start"]);
    release();
    expect(await first).toBe("first");
    expect(await second).toBe("second");
    expect(order).toEqual(["first:start", "first:end", "second:start", "second:end"]);
    // A failed request does not hold the queue.
    const failed = run(() => Promise.reject(new Error("lost reply")));
    const after = run(() => "after");
    await expect(failed).rejects.toThrow("lost reply");
    expect(await after).toBe("after");
  });
});

test("the browser section of the fixture is what this module produces", async () => {
  const browser = vectors.browser;
  expect(browser).toBeDefined();
  const browserSession = createSession(unb64(browser.key), unb64(browser.salt), unb64(browser.sid));
  const sealed = await browserSession.seal(DIR_CLIENT_TO_SERVER, browser.seq, browser.plaintext);
  expect(sealed).toEqual(browser.envelope);
  expect(await browserSession.open(DIR_CLIENT_TO_SERVER, browser.seq, browser.envelope)).toBe(browser.plaintext);
});

// Writes the browser-made section with a fresh key, so Rust proves it opens
// what WebCrypto sealed: `RELAY_UPDATE_VECTORS=1 bun test src/relay/web`.
if (process.env.RELAY_UPDATE_VECTORS) {
  test("update the browser vectors", async () => {
    const fresh = new Uint8Array(32).fill(0x21);
    const salt = new Uint8Array(16).fill(0x43);
    const sid = new Uint8Array(16).fill(0x65);
    const seq = 7;
    const plaintext = JSON.stringify({
      type: "command",
      id: "from-browser",
      machine: "m1",
      action: { type: "approvals.answer", target: "w1:p2", answer: "no" },
    });
    // Sealed by the fallback, so the Rust side proves it opens what a phone
    // without WebCrypto sends.
    const made = createSession(fresh, salt, sid);
    const nonce = new Uint8Array(12);
    nonce[3] = DIR_CLIENT_TO_SERVER;
    new DataView(nonce.buffer).setBigUint64(4, BigInt(seq));
    const prefix = new TextEncoder().encode("orbix-relay/v1");
    const aad = new Uint8Array(prefix.length + sid.length + 1);
    aad.set(prefix, 0);
    aad.set(sid, prefix.length);
    aad[aad.length - 1] = DIR_CLIENT_TO_SERVER;
    const derived = fallback().hkdfSha256(fresh, salt, new TextEncoder().encode("orbix relay session v1"), 32);
    const envelope = {
      v: RELAY_PROTOCOL,
      seq,
      ct: b64(fallback().aesGcmSeal(derived, nonce, aad, new TextEncoder().encode(plaintext))),
    };
    expect(await made.open(DIR_CLIENT_TO_SERVER, seq, envelope)).toBe(plaintext);
    const updated = {
      ...vectors,
      browser: { key: b64(fresh), salt: b64(salt), sid: b64(sid), seq, plaintext, envelope },
    };
    writeFileSync(FIXTURE, `${JSON.stringify(updated, null, 2)}\n`);
  });
}
