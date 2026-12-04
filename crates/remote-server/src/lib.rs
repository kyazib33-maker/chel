pub mod tunnel;

use antigravity_adapter::{
    build_process_spec as build_antigravity_spec, default_cache_path, read_workspace_conversation,
    AntigravityRequest,
};
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path, State,
    },
    http::{header::AUTHORIZATION, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use claude_code_adapter::{ClaudeApprovalBridge, ClaudeCodeManager, ClaudeStartRequest};
use codex_app_server::{CodexAppServerManager, CodexApprovalBridge, CodexStartRequest};
use futures_util::StreamExt;
use permission_engine::PermissionRequest;
use process_manager::ProcessManager;
use provider_adapters::build_process_spec;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use session_manager::{ManagedSession, SessionRegistry};
use session_manager::{RecoveryMode, SessionProvider};
use sha2::{Digest, Sha256};
use shared_protocol::{
    AgentLaunchRequest, ProviderId, TaskEvent, TaskEventPayload, TaskId, TaskSnapshot,
};
use std::{
    collections::VecDeque,
    net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket},
    path::{Path as FsPath, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use thiserror::Error;
use tokio::{
    net::TcpListener,
    sync::{broadcast, Mutex as AsyncMutex},
    task::JoinHandle,
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use usage_monitor::{UsageMonitor, UsageSnapshot};
use uuid::Uuid;
use workflow_engine::{WorkflowDefinition, WorkflowStore};
use workflow_runner::{
    WorkflowCheckpoint, WorkflowCheckpointStore, WorkflowProgressEvent, WorkflowRunPolicy,
    WorkflowRunRequest, WorkflowRunResult, WorkflowRunStore, WorkflowRunner,
};

const DEFAULT_PORT: u16 = 17_891;
const PAIRING_TTL_SECONDS: i64 = 180;
const EVENT_JOURNAL_CAPACITY: usize = 4_096;
const WS_AUTH_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_WS_FRAME_BYTES: usize = 64 * 1024;

#[derive(Debug, Error)]
pub enum RemoteServerError {
    #[error("não foi possível inicializar o banco de dispositivos: {0}")]
    Database(String),
    #[error("não foi possível iniciar o servidor remoto: {0}")]
    Bind(String),
    #[error("servidor remoto ainda não está iniciado")]
    NotRunning,
    #[error("servidor remoto já está iniciado")]
    AlreadyRunning,
}

#[derive(Debug, Clone, Serialize)]
pub struct RemoteServerInfo {
    pub running: bool,
    pub port: u16,
    pub lan_enabled: bool,
    pub endpoints: Vec<String>,
    pub security_notice: String,
    /// Public HTTPS address of the Cloudflare tunnel, once it is up.
    #[serde(default)]
    pub tunnel_url: Option<String>,
    /// Why the tunnel is not up (download or start failure), if known.
    #[serde(default)]
    pub tunnel_error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PairingInfo {
    pub version: u8,
    pub endpoints: Vec<String>,
    pub pairing_code: String,
    pub expires_at: DateTime<Utc>,
    /// Compact JSON to be rendered as a QR by the Desktop UI.
    pub qr_payload: String,
    /// Short codes to type on the phone, one per reachable address.
    pub short_codes: Vec<ShortCode>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ShortCode {
    pub label: String,
    pub endpoint: String,
    pub code: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PairedDevice {
    pub id: String,
    pub name: String,
    pub created_at: String,
    pub last_seen_at: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PairResponse {
    pub device_id: String,
    pub device_token: String,
    pub server_time: DateTime<Utc>,
    /// Per-device secret the phone uses to check it is talking to this PC (see `host_proof`)
    /// before sending its token to an address read from the board.
    pub host_key: String,
}

#[derive(Debug, Clone)]
pub struct RemoteServerConfig {
    pub enable_lan: bool,
    pub port: u16,
    pub allowed_root: PathBuf,
}

impl Default for RemoteServerConfig {
    fn default() -> Self {
        Self {
            enable_lan: false,
            port: DEFAULT_PORT,
            allowed_root: std::env::var_os("USERPROFILE")
                .or_else(|| std::env::var_os("HOME"))
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(".")),
        }
    }
}

/// Mirror of the desktop chat for paired phones. The desktop window publishes
/// its conversations here and receives commands (send, new chat…) back.
#[derive(Clone)]
pub struct ChatBridge {
    state: Arc<std::sync::RwLock<serde_json::Value>>,
    commands: broadcast::Sender<serde_json::Value>,
}

impl Default for ChatBridge {
    fn default() -> Self { Self::new() }
}

impl ChatBridge {
    pub fn new() -> Self {
        let (commands, _) = broadcast::channel(64);
        Self { state: Arc::new(std::sync::RwLock::new(serde_json::json!({ "chats": [], "working": [], "quotas": [] }))), commands }
    }
    /// Replaces the snapshot phones see.
    pub fn publish(&self, state: serde_json::Value) {
        if let Ok(mut guard) = self.state.write() { *guard = state; }
    }
    /// Commands sent by phones, to be executed by the desktop window.
    pub fn subscribe_commands(&self) -> broadcast::Receiver<serde_json::Value> { self.commands.subscribe() }
    fn snapshot(&self) -> serde_json::Value { self.state.read().map(|g| g.clone()).unwrap_or_default() }
    fn command(&self, command: serde_json::Value) -> Result<(), ApiError> {
        let command = sanitize_chat_command(&command)?;
        self.commands.send(command).map(|_| ()).map_err(|_| ApiError::bad_request("o Chel do computador não está aberto"))
    }
}

/// Keeps only the fields each phone command needs, as short strings. Access settings (extra
/// folders, tools, auto mode, agent command lines) never travel from the phone: the desktop
/// builds every launch from its own state.
fn sanitize_chat_command(command: &serde_json::Value) -> Result<serde_json::Value, ApiError> {
    let kind = command.get("type").and_then(|t| t.as_str()).unwrap_or_default();
    let fields: &[&str] = match kind {
        "send" => &["chat_id", "prompt", "provider", "title"],
        "new_chat" | "delete_chat" | "pin_chat" | "toggle_auto" => &["chat_id"],
        "rename_chat" => &["chat_id", "title"],
        "set_folder" => &["chat_id", "folder"],
        "allow_retry" => &["chat_id", "turn_id"],
        "cancel" => &["task_id"],
        _ => return Err(ApiError::bad_request("comando de chat desconhecido")),
    };
    let mut clean = serde_json::Map::new();
    clean.insert("type".into(), kind.into());
    for field in fields {
        match command.get(*field) {
            None | Some(serde_json::Value::Null) => {}
            Some(serde_json::Value::String(value)) => {
                let limit = if *field == "prompt" { 200_000 } else { 1_000 };
                if value.len() > limit { return Err(ApiError::bad_request(format!("{field} longo demais"))); }
                clean.insert((*field).into(), value.clone().into());
            }
            Some(_) => return Err(ApiError::bad_request(format!("{field} deve ser texto"))),
        }
    }
    // Only the built-in AIs can be forced from the phone; anything else means automatic choice.
    if let Some(provider) = clean.get("provider").and_then(|p| p.as_str()) {
        if !["auto", "claude_code", "codex", "antigravity"].contains(&provider) {
            clean.insert("provider".into(), "auto".into());
        }
    }
    Ok(serde_json::Value::Object(clean))
}

#[derive(Clone)]
pub struct RemoteServerController {
    processes: ProcessManager,
    usage: UsageMonitor,
    workflows: WorkflowStore,
    workflow_runner: WorkflowRunner,
    workflow_history: WorkflowRunStore,
    approvals: CodexApprovalBridge,
    claude_approvals: ClaudeApprovalBridge,
    claude_manager: ClaudeCodeManager,
    codex_manager: CodexAppServerManager,
    sessions: SessionRegistry,
    db_path: PathBuf,
    allowed_root: PathBuf,
    chat: ChatBridge,
    active: Arc<AsyncMutex<Option<RemoteServer>>>,
}

impl RemoteServerController {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        processes: ProcessManager,
        usage: UsageMonitor,
        workflows: WorkflowStore,
        workflow_runner: WorkflowRunner,
        workflow_history: WorkflowRunStore,
        approvals: CodexApprovalBridge,
        claude_approvals: ClaudeApprovalBridge,
        claude_manager: ClaudeCodeManager,
        codex_manager: CodexAppServerManager,
        sessions: SessionRegistry,
        db_path: PathBuf,
        allowed_root: PathBuf,
    ) -> Self {
        Self {
            processes,
            usage,
            workflows,
            workflow_runner,
            workflow_history,
            approvals,
            claude_approvals,
            claude_manager,
            codex_manager,
            sessions,
            db_path,
            allowed_root,
            chat: ChatBridge::new(),
            active: Arc::new(AsyncMutex::new(None)),
        }
    }

    pub fn chat(&self) -> ChatBridge { self.chat.clone() }

    pub async fn start(&self, enable_lan: bool) -> Result<RemoteServerInfo, RemoteServerError> {
        let mut active = self.active.lock().await;
        if active.is_some() {
            return Err(RemoteServerError::AlreadyRunning);
        }
        let config = RemoteServerConfig {
            enable_lan,
            port: DEFAULT_PORT,
            allowed_root: self.allowed_root.clone(),
        };
        let server = RemoteServer::start(
            config,
            self.processes.clone(),
            self.usage.clone(),
            self.workflows.clone(),
            self.workflow_runner.clone(),
            self.workflow_history.clone(),
            self.approvals.clone(),
            self.claude_approvals.clone(),
            self.claude_manager.clone(),
            self.codex_manager.clone(),
            self.sessions.clone(),
            self.db_path.clone(),
            self.chat.clone(),
        )
        .await?;
        let info = server.info();
        *active = Some(server);
        Ok(info)
    }

    pub async fn stop(&self) -> Result<(), RemoteServerError> {
        let mut active = self.active.lock().await;
        let server = active.take().ok_or(RemoteServerError::NotRunning)?;
        server.stop().await;
        Ok(())
    }

    pub async fn info(&self) -> RemoteServerInfo {
        self.active
            .lock()
            .await
            .as_ref()
            .map(RemoteServer::info)
            .unwrap_or(RemoteServerInfo {
                running: false,
                port: DEFAULT_PORT,
                lan_enabled: false,
                endpoints: Vec::new(),
                tunnel_url: None,
                tunnel_error: None,
                security_notice:
                    "Servidor desligado. O servidor inicia apenas após ação explícita.".into(),
            })
    }

    pub async fn create_pairing(&self) -> Result<PairingInfo, RemoteServerError> {
        let active = self.active.lock().await;
        let server = active.as_ref().ok_or(RemoteServerError::NotRunning)?;
        server.create_pairing().await
    }

    pub async fn list_devices(&self) -> Result<Vec<PairedDevice>, RemoteServerError> {
        let active = self.active.lock().await;
        let server = active.as_ref().ok_or(RemoteServerError::NotRunning)?;
        server.state.devices.list().await
    }

    pub async fn revoke_device(&self, id: String) -> Result<(), RemoteServerError> {
        let active = self.active.lock().await;
        let server = active.as_ref().ok_or(RemoteServerError::NotRunning)?;
        server.revoke_device(id).await
    }
}

struct RemoteServer {
    info: RemoteServerInfo,
    tunnel: Option<tunnel::Tunnel>,
    board: Option<tunnel::Board>,
    state: Arc<AppState>,
    shutdown: CancellationToken,
    server_task: JoinHandle<()>,
    forwarder_task: JoinHandle<()>,
}

impl RemoteServer {
    #[allow(clippy::too_many_arguments)]
    async fn start(
        config: RemoteServerConfig,
        processes: ProcessManager,
        usage: UsageMonitor,
        workflows: WorkflowStore,
        workflow_runner: WorkflowRunner,
        workflow_history: WorkflowRunStore,
        approvals: CodexApprovalBridge,
        claude_approvals: ClaudeApprovalBridge,
        claude_manager: ClaudeCodeManager,
        codex_manager: CodexAppServerManager,
        sessions: SessionRegistry,
        db_path: PathBuf,
        chat: ChatBridge,
    ) -> Result<Self, RemoteServerError> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| RemoteServerError::Database(error.to_string()))?;
        }
        let checkpoint_dir = db_path
            .parent()
            .unwrap_or_else(|| FsPath::new("."))
            .join("workflow-checkpoints");
        let data_dir = db_path.parent().map(FsPath::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
        let devices = DeviceStore::open(db_path)?;
        let mut process_events = processes.subscribe();
        // Phones reach Chel through the Cloudflare tunnel (HTTPS), or through Tailscale when it
        // is on. Never listen on the Wi-Fi/LAN address: that traffic would not be encrypted.
        let tailscale = if config.enable_lan { tailscale_address().await } else { None };
        let bind_ip = tailscale.unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
        let bind_addr = SocketAddr::new(bind_ip, config.port);
        let listener = TcpListener::bind(bind_addr)
            .await
            .map_err(|error| RemoteServerError::Bind(error.to_string()))?;
        let actual_addr = listener
            .local_addr()
            .map_err(|error| RemoteServerError::Bind(error.to_string()))?;
        let endpoints = vec![format!("http://{}:{}", actual_addr.ip(), actual_addr.port())];
        let board = if config.enable_lan {
            tunnel::Board::load_or_create(&data_dir).map_err(|e| RemoteServerError::Database(e.to_string())).ok()
        } else {
            None
        };
        let tunnel = board.clone().map(|board| tunnel::Tunnel::start(actual_addr, data_dir.clone(), board));
        let info = RemoteServerInfo {
            running: true,
            port: actual_addr.port(),
            lan_enabled: config.enable_lan,
            endpoints,
            tunnel_url: None,
            tunnel_error: None,
            security_notice: if config.enable_lan {
                "O celular conecta por um túnel HTTPS da Cloudflare (cifrado), em casa ou fora; o endereço vai cifrado para o celular. Todo acesso exige a chave do aparelho.".into()
            } else {
                "Servidor restrito a localhost; dispositivos móveis não conseguem acessá-lo até habilitar LAN/Tailscale.".into()
            },
        };

        let (workflow_event_tx, _) = broadcast::channel(512);
        let state = Arc::new(AppState {
            processes: processes.clone(),
            usage,
            workflows,
            workflow_runner,
            workflow_history,
            workflow_executions: WorkflowExecutionRegistry::default(),
            workflow_events: workflow_event_tx,
            checkpoint_dir,
            approvals,
            claude_approvals,
            claude_manager: claude_manager.clone(),
            codex_manager: codex_manager.clone(),
            sessions: sessions.clone(),
            devices,
            pairing: AsyncMutex::new(None),
            allowed_root: canonical_or_original(config.allowed_root),
            hub: EventHub::new(),
            chat,
            revocations: broadcast::channel(16).0,
            local_endpoints: info.endpoints.clone(),
            tunnel_url: tunnel.as_ref().map(|t| t.url.clone()),
        });
        let router = Router::new()
            .route("/health", get(health))
            .route("/api/v1/chat/state", get(get_chat_state))
            .route("/api/v1/chat/command", post(post_chat_command))
            .route("/api/v1/pair", post(pair_device))
            .route("/api/v1/host-proof", post(host_proof_handler))
            .route("/api/v1/host-key", post(host_key_handler))
            .route("/api/v1/tasks", get(list_tasks).post(start_task))
            .route("/api/v1/tasks/{id}", get(get_task).delete(cancel_task))
            .route("/api/v1/usage", get(get_usage))
            .route("/api/v1/workflows", get(list_workflows))
            .route("/api/v1/workflows/{id}/run", post(start_remote_workflow))
            .route(
                "/api/v1/workflow-executions",
                get(list_remote_workflow_executions),
            )
            .route(
                "/api/v1/workflow-checkpoints",
                get(list_remote_workflow_checkpoints),
            )
            .route(
                "/api/v1/workflow-executions/{id}/cancel",
                post(cancel_remote_workflow),
            )
            .route("/api/v1/approvals", get(list_approvals))
            .route("/api/v1/sessions", get(list_managed_sessions))
            .route("/api/v1/providers", get(list_provider_capabilities))
            .route("/api/v1/sessions/{id}/resume", post(resume_managed_session))
            .route("/api/v1/sessions/{id}/messages", post(send_session_message))
            .route("/api/v1/sessions/{id}/stop", post(stop_managed_session))
            .route("/api/v1/approvals/{id}/decision", post(decide_approval))
            .route("/api/v1/devices", get(list_devices))
            .route("/ws", get(websocket_handler))
            .with_state(state.clone());

        let shutdown = CancellationToken::new();
        let server_shutdown = shutdown.clone();
        let server_task = tokio::spawn(async move {
            let result = axum::serve(listener, router)
                .with_graceful_shutdown(server_shutdown.cancelled_owned())
                .await;
            if let Err(error) = result {
                warn!(%error, "remote server stopped with an error");
            }
        });

        let relay_state = state.clone();
        let forwarder_task = tokio::spawn(async move {
            loop {
                match process_events.recv().await {
                    Ok(event) => relay_state.hub.publish(event).await,
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!(
                            skipped,
                            "remote event relay lagged; connected clients will need a snapshot"
                        );
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        info!(
            port = actual_addr.port(),
            lan = config.enable_lan,
            "remote server started"
        );
        Ok(Self {
            info,
            tunnel,
            board,
            state,
            shutdown,
            server_task,
            forwarder_task,
        })
    }

    fn info(&self) -> RemoteServerInfo {
        let mut info = self.info.clone();
        if let Some(t) = self.tunnel.as_ref() {
            info.tunnel_url = t.url.try_read().ok().and_then(|u| u.clone());
            info.tunnel_error = t.error.try_read().ok().and_then(|e| e.clone());
        }
        info
    }

    async fn create_pairing(&self) -> Result<PairingInfo, RemoteServerError> {
        let code = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let secret: [u8; 4] = Uuid::new_v4().as_bytes()[..4].try_into().unwrap_or([0; 4]);
        let short_secret = hex::encode(secret);
        let expires_at = Utc::now() + ChronoDuration::seconds(PAIRING_TTL_SECONDS);
        let mut pairing = self.state.pairing.lock().await;
        *pairing = Some(PairingChallenge {
            code: code.clone(),
            short_secret,
            expires_at,
            failures: 0,
        });
        let short_codes: Vec<ShortCode> = self.info.endpoints.iter().filter_map(|endpoint| {
            let rest = endpoint.strip_prefix("http://")?;
            let (host, port) = rest.rsplit_once(':')?;
            let ip: Ipv4Addr = host.parse().ok()?;
            if !is_tailscale_ip(&IpAddr::V4(ip)) { return None; }
            let label = "Tailscale";
            Some(ShortCode { label: label.into(), endpoint: endpoint.clone(), code: short_pairing_code(ip, port.parse().ok()?, secret) })
        }).collect();
        // The tunnel address goes first; Tailscale (when on) stays as a second way in.
        let mut endpoints: Vec<String> = Vec::new();
        if let Some(t) = self.tunnel.as_ref() {
            match t.wait_url(std::time::Duration::from_secs(30)).await {
                Some(url) => endpoints.push(url),
                None => {
                    let why = t.error.read().await.clone().unwrap_or_else(|| "sem resposta da Cloudflare".into());
                    if short_codes.is_empty() {
                        return Err(RemoteServerError::Bind(format!("O túnel para o celular ainda não ficou pronto ({why}). Confira a internet e tente de novo.")));
                    }
                }
            }
        }
        endpoints.extend(short_codes.iter().map(|c| c.endpoint.clone()));
        let payload = serde_json::json!({
            "version": 2,
            "endpoints": endpoints,
            "pairing_code": code,
            "expires_at": expires_at,
            "board": self.board.as_ref().map(|b| serde_json::json!({ "topic": b.topic, "key": b.key })),
        });
        let qr_payload = serde_json::to_string(&payload)
            .map_err(|error| RemoteServerError::Database(error.to_string()))?;
        Ok(PairingInfo {
            version: 2,
            endpoints,
            pairing_code: code,
            expires_at,
            qr_payload,
            short_codes,
        })
    }

    async fn revoke_device(&self, id: String) -> Result<(), RemoteServerError> {
        self.state.devices.revoke(id.clone()).await?;
        // Close the WebSockets this device still has open (requests are checked one by one).
        let _ = self.state.revocations.send(id);
        Ok(())
    }

    async fn stop(self) {
        if let Some(t) = self.tunnel.as_ref() { t.stop(); }
        self.shutdown.cancel();
        self.forwarder_task.abort();
        let _ = timeout(Duration::from_secs(3), self.server_task).await;
    }
}

struct PairingChallenge {
    code: String,
    /// Hex secret carried inside the short typed code (CHEL-XXXX-…).
    short_secret: String,
    expires_at: DateTime<Utc>,
    failures: u8,
}

/// Wrong codes allowed before the pairing is cancelled (the short code has 32 bits of secret).
const MAX_PAIRING_FAILURES: u8 = 5;
const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Packs an IPv4 address, a port and a 4-byte secret into "CHEL-XXXX-XXXX-XXXX-XXXX".
pub fn short_pairing_code(ip: Ipv4Addr, port: u16, secret: [u8; 4]) -> String {
    let mut bytes = Vec::with_capacity(10);
    bytes.extend_from_slice(&ip.octets());
    bytes.extend_from_slice(&port.to_be_bytes());
    bytes.extend_from_slice(&secret);
    let mut bits: u64 = 0; let mut nbits = 0; let mut out = String::new();
    for b in bytes {
        bits = (bits << 8) | b as u64; nbits += 8;
        while nbits >= 5 { nbits -= 5; out.push(CROCKFORD[((bits >> nbits) & 31) as usize] as char); }
    }
    if nbits > 0 { out.push(CROCKFORD[((bits << (5 - nbits)) & 31) as usize] as char); }
    let groups: Vec<String> = out.as_bytes().chunks(4).map(|c| String::from_utf8_lossy(c).into_owned()).collect();
    format!("CHEL-{}", groups.join("-"))
}

#[derive(Debug, Clone, Serialize)]
struct RemoteWorkflowExecution {
    run_id: Uuid,
    workflow_id: Uuid,
    workflow_name: String,
    status: String,
    started_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    events: Vec<WorkflowProgressEvent>,
    result: Option<WorkflowRunResult>,
    error: Option<String>,
}

#[derive(Clone, Default)]
struct WorkflowExecutionRegistry {
    snapshots: Arc<AsyncMutex<std::collections::HashMap<Uuid, RemoteWorkflowExecution>>>,
    cancellations:
        Arc<AsyncMutex<std::collections::HashMap<Uuid, tokio::sync::watch::Sender<bool>>>>,
}

struct AppState {
    processes: ProcessManager,
    usage: UsageMonitor,
    workflows: WorkflowStore,
    workflow_runner: WorkflowRunner,
    workflow_history: WorkflowRunStore,
    workflow_executions: WorkflowExecutionRegistry,
    workflow_events: broadcast::Sender<WorkflowProgressEvent>,
    checkpoint_dir: PathBuf,
    approvals: CodexApprovalBridge,
    claude_approvals: ClaudeApprovalBridge,
    claude_manager: ClaudeCodeManager,
    codex_manager: CodexAppServerManager,
    sessions: SessionRegistry,
    devices: DeviceStore,
    pairing: AsyncMutex<Option<PairingChallenge>>,
    allowed_root: PathBuf,
    hub: EventHub,
    chat: ChatBridge,
    /// Ids of devices just revoked: their open WebSockets close on receipt.
    revocations: broadcast::Sender<String>,
    /// Addresses of this PC (local/Tailscale endpoints and the live tunnel URL). The PC only
    /// proves its identity for these, so a fake server cannot relay the proof.
    local_endpoints: Vec<String>,
    tunnel_url: Option<Arc<tokio::sync::RwLock<Option<String>>>>,
}

impl AppState {
    async fn is_own_endpoint(&self, endpoint: &str) -> bool {
        let wanted = normalize_endpoint(endpoint);
        if self.local_endpoints.iter().any(|own| normalize_endpoint(own) == wanted) {
            return true;
        }
        match self.tunnel_url.as_ref() {
            Some(url) => url.read().await.as_deref().map(normalize_endpoint) == Some(wanted),
            None => false,
        }
    }
}

fn normalize_endpoint(endpoint: &str) -> String {
    endpoint.trim().trim_end_matches('/').to_ascii_lowercase()
}

#[derive(Clone)]
struct DeviceStore {
    connection: Arc<Mutex<Connection>>,
}

impl DeviceStore {
    fn open(path: PathBuf) -> Result<Self, RemoteServerError> {
        let connection = Connection::open(path)
            .map_err(|error| RemoteServerError::Database(error.to_string()))?;
        connection
            .busy_timeout(Duration::from_secs(2))
            .map_err(|error| RemoteServerError::Database(error.to_string()))?;
        connection
            .execute_batch(
                "PRAGMA journal_mode=WAL;
             PRAGMA foreign_keys=ON;
             CREATE TABLE IF NOT EXISTS paired_devices (
                id TEXT PRIMARY KEY NOT NULL,
                name TEXT NOT NULL,
                token_hash TEXT NOT NULL UNIQUE,
                created_at TEXT NOT NULL,
                last_seen_at TEXT,
                revoked_at TEXT
             );",
            )
            .map_err(|error| RemoteServerError::Database(error.to_string()))?;
        // Devices paired before host keys existed have none; it is created on first request.
        let has_host_key = connection
            .prepare("SELECT 1 FROM pragma_table_info('paired_devices') WHERE name='host_key'")
            .and_then(|mut statement| statement.exists([]))
            .map_err(|error| RemoteServerError::Database(error.to_string()))?;
        if !has_host_key {
            connection
                .execute_batch("ALTER TABLE paired_devices ADD COLUMN host_key TEXT;")
                .map_err(|error| RemoteServerError::Database(error.to_string()))?;
        }
        Ok(Self {
            connection: Arc::new(Mutex::new(connection)),
        })
    }

    /// Stores a new device; returns its id and host key.
    async fn add(&self, name: String, token: &str) -> Result<(String, String), ApiError> {
        let store = self.clone();
        let token_hash = hash_token(token);
        tokio::task::spawn_blocking(move || {
            let id = Uuid::new_v4().to_string();
            let host_key = new_host_key();
            let now = Utc::now().to_rfc3339();
            let connection = store.connection.lock().map_err(|_| ApiError::internal("database mutex poisoned"))?;
            connection.execute(
                "INSERT INTO paired_devices(id, name, token_hash, created_at, host_key) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![id, name, token_hash, now, host_key],
            ).map_err(|error| ApiError::internal(error.to_string()))?;
            Ok((id, host_key))
        }).await.map_err(|error| ApiError::internal(error.to_string()))?
    }

    /// Host key of an active device, creating it for devices paired before host keys existed.
    async fn ensure_host_key(&self, device_id: String) -> Result<String, ApiError> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            let connection = store.connection.lock().map_err(|_| ApiError::internal("database mutex poisoned"))?;
            connection.execute(
                "UPDATE paired_devices SET host_key=?1 WHERE id=?2 AND host_key IS NULL AND revoked_at IS NULL",
                params![new_host_key(), device_id],
            ).map_err(|error| ApiError::internal(error.to_string()))?;
            connection.query_row(
                "SELECT host_key FROM paired_devices WHERE id=?1 AND revoked_at IS NULL",
                params![device_id],
                |row| row.get::<_, Option<String>>(0),
            ).optional().map_err(|error| ApiError::internal(error.to_string()))?
                .flatten()
                .ok_or_else(|| ApiError::unauthorized("device token inválido ou revogado"))
        }).await.map_err(|error| ApiError::internal(error.to_string()))?
    }

    /// Host key of an active device, if it has one.
    async fn host_key(&self, device_id: String) -> Result<Option<String>, ApiError> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            let connection = store.connection.lock().map_err(|_| ApiError::internal("database mutex poisoned"))?;
            connection.query_row(
                "SELECT host_key FROM paired_devices WHERE id=?1 AND revoked_at IS NULL",
                params![device_id],
                |row| row.get::<_, Option<String>>(0),
            ).optional().map(Option::flatten).map_err(|error| ApiError::internal(error.to_string()))
        }).await.map_err(|error| ApiError::internal(error.to_string()))?
    }

    async fn authenticate(&self, token: &str) -> Result<DeviceIdentity, ApiError> {
        let store = self.clone();
        let token_hash = hash_token(token);
        tokio::task::spawn_blocking(move || {
            let connection = store
                .connection
                .lock()
                .map_err(|_| ApiError::internal("database mutex poisoned"))?;
            let row = connection.query_row(
                "SELECT id, name FROM paired_devices WHERE token_hash=?1 AND revoked_at IS NULL",
                params![token_hash],
                |row| Ok(DeviceIdentity { id: row.get(0)?, name: row.get(1)? }),
            ).optional().map_err(|error| ApiError::internal(error.to_string()))?;
            let device =
                row.ok_or_else(|| ApiError::unauthorized("device token inválido ou revogado"))?;
            let now = Utc::now().to_rfc3339();
            connection
                .execute(
                    "UPDATE paired_devices SET last_seen_at=?1 WHERE id=?2",
                    params![now, device.id],
                )
                .map_err(|error| ApiError::internal(error.to_string()))?;
            Ok(device)
        })
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?
    }

    async fn list(&self) -> Result<Vec<PairedDevice>, RemoteServerError> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            let connection = store.connection.lock().map_err(|_| RemoteServerError::Database("database mutex poisoned".into()))?;
            let mut statement = connection.prepare(
                "SELECT id, name, created_at, last_seen_at FROM paired_devices WHERE revoked_at IS NULL ORDER BY created_at DESC"
            ).map_err(|error| RemoteServerError::Database(error.to_string()))?;
            let rows = statement.query_map([], |row| Ok(PairedDevice {
                id: row.get(0)?, name: row.get(1)?, created_at: row.get(2)?, last_seen_at: row.get(3)?,
            })).map_err(|error| RemoteServerError::Database(error.to_string()))?;
            rows.collect::<Result<Vec<_>, _>>().map_err(|error| RemoteServerError::Database(error.to_string()))
        }).await.map_err(|error| RemoteServerError::Database(error.to_string()))?
    }

    async fn revoke(&self, id: String) -> Result<(), RemoteServerError> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            let connection = store
                .connection
                .lock()
                .map_err(|_| RemoteServerError::Database("database mutex poisoned".into()))?;
            connection
                .execute(
                    "UPDATE paired_devices SET revoked_at=?1 WHERE id=?2",
                    params![Utc::now().to_rfc3339(), id],
                )
                .map_err(|error| RemoteServerError::Database(error.to_string()))?;
            Ok(())
        })
        .await
        .map_err(|error| RemoteServerError::Database(error.to_string()))?
    }
}

