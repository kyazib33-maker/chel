import { useEffect, useMemo, useRef, useState } from "react";
import { cancelTask, defaultWorkspace, installedPrograms, desktopBridgeAvailable, launchAgent, onRemoteChatCommand, publishChatState, modelCatalog, readQuotas, recommendAgentRoute, type ModelCatalog, type ProviderId, type ProviderQuota, type TaskEvent, type TaskSnapshot } from "../../lib/tauri";
import { ACP_AGENTS, acpAgent, attemptName, requestedAcpAgent, type AcpAgent, CHEL_NOTE, chooseModel, effortFor, finished, splitAnswer, names, newChat, prettyModel, handoffNote, readStreams, requestedProvider, titleFrom, type Chat, type Turn } from "./engine";

function load<T>(key: string, fallback: T): T { try { const v = localStorage.getItem(key); return v ? JSON.parse(v) as T : fallback; } catch { return fallback; } }
function save(key: string, value: unknown) { try { localStorage.setItem(key, JSON.stringify(value)); } catch { /* ignore */ } }

function initialChats(): Chat[] {
  const chats = load<Chat[]>("psylium.chats", []);
  if (chats.length) return chats;
  // Bring over the single conversation from older versions.
  const old = load<Turn[]>("psylium.chat", []);
  const folder = (() => { try { return localStorage.getItem("psylium.folder") ?? ""; } catch { return ""; } })();
  const first = newChat(folder);
  if (old.length) { first.turns = old; first.title = titleFrom(old[0].prompt); }
  return [first];
}

