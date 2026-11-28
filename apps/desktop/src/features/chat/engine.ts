import type { ModelCatalog, ProviderId, ProviderQuota, RouteRecommendation, TaskEvent } from "../../lib/tauri";

export type Quality = "economy" | "balanced" | "maximum";
export type Attempt = { provider: ProviderId; agent?: string; taskId: string; sessionId?: string; model?: string | null; modelName?: string };
export type Turn = { id: string; prompt: string; route: RouteRecommendation | null; attempts: Attempt[]; error: string | null; notes: string[]; at: number; answer?: string; steps?: string[]; cwd?: string; denials?: Denial[]; retried?: boolean };
export type Chat = { id: string; title: string; turns: Turn[]; folder: string; quality: Quality; updatedAt: number; pinned?: boolean; auto?: boolean; grants?: { dirs: string[]; tools: string[] } };
/** Something the AI tried to do and was blocked from, waiting for the user's OK. */
export type Denial = { tool: string; target: string; dir: string | null };
export type Subagent = { id: string; taskId: string; description: string; kind: string; done: boolean };

export const names: Record<ProviderId, string> = { claude_code: "Claude", codex: "Codex", antigravity: "Antigravity", acp: "Agente ACP" };
export const qualityLabel: Record<Quality, string> = { economy: "Econômico", balanced: "Equilibrado", maximum: "Caprichado" };
export const finished = ["succeeded", "failed", "cancelled", "quota_exceeded"];
export const validEffort: Record<ProviderId, string[]> = { claude_code: ["low", "medium", "high", "max"], codex: ["low", "medium", "high", "xhigh"], antigravity: ["low", "medium", "high", "xhigh", "max"], acp: [] };

function json(line: string): Record<string, any> | null {
  const t = line.trim();
  if (!t.startsWith("{")) return null;
  try { return JSON.parse(t); } catch { return null; }
}

/** Human-readable failure reason in CLI output (quota, login…). */
function failureText(line: string): string | null {
  const d = json(line);
  if (d) return d.event === "result" && d.result?.error ? d.result.error : d.type === "result" && d.is_error ? (d.result ?? null) : null;
  const t = line.trim();
  return /quota|limit|rate|unauthori|login|not logged/i.test(t) && !t.startsWith("AGY_ERROR") ? t.replace(/^error:\s*/i, "") : null;
}

/** "claude-sonnet-5-5" → "Sonnet 5.5", "claude-opus-4-6-thinking" → "Opus 4.6". */
export function prettyModel(id: string): string {
  const m = id.match(/^claude-([a-z]+)-(\d+)-(\d+)/);
  if (m) return `${m[1][0].toUpperCase()}${m[1].slice(1)} ${m[2]}.${m[3]}`;
  if (/^(fable|opus|sonnet|haiku)$/.test(id)) return id[0].toUpperCase() + id.slice(1);
  return id;
}

