//! Dev helper: `acp-bridge '<json config>'` runs one turn, like `chel-desktop --acp-bridge`.
#[tokio::main]
async fn main() {
    let raw = std::env::args().nth(1).unwrap_or_default();
    let config = serde_json::from_str(&raw).expect("config JSON");
    std::process::exit(acp_bridge::run(config).await);
}
