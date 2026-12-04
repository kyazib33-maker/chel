// Run: node --test apps/mobile/src/lib/hostProof.test.mjs  (Node 23.6+ reads the .ts directly)
import { test } from "node:test";
import assert from "node:assert/strict";
import { hostProofBinding, newChallenge, verifyHostProof } from "./hostProof.ts";

// Same vector as host_proof_known_vector in crates/remote-server/src/lib.rs.
const KEY = Buffer.alloc(32, 7).toString("base64");
const PROOF = "CQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJgYEYfFeLFOVADJSzf2nA4g==";
const NONCE = "00112233445566778899aabbccddeeff";
const URL = "https://a-b.trycloudflare.com";

test("binding matches the PC", () => {
  assert.equal(hostProofBinding("dev-1", URL + "/", NONCE), `chel-host-proof-v1\ndev-1\n${URL}\n${NONCE}`);
});

test("accepts the PC's proof", () => {
  assert.equal(verifyHostProof(KEY, "dev-1", URL, NONCE, PROOF), true);
});

test("rejects a proof for another address, device, challenge or key", () => {
  assert.equal(verifyHostProof(KEY, "dev-1", "https://evil.trycloudflare.com", NONCE, PROOF), false);
  assert.equal(verifyHostProof(KEY, "dev-2", URL, NONCE, PROOF), false);
  assert.equal(verifyHostProof(KEY, "dev-1", URL, NONCE.replace("0", "f"), PROOF), false);
  assert.equal(verifyHostProof(Buffer.alloc(32, 8).toString("base64"), "dev-1", URL, NONCE, PROOF), false);
  assert.equal(verifyHostProof(KEY, "dev-1", URL, NONCE, "not base64!"), false);
});

test("challenges are 32 hex chars and differ", () => {
  const a = newChallenge(), b = newChallenge();
  assert.match(a, /^[0-9a-f]{32}$/);
  assert.notEqual(a, b);
});
