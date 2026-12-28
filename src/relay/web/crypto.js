// The relay's construction in the browser, through WebCrypto, byte for byte
// what src/relay/crypto.rs does: a device key, HKDF-SHA-256 per session,
// HMAC-SHA-256 proofs, and AES-256-GCM envelopes whose nonce is the direction
// and a sequence number. tests/fixtures/relay/vectors.json pins both sides.
//
// WebCrypto exists only in a secure context (https:, or http://localhost); the
// page says so when `crypto.subtle` is missing instead of guessing.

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

async function hmac(keyBytes, text) {
  const key = await crypto.subtle.importKey("raw", keyBytes, { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
  return new Uint8Array(await crypto.subtle.sign("HMAC", key, text));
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
  const material = await crypto.subtle.importKey("raw", keyBytes, "HKDF", false, ["deriveBits"]);
  const bits = await crypto.subtle.deriveBits({ name: "HKDF", hash: "SHA-256", salt, info: HKDF_INFO }, material, 256);
  return new Uint8Array(bits);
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
  const aesKey = async (usages) => {
    await ready;
    return crypto.subtle.importKey("raw", key, { name: "AES-GCM" }, false, usages);
  };
  // Opens an envelope to its raw bytes: the rotation that hands a new
  // device its key carries 32 bytes, not text.
  async function openRaw(direction, seq, envelope) {
    if (!envelope || envelope.v !== RELAY_PROTOCOL || envelope.seq !== seq) throw new Error("malformed envelope");
    const aes = await aesKey(["decrypt"]);
    return new Uint8Array(
      await crypto.subtle.decrypt(
        { name: "AES-GCM", iv: nonce(direction, seq), additionalData: aad(sidBytes, direction), tagLength: 128 },
        aes,
        unb64(envelope.ct),
      ),
    );
  }
  return {
    sid: b64(sidBytes),
    openRaw,
    async seal(direction, seq, plaintext) {
      const aes = await aesKey(["encrypt"]);
      const sealed = await crypto.subtle.encrypt(
        { name: "AES-GCM", iv: nonce(direction, seq), additionalData: aad(sidBytes, direction), tagLength: 128 },
        aes,
        ENCODER.encode(plaintext),
      );
      return { v: RELAY_PROTOCOL, seq, ct: b64(new Uint8Array(sealed)) };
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

  // Opens the next envelope of one server channel; one that does not advance
  // is a replay. The stream and the replies count separately.
  async function openOn(seqName, direction, envelope) {
    const seq = following(state[seqName], envelope);
    const plaintext = await state.session.open(direction, seq, envelope);
    state[seqName] = seq;
    return JSON.parse(plaintext);
  }

  const openStream = (envelope) => openOn("streamSeq", DIR_SERVER_TO_CLIENT, envelope);
  const openReply = (envelope) => openOn("replySeq", DIR_SERVER_TO_REPLY, envelope);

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
  return typeof crypto !== "undefined" && crypto.subtle !== undefined;
}