#[derive(Debug, Clone)]
struct DeviceIdentity {
    id: String,
    name: String,
}

fn hash_token(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

fn new_host_key() -> String {
    use base64::Engine;
    use chacha20poly1305::aead::{KeyInit, OsRng};
    base64::engine::general_purpose::STANDARD.encode(chacha20poly1305::XChaCha20Poly1305::generate_key(&mut OsRng))
}

/// What the PC signs to prove who it is: the device, the address the phone used and its nonce.
fn host_proof_binding(device_id: &str, endpoint: &str, nonce: &str) -> String {
    format!("chel-host-proof-v1
{device_id}
{}
{nonce}", normalize_endpoint(endpoint))
}

/// base64(24-byte nonce || tag): XChaCha20-Poly1305 over an empty message with the binding as
/// associated data, under the device's host key. Only this PC and that phone know the key, so
/// a server that saw the QR (board key) or was revoked cannot produce it.
fn host_proof(host_key: &str, binding: &str, aead_nonce: [u8; 24]) -> Option<String> {
    use base64::Engine;
    use chacha20poly1305::aead::{Aead, KeyInit, Payload};
    let key = base64::engine::general_purpose::STANDARD.decode(host_key).ok()?;
    let cipher = chacha20poly1305::XChaCha20Poly1305::new_from_slice(&key).ok()?;
    let tag = cipher
        .encrypt(chacha20poly1305::XNonce::from_slice(&aead_nonce), Payload { msg: b"", aad: binding.as_bytes() })
        .ok()?;
    let mut out = aead_nonce.to_vec();
    out.extend(tag);
    Some(base64::engine::general_purpose::STANDARD.encode(out))
}

#[derive(Debug, Clone, Serialize)]
struct JournalItem {
    sequence: u64,
    event: TaskEvent,
}

struct EventJournalState {
    next_sequence: u64,
    entries: VecDeque<JournalItem>,
}

struct EventHub {
    journal: Mutex<EventJournalState>,
    sender: broadcast::Sender<JournalItem>,
}

impl EventHub {
    fn new() -> Self {
        let (sender, _) = broadcast::channel(2_048);
        Self {
            journal: Mutex::new(EventJournalState {
                next_sequence: 0,
                entries: VecDeque::new(),
            }),
            sender,
        }
    }

    async fn publish(&self, event: TaskEvent) {
        let item = {
            let mut journal = self.journal.lock().expect("event journal mutex poisoned");
            journal.next_sequence += 1;
            let item = JournalItem {
                sequence: journal.next_sequence,
                event,
            };
            journal.entries.push_back(item.clone());
            while journal.entries.len() > EVENT_JOURNAL_CAPACITY {
                journal.entries.pop_front();
            }
            item
        };
        let _ = self.sender.send(item);
    }

    async fn replay_after(&self, last_sequence: u64) -> Option<(u64, Vec<JournalItem>)> {
        let journal = self.journal.lock().ok()?;
        let high_water = journal.next_sequence;
        let oldest = journal
            .entries
            .front()
            .map(|item| item.sequence)
            .unwrap_or(high_water + 1);
        if last_sequence > high_water || last_sequence.saturating_add(1) < oldest {
            return None;
        }
        Some((
            high_water,
            journal
                .entries
                .iter()
                .filter(|item| item.sequence > last_sequence)
                .cloned()
                .collect(),
        ))
    }

    async fn sequence(&self) -> u64 {
        self.journal
            .lock()
            .expect("event journal mutex poisoned")
            .next_sequence
    }
}

#[derive(Debug, Deserialize)]
struct PairRequest {
    pairing_code: String,
    device_name: String,
}

#[derive(Debug, Deserialize)]
struct WsAuthRequest {
    #[serde(rename = "type")]
    message_type: String,
    token: String,
    #[serde(default)]
    last_sequence: Option<u64>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
enum ServerMessage {
    Authenticated {
        device_id: String,
        device_name: String,
    },
    Snapshot {
        sequence: u64,
        tasks: Vec<TaskSnapshot>,
        usage: UsageSnapshot,
    },
    Replay {
        high_water: u64,
        events: Vec<JournalItem>,
    },
    Event {
        item: JournalItem,
    },
    Usage {
        usage: UsageSnapshot,
    },
    WorkflowEvent {
        event: WorkflowProgressEvent,
    },
    Pong,
    Error {
        code: String,
        message: String,
    },
}

#[derive(Debug, Serialize)]
struct HealthResponse {
    status: &'static str,
    protocol_version: u8,
}

#[derive(Debug, Error)]
#[error("{message}")]
struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
}

impl ApiError {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }
    fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", message)
    }
    fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, "forbidden", message)
    }
    fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "bad_request", message)
    }
    fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", message)
    }
    fn internal(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", message)
    }
    fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, "provider_conflict", message.into())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(serde_json::json!({"error": {"code": self.code, "message": self.message}})),
        )
            .into_response()
    }
}

