//! Agent Client Protocol bridge.
//!
//! Chel runs one agent turn per process. This bridge starts an ACP agent
//! (`opencode acp`, `gemini --experimental-acp`, …), talks JSON-RPC 2.0 with it
//! over newline-delimited stdio, and prints Claude-style JSON lines on its own
//! stdout (`system/init`, `assistant`, `result`), which the chat already reads.
//! It advertises no fs/terminal capabilities: agents use their own tools, and
//! permission requests are answered from the auto-mode setting.

use serde::Deserialize;
use serde_json::{json, Value};
use std::io::Write;
use std::path::PathBuf;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{ChildStdin, ChildStdout, Command};

#[derive(Debug, Deserialize)]
pub struct Config {
    pub command: Vec<String>,
    pub prompt: String,
    pub cwd: PathBuf,
    #[serde(default)]
    pub resume_id: Option<String>,
    #[serde(default)]
    pub auto_mode: bool,
    #[serde(default)]
    pub model: Option<String>,
}

/// Runs one turn and returns the process exit code.
pub async fn run(config: Config) -> i32 {
    match turn(config).await {
        Ok(()) => 0,
        Err(message) => {
            emit(json!({ "type": "result", "is_error": true, "result": message }));
            1
        }
    }
}

fn emit(value: Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{value}");
    let _ = out.flush();
}

struct Conn {
    stdin: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    next_id: u64,
    auto_mode: bool,
    /// While replaying history from session/load, updates are not shown again.
    replaying: bool,
    message: String,
    message_id: Option<String>,
    last_message: String,
    denials: Vec<Value>,
}

impl Conn {
    async fn send(&mut self, value: Value) -> Result<(), String> {
        let mut line = value.to_string();
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).await.map_err(|e| format!("agente fechou a entrada: {e}"))?;
        self.stdin.flush().await.map_err(|e| e.to_string())
    }

    /// Sends a request and handles everything the agent sends until its response arrives.
    async fn request(&mut self, method: &str, params: Value) -> Result<Value, Value> {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .await
            .map_err(|m| json!({ "message": m }))?;
        loop {
            let line = match self.lines.next_line().await {
                Ok(Some(line)) => line,
                _ => return Err(json!({ "message": "o agente encerrou sem responder" })),
            };
            let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else { continue };
            let method_in = msg.get("method").and_then(Value::as_str);
            match (msg.get("id"), method_in) {
                (Some(_), Some(m)) => self.answer(&msg, m).await,
                (None, Some("session/update")) => self.update(&msg["params"]["update"]),
                (Some(rid), None) if rid.as_u64() == Some(id) => {
                    return match msg.get("error") {
                        Some(error) => Err(error.clone()),
                        None => Ok(msg.get("result").cloned().unwrap_or(Value::Null)),
                    };
                }
                _ => {}
            }
        }
    }

    /// Requests the agent makes of the client.
    async fn answer(&mut self, msg: &Value, method: &str) {
        let id = msg["id"].clone();
        let reply = if method == "session/request_permission" {
            json!({ "jsonrpc": "2.0", "id": id, "result": { "outcome": self.permission(&msg["params"]) } })
        } else {
            json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "não suportado pelo Chel" } })
        };
        let _ = self.send(reply).await;
    }

    fn permission(&mut self, params: &Value) -> Value {
        let options = params["options"].as_array().cloned().unwrap_or_default();
        let pick = |kinds: &[&str]| {
            kinds.iter().find_map(|k| options.iter().find(|o| o["kind"] == *k)).and_then(|o| o["optionId"].as_str().map(str::to_string))
        };
        if self.auto_mode {
            if let Some(option) = pick(&["allow_once", "allow_always"]) {
                return json!({ "outcome": "selected", "optionId": option });
            }
        }
        // Record what was blocked, in Claude's permission_denials shape, for "Permitir e repetir".
        let call = &params["toolCall"];
        let path = call["locations"][0]["path"].as_str().unwrap_or("");
        let command = call["rawInput"]["command"].as_str().unwrap_or("");
        let tool = call["title"].as_str().or_else(|| call["kind"].as_str()).unwrap_or("ferramenta");
        self.denials.push(json!({ "tool_name": tool, "tool_input": { "file_path": path, "command": command } }));
        match pick(&["reject_once", "reject_always"]) {
            Some(option) => json!({ "outcome": "selected", "optionId": option }),
            None => json!({ "outcome": "cancelled" }),
        }
    }

    fn update(&mut self, update: &Value) {
        if self.replaying {
            return;
        }
        match update["sessionUpdate"].as_str() {
            Some("agent_message_chunk") => {
                let id = update["messageId"].as_str().map(str::to_string);
                if id.is_some() && id != self.message_id {
                    self.flush();
                    self.message_id = id;
                }
                if let Some(text) = update["content"]["text"].as_str() {
                    self.message.push_str(text);
                }
            }
            // A tool call closes the text before it, which then shows as an intermediate step.
            Some("tool_call") => self.flush(),
            _ => {}
        }
    }

    fn flush(&mut self) {
        let text = std::mem::take(&mut self.message);
        if text.trim().is_empty() {
            return;
        }
        // A quota notice is not an answer: keep it out of the chat so the fallback kicks in.
        if !is_quota(&text) {
            emit(json!({ "type": "assistant", "message": { "content": [{ "type": "text", "text": text }] } }));
        }
        self.last_message = text;
    }
}