/** Everything the chat needs from the raw CLI output of all tasks. */
export function readStreams(events: TaskEvent[]) {
  const replies = new Map<string, string[]>();
  const failures = new Map<string, string>();
  const sessions = new Map<string, string>();
  const models = new Map<string, string>();
  const subagents = new Map<string, Subagent>();
  const finals = new Map<string, string>();
  const denials = new Map<string, Denial[]>();
  const lastErr = new Map<string, string>();
  for (const event of events) {
    if (event.payload.type !== "output") continue;
    const line = event.payload.data.line;
    const d = json(line);
    if (d) {
      if (d.type === "system" && d.subtype === "init") {
        if (d.session_id) sessions.set(event.task_id, d.session_id);
        if (typeof d.model === "string") models.set(event.task_id, d.model);
        continue;
      }
      if (d.type === "thread.started" && d.thread_id) { sessions.set(event.task_id, d.thread_id); continue; }
      if (d.event === "init" && d.conversation_id) { sessions.set(event.task_id, d.conversation_id); continue; }
      // Final answer + anything the AI was not allowed to do.
      if (d.type === "result") {
        if (!d.is_error && typeof d.result === "string" && d.result.trim()) finals.set(event.task_id, d.result);
        if (Array.isArray(d.permission_denials) && d.permission_denials.length) denials.set(event.task_id, d.permission_denials.map(toDenial));
      }
      if (d.event === "result" && d.result?.response) finals.set(event.task_id, d.result.response);
      // Claude subagents: an Agent/Task tool call starts one; its tool_result ends it.
      const content = Array.isArray(d.message?.content) ? d.message.content : [];
      for (const c of content) {
        if (c.type === "tool_use" && (c.name === "Agent" || c.name === "Task")) {
          subagents.set(c.id, { id: c.id, taskId: event.task_id, description: c.input?.description ?? String(c.input?.prompt ?? "").slice(0, 60), kind: c.input?.subagent_type ?? "agente", done: false });
        }
        if (c.type === "tool_result" && subagents.has(c.tool_use_id)) subagents.get(c.tool_use_id)!.done = true;
      }
      // Antigravity subagents
      if (d.event === "step_update" && /subagent/i.test(JSON.stringify(d.step_update?.step_type ?? ""))) {
        const id = `${event.task_id}:${d.step_update.step_index}`;
        subagents.set(id, { id, taskId: event.task_id, description: "Subagente", kind: "subagente", done: d.step_update.state === "DONE" });
      }
    }
    const why = failureText(line);
    if (why) { failures.set(event.task_id, why); continue; }
    // Last plain stderr line: shown as the reason when the CLI just exits with a code.
    if (event.payload.data.stream === "stderr" && !d && line.trim()) lastErr.set(event.task_id, line.trim().slice(0, 200));
    if (event.payload.data.stream !== "stdout") continue;
    let piece: string | null = null;
    if (!d) piece = line.trim() || null;
    else if (d.type === "assistant" && content(d)) piece = content(d);
    else if (d.type === "item.completed" && d.item?.type === "agent_message") piece = d.item.text ?? null;
    else if (d.msg?.type === "agent_message") piece = d.msg.message ?? null;
    else if (d.event === "result" && d.result?.response) piece = d.result.response;
    if (piece) replies.set(event.task_id, [...(replies.get(event.task_id) ?? []), piece]);
  }
  for (const [id, err] of lastErr) if (!failures.has(id)) failures.set(id, err);
  return { replies, failures, sessions, models, subagents, finals, denials };
}

function toDenial(x: { tool_name?: string; tool_input?: Record<string, unknown> }): Denial {
  const input = x.tool_input ?? {};
  const path = String(input.file_path ?? input.path ?? input.notebook_path ?? "");
  const target = path || String(input.command ?? input.pattern ?? input.url ?? "");
  const dir = path ? path.replace(/[\\/][^\\/]*$/, "") || path : null;
  return { tool: x.tool_name ?? "ferramenta", target, dir };
}

/** Splits what the AI said into intermediate steps and the final answer. */
export function splitAnswer(pieces: string[], final: string | undefined): { steps: string[]; answer: string } {
  if (final) return { steps: pieces.filter((p) => p.trim() !== final.trim()), answer: final };
  if (pieces.length === 0) return { steps: [], answer: "" };
  return { steps: pieces.slice(0, -1), answer: pieces[pieces.length - 1] };
}

/** Reads the choice box the AI may end its answer with (a ```opcoes block). */
export function parseChoices(answer: string): { text: string; question: string; options: string[] } | null {
  const m = answer.match(/```opc(?:oes|ões)\s*\n([\s\S]*?)```\s*$/i);
  if (!m) return null;
  const lines = m[1].split("\n").map((l) => l.trim()).filter(Boolean);
  const options = lines.filter((l) => /^[-*•]|^\d+[.)]/.test(l)).map((l) => l.replace(/^([-*•]|\d+[.)])\s*/, ""));
  const question = lines.find((l) => !/^[-*•]|^\d+[.)]/.test(l)) ?? "";
  return options.length ? { text: answer.slice(0, m.index).trim(), question, options } : null;
}