async fn health() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        protocol_version: 1,
    })
}

async fn pair_device(
    State(state): State<Arc<AppState>>,
    Json(request): Json<PairRequest>,
) -> Result<Json<PairResponse>, ApiError> {
    if request.device_name.trim().is_empty() || request.device_name.trim().len() > 80 {
        return Err(ApiError::bad_request(
            "device_name deve possuir entre 1 e 80 caracteres",
        ));
    }
    let mut pairing = state.pairing.lock().await;
    let challenge = pairing
        .as_ref()
        .ok_or_else(|| ApiError::unauthorized("nenhum pareamento está ativo"))?;
    if challenge.expires_at < Utc::now() {
        *pairing = None;
        return Err(ApiError::unauthorized("código de pareamento expirado"));
    }
    let given = request.pairing_code.trim().to_ascii_lowercase();
    if challenge.code != request.pairing_code && challenge.short_secret != given {
        let failures = challenge.failures + 1;
        if failures >= MAX_PAIRING_FAILURES {
            *pairing = None;
            return Err(ApiError::unauthorized("muitas tentativas erradas; gere um código novo no computador"));
        }
        if let Some(c) = pairing.as_mut() { c.failures = failures; }
        return Err(ApiError::unauthorized("código de pareamento inválido"));
    }
    let token = format!("{}.{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let (device_id, host_key) = state
        .devices
        .add(request.device_name.trim().to_string(), &token)
        .await?;
    *pairing = None; // one-time challenge is consumed only after durable credential storage
    Ok(Json(PairResponse {
        device_id,
        device_token: token,
        server_time: Utc::now(),
        host_key,
    }))
}

#[derive(Debug, Deserialize)]
struct HostProofRequest {
    device_id: String,
    /// The address the phone is calling (its origin, e.g. https://x.trycloudflare.com).
    endpoint: String,
    /// The phone's random challenge.
    nonce: String,
}

/// Before sending its token to an address read from the board, the phone asks the server
/// there to prove it is this PC. No token travels in this request.
async fn host_proof_handler(
    State(state): State<Arc<AppState>>,
    Json(request): Json<HostProofRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if request.nonce.len() < 16 || request.nonce.len() > 128 || request.device_id.len() > 64 {
        return Err(ApiError::bad_request("pedido de prova inválido"));
    }
    // Sign only for this PC's own addresses: a fake server relaying the challenge here with
    // its own address gets nothing, and a proof for our address does not match theirs.
    if !state.is_own_endpoint(&request.endpoint).await {
        return Err(ApiError::forbidden("endereço não pertence a este computador"));
    }
    let host_key = state
        .devices
        .host_key(request.device_id.clone())
        .await?
        .ok_or_else(|| ApiError::not_found("aparelho desconhecido"))?;
    let aead_nonce: [u8; 24] = {
        use chacha20poly1305::aead::{AeadCore, OsRng};
        chacha20poly1305::XChaCha20Poly1305::generate_nonce(&mut OsRng).into()
    };
    let binding = host_proof_binding(&request.device_id, &request.endpoint, &request.nonce);
    let proof = host_proof(&host_key, &binding, aead_nonce)
        .ok_or_else(|| ApiError::internal("não consegui assinar a prova"))?;
    Ok(Json(serde_json::json!({ "proof": proof })))
}

/// Gives a device paired before host keys existed its key, over the address it already uses.
async fn host_key_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    let device = authenticate_headers(&state, &headers).await?;
    let host_key = state.devices.ensure_host_key(device.id).await?;
    Ok(Json(serde_json::json!({ "host_key": host_key })))
}