fn is_quota(text: &str) -> bool {
    let lower = text.to_lowercase();
    text.len() < 400 && ["quota", "rate limit", "resets in", "usage limit", "limite de uso"].iter().any(|w| lower.contains(w))
}

fn error_text(error: &Value) -> String {
    let message = error["message"].as_str().unwrap_or("erro do agente");
    if message.contains("auth") || error["code"] == -32000 {
        format!("O agente pediu login ({message}). Abra o agente no terminal e entre na sua conta.")
    } else {
        message.to_string()
    }
}

async fn turn(config: Config) -> Result<(), String> {
    let (program, args) = config.command.split_first().ok_or("agente sem comando")?;
    let mut command = if cfg!(windows) {
        // npm installs agents as .cmd shims; cmd resolves them like a terminal would.
        let mut c = Command::new("cmd");
        c.arg("/C").arg(program).args(args);
        c
    } else {
        let mut c = Command::new(program);
        c.args(args);
        c
    };
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let mut child = command
        .current_dir(&config.cwd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("não consegui abrir {program}: {e}"))?;
    let mut conn = Conn {
        stdin: child.stdin.take().ok_or("sem entrada do agente")?,
        lines: BufReader::new(child.stdout.take().ok_or("sem saída do agente")?).lines(),
        next_id: 0,
        auto_mode: config.auto_mode,
        replaying: false,
        message: String::new(),
        message_id: None,
        last_message: String::new(),
        denials: Vec::new(),
    };

    let init = conn
        .request("initialize", json!({
            "protocolVersion": 1,
            "clientCapabilities": { "fs": { "readTextFile": false, "writeTextFile": false }, "terminal": false },
            "clientInfo": { "name": "chel", "title": "Chel", "version": env!("CARGO_PKG_VERSION") },
        }))
        .await
        .map_err(|e| format!("o agente não respondeu ao ACP: {}", error_text(&e)))?;
    let caps = &init["agentCapabilities"];
    let cwd = config.cwd.to_string_lossy().to_string();

    // Continue the earlier session when the agent can; otherwise start a new one.
    let mut session = None;
    if let Some(id) = config.resume_id.as_ref() {
        let params = json!({ "sessionId": id, "cwd": cwd, "mcpServers": [] });
        if caps["sessionCapabilities"]["resume"].as_bool() == Some(true) || caps["sessionCapabilities"]["resume"].is_object() {
            if conn.request("session/resume", params.clone()).await.is_ok() {
                session = Some(id.clone());
            }
        }
        if session.is_none() && caps["loadSession"].as_bool() == Some(true) {
            conn.replaying = true;
            let loaded = conn.request("session/load", params).await;
            conn.replaying = false;
            if loaded.is_ok() {
                session = Some(id.clone());
            }
        }
    }
    let session = match session {
        Some(id) => id,
        None => {
            let created = conn
                .request("session/new", json!({ "cwd": cwd, "mcpServers": [] }))
                .await
                .map_err(|e| error_text(&e))?;
            created["sessionId"].as_str().ok_or("o agente não criou a sessão")?.to_string()
        }
    };
    emit(json!({ "type": "system", "subtype": "init", "session_id": session, "model": config.model }));

    let done = conn
        .request("session/prompt", json!({ "sessionId": session, "prompt": [{ "type": "text", "text": config.prompt }] }))
        .await
        .map_err(|e| error_text(&e))?;
    conn.flush();
    let stop = done["stopReason"].as_str().unwrap_or("end_turn");
    // Some agents report "quota reached" as a normal message; it must count as a failure
    // so Chel hands the turn to another AI.
    let quota = is_quota(&conn.last_message);
    let mut result = json!({
        "type": "result",
        "is_error": quota || stop == "refusal" || conn.last_message.is_empty() && stop != "end_turn",
        "result": if conn.last_message.is_empty() { format!("O agente terminou sem resposta ({stop}).") } else { conn.last_message.clone() },
    });
    if !conn.denials.is_empty() {
        result["permission_denials"] = Value::Array(conn.denials.clone());
    }
    emit(result);
    drop(conn);
    let _ = child.kill().await;
    Ok(())
}
