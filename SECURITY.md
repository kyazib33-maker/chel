# Security Policy

## Trust boundaries

- Claude Code, Codex CLI e Antigravity CLI são executados com as autenticações e políticas locais existentes. O Orchestrator não lê nem exporta seus tokens.
- A chave do aparelho (Bearer token) é uma credencial de controle total do PC: trate o celular pareado como alguém com acesso à sua conta de usuário. Revogue aparelhos desconhecidos e proteja o diretório de dados do aplicativo com as permissões do sistema operacional.
- Worktrees isolados reduzem colisões entre agentes, mas não impedem comandos de rede ou efeitos externos que um CLI possa executar.
- A retomada de workflows verifica o estado Git e exige confirmação antes de reexecutar nós sem resultado. Não há garantia de exactly-once para efeitos externos.

## Acesso pelo celular

### Rede

- O servidor remoto só inicia por ação explícita (**Usar no celular → Ligar e gerar código**). Porta padrão: 17891.
- Ele escuta em `127.0.0.1` ou, se o Tailscale for detectado, no endereço Tailscale (faixa `100.64.0.0/10`). Sem o comando do Tailscale, a detecção usa a rota de rede; um PC cuja rede comum use essa mesma faixa (CGNAT) pode ser confundido com Tailscale e expor o servidor HTTP nela.
- Ao ligar o acesso pelo celular, o Chel abre um túnel rápido da Cloudflare, que dá ao servidor um endereço HTTPS **público** (`*.trycloudflare.com`). Qualquer pessoa na Internet que conheça o endereço alcança o servidor. O HTTPS vai até a Cloudflare, que repassa o tráfego pelo `cloudflared`; não é criptografia de ponta a ponta entre o celular e o Chel.
- Pelo Tailscale a conexão é HTTP, sem cifra própria do Chel; a proteção é a da VPN. Não exponha a porta do servidor diretamente à Internet por outros meios.
- O endereço do túnel é publicado em um tópico aleatório do ntfy.sh, cifrado com XChaCha20-Poly1305, ao ser obtido e a cada 4 horas. O conteúdo é cifrado, mas o ntfy.sh ainda vê o tópico e os metadados da conexão.
- O `cloudflared` é baixado da última versão no GitHub e a assinatura Authenticode da Cloudflare é conferida no download. Um `cloudflared.exe` já presente na pasta de ferramentas (inclusive a indicada por `CHEL_TOOLS_DIR`) é executado sem nova verificação: use uma pasta em que só o seu usuário possa gravar.
- O instalador do Windows instala o Tailscale, se ainda não existir, depois de conferir a assinatura do pacote.

### Autenticação

- `/health` não exige autenticação. `/api/v1/pair` exige um código de pareamento ativo. `/api/v1/host-proof` (prova de identidade do PC, abaixo) não exige a chave: só responde para os endereços do próprio PC e para aparelhos ativos, e não revela nada além de um identificador de aparelho existir. As demais rotas exigem a chave do aparelho (no WebSocket `/ws`, na primeira mensagem).
- O código do QR (e o código curto digitável, com 32 bits de segredo) vale 3 minutos e uma única vez; 5 tentativas erradas cancelam o pareamento. Quem conhecer o endereço do túnel pode gastar essas tentativas e impedir um pareamento.
- O PC guarda só o hash SHA-256 da chave do aparelho. A chave não expira; vale até ser revogada. No celular, fica no armazenamento seguro do sistema (Expo SecureStore).
- O QR contém o código de pareamento e também o tópico e a chave do quadro no ntfy.sh. Não fotografe nem compartilhe o QR: a chave do quadro continua válida depois que o código expira.
- No pareamento, cada aparelho recebe também um segredo próprio com o PC (fora do QR). Quando o quadro aponta um endereço novo, o celular manda a esse endereço um desafio aleatório, sem a chave do aparelho, e só envia a chave se a resposta for uma prova feita com esse segredo para aquele endereço. O PC só assina para os próprios endereços, então um servidor falso não consegue repassar o desafio ao PC verdadeiro e reaproveitar a prova.
- Desconectar (revogar) um aparelho bloqueia as requisições seguintes e fecha na hora o WebSocket que ele tiver aberto.

### O que um aparelho pareado pode fazer

- Ler as conversas publicadas pelo app do PC, tarefas, uso, sessões e aprovações.
- Enviar mensagens às IAs, decidir aprovações, retomar sessões, rodar workflows, trocar a pasta de uma conversa, liberar acessos bloqueados e ligar o modo automático (acesso total ao PC, sem pedir permissão). A confirmação do modo automático é feita na tela do app, não pelo servidor.
- Iniciar tarefas pela API escolhendo a IA, a mensagem, o modelo e a pasta de trabalho (dentro da pasta do usuário). Pastas e ferramentas extras, modo automático e o comando de agentes ACP não vêm do cliente: o servidor recusa esses campos, e um agente ACP só pode ser pedido pelo nome, entre os cadastrados no PC. Os comandos de chat repassados ao app do PC levam apenas os campos de cada comando.
- A restrição à pasta do usuário vale para o diretório de trabalho de tarefas, workflows e sessões iniciados pela API; **não é um sandbox** e não limita o que a IA ou o programa acessa, nem a troca de pasta feita pelos comandos de chat.

## Secrets and memory

- Não armazene API keys, senhas, cookies, tokens, dados pessoais sensíveis ou conteúdo de `.env` na memória compartilhada.
- O filtro de credenciais da memória é heurístico e não é um DLP. Faça revisão humana antes de salvar contexto persistente.
- Nunca publique `sessions.json`, `remote-devices.sqlite3` (contém os segredos de cada aparelho com o PC), `remote-board.json` (contém a chave do quadro), o QR ou arquivos de pairing, logs privados ou diretórios locais de dados.

## Reporting

Ao identificar uma vulnerabilidade, evite publicar tokens, arquivos locais ou passos de exploração em issue pública. Registre versão, sistema operacional, CLI afetada e um caso reproduzível com dados fictícios.

## Known limitations

- O journal FNV encadeado detecta corrupção acidental, mas não substitui assinatura criptográfica nem armazenamento imutável.
- O scanner PowerShell é heurístico e não substitui secret scanning dedicado.
- A chave do quadro no ntfy.sh é a mesma para todos os aparelhos do PC e não muda ao revogar um aparelho. Quem a tiver (quem viu o QR, ou um aparelho revogado) consegue ler o endereço atual do túnel e publicar endereços falsos no quadro. Isso não entrega a chave de outro aparelho, por causa da prova de identidade do PC, mas pode atrapalhar a reconexão do celular depois que o endereço muda. Se um celular for perdido ou o QR vazar, revogue o aparelho, feche o Chel, apague `remote-board.json` no diretório de dados e pareie novamente os aparelhos.
- Aparelhos pareados antes da prova de identidade continuam funcionando e recebem o segredo na primeira conexão bem-sucedida, pelo endereço que já usam. Se o endereço do túnel mudar antes disso, o app pede um novo pareamento. Versões antigas do app não fazem a verificação e continuam seguindo o quadro sem conferir: atualize o app do celular.
- Um aparelho pareado ainda pode, pelos comandos de chat, ligar o modo automático de uma conversa, liberar o que a IA teve bloqueado naquela resposta e trocar a pasta de uma conversa para qualquer pasta do PC. São funções do app, com a mesma confiança dada ao aparelho.