fn bearer_token(headers: &HeaderMap) -> Result<&str, ApiError> {
    let value = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| ApiError::unauthorized("Authorization Bearer ausente"))?;
    value
        .strip_prefix("Bearer ")
        .filter(|token| !token.trim().is_empty())
        .ok_or_else(|| ApiError::unauthorized("Authorization deve usar Bearer"))
}

async fn authenticate_headers(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<DeviceIdentity, ApiError> {
    state.devices.authenticate(bearer_token(headers)?).await
}

async fn get_chat_state(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    authenticate_headers(&state, &headers).await?;
    Ok(Json(state.chat.snapshot()))
}

async fn post_chat_command(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(command): Json<serde_json::Value>,
) -> Result<StatusCode, ApiError> {
    authenticate_headers(&state, &headers).await?;
    state.chat.command(command)?;
    Ok(StatusCode::ACCEPTED)
}

async fn list_tasks(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Vec<TaskSnapshot>>, ApiError> {
    authenticate_headers(&state, &headers).await?;
    Ok(Json(state.processes.list_tasks().await))
}

async fn get_task(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<TaskSnapshot>, ApiError> {
    authenticate_headers(&state, &headers).await?;
    let task_id = id
        .parse::<TaskId>()
        .map_err(|_| ApiError::bad_request("task id inválido"))?;
    state
        .processes
        .get_task(task_id)
        .await
        .map(Json)
        .ok_or_else(|| ApiError::not_found("tarefa não encontrada"))
}

/// What a remote client may ask for when starting a task. Access is decided by this PC:
/// extra folders, pre-approved tools and auto mode are never taken from the client, and an
/// ACP agent is named by id from the PC's own registry, never by command line.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoteTaskRequest {
    provider: ProviderId,
    prompt: String,
    cwd: PathBuf,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    resume_id: Option<String>,
    /// For provider "acp": an agent configured on this PC ("opencode", "gemini"…).
    #[serde(default)]
    acp_agent: Option<String>,
    // Accepted only to refuse them clearly when a client tries to set them.
    #[serde(default)]
    add_dirs: Vec<String>,
    #[serde(default)]
    allowed_tools: Vec<String>,
    #[serde(default)]
    auto_mode: bool,
    #[serde(default)]
    acp_command: Vec<String>,
}

/// Auto mode (no permission prompts, full access) is never granted to tasks started through
/// the remote API: it is a per-conversation choice kept on the PC.
const REMOTE_TASKS_MAY_USE_AUTO_MODE: bool = false;

/// A value that becomes a CLI argument (model, effort, session id): plain identifier only,
/// never something the CLI could read as an option.
fn plain_arg(value: Option<String>, field: &str) -> Result<Option<String>, ApiError> {
    let Some(value) = value else { return Ok(None) };
    let ok = !value.is_empty()
        && value.len() <= 200
        && !value.starts_with('-')
        && value.chars().all(|c| c.is_ascii_alphanumeric() || "._:/@-[]".contains(c));
    if ok { Ok(Some(value)) } else { Err(ApiError::bad_request(format!("{field} inválido"))) }
}

fn remote_launch_request(
    request: RemoteTaskRequest,
    allowed_root: &FsPath,
) -> Result<AgentLaunchRequest, ApiError> {
    if !request.add_dirs.is_empty() || !request.allowed_tools.is_empty() {
        return Err(ApiError::forbidden(
            "pastas extras e ferramentas liberadas são definidas no computador, não pelo cliente remoto",
        ));
    }
    if request.auto_mode && !REMOTE_TASKS_MAY_USE_AUTO_MODE {
        return Err(ApiError::forbidden("o modo automático só pode ser ligado no computador"));
    }
    if !request.acp_command.is_empty() {
        return Err(ApiError::forbidden(
            "o comando do agente ACP vem do computador; envie acp_agent com o id de um agente configurado",
        ));
    }
    let acp_command = match (request.provider, request.acp_agent.as_deref()) {
        (ProviderId::Acp, Some(id)) => provider_adapters::acp_command_for(id)
            .ok_or_else(|| ApiError::bad_request("agente ACP não configurado neste computador"))?,
        (ProviderId::Acp, None) => return Err(ApiError::bad_request("informe acp_agent")),
        (_, Some(_)) => return Err(ApiError::bad_request("acp_agent só vale para provider acp")),
        (_, None) => Vec::new(),
    };
    let cwd = std::fs::canonicalize(&request.cwd)
        .map_err(|_| ApiError::bad_request("cwd não existe ou não pode ser canonicalizado"))?;
    if !cwd.is_dir() || !path_is_within(&cwd, allowed_root) {
        return Err(ApiError::forbidden(
            "diretório fora da raiz autorizada para controle remoto",
        ));
    }
    Ok(AgentLaunchRequest {
        provider: request.provider,
        prompt: request.prompt,
        cwd,
        model: plain_arg(request.model, "model")?,
        effort: plain_arg(request.effort, "effort")?,
        display_name: request.display_name.map(|name| name.chars().take(120).collect()),
        resume_id: plain_arg(request.resume_id, "resume_id")?,
        add_dirs: Vec::new(),
        allowed_tools: Vec::new(),
        system_note: None,
        auto_mode: false,
        acp_command,
    })
}

async fn start_task(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(request): Json<RemoteTaskRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    authenticate_headers(&state, &headers).await?;
    let request = remote_launch_request(request, &state.allowed_root)?;
    let spec =
        build_process_spec(request).map_err(|error| ApiError::bad_request(error.to_string()))?;
    let id = state
        .processes
        .start(spec)
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?;
    Ok(Json(serde_json::json!({"task_id": id})))
}

async fn cancel_task(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    authenticate_headers(&state, &headers).await?;
    let task_id = id
        .parse::<TaskId>()
        .map_err(|_| ApiError::bad_request("task id inválido"))?;
    state
        .processes
        .cancel(task_id)
        .await
        .map_err(|error| ApiError::not_found(error.to_string()))?;
    Ok(StatusCode::NO_CONTENT)
}

async fn get_usage(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<UsageSnapshot>, ApiError> {
    authenticate_headers(&state, &headers).await?;
    let tasks = state.processes.list_tasks().await;
    Ok(Json(state.usage.snapshot(&tasks).await))
}

async fn list_workflows(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Vec<WorkflowDefinition>>, ApiError> {
    authenticate_headers(&state, &headers).await?;
    state
        .workflows
        .list()
        .await
        .map(Json)
        .map_err(|error| ApiError::internal(format!("não foi possível listar workflows: {error}")))
}

#[derive(Debug, Deserialize)]
struct StartRemoteWorkflowRequest {
    repository: PathBuf,
    initial_prompt: String,
    #[serde(default)]
    policy: Option<WorkflowRunPolicy>,
}

async fn start_remote_workflow(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(request): Json<StartRemoteWorkflowRequest>,
) -> Result<Json<RemoteWorkflowExecution>, ApiError> {
    let _device = authenticate_headers(&state, &headers).await?;
    if request.initial_prompt.trim().is_empty() {
        return Err(ApiError::bad_request("prompt inicial vazio"));
    }
    let workflow_id = id
        .parse::<Uuid>()
        .map_err(|_| ApiError::bad_request("workflow id inválido"))?;
    let workflow = state
        .workflows
        .list()
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .into_iter()
        .find(|item| item.id == workflow_id)
        .ok_or_else(|| ApiError::not_found("workflow não encontrado"))?;
    let repository = std::fs::canonicalize(&request.repository)
        .map_err(|_| ApiError::bad_request("diretório do projeto não existe"))?;
    if !repository.is_dir() || !path_is_within(&repository, &state.allowed_root) {
        return Err(ApiError::forbidden(
            "workspace fora da raiz permitida pelo Host",
        ));
    }
    let run_id = Uuid::new_v4();
    let now = Utc::now();
    let snapshot = RemoteWorkflowExecution {
        run_id,
        workflow_id,
        workflow_name: workflow.name.clone(),
        status: "queued".into(),
        started_at: now,
        updated_at: now,
        events: Vec::new(),
        result: None,
        error: None,
    };
    {
        let mut snapshots = state.workflow_executions.snapshots.lock().await;
        snapshots.insert(run_id, snapshot.clone());
        if snapshots.len() > 100 {
            let mut ordered: Vec<_> = snapshots
                .values()
                .map(|item| (item.started_at, item.run_id))
                .collect();
            ordered.sort_by_key(|item| item.0);
            for (_, old_id) in ordered
                .into_iter()
                .take(snapshots.len().saturating_sub(100))
            {
                snapshots.remove(&old_id);
            }
        }
    }
    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    state
        .workflow_executions
        .cancellations
        .lock()
        .await
        .insert(run_id, cancel_tx);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
    let runner = state.workflow_runner.clone();
    let history = state.workflow_history.clone();
    let registry = state.workflow_executions.clone();
    let broadcast = state.workflow_events.clone();
    let policy = request.policy.unwrap_or_default();
    let checkpoint_dir = state.checkpoint_dir.clone();
    tokio::spawn(async move {
        let run_request = WorkflowRunRequest {
            workflow,
            repository,
            initial_prompt: request.initial_prompt,
            policy,
            run_id: Some(run_id),
            checkpoint_path: Some(checkpoint_dir),
            resume: None,
        };
        let mut execution = tokio::spawn(async move {
            runner
                .run_controlled(run_request, cancel_rx, event_tx)
                .await
        });
        let mut events_open = true;
        loop {
            tokio::select! {
                event = event_rx.recv(), if events_open => {
                    if let Some(event) = event {
                        if let Some(snapshot) = registry.snapshots.lock().await.get_mut(&run_id) {
                            snapshot.status = if matches!(event.event.as_str(), "started" | "cancelled" | "finished") { event.status.clone() } else if snapshot.status == "queued" { "running".into() } else { snapshot.status.clone() };
                            snapshot.updated_at = Utc::now();
                            snapshot.events.push(event.clone());
                            if snapshot.events.len() > 500 { snapshot.events.remove(0); }
                        }
                        let _ = broadcast.send(event);
                    } else { events_open = false; }
                }
                result = &mut execution => {
                    let (status, value, error) = match result {
                        Ok(Ok(value)) => (value.status.clone(), Some(value), None),
                        Ok(Err(error)) => { let message = error.to_string(); (if message.contains("cancelado") { "cancelled" } else { "failed" }.to_string(), None, Some(message)) },
                        Err(error) => ("failed".into(), None, Some(format!("falha interna: {error}"))),
                    };
                    if let Some(value) = value.as_ref() { let _ = history.record(value.clone()).await; }
                    if let Some(snapshot) = registry.snapshots.lock().await.get_mut(&run_id) {
                        snapshot.status = status; snapshot.updated_at = Utc::now(); snapshot.result = value; snapshot.error = error;
                    }
                    registry.cancellations.lock().await.remove(&run_id);
                    break;
                }
            }
        }
    });
    Ok(Json(snapshot))
}

async fn list_remote_workflow_executions(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Vec<RemoteWorkflowExecution>>, ApiError> {
    authenticate_headers(&state, &headers).await?;
    let mut active: Vec<_> = state
        .workflow_executions
        .snapshots
        .lock()
        .await
        .values()
        .cloned()
        .collect();
    active.sort_by_key(|a| std::cmp::Reverse(a.started_at));
    let history = state
        .workflow_history
        .list(100)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    for item in history {
        if !active.iter().any(|entry| entry.run_id == item.run_id) {
            active.push(RemoteWorkflowExecution {
                run_id: item.run_id,
                workflow_id: item.workflow_id,
                workflow_name: "Workflow concluído".into(),
                status: item.status.clone(),
                started_at: item.started_at,
                updated_at: item.finished_at,
                events: Vec::new(),
                result: Some(item),
                error: None,
            });
        }
    }
    active.sort_by_key(|a| std::cmp::Reverse(a.started_at));
    active.truncate(100);
    Ok(Json(active))
}

async fn list_remote_workflow_checkpoints(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Vec<WorkflowCheckpoint>>, ApiError> {
    authenticate_headers(&state, &headers).await?;
    let checkpoints = WorkflowCheckpointStore::new(state.checkpoint_dir.clone())
        .list()
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(checkpoints))
}

async fn cancel_remote_workflow(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    authenticate_headers(&state, &headers).await?;
    let run_id = id
        .parse::<Uuid>()
        .map_err(|_| ApiError::bad_request("run_id inválido"))?;
    let sender = state
        .workflow_executions
        .cancellations
        .lock()
        .await
        .get(&run_id)
        .cloned()
        .ok_or_else(|| ApiError::not_found("workflow não está em execução"))?;
    sender.send(true).map_err(|_| {
        ApiError::new(
            StatusCode::CONFLICT,
            "workflow_finished",
            "workflow já encerrou",
        )
    })?;
    Ok(StatusCode::ACCEPTED)
}

#[derive(Debug, Deserialize)]
struct ApprovalDecisionRequest {
    approve: bool,
}

async fn list_provider_capabilities(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Vec<provider_runtime::ProviderCapabilities>>, ApiError> {
    authenticate_headers(&state, &headers).await?;
    Ok(Json(provider_runtime::catalog()))
}

async fn list_managed_sessions(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Vec<ManagedSession>>, ApiError> {
    authenticate_headers(&state, &headers).await?;
    Ok(Json(state.sessions.list().await))
}

#[derive(Debug, Deserialize)]
struct ResumeSessionRequest {
    prompt: String,
}

async fn resume_managed_session(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(request): Json<ResumeSessionRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let device = authenticate_headers(&state, &headers).await?;
    if request.prompt.trim().is_empty() {
        return Err(ApiError::bad_request("prompt vazio"));
    }
    let id = id
        .parse::<Uuid>()
        .map_err(|_| ApiError::bad_request("session id inválido"))?;
    let previous = state
        .sessions
        .get(id)
        .await
        .ok_or_else(|| ApiError::not_found("sessão não encontrada"))?;
    if matches!(previous.status.as_str(), "running" | "starting") {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "session_running",
            "esta sessão já possui uma execução em andamento",
        ));
    }
    if previous.recovery_mode != RecoveryMode::NativeResume {
        return Err(ApiError::bad_request("sessão não possui retomada nativa"));
    }
    let cwd = std::fs::canonicalize(&previous.cwd)
        .map_err(|_| ApiError::bad_request("workspace da sessão não está disponível"))?;
    if !path_is_within(&cwd, &state.allowed_root) {
        return Err(ApiError::forbidden(
            "workspace fora da raiz autorizada para controle remoto",
        ));
    }
    let (new_id, provider, external_id, started_at) = match previous.provider {
        SessionProvider::ClaudeCode => {
            let native_id = previous
                .external_session_id
                .clone()
                .ok_or_else(|| ApiError::bad_request("sessão sem ID nativo do Claude Code"))?;
            let info = state
                .claude_manager
                .start(ClaudeStartRequest {
                    cwd: cwd.clone(),
                    prompt: request.prompt,
                    model: previous.model.clone(),
                    effort: None,
                    permission_mode: Some("default".into()),
                    resume_session_id: Some(native_id.clone()),
                })
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?;
            (
                info.id,
                SessionProvider::ClaudeCode,
                Some(native_id),
                info.started_at,
            )
        }
        SessionProvider::Codex => {
            let native_id = previous
                .external_session_id
                .clone()
                .ok_or_else(|| ApiError::bad_request("sessão sem thread ID do Codex"))?;
            let info = state
                .codex_manager
                .start(CodexStartRequest {
                    cwd: cwd.clone(),
                    prompt: request.prompt,
                    model: previous.model.clone(),
                    sandbox: Some("workspace-write".into()),
                    persistent: Some(true),
                    resume_thread_id: Some(native_id.clone()),
                })
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?;
            (
                info.id,
                SessionProvider::Codex,
                Some(native_id),
                info.started_at,
            )
        }
        SessionProvider::Antigravity => {
            return resume_antigravity_session(
                State(state),
                headers,
                Path(id.to_string()),
                Json(ResumeSessionRequest {
                    prompt: request.prompt,
                }),
            )
            .await;
        }
    };
    let managed = ManagedSession {
        id: new_id,
        provider,
        external_session_id: external_id,
        cwd,
        model: previous.model,
        status: "running".into(),
        recovery_mode: RecoveryMode::NativeResume,
        recovery_note: "Sessão retomada remotamente pelo protocolo nativo do provedor.".into(),
        started_at,
        updated_at: Utc::now(),
        last_error: None,
    };
    state
        .sessions
        .upsert(managed)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    info!(device_id = %device.id, previous_session_id = %id, resumed_session_id = %new_id, "native session resumed remotely");
    Ok(Json(serde_json::json!({"session_id": new_id})))
}

async fn send_session_message(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(request): Json<ResumeSessionRequest>,
) -> Result<StatusCode, ApiError> {
    authenticate_headers(&state, &headers).await?;
    if request.prompt.trim().is_empty() {
        return Err(ApiError::bad_request("prompt vazio"));
    }
    let id = id
        .parse::<Uuid>()
        .map_err(|_| ApiError::bad_request("session id inválido"))?;
    let session = state
        .sessions
        .get(id)
        .await
        .ok_or_else(|| ApiError::not_found("sessão não encontrada"))?;
    if session.status != "running" {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "session_not_running",
            "a sessão não está em execução",
        ));
    }
    match session.provider {
        SessionProvider::ClaudeCode => state
            .claude_manager
            .send_user_message(id, request.prompt)
            .await
            .map_err(|e| ApiError::conflict(e.to_string()))?,
        SessionProvider::Codex => state
            .codex_manager
            .send_user_message(id, request.prompt)
            .await
            .map_err(|e| ApiError::conflict(e.to_string()))?,
        SessionProvider::Antigravity => {
            return Err(ApiError::bad_request(
                "Antigravity executa um turno por processo; use retomada para enviar outro prompt",
            ))
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn stop_managed_session(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    authenticate_headers(&state, &headers).await?;
    let id = id
        .parse::<Uuid>()
        .map_err(|_| ApiError::bad_request("session id inválido"))?;
    let session = state
        .sessions
        .get(id)
        .await
        .ok_or_else(|| ApiError::not_found("sessão não encontrada"))?;
    match session.provider {
        SessionProvider::ClaudeCode => state
            .claude_manager
            .stop(id)
            .await
            .map_err(|e| ApiError::not_found(e.to_string()))?,
        SessionProvider::Codex => state
            .codex_manager
            .stop(id)
            .await
            .map_err(|e| ApiError::not_found(e.to_string()))?,
        SessionProvider::Antigravity => {
            return Err(ApiError::bad_request(
                "Para cancelar Antigravity, cancele a tarefa associada no painel de tarefas.",
            ))
        }
    }
    let _ = state.sessions.set_status(id, "stopped", None).await;
    Ok(StatusCode::NO_CONTENT)
}

async fn resume_antigravity_session(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(request): Json<ResumeSessionRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let device = authenticate_headers(&state, &headers).await?;
    if request.prompt.trim().is_empty() {
        return Err(ApiError::bad_request("prompt vazio"));
    }
    let id = id
        .parse::<Uuid>()
        .map_err(|_| ApiError::bad_request("session id inválido"))?;
    let session = state
        .sessions
        .get(id)
        .await
        .ok_or_else(|| ApiError::not_found("sessão não encontrada"))?;
    if session.provider != SessionProvider::Antigravity {
        return Err(ApiError::bad_request(
            "retomada remota disponível nesta etapa apenas para Antigravity",
        ));
    }
    if matches!(session.status.as_str(), "running" | "starting") {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "session_running",
            "esta sessão já possui uma execução em andamento",
        ));
    }
    if session.recovery_mode != RecoveryMode::NativeResume {
        return Err(ApiError::bad_request("sessão não possui retomada nativa"));
    }
    let native_id = session
        .external_session_id
        .clone()
        .ok_or_else(|| ApiError::bad_request("sessão sem conversation ID"))?;
    let cwd = std::fs::canonicalize(&session.cwd)
        .map_err(|_| ApiError::bad_request("workspace da sessão não está disponível"))?;
    if !path_is_within(&cwd, &state.allowed_root) {
        return Err(ApiError::forbidden(
            "workspace fora da raiz autorizada para controle remoto",
        ));
    }
    let spec = build_antigravity_spec(AntigravityRequest {
        cwd,
        prompt: request.prompt,
        model: session.model.clone(),
        effort: None,
        mode: None,
        conversation_id: Some(native_id),
    })
    .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let mut events = state.processes.subscribe();
    let task_id = state
        .processes
        .start(spec)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    state
        .sessions
        .set_status(id, "running", None)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let sessions = state.sessions.clone();
    let mut record = session;
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from);
    tokio::spawn(async move {
        loop {
            match events.recv().await {
                Ok(event) if event.task_id == task_id => {
                    if let TaskEventPayload::Exited { code } = event.payload {
                        record.status = if code == Some(0) { "idle" } else { "failed" }.into();
                        record.last_error = if code == Some(0) {
                            None
                        } else {
                            Some(format!("AGY encerrou com código {code:?}"))
                        };
                        if let Some(home) = home {
                            if let Ok(Some(native_id)) =
                                read_workspace_conversation(default_cache_path(home), &record.cwd)
                            {
                                record.external_session_id = Some(native_id);
                            }
                        }
                        record.updated_at = Utc::now();
                        let _ = sessions.upsert(record).await;
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
                _ => {}
            }
        }
    });
    info!(device_id = %device.id, session_id = %id, task_id = %task_id, "Antigravity session resumed remotely");
    Ok(Json(serde_json::json!({"task_id": task_id})))
}

async fn list_approvals(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Vec<PermissionRequest>>, ApiError> {
    authenticate_headers(&state, &headers).await?;
    let mut items = state.approvals.list().await;
    items.extend(state.claude_approvals.list().await);
    items.sort_by_key(|a| std::cmp::Reverse(a.created_at));
    Ok(Json(items))
}

async fn decide_approval(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(request): Json<ApprovalDecisionRequest>,
) -> Result<Json<PermissionRequest>, ApiError> {
    let device = authenticate_headers(&state, &headers).await?;
    let id = id
        .parse::<Uuid>()
        .map_err(|_| ApiError::bad_request("approval id inválido"))?;
    let provider = state
        .approvals
        .list()
        .await
        .into_iter()
        .chain(state.claude_approvals.list().await)
        .find(|item| item.id == id)
        .map(|item| item.provider);
    let decision = if provider.as_deref() == Some("claude_code") {
        state
            .claude_approvals
            .decide(id, request.approve, format!("mobile:{}", device.id))
            .await
    } else {
        state
            .approvals
            .decide(id, request.approve, format!("mobile:{}", device.id))
            .await
    };
    decision.map(Json).map_err(|error| match error {
        permission_engine::PermissionError::NotFound => ApiError::not_found(error.to_string()),
        permission_engine::PermissionError::NotPending => {
            ApiError::new(StatusCode::CONFLICT, "not_pending", error.to_string())
        }
        permission_engine::PermissionError::InvalidActor => {
            ApiError::bad_request(error.to_string())
        }
        _ => ApiError::internal(error.to_string()),
    })
}

async fn list_devices(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Vec<PairedDevice>>, ApiError> {
    authenticate_headers(&state, &headers).await?;
    state
        .devices
        .list()
        .await
        .map(Json)
        .map_err(|error| ApiError::internal(error.to_string()))
}

async fn websocket_handler(State(state): State<Arc<AppState>>, ws: WebSocketUpgrade) -> Response {
    ws.max_message_size(MAX_WS_FRAME_BYTES)
        .on_upgrade(move |socket| handle_socket(socket, state))
}

async fn handle_socket(mut socket: WebSocket, state: Arc<AppState>) {
    // Listen for revocations before checking the token, so none is missed in between.
    let mut revocations = state.revocations.subscribe();
    let first = timeout(WS_AUTH_TIMEOUT, socket.recv()).await;
    let auth_text = match first {
        Ok(Some(Ok(Message::Text(text)))) => text,
        _ => return,
    };
    let auth: WsAuthRequest = match serde_json::from_str::<WsAuthRequest>(auth_text.as_str()) {
        Ok(value) if value.message_type == "authenticate" => value,
        _ => {
            let _ = send_ws(
                &mut socket,
                &ServerMessage::Error {
                    code: "invalid_auth".into(),
                    message: "primeiro frame deve ser authenticate".into(),
                },
            )
            .await;
            return;
        }
    };
    let device = match state.devices.authenticate(&auth.token).await {
        Ok(device) => device,
        Err(error) => {
            let _ = send_ws(
                &mut socket,
                &ServerMessage::Error {
                    code: error.code.into(),
                    message: error.message,
                },
            )
            .await;
            return;
        }
    };
    let device_id = device.id.clone();
    if send_ws(
        &mut socket,
        &ServerMessage::Authenticated {
            device_id: device.id,
            device_name: device.name,
        },
    )
    .await
    .is_err()
    {
        return;
    }

    // Subscribe before reading the journal/snapshot to avoid a reconnect race.
    // Events at or below the returned high-water mark are skipped below.
    let mut events = state.hub.sender.subscribe();
    let mut workflow_events = state.workflow_events.subscribe();
    let mut usage_refresh = tokio::time::interval(Duration::from_secs(10));
    let skip_through = if let Some(last_sequence) = auth.last_sequence {
        if let Some((high_water, replay)) = state.hub.replay_after(last_sequence).await {
            if send_ws(
                &mut socket,
                &ServerMessage::Replay {
                    high_water,
                    events: replay,
                },
            )
            .await
            .is_err()
            {
                return;
            }
            high_water
        } else {
            let tasks = state.processes.list_tasks().await;
            let usage = state.usage.snapshot(&tasks).await;
            let sequence = state.hub.sequence().await;
            if send_ws(
                &mut socket,
                &ServerMessage::Snapshot {
                    sequence,
                    tasks,
                    usage,
                },
            )
            .await
            .is_err()
            {
                return;
            }
            sequence
        }
    } else {
        let tasks = state.processes.list_tasks().await;
        let usage = state.usage.snapshot(&tasks).await;
        let sequence = state.hub.sequence().await;
        if send_ws(
            &mut socket,
            &ServerMessage::Snapshot {
                sequence,
                tasks,
                usage,
            },
        )
        .await
        .is_err()
        {
            return;
        }
        sequence
    };
    let mut heartbeat = tokio::time::interval(Duration::from_secs(25));
    loop {
        tokio::select! {
            revoked = revocations.recv() => {
                let still_valid = match revoked {
                    Ok(id) => id != device_id,
                    // Missed some revocations: check this device again.
                    Err(broadcast::error::RecvError::Lagged(_)) => state.devices.authenticate(&auth.token).await.is_ok(),
                    Err(broadcast::error::RecvError::Closed) => false,
                };
                if !still_valid {
                    let _ = send_ws(&mut socket, &ServerMessage::Error { code: "revoked".into(), message: "este aparelho foi desconectado no computador".into() }).await;
                    let _ = socket.send(Message::Close(None)).await;
                    // Wait for the phone's close reply so the notice is not lost to a reset.
                    let _ = timeout(Duration::from_secs(2), async {
                        while let Some(Ok(message)) = socket.next().await {
                            if matches!(message, Message::Close(_)) { break; }
                        }
                    }).await;
                    break;
                }
            },
            workflow_event = workflow_events.recv() => match workflow_event {
                Ok(event) => if send_ws(&mut socket, &ServerMessage::WorkflowEvent { event }).await.is_err() { break; },
                Err(broadcast::error::RecvError::Lagged(_)) => { let _ = send_ws(&mut socket, &ServerMessage::Error { code: "workflow_resync_required".into(), message: "eventos de workflow perdidos; consulte /api/v1/workflow-executions".into() }).await; },
                Err(broadcast::error::RecvError::Closed) => {},
            },
            item = events.recv() => match item {
                Ok(item) if item.sequence > skip_through => if send_ws(&mut socket, &ServerMessage::Event { item }).await.is_err() { break; },
                Ok(_) => {},
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    warn!(skipped, "remote client fell behind; reconnect with last_sequence for replay or snapshot");
                    let _ = send_ws(&mut socket, &ServerMessage::Error { code: "resync_required".into(), message: "eventos perdidos; reconecte usando o último sequence".into() }).await;
                    break;
                },
                Err(broadcast::error::RecvError::Closed) => break,
            },
            incoming = socket.next() => match incoming {
                Some(Ok(Message::Text(text))) => {
                    if text.as_str() == "ping"
                        && send_ws(&mut socket, &ServerMessage::Pong).await.is_err()
                    {
                        break;
                    }
                }
                Some(Ok(Message::Ping(payload))) => if socket.send(Message::Pong(payload)).await.is_err() { break; },
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                _ => {},
            },
            _ = heartbeat.tick() => if socket.send(Message::Ping(Vec::new().into())).await.is_err() { break; },
            _ = usage_refresh.tick() => {
                let tasks = state.processes.list_tasks().await;
                let usage = state.usage.snapshot(&tasks).await;
                if send_ws(&mut socket, &ServerMessage::Usage { usage }).await.is_err() { break; }
            },
        }
    }
}

async fn send_ws(socket: &mut WebSocket, message: &ServerMessage) -> Result<(), ()> {
    let text = serde_json::to_string(message).map_err(|_| ())?;
    socket
        .send(Message::Text(text.into()))
        .await
        .map_err(|_| ())
}

fn path_is_within(path: &FsPath, root: &FsPath) -> bool {
    #[cfg(windows)]
    {
        let path = path.to_string_lossy().to_ascii_lowercase();
        let root = root.to_string_lossy().to_ascii_lowercase();
        path == root || path.starts_with(&format!("{}\\", root.trim_end_matches('\\')))
    }
    #[cfg(not(windows))]
    {
        path == root || path.starts_with(&format!("{}/", root.trim_end_matches('/')))
    }
}

fn canonical_or_original(path: PathBuf) -> PathBuf {
    std::fs::canonicalize(&path).unwrap_or(path)
}

/// True for Tailscale's CGNAT range 100.64.0.0/10.
pub fn is_tailscale_ip(ip: &IpAddr) -> bool {
    matches!(ip, IpAddr::V4(v4) if v4.octets()[0] == 100 && (64..=127).contains(&v4.octets()[1]))
}

/// Finds this computer's Tailscale IPv4 address, if Tailscale is running.
async fn tailscale_address() -> Option<IpAddr> {
    let candidates = ["tailscale", r"C:\Program Files\Tailscale\tailscale.exe"];
    for program in candidates {
        if let Ok(Ok(output)) = timeout(Duration::from_secs(2), tokio::process::Command::new(program).args(["ip", "-4"]).output()).await {
            if output.status.success() {
                if let Some(ip) = String::from_utf8_lossy(&output.stdout).lines().filter_map(|l| l.trim().parse::<IpAddr>().ok()).find(is_tailscale_ip) {
                    return Some(ip);
                }
            }
        }
    }
    // Fallback without the CLI: the route to Tailscale's own service address goes through the Tailscale adapter.
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("100.100.100.100:80").ok()?;
    let ip = socket.local_addr().ok()?.ip();
    is_tailscale_ip(&ip).then_some(ip)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_hash_is_one_way_and_stable() {
        let token = "unit-test-token";
        assert_eq!(hash_token(token), hash_token(token));
        assert_ne!(hash_token(token), token);
    }

    #[test]
    fn path_guard_accepts_root_descendant_and_rejects_sibling_prefix() {
        let base = std::env::temp_dir();
        let root = base.join(format!("orchestrator-root-{}", Uuid::new_v4()));
        let child = root.join("src");
        let sibling = root.with_file_name(format!(
            "{}-evil",
            root.file_name().unwrap().to_string_lossy()
        ));
        assert!(path_is_within(&child, &root));
        assert!(!path_is_within(&sibling, &root));
    }

    #[tokio::test]
    async fn paired_device_token_can_be_revoked() {
        let path =
            std::env::temp_dir().join(format!("chel-device-{}.sqlite3", Uuid::new_v4()));
        let store = DeviceStore::open(path.clone()).unwrap();
        let token = "secret-test-token";
        let (id, _) = store.add("test phone".into(), token).await.unwrap();
        let authenticated = store.authenticate(token).await.unwrap();
        assert_eq!(authenticated.id, id);
        store.revoke(id).await.unwrap();
        assert!(store.authenticate(token).await.is_err());
        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn event_hub_replays_events_after_sequence() {
        let hub = EventHub::new();
        let event = TaskEvent {
            task_id: Uuid::new_v4(),
            sequence: 1,
            emitted_at: Utc::now(),
            payload: shared_protocol::TaskEventPayload::Exited { code: Some(0) },
        };
        hub.publish(event).await;
        let (high, events) = hub.replay_after(0).await.unwrap();
        assert_eq!(high, 1);
        assert_eq!(events.len(), 1);
    }

    #[tokio::test]
    async fn websocket_requires_device_token_and_sends_snapshot() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::{connect_async, tungstenite::Message as ClientMessage};

        let temp =
            std::env::temp_dir().join(format!("chel-remote-{}.sqlite3", Uuid::new_v4()));
        let processes = ProcessManager::new(Default::default());
        let server = RemoteServer::start(
            RemoteServerConfig {
                enable_lan: false,
                port: 0,
                allowed_root: std::env::temp_dir(),
            },
            processes.clone(),
            UsageMonitor::default(),
            WorkflowStore::new(temp.with_extension("workflows")),
            WorkflowRunner::new(
                processes.clone(),
                workspace_manager::WorkspaceManager::new(temp.with_extension("worktrees")),
            ),
            WorkflowRunStore::new(temp.with_extension("workflow-runs.json")),
            CodexApprovalBridge::new(
                CodexAppServerManager::default(),
                permission_engine::PermissionEngine::default(),
            ),
            ClaudeApprovalBridge::new(
                claude_code_adapter::ClaudeCodeManager::default(),
                permission_engine::PermissionEngine::default(),
            ),
            ClaudeCodeManager::default(),
            CodexAppServerManager::default(),
            SessionRegistry::open(temp.with_extension("sessions.json"))
                .await
                .unwrap(),
            temp.clone(),
            ChatBridge::new(),
        )
        .await
        .unwrap();
        let token = format!("{}.{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        server
            .state
            .devices
            .add("integration test phone".into(), &token)
            .await
            .unwrap();
        let port = server.info.port;
        let (mut socket, _) = connect_async(format!("ws://127.0.0.1:{port}/ws"))
            .await
            .unwrap();
        let auth = serde_json::json!({"type":"authenticate", "token":token, "last_sequence":null});
        socket
            .send(ClientMessage::Text(auth.to_string().into()))
            .await
            .unwrap();
        let authenticated = socket.next().await.unwrap().unwrap();
        let ClientMessage::Text(authenticated) = authenticated else {
            panic!("expected text response")
        };
        let authenticated: serde_json::Value =
            serde_json::from_str(authenticated.as_str()).unwrap();
        assert_eq!(authenticated["type"], "authenticated");
        let snapshot = socket.next().await.unwrap().unwrap();
        let ClientMessage::Text(snapshot) = snapshot else {
            panic!("expected snapshot text")
        };
        let snapshot: serde_json::Value = serde_json::from_str(snapshot.as_str()).unwrap();
        assert_eq!(snapshot["type"], "snapshot");
        socket.close(None).await.unwrap();
        server.stop().await;
        let _ = std::fs::remove_file(temp);
    }
}

#[cfg(test)]
mod short_code_tests {
    use super::*;
    #[test]
    fn packs_address_port_and_secret() {
        let code = short_pairing_code(Ipv4Addr::new(192, 168, 1, 23), 17_891, [0xde, 0xad, 0xbe, 0xef]);
        assert!(code.starts_with("CHEL-"));
        assert_eq!(code.len(), "CHEL-".len() + 16 + 3);
        println!("CODE={code}");
    }
}

#[cfg(test)]
mod chat_bridge_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn http(port: u16, method: &str, path: &str, token: Option<&str>, body: Option<serde_json::Value>) -> (u16, serde_json::Value) {
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let body = body.map(|b| b.to_string()).unwrap_or_default();
        let auth = token.map(|t| format!("Authorization: Bearer {t}\r\n")).unwrap_or_default();
        let req = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\n{auth}Content-Length: {}\r\n\r\n{body}", body.len());
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.unwrap();
        let text = String::from_utf8_lossy(&raw).to_string();
        let status: u16 = text.split_whitespace().nth(1).unwrap().parse().unwrap();
        let payload = text.split_once("\r\n\r\n").map(|x| x.1).unwrap_or("");
        (status, serde_json::from_str(payload.trim()).unwrap_or(serde_json::Value::Null))
    }

    async fn start(chat: ChatBridge) -> (RemoteServer, PathBuf) {
        let temp = std::env::temp_dir().join(format!("chel-chat-{}.sqlite3", Uuid::new_v4()));
        let processes = ProcessManager::new(Default::default());
        let server = RemoteServer::start(
            RemoteServerConfig { enable_lan: false, port: 0, allowed_root: std::env::temp_dir() },
            processes.clone(), UsageMonitor::default(), WorkflowStore::new(temp.with_extension("workflows")),
            WorkflowRunner::new(processes.clone(), workspace_manager::WorkspaceManager::new(temp.with_extension("worktrees"))),
            WorkflowRunStore::new(temp.with_extension("workflow-runs.json")),
            CodexApprovalBridge::new(CodexAppServerManager::default(), permission_engine::PermissionEngine::default()),
            ClaudeApprovalBridge::new(claude_code_adapter::ClaudeCodeManager::default(), permission_engine::PermissionEngine::default()),
            ClaudeCodeManager::default(), CodexAppServerManager::default(),
            SessionRegistry::open(temp.with_extension("sessions.json")).await.unwrap(),
            temp.clone(), chat,
        ).await.unwrap();
        (server, temp)
    }

    #[tokio::test]
    async fn phone_pairs_with_short_secret_reads_chats_and_sends_commands() {
        let chat = ChatBridge::new();
        let (server, temp) = start(chat.clone()).await;
        let port = server.info.port;
        server.create_pairing().await.unwrap();
        let secret = server.state.pairing.lock().await.as_ref().unwrap().short_secret.clone();

        let (status, paired) = http(port, "POST", "/api/v1/pair", None, Some(serde_json::json!({"pairing_code": secret.to_uppercase(), "device_name": "Pixel"}))).await;
        assert_eq!(status, 200, "{paired}");
        let token = paired["device_token"].as_str().unwrap().to_string();

        chat.publish(serde_json::json!({"chats": [{"id": "c1", "title": "Teste"}]}));
        assert_eq!(http(port, "GET", "/api/v1/chat/state", None, None).await.0, 401);
        let (status, state) = http(port, "GET", "/api/v1/chat/state", Some(&token), None).await;
        assert_eq!(status, 200);
        assert_eq!(state["chats"][0]["title"], "Teste");

        let mut commands = chat.subscribe_commands();
        let (status, _) = http(port, "POST", "/api/v1/chat/command", Some(&token), Some(serde_json::json!({"type": "send", "chat_id": "c1", "prompt": "oi"}))).await;
        assert_eq!(status, 202);
        assert_eq!(commands.recv().await.unwrap()["prompt"], "oi");
        let (status, _) = http(port, "POST", "/api/v1/chat/command", Some(&token), Some(serde_json::json!({"type": "rm -rf"}))).await;
        assert_eq!(status, 400);
        server.stop().await;
        let _ = std::fs::remove_file(temp);
    }

    #[tokio::test]
    async fn five_wrong_codes_cancel_the_pairing() {
        let (server, temp) = start(ChatBridge::new()).await;
        let port = server.info.port;
        server.create_pairing().await.unwrap();
        for _ in 0..MAX_PAIRING_FAILURES {
            let (status, _) = http(port, "POST", "/api/v1/pair", None, Some(serde_json::json!({"pairing_code": "00000000", "device_name": "x"}))).await;
            assert_eq!(status, 401);
        }
        assert!(server.state.pairing.lock().await.is_none());
        server.stop().await;
        let _ = std::fs::remove_file(temp);
    }

    // ---- 1) Remote tasks: access comes from the PC, not from the client.

    fn task(extra: serde_json::Value) -> RemoteTaskRequest {
        let mut base = serde_json::json!({"provider": "claude_code", "prompt": "oi", "cwd": std::env::temp_dir()});
        base.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        serde_json::from_value(base).unwrap()
    }

    #[test]
    fn remote_task_cannot_widen_access_or_pick_a_command() {
        let root = canonical_or_original(std::env::temp_dir());
        let refused = |extra: serde_json::Value| remote_launch_request(task(extra), &root).unwrap_err().status;
        assert_eq!(refused(serde_json::json!({"add_dirs": ["C:\\"]})), StatusCode::FORBIDDEN);
        assert_eq!(refused(serde_json::json!({"allowed_tools": ["Bash"]})), StatusCode::FORBIDDEN);
        assert_eq!(refused(serde_json::json!({"auto_mode": true})), StatusCode::FORBIDDEN);
        assert_eq!(refused(serde_json::json!({"provider": "acp", "acp_command": ["calc.exe"]})), StatusCode::FORBIDDEN);
        assert_eq!(refused(serde_json::json!({"provider": "acp", "acp_agent": "calc"})), StatusCode::BAD_REQUEST);
        assert_eq!(refused(serde_json::json!({"provider": "acp"})), StatusCode::BAD_REQUEST);
        assert_eq!(refused(serde_json::json!({"model": "--dangerously-skip-permissions"})), StatusCode::BAD_REQUEST);
        assert_eq!(refused(serde_json::json!({"resume_id": "x & calc"})), StatusCode::BAD_REQUEST);
        assert_eq!(refused(serde_json::json!({"cwd": "C:\\Windows"})), StatusCode::FORBIDDEN);
        assert!(serde_json::from_value::<RemoteTaskRequest>(serde_json::json!({"provider": "codex", "prompt": "x", "cwd": ".", "system_note": "y"})).is_err(), "unknown fields are refused");

        // Harmless defaults sent by a full AgentLaunchRequest are fine; the PC fills access in.
        let ok = remote_launch_request(task(serde_json::json!({"add_dirs": [], "allowed_tools": [], "auto_mode": false, "model": "claude-opus-4-5[1m]", "effort": "high"})), &root).unwrap();
        assert!(ok.add_dirs.is_empty() && ok.allowed_tools.is_empty() && !ok.auto_mode && ok.acp_command.is_empty() && ok.system_note.is_none());
        let acp = remote_launch_request(task(serde_json::json!({"provider": "acp", "acp_agent": "opencode"})), &root).unwrap();
        assert_eq!(acp.acp_command, vec!["opencode".to_string(), "acp".to_string()]);
    }

    #[tokio::test]
    async fn tasks_route_refuses_a_client_command_line_and_starts_nothing() {
        let (server, temp) = start(ChatBridge::new()).await;
        let port = server.info.port;
        let token = format!("{}.{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        server.state.devices.add("phone".into(), &token).await.unwrap();
        let body = serde_json::json!({"provider": "acp", "prompt": "oi", "cwd": std::env::temp_dir(), "acp_command": ["cmd", "/C", "calc"], "auto_mode": true, "add_dirs": ["C:\\"]});
        let (status, _) = http(port, "POST", "/api/v1/tasks", Some(&token), Some(body)).await;
        assert_eq!(status, 403);
        assert!(server.state.processes.list_tasks().await.is_empty());
        server.stop().await;
        let _ = std::fs::remove_file(temp);
    }

    #[test]
    fn chat_commands_carry_only_their_own_fields() {
        let chat = ChatBridge::new();
        let mut commands = chat.subscribe_commands();
        chat.command(serde_json::json!({"type": "send", "chat_id": "c1", "prompt": "oi", "provider": "codex", "auto_mode": true, "add_dirs": ["C:\\"], "allowed_tools": ["Bash"], "acp_command": ["calc"]})).unwrap();
        let sent = commands.try_recv().unwrap();
        assert_eq!(sent, serde_json::json!({"type": "send", "chat_id": "c1", "prompt": "oi", "provider": "codex"}));
        chat.command(serde_json::json!({"type": "send", "chat_id": "c1", "prompt": "oi", "provider": "acp"})).unwrap();
        assert_eq!(commands.try_recv().unwrap()["provider"], "auto");
        assert!(chat.command(serde_json::json!({"type": "toggle_auto", "chat_id": ["x"]})).is_err());
        chat.command(serde_json::json!({"type": "allow_retry", "chat_id": "c1", "turn_id": "t1", "tools": ["Bash"]})).unwrap();
        assert_eq!(commands.try_recv().unwrap(), serde_json::json!({"type": "allow_retry", "chat_id": "c1", "turn_id": "t1"}));
    }

    // ---- 2) The phone checks it is talking to its own PC before sending the token.

    fn proof_is_valid(host_key: &str, binding: &str, proof: &str) -> bool {
        use base64::Engine;
        use chacha20poly1305::aead::{Aead, KeyInit, Payload};
        let b64 = base64::engine::general_purpose::STANDARD;
        let (Ok(key), Ok(raw)) = (b64.decode(host_key), b64.decode(proof)) else { return false };
        if raw.len() != 40 { return false; }
        let cipher = chacha20poly1305::XChaCha20Poly1305::new_from_slice(&key).unwrap();
        cipher.decrypt(chacha20poly1305::XNonce::from_slice(&raw[..24]), Payload { msg: &raw[24..], aad: binding.as_bytes() }).is_ok()
    }

    #[tokio::test]
    async fn pc_proves_itself_only_for_its_own_address_and_per_device() {
        let (server, temp) = start(ChatBridge::new()).await;
        let port = server.info.port;
        let own = server.info.endpoints[0].clone();
        server.create_pairing().await.unwrap();
        let code = server.state.pairing.lock().await.as_ref().unwrap().code.clone();
        let (status, paired) = http(port, "POST", "/api/v1/pair", None, Some(serde_json::json!({"pairing_code": code, "device_name": "Pixel"}))).await;
        assert_eq!(status, 200);
        let device = paired["device_id"].as_str().unwrap().to_string();
        let host_key = paired["host_key"].as_str().unwrap().to_string();
        let nonce = "0123456789abcdef0123456789abcdef";

        let ask = |endpoint: String, device: String| http(port, "POST", "/api/v1/host-proof", None, Some(serde_json::json!({"device_id": device, "endpoint": endpoint, "nonce": nonce})));
        let (status, body) = ask(own.clone(), device.clone()).await;
        assert_eq!(status, 200, "{body}");
        let proof = body["proof"].as_str().unwrap();
        assert!(proof_is_valid(&host_key, &host_proof_binding(&device, &own, nonce), proof));
        // A fake server relaying the challenge: the proof does not cover its address…
        assert!(!proof_is_valid(&host_key, &host_proof_binding(&device, "https://evil.trycloudflare.com", nonce), proof));
        // …and the PC refuses to sign for an address that is not its own.
        assert_eq!(ask("https://evil.trycloudflare.com".into(), device.clone()).await.0, 403);
        // Another device's key (e.g. a revoked phone, or someone with the board key) does not verify it.
        assert!(!proof_is_valid(&new_host_key(), &host_proof_binding(&device, &own, nonce), proof));
        assert_eq!(ask(own.clone(), Uuid::new_v4().to_string()).await.0, 404);
        server.revoke_device(device.clone()).await.unwrap();
        assert_eq!(ask(own.clone(), device).await.0, 404, "revoked devices get no proof");
        server.stop().await;
        let _ = std::fs::remove_file(temp);
    }

    #[tokio::test]
    async fn devices_paired_before_host_keys_keep_working_and_get_one() {
        let temp = std::env::temp_dir().join(format!("chel-legacy-{}.sqlite3", Uuid::new_v4()));
        let token = "legacy-token";
        {
            let old = Connection::open(&temp).unwrap();
            old.execute_batch("CREATE TABLE paired_devices (id TEXT PRIMARY KEY NOT NULL, name TEXT NOT NULL, token_hash TEXT NOT NULL UNIQUE, created_at TEXT NOT NULL, last_seen_at TEXT, revoked_at TEXT);").unwrap();
            old.execute("INSERT INTO paired_devices(id, name, token_hash, created_at) VALUES ('old-phone', 'Moto', ?1, '2026-01-01T00:00:00Z')", params![hash_token(token)]).unwrap();
        }
        let store = DeviceStore::open(temp.clone()).unwrap();
        assert_eq!(store.authenticate(token).await.unwrap().id, "old-phone", "old pairing still valid");
        assert_eq!(store.host_key("old-phone".into()).await.unwrap(), None);
        let key = store.ensure_host_key("old-phone".into()).await.unwrap();
        assert_eq!(store.ensure_host_key("old-phone".into()).await.unwrap(), key, "stable once created");
        assert_eq!(store.host_key("old-phone".into()).await.unwrap(), Some(key));
        drop(store);
        let _ = std::fs::remove_file(temp);
    }

    /// Same vector as apps/mobile/src/lib/hostProof.test.mjs: the phone's check matches the PC.
    #[test]
    fn host_proof_known_vector() {
        use base64::Engine;
        let key = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
        let binding = host_proof_binding("dev-1", "https://a-b.trycloudflare.com/", "00112233445566778899aabbccddeeff");
        assert_eq!(binding, "chel-host-proof-v1\ndev-1\nhttps://a-b.trycloudflare.com\n00112233445566778899aabbccddeeff");
        let proof = host_proof(&key, &binding, [9u8; 24]).unwrap();
        assert_eq!(proof, HOST_PROOF_VECTOR);
    }
    const HOST_PROOF_VECTOR: &str = "CQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJgYEYfFeLFOVADJSzf2nA4g==";

    // ---- 3) Revoking a device closes its open WebSocket.

    #[tokio::test]
    async fn revoking_a_device_closes_its_websocket() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::{connect_async, tungstenite::Message as ClientMessage};
        let (server, temp) = start(ChatBridge::new()).await;
        let token = format!("{}.{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let (id, _) = server.state.devices.add("phone".into(), &token).await.unwrap();
        let other = format!("{}.{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        server.state.devices.add("other".into(), &other).await.unwrap();
        let port = server.info.port;
        let connect = |token: String| async move {
            let (mut socket, _) = connect_async(format!("ws://127.0.0.1:{port}/ws")).await.unwrap();
            socket.send(ClientMessage::Text(serde_json::json!({"type": "authenticate", "token": token}).to_string().into())).await.unwrap();
            for _ in 0..2 { socket.next().await.unwrap().unwrap(); } // authenticated + snapshot
            socket
        };
        let mut socket = connect(token).await;
        let mut kept = connect(other).await;
        server.revoke_device(id).await.unwrap();
        let mut saw_revoked = false;
        let closed = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(message) = socket.next().await {
                match message {
                    Ok(ClientMessage::Text(text)) => saw_revoked |= text.as_str().contains("\"revoked\""),
                    Ok(ClientMessage::Close(_)) | Err(_) => break,
                    _ => {}
                }
            }
        }).await;
        assert!(closed.is_ok(), "socket of the revoked device stayed open");
        assert!(saw_revoked);
        // The other phone stays connected.
        kept.send(ClientMessage::Text("ping".into())).await.unwrap();
        let pong = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(Ok(message)) = kept.next().await {
                if message.to_text().is_ok_and(|t| t.contains("\"pong\"")) { return true; }
                if message.to_text().is_ok_and(|t| t.contains("revoked")) { return false; }
            }
            false
        }).await;
        assert_eq!(pong.ok(), Some(true), "the other phone was disconnected");
        server.stop().await;
        let _ = std::fs::remove_file(temp);
    }
}

#[cfg(test)]
mod tailscale_only_tests {
    use super::*;
    #[test]
    fn only_cgnat_range_counts_as_tailscale() {
        assert!(is_tailscale_ip(&"100.101.5.9".parse().unwrap()));
        assert!(!is_tailscale_ip(&"192.168.1.23".parse().unwrap()));
        assert!(!is_tailscale_ip(&"100.128.0.1".parse().unwrap()));
        assert!(!is_tailscale_ip(&"10.0.0.5".parse().unwrap()));
    }
    /// Real network: turns phone access on, pairs through the public tunnel address from the
    /// QR, then reads the chats with the device token, as the phone does. Run with --ignored.
    #[tokio::test]
    #[ignore = "uses the internet (Cloudflare and ntfy.sh)"]
    async fn phone_pairs_and_reads_chats_through_the_tunnel() {
        let processes = ProcessManager::new(Default::default());
        let dir = std::env::var_os("CHEL_TEST_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir).join("chel-e2e");
        std::fs::create_dir_all(&dir).unwrap();
        let temp = dir.join(format!("devices-{}.sqlite3", Uuid::new_v4()));
        let chat = ChatBridge::new();
        let server = RemoteServer::start(
            RemoteServerConfig { enable_lan: true, port: 0, allowed_root: std::env::temp_dir() },
            processes.clone(), UsageMonitor::default(), WorkflowStore::new(temp.with_extension("workflows")),
            WorkflowRunner::new(processes.clone(), workspace_manager::WorkspaceManager::new(temp.with_extension("worktrees"))),
            WorkflowRunStore::new(temp.with_extension("runs.json")),
            CodexApprovalBridge::new(CodexAppServerManager::default(), permission_engine::PermissionEngine::default()),
            ClaudeApprovalBridge::new(claude_code_adapter::ClaudeCodeManager::default(), permission_engine::PermissionEngine::default()),
            ClaudeCodeManager::default(), CodexAppServerManager::default(),
            SessionRegistry::open(temp.with_extension("sessions.json")).await.unwrap(),
            temp.clone(), chat.clone(),
        ).await.unwrap();
        // Never on the Wi-Fi address: only loopback (for the tunnel) or Tailscale.
        let bound: IpAddr = server.info.endpoints[0].trim_start_matches("http://").rsplit_once(':').unwrap().0.parse().unwrap();
        assert!(bound.is_loopback() || is_tailscale_ip(&bound), "bound to {bound}");

        let pairing = server.create_pairing().await.unwrap();
        let qr: serde_json::Value = serde_json::from_str(&pairing.qr_payload).unwrap();
        assert_eq!(qr["version"], 2);
        assert!(qr["board"]["topic"].as_str().unwrap().starts_with("chel-"));
        let url = qr["endpoints"][0].as_str().unwrap().to_string();
        assert!(url.starts_with("https://") && url.ends_with(".trycloudflare.com"), "{url}");

        let http = reqwest::Client::new();
        let mut paired = serde_json::Value::Null;
        for _ in 0..30 {
            if let Ok(r) = http.post(format!("{url}/api/v1/pair")).json(&serde_json::json!({"pairing_code": qr["pairing_code"], "device_name": "Teste"})).send().await {
                if r.status().is_success() { paired = r.json().await.unwrap(); break; }
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
        let token = paired["device_token"].as_str().expect("paired through the tunnel").to_string();
        chat.publish(serde_json::json!({"chats": [{"id": "c1", "title": "Pelo túnel"}]}));
        let anon = http.get(format!("{url}/api/v1/chat/state")).send().await.unwrap();
        assert_eq!(anon.status().as_u16(), 401, "the tunnel does not open anything without the token");
        let state: serde_json::Value = http.get(format!("{url}/api/v1/chat/state")).bearer_auth(&token).send().await.unwrap().json().await.unwrap();
        assert_eq!(state["chats"][0]["title"], "Pelo túnel");
        server.stop().await;
    }
}
