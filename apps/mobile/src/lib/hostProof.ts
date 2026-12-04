import { xchacha20poly1305 } from "@noble/ciphers/chacha";

/**
 * Checks that an address really is the paired PC before the phone sends it the device token.
 * At pairing the PC gives this phone its own secret (host_key). When the board points to a new
 * address, the phone sends a random challenge there (no token) and the PC answers with a proof
 * that covers this phone, that address and the challenge (see host_proof in
 * crates/remote-server/src/lib.rs). Someone who only saw the QR (board key), or a revoked phone,
 * does not have this phone's secret, and a proof the real PC made for its own address does not
 * match any other address.
 */

const B64 = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

export function base64ToBytes(text: string): Uint8Array {
  const clean = (text ?? "").replace(/[^A-Za-z0-9+/]/g, "");
  const out: number[] = []; let bits = 0; let value = 0;
  for (const ch of clean) {
    value = (value << 6) | B64.indexOf(ch); bits += 6;
    if (bits >= 8) { bits -= 8; out.push((value >> bits) & 0xff); }
  }
  return Uint8Array.from(out);
}

function utf8(text: string): Uint8Array {
  const bytes: number[] = [];
  for (const ch of text) {
    const c = ch.codePointAt(0)!;
    if (c < 0x80) bytes.push(c);
    else if (c < 0x800) bytes.push(0xc0 | (c >> 6), 0x80 | (c & 63));
    else if (c < 0x10000) bytes.push(0xe0 | (c >> 12), 0x80 | ((c >> 6) & 63), 0x80 | (c & 63));
    else bytes.push(0xf0 | (c >> 18), 0x80 | ((c >> 12) & 63), 0x80 | ((c >> 6) & 63), 0x80 | (c & 63));
  }
  return Uint8Array.from(bytes);
}

/** Must match host_proof_binding on the PC. `endpoint` is an origin without the trailing slash. */
export function hostProofBinding(deviceId: string, endpoint: string, nonce: string): string {
  return `chel-host-proof-v1\n${deviceId}\n${endpoint.trim().replace(/\/+$/, "").toLowerCase()}\n${nonce}`;
}

/** proof = base64(24-byte nonce || 16-byte tag) of XChaCha20-Poly1305 over "" with the binding as AAD. */
export function verifyHostProof(hostKey: string, deviceId: string, endpoint: string, nonce: string, proof: string): boolean {
  try {
    const key = base64ToBytes(hostKey);
    const raw = base64ToBytes(proof);
    if (key.length !== 32 || raw.length !== 40) return false;
    const plain = xchacha20poly1305(key, raw.slice(0, 24), utf8(hostProofBinding(deviceId, endpoint, nonce))).decrypt(raw.slice(24));
    return plain.length === 0;
  } catch { return false; }
}

/** 32 hex chars. Uses the platform's secure random when present (the address binding is what stops relays). */
export function newChallenge(): string {
  const bytes = new Uint8Array(16);
  const cryptoApi = (globalThis as { crypto?: { getRandomValues?: (b: Uint8Array) => Uint8Array } }).crypto;
  if (cryptoApi?.getRandomValues) cryptoApi.getRandomValues(bytes);
  else for (let i = 0; i < bytes.length; i++) bytes[i] = Math.floor(Math.random() * 256) ^ (Date.now() >> (i % 8)) & 0xff;
  return Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
}
