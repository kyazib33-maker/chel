use shared_protocol::{AgentLaunchRequest, ProcessSpec, ProviderId};
use std::collections::BTreeMap;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum AdapterError {
    #[error("prompt vazio")]
    EmptyPrompt,
    #[error("agente ACP sem comando")]
    MissingAcpCommand,
    #[error("effort inválido para {provider:?}: {effort}")]
    InvalidEffort {
        provider: ProviderId,
        effort: String,
    },
}

/// Creates a provider-specific argv without invoking a shell.
/// Provider flags are deliberately isolated here: CLI changes should not leak
/// into the process manager or UI.
pub fn build_process_spec(request: AgentLaunchRequest) -> Result<ProcessSpec, AdapterError> {
    if request.prompt.trim().is_empty() {
        return Err(AdapterError::EmptyPrompt);
    }

    let mut request = request;
    if request.provider != ProviderId::ClaudeCode {
        if let Some(note) = request.system_note.take() {
            // The user's message comes first; the app's rules follow, marked as background.
            // With the note first, Codex answered the note ("Entendido…") and ignored the question.
            request.prompt = format!(
                "{}\n\n---\n(Regras do app Chel, só para seguir; não responda a isto, responda à mensagem acima.)\n{note}",
                request.prompt
            );
        }
    }
    // Windows caps a command line (8191 chars through the npm .cmd shims, 32767 at most; error 206).
    // A long message goes in a .txt and the AI is asked to read it.
    if request.prompt.chars().count() > LONG_PROMPT_CHARS {
        if let Some((path, dir)) = save_long_prompt(&request.prompt) {
            request.prompt = format!(
                "A mensagem do usuário é longa e foi salva neste arquivo de texto: {path}\nLeia o arquivo inteiro e responda a ela como se tivesse sido escrita aqui."
            );
            if !request.add_dirs.contains(&dir) {
                request.add_dirs.push(dir);
            }
        }
    }
    // A message that starts with "-" would be read by the CLI as an option (e.g. a flag that
    // turns off permission prompts). A leading space keeps it a plain message.
    if request.prompt.starts_with('-') {
        request.prompt.insert(0, ' ');
    }
    let mut args = Vec::new();
    let program = match request.provider {
        ProviderId::ClaudeCode => {
            args.extend([
                "-p".to_string(),
                request.prompt,
                "--output-format".to_string(),
                "stream-json".to_string(),
                "--verbose".to_string(),
                "--include-partial-messages".to_string(),
            ]);
            if let Some(id) = request.resume_id.as_ref() {
                args.extend(["--resume".into(), id.clone()]);
            }
            for dir in &request.add_dirs {
                args.extend(["--add-dir".into(), dir.clone()]);
            }
            if !request.allowed_tools.is_empty() {
                args.push("--allowedTools".into());
                args.extend(request.allowed_tools.iter().cloned());
            }
            if request.auto_mode {
                args.extend(["--permission-mode".into(), "bypassPermissions".into()]);
            }
            if let Some(note) = request.system_note.as_ref() {
                args.extend(["--append-system-prompt".into(), note.clone()]);
            }
            if let Some(model) = request.model.as_ref() {
                args.extend(["--model".into(), model.clone()]);
            }
            if let Some(effort) = request.effort.as_ref() {
                validate_effort(request.provider, effort)?;
                args.extend(["--effort".into(), effort.to_ascii_lowercase()]);
            }
            "claude"
        }
        ProviderId::Codex => {
            args.extend(["exec".into(), "--json".into(), "--skip-git-repo-check".into()]);
            if request.auto_mode {
                args.extend(["--sandbox".into(), "danger-full-access".into()]);
            }
            if let Some(model) = request.model.as_ref() {
                args.extend(["--model".into(), model.clone()]);
            }
            if let Some(effort) = request.effort.as_ref() {
                validate_effort(request.provider, effort)?;
                args.extend([
                    "-c".into(),
                    format!("model_reasoning_effort={}", effort.to_ascii_lowercase()),
                ]);
            }
            if let Some(id) = request.resume_id.as_ref() {
                args.extend(["resume".into(), id.clone()]);
            }
            args.push(request.prompt);
            "codex"
        }
        ProviderId::Antigravity => {
            args.extend([
                "-p".into(),
                request.prompt,
                "--output-format".into(),
                "stream-json".into(),
            ]);
            if request.auto_mode {
                args.push("--dangerously-skip-permissions".into());
            }
            if let Some(id) = request.resume_id.as_ref() {
                args.extend(["--conversation".into(), id.clone()]);
            }
            if let Some(model) = request.model.as_ref() {
                args.extend(["--model".into(), model.clone()]);
            }
            // agy model ids already carry the effort ("gemini-3.8-flash-low"), and Claude models
            // reject --effort outright; pass it only when no model is chosen.
            if let (None, Some(effort)) = (request.model.as_ref(), request.effort.as_ref()) {
                validate_effort(request.provider, effort)?;
                args.extend(["--effort".into(), effort.to_ascii_lowercase()]);
            }
            "agy"
        }
        ProviderId::Acp => {
            // Chel's own executable runs the ACP bridge: it talks JSON-RPC with the agent and
            // prints Claude-style JSON lines, so the chat reads every agent the same way.
            if request.acp_command.is_empty() {
                return Err(AdapterError::MissingAcpCommand);
            }
            let config = serde_json::json!({
                "command": request.acp_command,
                "prompt": request.prompt,
                "cwd": request.cwd,
                "resume_id": request.resume_id,
                "auto_mode": request.auto_mode,
                "model": request.model,
            });
            args.extend(["--acp-bridge".into(), config.to_string()]);
            return Ok(ProcessSpec {
                provider: Some(request.provider),
                display_name: request.display_name.unwrap_or_else(|| "ACP task".into()),
                model: request.model,
                effort: None,
                program: std::env::current_exe()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| "chel-desktop.exe".into()),
                args,
                cwd: request.cwd,
                env: BTreeMap::new(),
                timeout_seconds: None,
            });
        }
    };

    Ok(ProcessSpec {
        provider: Some(request.provider),
        display_name: request
            .display_name
            .unwrap_or_else(|| format!("{} task", request.provider.as_str())),
        model: request.model,
        effort: request.effort.map(|value| value.to_ascii_lowercase()),
        program: program.into(),
        args,
        cwd: request.cwd,
        env: BTreeMap::new(),
        timeout_seconds: None,
    })
}

