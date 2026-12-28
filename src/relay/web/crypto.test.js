// The browser crypto module against the vectors Rust derives
// (tests/fixtures/relay/vectors.json): what Rust sealed, the browser opens;
// what the browser seals, Rust opens — pinned in the fixture's `browser`
// section, which this file writes when RELAY_UPDATE_VECTORS is set.
import { describe, expect, test } from "bun:test";
import { readFileSync, writeFileSync } from "node:fs";
import * as file from "node:url";

import {
  DIR_CLIENT_TO_SERVER,
  DIR_SERVER_TO_CLIENT,
  DIR_SERVER_TO_REPLY,
  b64,
  createSession,
  following,
  pairingKeyFromFragment,
  pairingToken,
  proof,
  unb64,
} from "./crypto.js";

const FIXTURE = file.fileURLToPath(new URL("../../../tests/fixtures/relay/vectors.json", import.meta.url));
const vectors = JSON.parse(readFileSync(FIXTURE, "utf8"));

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
    const made = createSession(fresh, salt, sid);
    const envelope = await made.seal(DIR_CLIENT_TO_SERVER, seq, plaintext);
    const updated = {
      ...vectors,
      browser: { key: b64(fresh), salt: b64(salt), sid: b64(sid), seq, plaintext, envelope },
    };
    writeFileSync(FIXTURE, `${JSON.stringify(updated, null, 2)}\n`);
  });
}