/** Tells every AI it is talking through Chel, how permissions work and how to offer choices. */
export const CHEL_NOTE = [
  "Você está respondendo pelo Chel, um app em que o usuário conversa com você pelo PC ou pelo celular.",
  "Ele não vê o terminal nem as configurações do Claude Code, Codex ou Antigravity: nunca peça para ele mudar configurações ou permissões.",
  "Se uma ação for bloqueada por falta de permissão, diga em uma frase o que você precisa acessar; o Chel mostra ao usuário um botão \"Permitir e repetir\".",
  "Quando precisar que o usuário escolha algo, termine a resposta com um bloco exatamente neste formato, com 2 a 4 opções curtas:",
  "```opcoes\nPergunta curta?\n- Opção 1\n- Opção 2\n```",
  "Responda em português, de forma simples e direta.",
].join("\n");

const clip = (s: string, n: number) => { const t = s.replace(/\s+/g, " ").trim(); return t.length > n ? `${t.slice(0, n)}…` : t; };

/**
 * Tiny catch-up for an AI that did not take part in the latest turns (after a switch):
 * only the turns it missed, at most 2, each clipped — roughly 300 tokens at most.
 */
export function handoffNote(missed: Turn[], answerOf: (t: Turn) => string): string {
  const recent = missed.filter((t) => t.prompt.trim()).slice(-2);
  if (!recent.length) return "";
  const lines = recent.map((t) => {
    const who = t.attempts[t.attempts.length - 1]?.provider;
    const answer = clip(answerOf(t), 350);
    return `- Usuário: ${clip(t.prompt, 200)}${answer ? `\n  ${who ? names[who] : "IA"}: ${answer}` : ""}`;
  });
  return `Resumo do que veio antes nesta conversa (outra IA respondeu; os arquivos da pasta já refletem o trabalho feito):\n${lines.join("\n")}`;
}

function content(d: Record<string, any>): string | null {
  const text = (d.message?.content ?? []).filter((c: { type: string }) => c.type === "text").map((c: { text: string }) => c.text).join("");
  return text || null;
}

/**
 * Agents Chel can drive through the Agent Client Protocol bridge. Adding one is just a line here.
 * Only the installed ones are used (checked at start-up); they come after Claude, Codex and Antigravity.
 * `command` is how each CLI starts in ACP mode, per its own docs.
 */
export type AcpAgent = { id: string; name: string; command: string[] };
export const ACP_AGENTS: AcpAgent[] = [
  { id: "opencode", name: "OpenCode", command: ["opencode", "acp"] },
  { id: "gemini", name: "Gemini CLI", command: ["gemini", "--experimental-acp"] },
  { id: "qwen", name: "Qwen Code", command: ["qwen", "--experimental-acp"] },
  { id: "goose", name: "goose", command: ["goose", "acp"] },
  { id: "kimi", name: "Kimi CLI", command: ["kimi", "--acp"] },
  { id: "copilot", name: "GitHub Copilot", command: ["copilot", "--acp"] },
  { id: "auggie", name: "Auggie", command: ["auggie", "--acp"] },
];
export const acpAgent = (id: string | undefined) => ACP_AGENTS.find((a) => a.id === id);
/** Display name of whoever answered: the ACP agent's own name, or the provider's. */
export const attemptName = (a: { provider: ProviderId; agent?: string }) => (a.provider === "acp" && acpAgent(a.agent)?.name) || names[a.provider];

/** "@opencode", "@qwen"… → the ACP agent the user asked for, if any. */
export function requestedAcpAgent(prompt: string): string | null {
  const p = prompt.toLowerCase();
  return ACP_AGENTS.find((a) => new RegExp(`(?:^|\\s)@${a.id}\\b`).test(p))?.id ?? null;
}

/** Top-of-line models Chel never uses, to keep costs down (Claude: Fable/Mythos; GPT: Astra/Terra; Antigravity: Argon). */
const TOP_TIER = /fable|mythos|astra|terra|argon/i;

/** Effort follows how complex the request is, capped at "high". */
export function effortFor(complexity: string | undefined): string {
  return complexity === "high" ? "high" : complexity === "low" ? "low" : "medium";
}

