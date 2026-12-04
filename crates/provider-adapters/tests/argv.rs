use provider_adapters::{build_process_spec, AdapterError};
use shared_protocol::{AgentLaunchRequest, ProviderId};
use std::path::PathBuf;

fn request(provider: ProviderId) -> AgentLaunchRequest {
    AgentLaunchRequest {
        provider,
        prompt: "Implementar endpoint de saúde".into(),
        cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        model: Some("model-test".into()),
        effort: Some("HIGH".into()),
        display_name: Some("Backend agent".into()),
        resume_id: None,
        add_dirs: Vec::new(),
        allowed_tools: Vec::new(),
        system_note: None,
        auto_mode: false,
        acp_command: vec![],
    }
}

#[test]
fn claude_adapter_builds_streaming_print_arguments() {
    let spec = build_process_spec(request(ProviderId::ClaudeCode)).unwrap();
    assert_eq!(spec.program, "claude");
    assert!(spec
        .args
        .windows(2)
        .any(|pair| pair[0] == "--output-format" && pair[1] == "stream-json"));
    assert!(spec
        .args
        .iter()
        .any(|arg| arg == "--include-partial-messages"));
    assert!(spec
        .args
        .windows(2)
        .any(|pair| pair[0] == "--effort" && pair[1] == "high"));
    assert_eq!(spec.model.as_deref(), Some("model-test"));
    assert_eq!(spec.effort.as_deref(), Some("high"));
}

#[test]
fn codex_adapter_uses_exec_json_and_reasoning_effort_override() {
    let spec = build_process_spec(request(ProviderId::Codex)).unwrap();
    assert_eq!(spec.program, "codex");
    assert_eq!(spec.args[0], "exec");
    assert_eq!(spec.args[1], "--json");
    assert!(spec
        .args
        .windows(2)
        .any(|pair| pair[0] == "--model" && pair[1] == "model-test"));
    assert!(spec
        .args
        .windows(2)
        .any(|pair| pair[0] == "-c" && pair[1] == "model_reasoning_effort=high"));
    assert_eq!(
        spec.args.last().map(String::as_str),
        Some("Implementar endpoint de saúde")
    );
}

#[test]
fn antigravity_adapter_is_isolated_from_other_provider_flags() {
    let spec = build_process_spec(request(ProviderId::Antigravity)).unwrap();
    assert_eq!(spec.program, "agy");
    assert!(spec
        .args
        .windows(2)
        .any(|pair| pair[0] == "--output-format" && pair[1] == "stream-json"));
    // The model id already carries the effort; agy rejects --effort with Claude models.
    assert!(!spec.args.iter().any(|arg| arg == "--effort"));
    assert!(!spec.args.iter().any(|arg| arg == "--json"));

    let mut no_model = request(ProviderId::Antigravity);
    no_model.model = None;
    let spec = build_process_spec(no_model).unwrap();
    assert!(spec
        .args
        .windows(2)
        .any(|pair| pair[0] == "--effort" && pair[1] == "high"));
}

#[test]
fn adapter_rejects_effort_values_outside_provider_contract() {
    let mut input = request(ProviderId::Codex);
    input.effort = Some("max".into());
    assert!(matches!(
        build_process_spec(input),
        Err(AdapterError::InvalidEffort {
            provider: ProviderId::Codex,
            ..
        })
    ));
}

#[test]
fn adapter_rejects_an_empty_prompt() {
    let mut input = request(ProviderId::ClaudeCode);
    input.prompt = "  \n".into();
    assert!(matches!(
        build_process_spec(input),
        Err(AdapterError::EmptyPrompt)
    ));
}

#[test]
fn auto_mode_adds_each_providers_full_access_flag_and_off_adds_none() {
    let flag = |provider: ProviderId, auto: bool| {
        let mut r = request(provider);
        r.auto_mode = auto;
        build_process_spec(r).unwrap().args.join(" ")
    };
    assert!(flag(ProviderId::ClaudeCode, true).contains("--permission-mode bypassPermissions"));
    assert!(flag(ProviderId::Codex, true).contains("--sandbox danger-full-access"));
    assert!(flag(ProviderId::Antigravity, true).contains("--dangerously-skip-permissions"));
    for p in [ProviderId::ClaudeCode, ProviderId::Codex, ProviderId::Antigravity] {
        let off = flag(p, false);
        assert!(!off.contains("bypassPermissions") && !off.contains("danger-full-access") && !off.contains("skip-permissions"));
    }
}

#[test]
fn acp_agents_run_through_chel_bridge() {
    let mut req = request(ProviderId::Acp);
    assert!(build_process_spec(req.clone()).is_err(), "an ACP agent needs its command");
    req.acp_command = vec!["opencode".into(), "acp".into()];
    let spec = build_process_spec(req).unwrap();
    assert_eq!(spec.args[0], "--acp-bridge");
    let config: serde_json::Value = serde_json::from_str(&spec.args[1]).unwrap();
    assert_eq!(config["command"], serde_json::json!(["opencode", "acp"]));
    assert_eq!(config["prompt"], "Implementar endpoint de saúde");
}

#[test]
fn a_message_starting_with_a_dash_is_never_read_as_an_option() {
    for provider in [ProviderId::ClaudeCode, ProviderId::Codex, ProviderId::Antigravity] {
        let mut req = request(provider);
        req.prompt = "--dangerously-skip-permissions".into();
        let spec = build_process_spec(req).unwrap();
        assert!(
            !spec.args.iter().any(|a| a.starts_with("--dangerously") || a == "--permission-mode"),
            "{provider:?}: {:?}",
            spec.args
        );
        assert!(spec.args.iter().any(|a| a == " --dangerously-skip-permissions"));
    }
}

#[test]
fn acp_registry_matches_the_desktop_list() {
    let engine = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../apps/desktop/src/features/chat/engine.ts"),
    )
    .unwrap();
    for (id, command) in provider_adapters::ACP_AGENTS {
        let quoted: Vec<String> = command.iter().map(|c| format!("\"{c}\"")).collect();
        let line = format!("id: \"{id}\"");
        let entry = engine.lines().find(|l| l.contains(&line)).unwrap_or_else(|| panic!("{id} missing in engine.ts"));
        assert!(entry.contains(&format!("command: [{}]", quoted.join(", "))), "{id}: {entry}");
    }
    let count = engine.lines().filter(|l| l.trim_start().starts_with("{ id: \"")).count();
    assert_eq!(count, provider_adapters::ACP_AGENTS.len(), "engine.ts has agents the PC registry lacks");
    assert_eq!(provider_adapters::acp_command_for("opencode"), Some(vec!["opencode".into(), "acp".into()]));
    assert_eq!(provider_adapters::acp_command_for("calc"), None);
}

#[test]
fn long_messages_go_to_a_text_file() {
    for provider in [ProviderId::ClaudeCode, ProviderId::Codex, ProviderId::Antigravity] {
        let mut req = request(provider);
        let long = "ação ".repeat(3000);
        req.prompt = long.clone();
        let spec = build_process_spec(req).unwrap();
        let joined = spec.args.join(" ");
        assert!(joined.len() < 4000, "{provider:?} command line still long");
        let path = joined.split("arquivo de texto: ").nth(1).unwrap().split('\n').next().unwrap();
        assert!(std::fs::read_to_string(path).unwrap().starts_with(&long));
        std::fs::remove_file(path).ok();
    }
}
