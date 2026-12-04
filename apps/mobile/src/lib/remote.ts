import * as SecureStore from "expo-secure-store";
import { xchacha20poly1305 } from "@noble/ciphers/chacha";
import { base64ToBytes, newChallenge, verifyHostProof } from "./hostProof";

const CONNECTION_KEY = "chel.remote-connection.v1";

/** Where the PC posts its current tunnel address, encrypted (see crates/remote-server/src/tunnel.rs). */
export interface Board { topic: string; key: string }

export interface HostPairingPayload {
  version: number;
  endpoints: string[];
  pairing_code: string;
  expires_at: string;
  board?: Board | null;
}

export interface RemoteConnection {
  endpoint: string;
  device_id: string;
  device_token: string;
  paired_at: string;
  board?: Board;
  /** This phone's secret with the PC, to check a new address before sending the token. */
  host_key?: string;
}

/** Only accept the PC's Cloudflare tunnel (HTTPS) or a Tailscale address. */
function validateHostEndpoint(value: string): string {
  let url: URL;
  try { url = new URL(value); }
  catch { throw new Error("Endpoint do QR inválido."); }

  if (!["http:", "https:"].includes(url.protocol) || url.username || url.password ||
      (url.pathname !== "/" && url.pathname !== "") || url.search || url.hash) {
    throw new Error("O QR contém um endpoint não permitido.");
  }

  const host = url.hostname.replace(/^\[|\]$/g, "").toLowerCase();
  const octets = host.split(".").map((part) => /^\d{1,3}$/.test(part) ? Number(part) : NaN);
  const isIpv4 = octets.length === 4 && octets.every((part) => Number.isInteger(part) && part >= 0 && part <= 255);
  // Cloudflare quick tunnel (encrypted HTTPS) or Tailscale (100.64.0.0/10).
  const isTunnel = url.protocol === "https:" && /^[a-z0-9-]+\.trycloudflare\.com$/.test(host);
  const isTailscale = url.protocol === "http:" && isIpv4 && octets[0] === 100 && octets[1] >= 64 && octets[1] <= 127;
  if (!isTunnel && !isTailscale) {
    throw new Error("Esse código não aponta para o seu PC. Gere um código novo no Chel do computador.");
  }
  return url.origin;
}

export async function pairWithHost(
  scannedPayload: string,
  deviceName: string,
): Promise<RemoteConnection> {
  const pairing = JSON.parse(scannedPayload) as HostPairingPayload;
  if (![1, 2].includes(pairing.version) || !Array.isArray(pairing.endpoints) || pairing.endpoints.length === 0 || !pairing.pairing_code) {
    throw new Error("QR de pareamento inválido ou incompatível.");
  }
  const expiresAt = Date.parse(pairing.expires_at);
  if (!Number.isFinite(expiresAt)) throw new Error("O QR não informa uma expiração válida.");
  if (expiresAt <= Date.now()) {
    throw new Error("O QR de pareamento expirou. Gere outro no Desktop.");
  }

  const endpoints = [...new Set(pairing.endpoints.map(validateHostEndpoint))];
  const failures: string[] = [];
  for (const endpoint of endpoints) {
    const controller = new AbortController();
    const timeout = setTimeout(() => controller.abort(), 15_000);
    try {
      const response = await fetch(`${endpoint}/api/v1/pair`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ pairing_code: pairing.pairing_code, device_name: deviceName }),
        signal: controller.signal,
      });
      const body = await response.json();
      if (!response.ok) throw new Error(body?.error?.message ?? `HTTP ${response.status}`);
      const connection: RemoteConnection = {
        endpoint,
        device_id: body.device_id,
        device_token: body.device_token,
        paired_at: new Date().toISOString(),
        board: validBoard(pairing.board) ?? undefined,
        host_key: typeof body.host_key === "string" ? body.host_key : undefined,
      };
      await SecureStore.setItemAsync(CONNECTION_KEY, JSON.stringify(connection));
      return connection;
    } catch (error) {
      failures.push(`${endpoint}: ${error instanceof Error ? error.message : String(error)}`);
    } finally {
      clearTimeout(timeout);
    }
  }
  throw new Error(`Não foi possível parear com nenhum endereço anunciado. ${failures.join(" | ")}`);
}

export async function loadRemoteConnection(): Promise<RemoteConnection | null> {
  const value = await SecureStore.getItemAsync(CONNECTION_KEY);
  if (!value) return null;
  try {
    const connection = JSON.parse(value) as RemoteConnection;
    connection.endpoint = validateHostEndpoint(connection.endpoint);
    if (!connection.device_token || !connection.device_id) throw new Error("invalid connection");
    return connection;
  }
  catch {
    await SecureStore.deleteItemAsync(CONNECTION_KEY);
    return null;
  }
}

