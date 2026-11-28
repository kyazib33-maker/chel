//! Phone access without Tailscale: a Cloudflare quick tunnel plus an encrypted "board".
//!
//! `cloudflared tunnel --url http://<server>` gives the local remote server a public
//! HTTPS address (`https://<words>.trycloudflare.com`). That address changes every
//! time the tunnel starts, so Chel posts it to an ntfy.sh topic, encrypted with
//! XChaCha20-Poly1305 under a 256-bit key that only paired phones have (it travels
//! inside the pairing QR). ntfy only ever sees random bytes; the phone reads the
//! latest message whenever the old address stops answering.
//! Everything behind the tunnel still requires the device token, as before.

use base64::{engine::general_purpose::STANDARD as B64, Engine};
use chacha20poly1305::aead::{Aead, AeadCore, KeyInit, OsRng};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

const NTFY: &str = "https://ntfy.sh";
const CLOUDFLARED_URL: &str =
    "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-windows-amd64.exe";
/// ntfy keeps messages for about 12 hours: post the address again well before that.
const REPUBLISH_EVERY: Duration = Duration::from_secs(4 * 60 * 60);

/// Where the phone looks up the current address: a random ntfy topic and the key.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Board {
    pub topic: String,
    /// Base64 of the 32-byte key.
    pub key: String,
}

impl Board {
    /// Loads the board of this PC, creating it once. Phones paired before keep working.
    pub fn load_or_create(dir: &Path) -> std::io::Result<Self> {
        let path = dir.join("remote-board.json");
        if let Ok(raw) = std::fs::read_to_string(&path) {
            if let Ok(board) = serde_json::from_str::<Board>(&raw) {
                return Ok(board);
            }
        }
        let key = XChaCha20Poly1305::generate_key(&mut OsRng);
        let topic_bytes = XChaCha20Poly1305::generate_nonce(&mut OsRng); // 24 random bytes
        let board = Board {
            topic: format!("chel-{}", hex::encode(&topic_bytes[..16])),
            key: B64.encode(key),
        };
        std::fs::create_dir_all(dir)?;
        std::fs::write(&path, serde_json::to_string(&board).unwrap_or_default())?;
        Ok(board)
    }

    /// base64(nonce || ciphertext) of `{"url": …, "at": …}`.
    pub fn seal(&self, url: &str) -> Option<String> {
        let key = B64.decode(&self.key).ok()?;
        let cipher = XChaCha20Poly1305::new_from_slice(&key).ok()?;
        let nonce = XChaCha20Poly1305::generate_nonce(&mut OsRng);
        let plain = serde_json::json!({ "url": url, "at": chrono::Utc::now() }).to_string();
        let sealed = cipher.encrypt(&nonce, plain.as_bytes()).ok()?;
        let mut out = nonce.to_vec();
        out.extend(sealed);
        Some(B64.encode(out))
    }

    /// Inverse of `seal` (used by tests; the phone has its own copy).
    pub fn open(&self, message: &str) -> Option<String> {
        let raw = B64.decode(message.trim()).ok()?;
        if raw.len() < 24 { return None; }
        let key = B64.decode(&self.key).ok()?;
        let cipher = XChaCha20Poly1305::new_from_slice(&key).ok()?;
        let plain = cipher.decrypt(XNonce::from_slice(&raw[..24]), &raw[24..]).ok()?;
        let value: serde_json::Value = serde_json::from_slice(&plain).ok()?;
        value["url"].as_str().map(str::to_string)
    }
}

/// The running tunnel: its current public address, if any.
pub struct Tunnel {
    pub url: Arc<RwLock<Option<String>>>,
    pub error: Arc<RwLock<Option<String>>>,
    stop: CancellationToken,
}

impl Tunnel {
    pub fn start(target: SocketAddr, data_dir: PathBuf, board: Board) -> Self {
        let url = Arc::new(RwLock::new(None));
        let error = Arc::new(RwLock::new(None));
        let stop = CancellationToken::new();
        tokio::spawn(run(target, data_dir, board, url.clone(), error.clone(), stop.clone()));
        Self { url, error, stop }
    }

    /// Waits up to `limit` for the public address.
    pub async fn wait_url(&self, limit: Duration) -> Option<String> {
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            if let Some(url) = self.url.read().await.clone() { return Some(url); }
            if tokio::time::Instant::now() >= deadline { return None; }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }

