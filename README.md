# Chel

Chel é um app para conversar com várias IAs de programação ao mesmo tempo, no PC e no celular. Ele usa as IAs que você já tem instaladas e logadas no computador (Claude Code, Codex e Antigravity, além de agentes ACP como OpenCode e Gemini CLI), escolhe a mais econômica para cada pedido e troca sozinho quando uma fica sem cota.

O Chel não pede chaves de API: usa o login que cada CLI já tem no seu PC.

**Versão atual:** 0.2.8.

**Baixar:** [última versão](https://github.com/kyazib33-maker/chel/releases/latest) — `Chel_x.y.z_x64-setup.exe` (Windows) e `Chel_x.y.z_android-arm64.apk` (Android).

## O que ele faz

- **Chat com várias conversas em paralelo:** renomear, fixar, apagar; cada conversa lembra a pasta de trabalho e as permissões que você deu.
- **Roteamento econômico:** escolhe IA, modelo e esforço pela complexidade do pedido. Nunca usa os modelos de topo (Fable, Mythos, Astra, Terra, Argon).
- **Troca automática:** se uma IA falha ou está sem cota, a próxima assume com um resumo curto do que veio antes (poucos tokens). O painel lateral mostra a cota real de cada IA sem gastar tokens.
- **Pedir uma IA específica:** escreva `@claude`, `@codex`, `@gemini`, `@opencode`, `@qwen`… ou escolha no seletor do chat.
- **Agentes ACP:** qualquer agente que fale o [Agent Client Protocol](https://agentclientprotocol.com) entra pelo mesmo chat. Já vêm cadastrados OpenCode, Gemini CLI, Qwen Code, goose, Kimi CLI, GitHub Copilot e Auggie; o Chel usa os que estiverem instalados.
- **Modelos locais:** com o OpenCode configurado para o [Ollama](https://ollama.com), o Chel tem uma reserva que funciona sem cota e sem internet (mais lenta e mais simples que as IAs na nuvem).
- **Modo automático (⚡):** por conversa, as IAs trabalham sem pedir permissão, com acesso total ao PC. Pede confirmação ao ligar.
- **Mensagens longas:** texto grande colado no chat vai automaticamente para um arquivo `.txt` temporário, que a IA lê (evita o erro 206 do Windows).
- **Erros claros:** quando uma IA falha, o chat mostra o motivo real do erro, e não só o código de saída.
- **Permissões pelo chat:** quando uma IA é bloqueada, o chat mostra o que ela precisava e um botão **Permitir e repetir**.
- **Atualização automática:** o PC baixa, instala e reabre sozinho (assinatura verificada); o celular avisa e baixa o APK novo.

## Usar no celular

1. No PC: **Usar no celular → Ligar e gerar código**.
2. No celular: abra o app Chel, toque em **Conectar** e leia o **QR Code**.

A conexão vai por um **túnel HTTPS da Cloudflare** (cifrado), em casa ou fora, sem instalar nada a mais no celular (no PC, o instalador do Windows também instala o Tailscale, se faltar). O endereço do túnel muda quando o Chel reabre; o PC publica o endereço novo no [ntfy.sh](https://ntfy.sh) **cifrado** (XChaCha20-Poly1305, chave de 256 bits entregue ao celular dentro do QR), e o celular reconecta sozinho. O Tailscale continua funcionando como opção, inclusive com o código digitado `CHEL-XXXX-…`.

## Segurança

- O servidor do celular nunca escuta no endereço do Wi-Fi: só internamente (para o túnel) ou no endereço Tailscale.
- Fora o teste de status (`/health`), o pareamento e a prova de identidade do PC, todo acesso remoto exige a chave do aparelho (guardada só como hash SHA-256 no PC; dá para desconectar cada aparelho). O QR vale 3 minutos, serve uma vez, e 5 erros cancelam o pareamento.
- Antes de mandar a chave para um endereço novo lido no ntfy.sh, o celular pede ao PC uma prova feita com um segredo só daquele aparelho; desconectar um aparelho fecha também a conexão que ele tiver aberta.
- `cloudflared` é baixado uma vez e só é aceito se tiver a assinatura da Cloudflare (conferida no download). Para guardá-lo em outro disco, defina `CHEL_TOOLS_DIR` (ex.: `D:\Chel\tools`).
- Um celular pareado tem controle total sobre o PC, inclusive para ligar o modo automático: pareie só aparelhos seus.
- Os processos das IAs são encerrados junto com o Chel.
- Detalhes e limites: [`SECURITY.md`](SECURITY.md).

## Desenvolvimento

Requisitos (Windows 11): Node.js 22.13+, pnpm 10, Rust estável (MSVC) com Visual Studio Build Tools e Windows SDK, WebView2, Git, e os CLIs que você quiser usar (`claude`, `codex`, `agy`…).

```powershell
corepack enable
pnpm install
pnpm dev:desktop      # app do PC (Tauri)
pnpm dev:mobile       # app do celular (Expo)
```

Testes e verificação:

```powershell
cargo test --workspace
pnpm --filter @orchestrator/desktop exec tsc --noEmit
```

Os testes que usam a internet de verdade (túnel da Cloudflare e ntfy.sh) ficam desligados por padrão: `cargo test -p remote-server -- --ignored`.

Build de release: `pnpm --filter @orchestrator/desktop tauri:build` (com `TAURI_SIGNING_PRIVATE_KEY` para assinar a atualização). O APK é gerado com `gradlew assembleRelease` em `apps/mobile/android` — no Windows, a partir de um caminho curto (ex.: `C:\cb`) por causa do limite de 260 caracteres.

## Estrutura

```text
apps/
  desktop/              App do PC: Tauri v2 + React + TypeScript
  mobile/               App do celular: Expo + React Native
crates/
  provider-adapters/    Monta o comando de cada IA (Claude, Codex, Antigravity, ACP)
  acp-bridge/           Ponte Agent Client Protocol (roda dentro do Chel.exe)
  process-manager/      Processos das IAs, em paralelo, com streaming
  remote-server/        Servidor do celular, pareamento, túnel Cloudflare e quadro cifrado
  agent-router/         Escolha econômica de IA, modelo e esforço
  usage-monitor/        Uso e cota de cada IA
  …                     workflows, permissões, sessões, worktrees
docs/
  progresso/            Notas de progresso por dia
  ETAPA-*.md            Histórico da construção do projeto
```