export async function forgetRemoteConnection(): Promise<void> {
  await SecureStore.deleteItemAsync(CONNECTION_KEY);
}

function validBoard(board: Board | null | undefined): Board | null {
  if (!board || !/^chel-[0-9a-f]{32}$/.test(board.topic) || base64ToBytes(board.key).length !== 32) return null;
  return { topic: board.topic, key: board.key };
}

/** Decrypts a board message: base64(24-byte nonce || XChaCha20-Poly1305 ciphertext) → the tunnel URL. */
export function openBoardMessage(message: string, key: string): string | null {
  try {
    const raw = base64ToBytes(message);
    if (raw.length < 40) return null;
    const plain = xchacha20poly1305(base64ToBytes(key), raw.slice(0, 24)).decrypt(raw.slice(24));
    const json = JSON.parse(String.fromCharCode(...plain)) as { url?: string };
    return json.url ? validateHostEndpoint(json.url) : null;
  } catch { return null; }
}

/**
 * Asks the server at `endpoint` to prove it is this phone's PC. Sends no token: anyone can post
 * an address to the board (the board key travels in the QR), so the token only goes to an
 * address that answers with a proof made with this phone's own host key.
 */
async function isMyPc(connection: RemoteConnection, endpoint: string): Promise<boolean> {
  if (!connection.host_key) return false;
  const nonce = newChallenge();
  const controller = new AbortController();
  const timeout = setTimeout(() => controller.abort(), 10_000);
  try {
    const response = await fetch(`${endpoint}/api/v1/host-proof`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ device_id: connection.device_id, endpoint, nonce }),
      signal: controller.signal,
    });
    if (!response.ok) return false;
    const body = await response.json() as { proof?: unknown };
    return typeof body.proof === "string" && verifyHostProof(connection.host_key, connection.device_id, endpoint, nonce, body.proof);
  } catch { return false; } finally { clearTimeout(timeout); }
}

class RepairNeededError extends Error {}

/** Reads the PC's latest address from the board; saves and returns it once the PC proves it is there. */
async function refreshEndpoint(connection: RemoteConnection): Promise<RemoteConnection | null> {
  if (!connection.board) return null;
  // Pairings from before host keys cannot check a new address: following it blindly could hand
  // the token to someone else, so ask for a new pairing instead.
  if (!connection.host_key) throw new RepairNeededError("O endereço do computador mudou. Pareie de novo: gere um QR no Chel do computador.");
  const controller = new AbortController();
  const timeout = setTimeout(() => controller.abort(), 10_000);
  let lines: string[];
  try {
    const response = await fetch(`https://ntfy.sh/${connection.board.topic}/json?poll=1&since=12h`, { signal: controller.signal });
    if (!response.ok) return null;
    lines = (await response.text()).split("\n").filter(Boolean);
  } catch { return null; } finally { clearTimeout(timeout); }
  const tried = new Set<string>([connection.endpoint]);
  for (const line of lines.reverse()) {
    let event: { event?: string; message?: string };
    try { event = JSON.parse(line); } catch { continue; }
    if (event.event !== "message" || !event.message) continue;
    const url = openBoardMessage(event.message, connection.board.key);
    if (!url || tried.has(url)) continue;
    tried.add(url);
    if (tried.size > 6) break; // a flood of fake addresses must not stall the app
    if (!(await isMyPc(connection, url))) continue;
    const updated = { ...connection, endpoint: url };
    await SecureStore.setItemAsync(CONNECTION_KEY, JSON.stringify(updated));
    return updated;
  }
  return null;
}

/** Pairings made before host keys: fetch this phone's key from the address it already trusts. */
let hostKeyAskedAt = 0;
async function ensureHostKey(connection: RemoteConnection): Promise<void> {
  if (connection.host_key || Date.now() - hostKeyAskedAt < 5 * 60_000) return;
  hostKeyAskedAt = Date.now();
  try {
    const body = await fetchFrom<{ host_key?: unknown }>(connection, "/api/v1/host-key", { method: "POST" });
    if (typeof body?.host_key !== "string" || base64ToBytes(body.host_key).length !== 32) return;
    const current = await loadRemoteConnection();
    if (!current || current.device_id !== connection.device_id || current.endpoint !== connection.endpoint) return;
    await SecureStore.setItemAsync(CONNECTION_KEY, JSON.stringify({ ...current, host_key: body.host_key }));
  } catch { /* older PC version or offline: try again on the next request */ }
}

/** Cloudflare answers 502/530 when the PC's old tunnel is gone. */
const TUNNEL_GONE = [502, 503, 504, 530];