/** Runs every conversation: sending, falling back to another AI, and saving answers — also for conversations not on screen. */
export function useChats(tasks: TaskSnapshot[], events: TaskEvent[]) {
  const [chats, setChats] = useState<Chat[]>(initialChats);
  const [activeId, setActiveId] = useState<string>(() => load<string>("psylium.activeChat", "") || chats[0]?.id);
  const [busy, setBusy] = useState<Record<string, boolean>>({});
  const [quotas, setQuotas] = useState<ProviderQuota[]>([]);
  const [quotasAt, setQuotasAt] = useState(0);
  const [fallbackDir, setFallbackDir] = useState("");
  const catalog = useRef<ModelCatalog | null>(null);
  const quotasRef = useRef<ProviderQuota[]>([]);
  quotasRef.current = quotas;
  // ACP agents found on this PC, in registry order: the last resort after Claude, Codex and Antigravity.
  const acpRef = useRef<AcpAgent[]>([]);

  useEffect(() => save("psylium.chats", chats.map((c) => ({ ...c, turns: c.turns.slice(-200) }))), [chats]);
  useEffect(() => save("psylium.activeChat", activeId), [activeId]);
  useEffect(() => {
    if (!desktopBridgeAvailable) return;
    void defaultWorkspace().then(setFallbackDir).catch(() => undefined);
    void modelCatalog().then((c) => { catalog.current = c; }).catch(() => undefined);
    void installedPrograms(ACP_AGENTS.map((a) => a.command[0])).then((found) => { acpRef.current = ACP_AGENTS.filter((a) => found.includes(a.command[0])); }).catch(() => undefined);
    void refreshQuotas();
    const timer = window.setInterval(() => void refreshQuotas(), 180_000);
    return () => window.clearInterval(timer);
  }, []);

  async function refreshQuotas() {
    if (!desktopBridgeAvailable) return;
    try { const q = await readQuotas(); setQuotas(q); quotasRef.current = q; setQuotasAt(Date.now()); } catch { /* keep last */ }
  }
  const hasQuota = (p: ProviderId) => { const q = quotasRef.current.find((x) => x.provider === p); return !q || q.error !== null || q.available; };

  const streams = useMemo(() => readStreams(events), [events]);
  const active = chats.find((c) => c.id === activeId) ?? chats[0];

  function patchChat(chatId: string, fn: (c: Chat) => Chat) { setChats((all) => all.map((c) => c.id === chatId ? fn(c) : c)); }
  function patchTurn(chatId: string, turnId: string, patch: Partial<Turn> | ((t: Turn) => Turn)) {
    patchChat(chatId, (c) => ({ ...c, updatedAt: Date.now(), turns: c.turns.map((t) => t.id !== turnId ? t : typeof patch === "function" ? patch(t) : { ...t, ...patch }) }));
  }

  // Save answers, conversation ids and real model names into the conversations.
  useEffect(() => {
    const { replies, sessions, models, finals, denials } = streams;
    const update = (t: Turn): Turn => {
      const last = t.attempts[t.attempts.length - 1];
      if (!last) return t;
      const { steps, answer: live } = splitAnswer(replies.get(last.taskId) ?? [], finals.get(last.taskId));
      const sid = sessions.get(last.taskId);
      const real = models.get(last.taskId);
      const blocked = denials.get(last.taskId);
      let next = t;
      if (live && live !== t.answer) next = { ...next, answer: live, steps };
      if (blocked && !t.denials) next = { ...next, denials: blocked };
      if ((sid && sid !== last.sessionId) || (real && prettyModel(real) !== last.modelName)) {
        next = { ...next, attempts: next.attempts.map((a, i) => i !== next.attempts.length - 1 ? a : { ...a, sessionId: sid ?? a.sessionId, modelName: real ? prettyModel(real) : a.modelName }) };
      }
      return next;
    };
    if (!chats.some((c) => c.turns.some((t) => update(t) !== t))) return;
    setChats((all) => all.map((c) => { const turns = c.turns.map(update); return turns.some((t, i) => t !== c.turns[i]) ? { ...c, turns } : c; }));
  }, [streams, chats]);

  /** Resume this AI's own session in the chat, plus a short summary of the turns it never saw. */
  function contextFor(earlier: Turn[], provider: ProviderId, agent?: string): { resumeId: string | null; note: string } {
    const finalOf = (t: Turn) => t.attempts[t.attempts.length - 1];
    const me = slot({ provider, agent });
    const resumeId = [...earlier].reverse().map(finalOf).find((a) => a?.sessionId && slot(a) === me)?.sessionId ?? null;
    const answered = earlier.map((t) => { const a = finalOf(t); return a ? slot(a) : undefined; });
    const missed = earlier.filter((_, i) => i > answered.lastIndexOf(me) && answered[i] !== me);
    const handoff = handoffNote(missed, (t) => { const a = finalOf(t); return (a && splitAnswer(streams.replies.get(a.taskId) ?? [], streams.finals.get(a.taskId)).answer) || t.answer || ""; });
    return { resumeId, note: handoff ? `${CHEL_NOTE}\n\n${handoff}` : CHEL_NOTE };
  }

  /** Each ACP agent is its own AI for sessions and fallback; built-in providers are one each. */
  const slot = (a: { provider: ProviderId; agent?: string }) => a.provider === "acp" ? `acp:${a.agent}` : a.provider;
  const acpCommand = (agent?: string) => acpAgent(agent)?.command ?? [];

  // When an AI fails before answering, hand the message to the next AI that still has quota.
  useEffect(() => {
    for (const chat of chats) for (const turn of chat.turns) {
      const last = turn.attempts[turn.attempts.length - 1];
      if (!last || !turn.route || turn.error) continue;
      const task = tasks.find((t) => t.task_id === last.taskId);
      if (!task || !["failed", "quota_exceeded"].includes(task.status) || streams.replies.get(last.taskId)?.length) continue;
      const tried = turn.attempts.map(slot);
      const builtIn = turn.route.fallback_order.find((p) => !tried.includes(p) && hasQuota(p));
      // After the built-in AIs, try each installed ACP agent once.
      const acp = builtIn ? undefined : acpRef.current.find((a) => !tried.includes(`acp:${a.id}`));
      const next: ProviderId | undefined = builtIn ?? (acp ? "acp" : undefined);
      const why = streams.failures.get(last.taskId) ?? task.last_error ?? "erro desconhecido";
      if (!next) { patchTurn(chat.id, turn.id, { error: `Nenhuma IA conseguiu responder. Último motivo: ${why}` }); continue; }
      const agent = acp?.id;
      const effort = next === "acp" ? null : effortFor(turn.route.complexity);
      const chosen = next === "acp" ? { id: null, name: acp!.name } : chooseModel(next, turn.route.complexity, catalog.current, quotasRef.current, true);
      const nextName = attemptName({ provider: next, agent });
      patchTurn(chat.id, turn.id, (t) => ({ ...t, attempts: [...t.attempts, { provider: next, agent, taskId: "pending", model: chosen.id, modelName: chosen.name }], notes: [...t.notes, `${attemptName(last)} não conseguiu (${why}). Tentando com ${nextName}…`] }));
      const cwd = turn.cwd || chat.folder || fallbackDir;
      const earlier = chat.turns.slice(0, chat.turns.findIndex((t) => t.id === turn.id)).filter((t) => (t.cwd ?? cwd) === cwd);
      const ctx = contextFor(earlier, next, agent);
      void launchAgent({ provider: next, prompt: turn.prompt, cwd, model: chosen.id, effort, display_name: `${nextName} · ${chat.title}`, resume_id: ctx.resumeId, add_dirs: chat.grants?.dirs ?? [], allowed_tools: chat.grants?.tools ?? [], system_note: ctx.note, auto_mode: !!chat.auto, acp_command: acpCommand(agent) })
        .then((taskId) => patchTurn(chat.id, turn.id, (t) => ({ ...t, attempts: t.attempts.map((a) => a.taskId === "pending" ? { ...a, taskId } : a) })))
        .catch((reason) => patchTurn(chat.id, turn.id, { error: String(reason) }));
    }
  }, [tasks, chats, streams]);

  async function send(chatId: string, prompt: string, forced: ProviderId | "auto", grantsOverride?: { dirs: string[]; tools: string[] }) {
    const found = chats.find((c) => c.id === chatId);
    const chat = found && grantsOverride ? { ...found, grants: grantsOverride } : found;
    const workDir = chat?.folder.trim() || fallbackDir;
    if (!chat || !prompt.trim() || !workDir || busy[chatId]) return;
    const turnId = crypto.randomUUID();
    patchChat(chatId, (c) => ({ ...c, title: c.turns.length === 0 ? titleFrom(prompt) : c.title, updatedAt: Date.now(), turns: [...c.turns, { id: turnId, prompt, route: null, attempts: [], error: null, notes: [], at: Date.now(), cwd: workDir }] }));
    setBusy((b) => ({ ...b, [chatId]: true }));
    const update = (patch: Partial<Turn>) => patchTurn(chatId, turnId, patch);
    try {
      if (!quotasRef.current.length) await refreshQuotas();
      if (!catalog.current) catalog.current = await modelCatalog().catch(() => null);
      const route = await recommendAgentRoute({ prompt, quality: "economy", preferred_provider: null, allow_antigravity: true });
      const sameFolder = chat.turns.filter((t) => (t.cwd ?? workDir) === workDir);
      const lastOf = (p?: ProviderId) => [...sameFolder].reverse().map((t) => t.attempts[t.attempts.length - 1]).find((a) => a?.sessionId && (!p || a.provider === p));
      const askedAcp = forced === "auto" ? requestedAcpAgent(prompt) : null;
      const wanted = forced !== "auto" ? forced : askedAcp ? "acp" : requestedProvider(prompt);
      const notes: string[] = [];
      let provider: ProviderId;
      let agent: string | undefined;
      if (wanted === "acp") {
        // "@opencode …": an ACP agent the user named (it must be installed).
        provider = "acp";
        agent = askedAcp ?? acpRef.current[0]?.id;
        if (!agent || !acpRef.current.some((a) => a.id === agent)) { update({ route, error: `${acpAgent(agent)?.name ?? "Esse agente"} não está instalado neste PC.` }); return; }
      } else if (wanted) {
        provider = wanted;
        if (!hasQuota(wanted)) notes.push(`${names[wanted]} parece estar sem cota agora; tentando mesmo assim.`);
      } else {
        const previous = lastOf();
        if (previous && hasQuota(previous.provider)) { provider = previous.provider; agent = previous.agent; }
        else {
          const order = [route.provider, ...route.fallback_order.filter((p) => p !== route.provider)];
          const pick = order.find(hasQuota);
          if (!pick) { update({ route, error: "Todas as IAs estão sem cota agora. Veja ao lado quando cada uma volta." }); return; }
          if (pick !== route.provider) notes.push(`${names[route.provider]} está sem cota; usando ${names[pick]}.`);
          if (previous && previous.provider !== pick) notes.push(`${names[previous.provider]} está sem cota; seguindo com ${names[pick]}, com um resumo curto do histórico.`);
          provider = pick;
        }
      }
      const { resumeId, note } = contextFor(sameFolder, provider, agent);
      // A short follow-up ("ok", "???") must not drop the conversation to a weaker model.
      const rank = { low: 0, medium: 1, high: 2 } as const;
      const before = chat.turns.map((t) => t.route?.complexity).filter(Boolean) as Array<keyof typeof rank>;
      const complexity = [route.complexity as keyof typeof rank, ...before].reduce((a, b) => (rank[b] ?? 0) > (rank[a] ?? 0) ? b : a, "low" as keyof typeof rank);
      const effort = provider === "acp" ? null : effortFor(complexity);
      const chosen = provider === "acp" ? { id: null, name: acpAgent(agent)?.name ?? "Agente ACP" } : chooseModel(provider, complexity, catalog.current, quotasRef.current, sameFolder.length > 0);
      update({ route: { ...route, complexity, provider, model: chosen.id, effort: effort ?? route.effort }, notes });
      const taskId = await launchAgent({ provider, prompt, cwd: workDir, model: chosen.id, effort, display_name: `${attemptName({ provider, agent })} · ${chat.title === "Nova conversa" ? titleFrom(prompt) : chat.title}`, resume_id: resumeId,
        add_dirs: chat.grants?.dirs ?? [], allowed_tools: chat.grants?.tools ?? [], system_note: note, auto_mode: !!chat.auto, acp_command: acpCommand(agent) });
      update({ attempts: [{ provider, agent, taskId, model: chosen.id, modelName: chosen.name }] });
    } catch (reason) { update({ error: String(reason) }); }
    finally { setBusy((b) => ({ ...b, [chatId]: false })); }
  }

  /** The user allowed what the AI was blocked from: remember it for this conversation and let the AI continue. */
  function allowAndRetry(chatId: string, turnId: string) {
    const chat = chats.find((c) => c.id === chatId);
    const turn = chat?.turns.find((t) => t.id === turnId);
    if (!chat || !turn?.denials?.length || turn.retried) return;
    const grants = { dirs: [...(chat.grants?.dirs ?? [])], tools: [...(chat.grants?.tools ?? [])] };
    for (const d of turn.denials) {
      if (d.dir) { if (!grants.dirs.includes(d.dir)) grants.dirs.push(d.dir); if (!["Read", "Glob", "Grep", "LS"].includes(d.tool) && !grants.tools.includes(d.tool)) grants.tools.push(d.tool); }
      else if (!grants.tools.includes(d.tool)) grants.tools.push(d.tool);
    }
    patchChat(chatId, (c) => ({ ...c, grants, turns: c.turns.map((t) => t.id === turnId ? { ...t, retried: true } : t) }));
    const provider = turn.attempts[turn.attempts.length - 1]?.provider ?? "auto";
    void send(chatId, "Liberei o acesso. Pode continuar de onde parou.", provider, grants);
  }

  function createChat(id?: string, focus = true) {
    const c = newChat(active?.folder ?? "", active?.quality ?? "balanced");
    if (id) c.id = id;
    setChats((all) => [c, ...all]);
    if (focus) setActiveId(c.id);
    return c.id;
  }
  function removeChat(id: string) {
    setChats((all) => { const rest = all.filter((c) => c.id !== id); return rest.length ? rest : [newChat()]; });
    if (id === activeId) setActiveId(chats.find((c) => c.id !== id)?.id ?? "");
  }
  const setFolder = (id: string, folder: string) => patchChat(id, (c) => ({ ...c, folder }));
  const renameChat = (id: string, title: string) => { const t = title.trim(); if (t) patchChat(id, (c) => ({ ...c, title: t })); };
  const togglePin = (id: string) => patchChat(id, (c) => ({ ...c, pinned: !c.pinned }));
  const toggleAuto = (id: string) => patchChat(id, (c) => ({ ...c, auto: !c.auto }));

  // ---- Phone access: publish the conversations and run commands sent by paired phones.
  const snapshot = useMemo(() => {
    const view = chats.map((c) => ({
      id: c.id, title: c.title, folder: c.folder, pinned: !!c.pinned, auto: !!c.auto, updatedAt: c.updatedAt,
      turns: c.turns.slice(-60).map((t) => {
        const last = t.attempts[t.attempts.length - 1];
        const task = last && tasks.find((x) => x.task_id === last.taskId);
        return {
          id: t.id, prompt: t.prompt, at: t.at, notes: t.notes, error: t.error,
          provider: last?.provider ?? t.route?.provider ?? null, model: last?.modelName ?? null, effort: t.route?.effort ?? null,
          answer: (last && splitAnswer(streams.replies.get(last.taskId) ?? [], streams.finals.get(last.taskId)).answer) || t.answer || "",
          steps: t.steps ?? [], denials: t.denials ?? [], retried: !!t.retried,
          status: task?.status ?? (t.answer ? "succeeded" : null), task_id: last?.taskId ?? null,
        };
      }),
    }));
    const working = view.flatMap((c) => c.turns.filter((t) => t.task_id && t.status && !finished.includes(t.status)).map((t) => ({
      chat_id: c.id, chat_title: c.title, provider: t.provider, model: t.model, effort: t.effort, since: t.at, task_id: t.task_id, status: t.status,
      subagents: [...streams.subagents.values()].filter((s) => s.taskId === t.task_id).map((s) => ({ description: s.description, kind: s.kind, done: s.done })),
    })));
    return { chats: view, working, quotas, default_folder: fallbackDir, updated_at: Date.now() };
  }, [chats, tasks, streams, quotas, fallbackDir]);

  useEffect(() => {
    if (!desktopBridgeAvailable) return;
    const t = window.setTimeout(() => void publishChatState(snapshot).catch(() => undefined), 300);
    return () => window.clearTimeout(t);
  }, [snapshot]);

  const remoteHandler = useRef<(cmd: Record<string, unknown>) => void>(() => undefined);
  remoteHandler.current = (cmd) => {
    const chatId = typeof cmd.chat_id === "string" ? cmd.chat_id : "";
    switch (cmd.type) {
      case "new_chat": createChat(chatId || undefined, false); break;
      case "send": {
        // A phone can start a conversation by sending to a new id: create it, then send once it exists.
        if (chatId && !chats.some((c) => c.id === chatId)) {
          createChat(chatId, false);
          if (typeof cmd.title === "string") patchChat(chatId, (c) => ({ ...c, title: String(cmd.title) }));
          window.setTimeout(() => remoteHandler.current(cmd), 150);
          break;
        }
        const p = cmd.provider === "claude_code" || cmd.provider === "codex" || cmd.provider === "antigravity" ? cmd.provider : "auto";
        if (typeof cmd.prompt === "string") void send(chatId, cmd.prompt, p as ProviderId | "auto");
        break;
      }
      case "delete_chat": if (chatId) removeChat(chatId); break;
      case "rename_chat": if (chatId && typeof cmd.title === "string") renameChat(chatId, cmd.title); break;
      case "pin_chat": if (chatId) togglePin(chatId); break;
      case "toggle_auto": if (chatId) toggleAuto(chatId); break;
      case "allow_retry": if (chatId && typeof cmd.turn_id === "string") allowAndRetry(chatId, cmd.turn_id); break;
      case "set_folder": if (chatId && typeof cmd.folder === "string") setFolder(chatId, cmd.folder); break;
      case "cancel": if (typeof cmd.task_id === "string") void cancelTask(cmd.task_id); break;
    }
  };
  useEffect(() => {
    if (!desktopBridgeAvailable) return;
    let stop: (() => void) | undefined; let disposed = false;
    void onRemoteChatCommand((cmd) => remoteHandler.current(cmd)).then((u) => { if (disposed) u(); else stop = u; });
    return () => { disposed = true; stop?.(); };
  }, []);

  return { chats, active, activeId: active?.id, setActiveId, createChat, removeChat, setFolder, renameChat, togglePin, toggleAuto, send, allowAndRetry, busy, quotas, quotasAt, refreshQuotas, streams, fallbackDir };
}