/// ACP agents this PC knows how to start: (id, command line). Keep in step with `ACP_AGENTS`
/// in apps/desktop/src/features/chat/engine.ts (a test checks it). Remote clients name an
/// agent by id; they never send a command line.
pub const ACP_AGENTS: &[(&str, &[&str])] = &[
    ("opencode", &["opencode", "acp"]),
    ("gemini", &["gemini", "--experimental-acp"]),
    ("qwen", &["qwen", "--experimental-acp"]),
    ("goose", &["goose", "acp"]),
    ("kimi", &["kimi", "--acp"]),
    ("copilot", &["copilot", "--acp"]),
    ("auggie", &["auggie", "--acp"]),
];

/// The command line of a configured ACP agent.
pub fn acp_command_for(agent_id: &str) -> Option<Vec<String>> {
    ACP_AGENTS
        .iter()
        .find(|(id, _)| *id == agent_id)
        .map(|(_, command)| command.iter().map(|part| part.to_string()).collect())
}

/// Above this the message goes to a .txt (the shell wrapping can triple its size on the command line).
pub const LONG_PROMPT_CHARS: usize = 2500;

/// Writes the message to `%TEMP%\chel-mensagens\<time>.txt`; returns (file, folder).
fn save_long_prompt(prompt: &str) -> Option<(String, String)> {
    let dir = std::env::temp_dir().join("chel-mensagens");
    std::fs::create_dir_all(&dir).ok()?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let path = dir.join(format!("mensagem-{stamp}.txt"));
    std::fs::write(&path, prompt).ok()?;
    Some((path.to_string_lossy().into_owned(), dir.to_string_lossy().into_owned()))
}

fn validate_effort(provider: ProviderId, effort: &str) -> Result<(), AdapterError> {
    let allowed = match provider {
        ProviderId::ClaudeCode => &["low", "medium", "high", "max"][..],
        ProviderId::Codex => &["low", "medium", "high", "xhigh"][..],
        ProviderId::Antigravity | ProviderId::Acp => &["low", "medium", "high"][..],
    };
    if !allowed.contains(&effort.to_ascii_lowercase().as_str()) {
        return Err(AdapterError::InvalidEffort {
            provider,
            effort: effort.into(),
        });
    }
    Ok(())
}