export async function remoteFetch<T>(path: string, init: RequestInit = {}): Promise<T> {
  const connection = await loadRemoteConnection();
  if (!connection) throw new Error("Nenhum computador pareado.");
  try {
    const result = await fetchFrom<T>(connection, path, init);
    await ensureHostKey(connection);
    return result;
  } catch (error) {
    // The PC may have a new tunnel address: look it up on the board and try once more.
    const gone = error instanceof RemoteHttpError ? TUNNEL_GONE.includes(error.status) : !init.signal?.aborted;
    let updated: RemoteConnection | null = null;
    try { updated = gone ? await refreshEndpoint(connection) : null; }
    catch (repair) { if (repair instanceof RepairNeededError) throw new Error(repair.message); throw repair; }
    if (!updated) throw error instanceof RemoteHttpError ? new Error(error.message) : error;
    return fetchFrom<T>(updated, path, init);
  }
}

class RemoteHttpError extends Error {
  constructor(message: string, readonly status: number) { super(message); }
}

async function fetchFrom<T>(connection: RemoteConnection, path: string, init: RequestInit): Promise<T> {
  const headers = new Headers(init.headers);
  headers.set("Authorization", `Bearer ${connection.device_token}`);
  const controller = new AbortController();
  const externalSignal = init.signal;
  const abortFromCaller = () => controller.abort();
  if (externalSignal?.aborted) controller.abort();
  else externalSignal?.addEventListener("abort", abortFromCaller, { once: true });
  const timeout = setTimeout(() => controller.abort(), 12_000);
  let response: Response;
  try {
    response = await fetch(`${connection.endpoint}${path}`, { ...init, headers, signal: controller.signal });
  } finally {
    clearTimeout(timeout);
    externalSignal?.removeEventListener("abort", abortFromCaller);
  }
  if (!response.ok) {
    const body = await response.json().catch(() => null);
    throw new RemoteHttpError(body?.error?.message ?? `Falha HTTP ${response.status}`, response.status);
  }
  const text = await response.text();
  return (text ? JSON.parse(text) : undefined) as T;
}

const CROCKFORD = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/** Normalizes what the user typed: "chel 7k2q-9f4m…" → "CHEL-7K2Q-9F4M-…". */
export function formatShortCode(input: string): string {
  const body = input.toUpperCase().replace(/^CHEL/, "").replace(/[^0-9A-Z]/g, "").replace(/[IL]/g, "1").replace(/O/g, "0").slice(0, 16);
  const groups = body.match(/.{1,4}/g) ?? [];
  return groups.length ? `CHEL-${groups.join("-")}` : "";
}

/** "CHEL-XXXX-XXXX-XXXX-XXXX" carries the PC address, port and a one-time secret. */
export function decodeShortCode(code: string): { endpoint: string; secret: string } {
  const body = formatShortCode(code).replace(/^CHEL-/, "").replace(/-/g, "");
  if (body.length !== 16) throw new Error("O código tem 16 letras/números depois de CHEL-.");
  let bits = 0; let value = 0; const bytes: number[] = [];
  for (const ch of body) {
    const v = CROCKFORD.indexOf(ch);
    if (v < 0) throw new Error("Código inválido.");
    value = (value << 5) | v; bits += 5;
    if (bits >= 8) { bits -= 8; bytes.push((value >> bits) & 0xff); value &= (1 << bits) - 1; }
  }
  if (bytes.length < 10) throw new Error("Código incompleto.");
  const [a, b, c, d, p1, p2, ...secret] = bytes;
  const endpoint = validateHostEndpoint(`http://${a}.${b}.${c}.${d}:${(p1 << 8) | p2}`);
  return { endpoint, secret: secret.slice(0, 4).map((x) => x.toString(16).padStart(2, "0")).join("") };
}

/** Pairs using the short code typed by the user. */
export async function pairWithCode(code: string, deviceName: string): Promise<RemoteConnection> {
  const { endpoint, secret } = decodeShortCode(code);
  const controller = new AbortController();
  const timeout = setTimeout(() => controller.abort(), 6_000);
  try {
    const response = await fetch(`${endpoint}/api/v1/pair`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ pairing_code: secret, device_name: deviceName }),
      signal: controller.signal,
    });
    const body = await response.json().catch(() => null);
    if (!response.ok) throw new Error(body?.error?.message ?? `Erro ${response.status}`);
    const connection: RemoteConnection = { endpoint, device_id: body.device_id, device_token: body.device_token, paired_at: new Date().toISOString(), host_key: typeof body.host_key === "string" ? body.host_key : undefined };
    await SecureStore.setItemAsync(CONNECTION_KEY, JSON.stringify(connection));
    return connection;
  } catch (error) {
    if (error instanceof Error && error.name === "AbortError") throw new Error("O computador não respondeu. Confira se o Tailscale está ligado no celular e no PC, e se o Chel está aberto.");
    throw error;
  } finally { clearTimeout(timeout); }
}
