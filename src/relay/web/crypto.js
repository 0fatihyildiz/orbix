// The relay's construction in the browser, byte for byte what
// src/relay/crypto.rs does: a device key, HKDF-SHA-256 per session, HMAC-SHA-256
// proofs, and AES-256-GCM envelopes whose nonce is the direction and a
// sequence number. tests/fixtures/relay/vectors.json pins both sides.
//
// WebCrypto is the primary path, but browsers expose it only on a secure
// context (https:, or http://localhost). A phone opening the relay over plain
// LAN HTTP falls back to fallback.js, a dependency-free implementation of the
// same four primitives, so the page works there too; `webCryptoAvailable()`
// lets the page say which one it is using.

export const DIR_CLIENT_TO_SERVER = 1;
export const DIR_SERVER_TO_CLIENT = 2;
export const DIR_SERVER_TO_REPLY = 3;
export const RELAY_PROTOCOL = 1;

const ENCODER = new TextEncoder();
const DECODER = new TextDecoder();
const HKDF_INFO = ENCODER.encode("orbix relay session v1");
const PAIRING_TOKEN_INFO = ENCODER.encode("orbix relay pairing token");
const AAD_PREFIX = ENCODER.encode("orbix-relay/v1");

// base64url without padding.
export function b64(bytes) {
  let binary = "";
  for (const byte of bytes) binary += String.fromCharCode(byte);
  return btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

export function unb64(text) {
  if (!/^[A-Za-z0-9_-]*$/.test(text)) throw new Error("not base64url");
  const base64 = text.replace(/-/g, "+").replace(/_/g, "/") + "=".repeat((4 - (text.length % 4)) % 4);
  const binary = atob(base64);
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i += 1) bytes[i] = binary.charCodeAt(i);
  return bytes;
}

export function randomBytes(length) {
  const bytes = new Uint8Array(length);
  crypto.getRandomValues(bytes);
  return bytes;
}

// `globalThis.orbixRelayFallback` is set by fallback.js, which the page loads
// first; a module that imports this file alone loads that one too.
function fallback(name) {
  const impl = globalThis.orbixRelayFallback;
  if (!impl || !impl.available) throw new Error("no cryptography available on this page");
  return impl[name];
}