    pub fn stop(&self) { self.stop.cancel(); }
}

impl Drop for Tunnel {
    fn drop(&mut self) { self.stop.cancel(); }
}

async fn run(
    target: SocketAddr,
    data_dir: PathBuf,
    board: Board,
    url: Arc<RwLock<Option<String>>>,
    error: Arc<RwLock<Option<String>>>,
    stop: CancellationToken,
) {
    let http = reqwest::Client::builder().timeout(Duration::from_secs(60)).build().unwrap_or_default();
    let exe = loop {
        match ensure_cloudflared(&http, &data_dir).await {
            Ok(exe) => break exe,
            Err(e) => {
                warn!(error = %e, "cloudflared indisponível");
                *error.write().await = Some(e);
                tokio::select! { _ = stop.cancelled() => return, _ = tokio::time::sleep(Duration::from_secs(60)) => {} }
            }
        }
    };
    *error.write().await = None;
    loop {
        if stop.is_cancelled() { return; }
        let mut cmd = tokio::process::Command::new(&exe);
        cmd.args(["tunnel", "--no-autoupdate", "--url", &format!("http://{target}")])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(e) => {
                *error.write().await = Some(format!("não consegui abrir o cloudflared: {e}"));
                tokio::select! { _ = stop.cancelled() => return, _ = tokio::time::sleep(Duration::from_secs(30)) => {} }
                continue;
            }
        };
        let mut lines = BufReader::new(child.stderr.take().expect("piped")).lines();
        let mut republish = tokio::time::interval(REPUBLISH_EVERY);
        republish.tick().await;
        loop {
            tokio::select! {
                _ = stop.cancelled() => { let _ = child.kill().await; *url.write().await = None; return; }
                _ = republish.tick() => {
                    if let Some(current) = url.read().await.clone() { publish(&http, &board, &current).await; }
                }
                line = lines.next_line() => match line {
                    Ok(Some(line)) => {
                        if let Some(found) = find_tunnel_url(&line) {
                            info!(url = %found, "túnel do celular pronto");
                            *url.write().await = Some(found.clone());
                            publish(&http, &board, &found).await;
                        }
                    }
                    _ => break, // cloudflared exited
                }
            }
        }
        *url.write().await = None;
        warn!("cloudflared encerrou; reabrindo o túnel");
        tokio::select! { _ = stop.cancelled() => return, _ = tokio::time::sleep(Duration::from_secs(5)) => {} }
    }
}

fn find_tunnel_url(line: &str) -> Option<String> {
    let start = line.find("https://")?;
    let rest = &line[start..];
    let end = rest.find(|c: char| c.is_whitespace() || c == '|').unwrap_or(rest.len());
    let candidate = &rest[..end];
    candidate.ends_with(".trycloudflare.com").then(|| candidate.to_string())
}

async fn publish(http: &reqwest::Client, board: &Board, url: &str) {
    let Some(body) = board.seal(url) else { return };
    match http.post(format!("{NTFY}/{}", board.topic)).body(body).send().await {
        Ok(r) if r.status().is_success() => {}
        Ok(r) => warn!(status = %r.status(), "ntfy recusou o aviso do endereço"),
        Err(e) => warn!(error = %e, "não consegui publicar o endereço no ntfy"),
    }
}

/// Downloads cloudflared once into Chel's data folder, keeping it only if Cloudflare signed it.
/// Where downloaded tools live: `CHEL_TOOLS_DIR` when set (e.g. a bigger disk), else Chel's data folder.
fn tools_dir(data_dir: &Path) -> PathBuf {
    std::env::var_os("CHEL_TOOLS_DIR").map(PathBuf::from).unwrap_or_else(|| data_dir.join("bin"))
}