/** Picks the cheapest model that fits the task's complexity — never a top-tier one. */
export function chooseModel(provider: ProviderId, complexity: string | undefined, catalog: ModelCatalog | null, quotas: ProviderQuota[], hasHistory = false): { id: string | null; name: string } {
  const effort = effortFor(complexity);
  if (provider === "claude_code") {
    // Haiku only opens a brand-new chat; mid-conversation it loses the thread.
    const alias = complexity === "low" && !hasHistory ? "haiku" : complexity === "high" ? "opus" : "sonnet";
    return { id: alias, name: prettyModel(alias) };
  }
  if (provider === "codex") {
    const allowed = (catalog?.codex ?? []).filter((m) => !TOP_TIER.test(m.id) && !TOP_TIER.test(m.name));
    const fallback = allowed.find((m) => m.id === catalog?.codex_default) ?? allowed[0];
    // The catalog lists newer/larger models first: simple tasks take the last (smallest) one.
    const chosen = complexity === "low" ? allowed[allowed.length - 1] ?? fallback : fallback;
    return chosen ? { id: chosen.id, name: chosen.name } : { id: null, name: "Codex" };
  }
  const list = (catalog?.antigravity ?? []).filter((m) => !TOP_TIER.test(m.id));
  const windows = quotas.find((q) => q.provider === "antigravity")?.windows ?? [];
  const room = (family: string) => { const w = windows.filter((x) => x.label.startsWith(family)); return w.length === 0 || w.every((x) => x.remaining_pct > 0); };
  const candidates = room("Gemini")
    ? complexity === "high" ? [`gemini-4-hydrogen-${effort}`, `gemini-3.8-flash-${effort}`] : [`gemini-3.8-flash-${effort}`, `gemini-4-hydrogen-${effort}`]
    : complexity === "high" ? ["claude-opus-4-6-thinking", "claude-sonnet-4-6"] : ["claude-sonnet-4-6"];
  const found = candidates.map((c) => list.find((m) => m.id === c)).find(Boolean) ?? list[0];
  return found ? { id: found.id, name: found.name.replace(/\s*\((Thinking|Low|Medium|High|XHigh)\)$/i, "") } : { id: null, name: "Antigravity" };
}

/** "use o codex", "pede pro claude", "@gemini"… → the AI the user asked for, if any. */
export function requestedProvider(prompt: string): ProviderId | null {
  const p = prompt.toLowerCase();
  const target = "(claude|codex|gpt|chatgpt|antigravity|agy|gemini)";
  const asked = p.match(new RegExp(`(?:^|\\s)@${target}\\b`)) ??
    // Only an explicit request, at the start of a sentence/clause — "compara com o Claude" must not switch AI.
    p.match(new RegExp(`(?:^|[.!?;:,\\n]|\\b(?:e|mas|então|entao|depois|agora)\\b)\\s*(?:por favor,?\\s*)?(?:us[ae]r?|utiliz[ae]r?|chama|chamar|pede pr[ao]|pe[çc]a pr[ao]|troc[ae]r? (?:para|pro|pra)|mud[ae]r? (?:para|pro|pra)|pass[ae]r? (?:para|pro|pra)|vai de|com o)\\s+(?:o\\s+|a\\s+)?${target}\\b`));
  if (!asked) return null;
  // "Se eu falar: troca para o Codex, ele troca?" is a question about switching, not a request (an @mention still counts).
  if (!asked[0].includes("@") && /\?\s*$/.test(p)) return null;
  const who = asked[asked.length - 1];
  return who === "claude" ? "claude_code" : who === "codex" || who === "gpt" || who === "chatgpt" ? "codex" : "antigravity";
}

export function newChat(folder = "", quality: Quality = "balanced"): Chat {
  return { id: crypto.randomUUID(), title: "Nova conversa", turns: [], folder, quality, updatedAt: Date.now() };
}

export function titleFrom(prompt: string): string {
  const t = prompt.replace(/\s+/g, " ").trim();
  return t.length > 42 ? `${t.slice(0, 40)}…` : t || "Nova conversa";
}