async function hmac(keyBytes, text) {
  if (webCryptoAvailable()) {
    const key = await crypto.subtle.importKey("raw", keyBytes, { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
    return new Uint8Array(await crypto.subtle.sign("HMAC", key, text));
  }
  return fallback("hmacSha256")(keyBytes, text);
}

// What `Authorization` carries to start pairing: a one-way function of the key.
export async function pairingToken(keyBytes) {
  return b64((await hmac(keyBytes, PAIRING_TOKEN_INFO)).slice(0, 16));
}

// The answer to the relay's nonce.
export async function proof(keyBytes, nonce) {
  return b64(await hmac(keyBytes, nonce));
}

// HKDF-SHA-256(ikm = key, salt, info = "orbix relay session v1"), 32 bytes.
export async function sessionKey(keyBytes, salt) {
  if (webCryptoAvailable()) {
    const material = await crypto.subtle.importKey("raw", keyBytes, "HKDF", false, ["deriveBits"]);
    const bits = await crypto.subtle.deriveBits({ name: "HKDF", hash: "SHA-256", salt, info: HKDF_INFO }, material, 256);
    return new Uint8Array(bits);
  }
  return fallback("hkdfSha256")(keyBytes, salt, HKDF_INFO, 32);
}

function nonce(direction, seq) {
  const bytes = new Uint8Array(12);
  bytes[3] = direction;
  new DataView(bytes.buffer).setBigUint64(4, BigInt(seq));
  return bytes;
}

function aad(sid, direction) {
  const bytes = new Uint8Array(AAD_PREFIX.length + sid.length + 1);
  bytes.set(AAD_PREFIX, 0);
  bytes.set(sid, AAD_PREFIX.length);
  bytes[bytes.length - 1] = direction;
  return bytes;
}

// The symmetric state of one paired session.
export function createSession(keyBytes, salt, sidBytes) {
  let key = null;
  const ready = sessionKey(keyBytes, salt).then((derived) => {
    key = derived;
  });
  const iv = (direction, seq) => ({ name: "AES-GCM", iv: nonce(direction, seq), additionalData: aad(sidBytes, direction), tagLength: 128 });
  const aesKey = async (usages) => {
    await ready;
    return crypto.subtle.importKey("raw", key, { name: "AES-GCM" }, false, usages);
  };
  const rawKey = async () => {
    await ready;
    return key;
  };
  // Opens an envelope to its raw bytes: the rotation that hands a new
  // device its key carries 32 bytes, not text.
  async function openRaw(direction, seq, envelope) {
    if (!envelope || envelope.v !== RELAY_PROTOCOL || envelope.seq !== seq) throw new Error("malformed envelope");
    const sealed = unb64(envelope.ct);
    if (webCryptoAvailable()) {
      const aes = await aesKey(["decrypt"]);
      return new Uint8Array(await crypto.subtle.decrypt(iv(direction, seq), aes, sealed));
    }
    return fallback("aesGcmOpen")(await rawKey(), nonce(direction, seq), aad(sidBytes, direction), sealed);
  }
  return {
    sid: b64(sidBytes),
    openRaw,
    async seal(direction, seq, plaintext) {
      const bytes = ENCODER.encode(plaintext);
      let sealed;
      if (webCryptoAvailable()) {
        const aes = await aesKey(["encrypt"]);
        sealed = new Uint8Array(await crypto.subtle.encrypt(iv(direction, seq), aes, bytes));
      } else {
        sealed = fallback("aesGcmSeal")(await rawKey(), nonce(direction, seq), aad(sidBytes, direction), bytes);
      }
      return { v: RELAY_PROTOCOL, seq, ct: b64(sealed) };
    },
    async open(direction, seq, envelope) {
      return DECODER.decode(await openRaw(direction, seq, envelope));
    },
  };
}

function fragmentParams(hash) {
  const params = new Map();
  for (const pair of hash.replace(/^#/, "").split("&")) {
    const [key, value = ""] = pair.split("=");
    if (key) params.set(key, decodeURIComponent(value));
  }
  return params;
}

// The pairing key of a URL fragment `#k=<base64url>`, when it carries a
// valid one; anything else is no key.
export function pairingKeyFromFragment(hash) {
  const key = fragmentParams(hash).get("k");
  if (!key) return null;
  try {
    const bytes = unb64(key);
    return bytes.length === 32 ? bytes : null;
  } catch {
    return null;
  }
}

// The sequence an envelope must carry to follow `last`: exactly one more,
// so a replayed or skipped envelope is refused before it is decrypted.
export function following(last, envelope) {
  const seq = envelope && typeof envelope.seq === "number" ? envelope.seq : 0;
  if (seq !== last + 1) throw new Error(`envelope ${seq} does not follow ${last}`);
  return seq;
}

// The sequence a reply must carry: ahead of the last one, by any distance. A
// reply is answered by its own request and never carries an event, so one that
// skips ahead only means the reply before it was lost on the way (a connection
// that dropped after the relay sealed it); the counter moves to it. One at or
// below the last is a replay and is refused before it is decrypted.
export function followingReply(last, envelope) {
  const seq = envelope && typeof envelope.seq === "number" ? envelope.seq : 0;
  if (seq <= last) throw new Error(`reply ${seq} does not follow ${last}`);
  return seq;
}

// Runs reply-awaiting requests one at a time, in the order the page asks for
// them. The relay numbers its replies in the order it answers, which need not
// be the order two requests arrived in; a queue keeps each reply the next one
// the page expects. A failed request does not hold the queue.
export function oneAtATime() {
  let tail = Promise.resolve();
  return (task) => {
    const run = tail.then(task, task);
    tail = run.catch(() => {});
    return run;
  };
}

// A client that has paired: it sends envelopes that advance, refuses any
// that do not, and pairs again with the same key when asked.
export function createClient() {
  const state = { bearer: null, session: null, c2sSeq: 0, streamSeq: 0, replySeq: 0 };

  async function pair(url, keyBytes, kind, label) {
    const token = await pairingToken(keyBytes);
    const headers = { Authorization: `Bearer ${token}` };
    const challenge = await fetchJson(`${url}/api/pair`, { headers });
    const answer = await fetchJson(`${url}/api/pair`, {
      method: "POST",
      headers,
      body: JSON.stringify({ proof: await proof(keyBytes, unb64(challenge.nonce)), kind, label }),
    });
    const session = createSession(keyBytes, unb64(challenge.salt), unb64(challenge.sid));
    // A first pairing hands back a fresh key inside message zero; from then
    // on this device is known by it and the invitation's key is dead.
    const rotated = answer.rotate ? await session.openRaw(DIR_SERVER_TO_REPLY, 0, answer.rotate) : null;
    state.streamSeq = 0;
    // The rotation was reply number zero; replies count on from one.
    state.replySeq = 0;
    state.bearer = answer.session;
    state.session = session;
    state.c2sSeq = 0;
    state.s2cSeq = 0;
    return { session: answer.session, sid: answer.sid, device: answer.device, rotated };
  }

  function headers() {
    if (!state.bearer) throw new Error("not paired");
    return { Authorization: `Bearer ${state.bearer}`, "Content-Type": "application/json" };
  }

  /// Seals the next client envelope; every call advances the counter.
  async function seal(plaintext) {
    state.c2sSeq += 1;
    return state.session.seal(DIR_CLIENT_TO_SERVER, state.c2sSeq, plaintext);
  }

  // Opens the next envelope of one server channel. The stream must advance by
  // exactly one, so a skipped event is noticed; a reply may skip ahead, since a
  // reply is answered by its own request and a lost one is just that request's
  // failure. The stream and the replies count separately.
  async function openOn(seqName, direction, envelope, follows = following) {
    const seq = follows(state[seqName], envelope);
    const plaintext = await state.session.open(direction, seq, envelope);
    state[seqName] = seq;
    return JSON.parse(plaintext);
  }

  const openStream = (envelope) => openOn("streamSeq", DIR_SERVER_TO_CLIENT, envelope);
  const openReply = (envelope) => openOn("replySeq", DIR_SERVER_TO_REPLY, envelope, followingReply);

  return {
    pair,
    seal,
    openStream,
    openReply,
    headers,
    get bearer() {
      return state.bearer;
    },
    get paired() {
      return Boolean(state.bearer);
    },
  };
}

async function fetchJson(url, init) {
  const response = await fetch(url, { cache: "no-store", ...init });
  const body = await response.json().catch(() => ({}));
  if (!response.ok) {
    const error = new Error(body.message || `the relay answered ${response.status}`);
    error.code = body.error || "http";
    error.status = response.status;
    throw error;
  }
  return body;
}

export function webCryptoAvailable() {
  return typeof crypto !== "undefined" && crypto.subtle !== undefined && crypto.subtle !== null;
}