async fn ensure_cloudflared(http: &reqwest::Client, data_dir: &Path) -> Result<PathBuf, String> {
    let bin = tools_dir(data_dir);
    let exe = bin.join("cloudflared.exe");
    if exe.exists() { return Ok(exe); }
    std::fs::create_dir_all(&bin).map_err(|e| e.to_string())?;
    let tmp = bin.join("cloudflared.download");
    let bytes = http
        .get(CLOUDFLARED_URL)
        .timeout(Duration::from_secs(600))
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("não consegui baixar o cloudflared: {e}"))?
        .bytes()
        .await
        .map_err(|e| format!("download do cloudflared interrompido: {e}"))?;
    std::fs::write(&tmp, &bytes).map_err(|e| e.to_string())?;
    if !signed_by_cloudflare(&tmp).await {
        let _ = std::fs::remove_file(&tmp);
        return Err("o cloudflared baixado não tem a assinatura da Cloudflare".into());
    }
    std::fs::rename(&tmp, &exe).map_err(|e| e.to_string())?;
    Ok(exe)
}

#[cfg(windows)]
async fn signed_by_cloudflare(path: &Path) -> bool {
    let script = "param($p) $s = Get-AuthenticodeSignature -LiteralPath $p; if ($s.Status -eq 'Valid' -and $s.SignerCertificate.Subject -match 'Cloudflare') { 'ok' }";
    let mut cmd = tokio::process::Command::new("powershell");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", &format!("& {{{script}}} -p '{}'", path.display().to_string().replace('\'', "''"))]);
    cmd.creation_flags(0x0800_0000);
    cmd.output().await.map(|o| String::from_utf8_lossy(&o.stdout).trim() == "ok").unwrap_or(false)
}

#[cfg(not(windows))]
async fn signed_by_cloudflare(_path: &Path) -> bool { false }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn board_round_trip_and_wrong_key() {
        let dir = std::env::temp_dir().join(format!("chel-board-{}", uuid::Uuid::new_v4()));
        let board = Board::load_or_create(&dir).unwrap();
        assert_eq!(Board::load_or_create(&dir).unwrap().topic, board.topic, "board persists");
        let sealed = board.seal("https://a-b-c.trycloudflare.com").unwrap();
        assert!(!sealed.contains("trycloudflare"), "address is not readable on ntfy");
        assert_eq!(board.open(&sealed).as_deref(), Some("https://a-b-c.trycloudflare.com"));
        let other = Board::load_or_create(&dir.join("other")).unwrap();
        assert_eq!(other.open(&sealed), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn finds_quick_tunnel_url_in_cloudflared_log() {
        let line = "2026-11-28T15:00:00Z INF |  https://brave-cat-sun-moon.trycloudflare.com                                  |";
        assert_eq!(find_tunnel_url(line).as_deref(), Some("https://brave-cat-sun-moon.trycloudflare.com"));
        assert_eq!(find_tunnel_url("INF Requesting new quick Tunnel on trycloudflare.com..."), None);
        assert_eq!(find_tunnel_url("see https://www.cloudflare.com/website-terms/"), None);
    }
}

#[cfg(test)]
mod live {
    use super::*;

    /// Real network: cloudflared download, quick tunnel, ntfy board. Run with --ignored.
    #[tokio::test]
    #[ignore = "uses the internet (Cloudflare and ntfy.sh)"]
    async fn tunnel_reaches_local_server_and_board_has_address() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let app = axum::Router::new().route("/health", axum::routing::get(|| async { "chel-ok" }));
            axum::serve(listener, app).await.unwrap();
        });
        let dir = std::env::var_os("CHEL_TEST_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir).join("chel-tunnel-test");
        let board = Board::load_or_create(&dir).unwrap();
        let tunnel = Tunnel::start(addr, dir, board.clone());
        let url = tunnel.wait_url(Duration::from_secs(300)).await.unwrap_or_else(|| panic!("no tunnel url: {:?}", tunnel.error.try_read().map(|e| e.clone())));
        println!("tunnel: {url}");
        let http = reqwest::Client::new();
        let mut body = String::new();
        for _ in 0..30 {
            if let Ok(r) = http.get(format!("{url}/health")).send().await {
                body = r.text().await.unwrap_or_default();
                if body == "chel-ok" { break; }
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        assert_eq!(body, "chel-ok", "reached the local server through the tunnel");
        let raw = http.get(format!("{NTFY}/{}/json?poll=1&since=10m", board.topic)).send().await.unwrap().text().await.unwrap();
        let last = raw.lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).filter(|v| v["event"] == "message").last().expect("board message");
        let message = last["message"].as_str().unwrap();
        assert!(!message.contains("trycloudflare"));
        assert_eq!(board.open(message).as_deref(), Some(url.as_str()));
        tunnel.stop();
    }
}
