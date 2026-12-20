#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};

use super::{OpenCodeHarnessConfig, OpenCodeStreamState};
use crate::context::{EndpointAccess, SessionContext, SessionSettings, TurnOutcome};
use crate::errors::HarnessError;
use crate::events::Event;
use crate::options::{HarnessOptions, OpenCodeOptions};
use crate::sandbox::Sandbox as _;
use crate::sandbox::local::LocalSandbox;
use crate::sandbox::local::process::PROCESS_KILL_GRACE;
use crate::transformation::{
    BaseCLIHarnessConfig as _, BaseHarnessConfig as _, HarnessSessionSetup, TurnInput,
};
use crate::types::{Capabilities, Capability, Harness, JsonObject, PermissionMode};
use rstest::rstest;

#[test]
fn opencode_validation_rejects_managed_keys() {
    let config: JsonObject = serde_json::from_str(r#"{"permission":{"edit":"allow"}}"#).unwrap();
    assert!(matches!(
        super::config::validate_user_config(&config),
        Err(HarnessError::OpenCodeManagedTopLevelKey { key }) if key == "permission"
    ));
}

#[test]
fn opencode_validation_rejects_agent_managed_keys() {
    let config: JsonObject =
        serde_json::from_str(r#"{"agent":{"build":{"model":"other"}}}"#).unwrap();
    assert!(matches!(
        super::config::validate_user_config(&config),
        Err(HarnessError::OpenCodeAgentManagedKeys { section, agent, keys })
            if section == "agent" && agent == "build" && keys == ["model".to_owned()]
    ));
}

#[rstest::rstest]
#[case::top_level(
    r#"{"permission":{"edit":"allow"}}"#,
    "OpenCodeOptions.config['permission'] is managed by LiteLLM; use the matching agent() argument (model=, permissions=, disable_tools=) instead"
)]
#[case::agent(
    r#"{"agent":{"build":{"model":"other"}}}"#,
    "OpenCodeOptions.config['agent']['build'] sets ['model'], which LiteLLM manages; use permissions=/disable_tools=/model= instead"
)]
#[case::mode(
    r#"{"mode":{"plan":{"tools":false}}}"#,
    "OpenCodeOptions.config['mode']['plan'] sets ['tools'], which LiteLLM manages; use permissions=/disable_tools=/model= instead"
)]
#[case::not_a_mapping(
    r#"{"agent":"nope"}"#,
    "OpenCodeOptions.config['agent'] must be a mapping"
)]
#[case::agent_list_repeated_name(
    r#"{"agent":{"build":["model","model"]}}"#,
    "OpenCodeOptions.config['agent']['build'] sets ['model'], which LiteLLM manages; use permissions=/disable_tools=/model= instead"
)]
#[case::mode_list_two_names(
    r#"{"mode":{"plan":["tools","model"]}}"#,
    "OpenCodeOptions.config['mode']['plan'] sets ['model', 'tools'], which LiteLLM manages; use permissions=/disable_tools=/model= instead"
)]
fn config_errors_match_litellm(#[case] raw: &str, #[case] expected: &str) {
    let config: JsonObject = serde_json::from_str(raw).unwrap();
    assert_eq!(
        super::config::validate_user_config(&config)
            .unwrap_err()
            .to_string(),
        expected
    );
}

#[rstest::rstest]
#[case::null_section(r#"{"agent":null}"#)]
#[case::null_agent(r#"{"agent":{"build":null}}"#)]
#[case::false_agent(r#"{"agent":{"build":false}}"#)]
#[case::zero_agent(r#"{"agent":{"build":0}}"#)]
#[case::empty_string_agent(r#"{"agent":{"build":""}}"#)]
#[case::non_empty_string_agent(r#"{"agent":{"build":"model"}}"#)]
#[case::empty_list_agent(r#"{"agent":{"build":[]}}"#)]
#[case::empty_mapping_agent(r#"{"agent":{"build":{}}}"#)]
fn section_shapes_follow_litellm(#[case] raw: &str) {
    let config: JsonObject = serde_json::from_str(raw).unwrap();
    super::config::validate_user_config(&config).unwrap();
}

#[test]
fn opencode_validation_accepts_unmanaged_agent_fields() {
    let config: JsonObject =
        serde_json::from_str(r#"{"agent":{"build":{"description":"custom"}}}"#).unwrap();
    super::config::validate_user_config(&config).unwrap();
}

#[rstest::rstest]
#[case::read_only(PermissionMode::ReadOnly, &[], &[("bash", "deny"), ("edit", "deny"), ("webfetch", "deny")])]
#[case::edit(PermissionMode::Edit, &[], &[("bash", "deny"), ("edit", "allow"), ("webfetch", "allow")])]
#[case::full(PermissionMode::Full, &[], &[("*", "allow")])]
fn opencode_validation_permission_rules_match_mode(
    #[case] permissions: PermissionMode,
    #[case] disable_tools: &[&str],
    #[case] expected_pairs: &[(&str, &str)],
) {
    let disabled: Vec<String> = disable_tools
        .iter()
        .map(|tool| (*tool).to_owned())
        .collect();
    let rules = super::permissions::permission_rules(permissions, &disabled);
    let expected: BTreeMap<String, String> = expected_pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect();
    assert_eq!(rules, expected);
}

#[test]
fn opencode_validation_disable_tools_deny_wins_last() {
    let rules = super::permissions::permission_rules(
        PermissionMode::Edit,
        &["write".to_owned(), "bash".to_owned()],
    );
    assert_eq!(rules.get("edit").map(String::as_str), Some("deny"));
    assert_eq!(rules.get("bash").map(String::as_str), Some("deny"));
    assert_eq!(rules.get("webfetch").map(String::as_str), Some("allow"));
}

fn base_config_inputs<'cfg>(
    user_config: &'cfg JsonObject,
    disable_tools: &'cfg [String],
) -> super::config::ConfigInputs<'cfg> {
    super::config::ConfigInputs {
        model: "claude-x",
        base_url: "http://localhost:1234/v1".to_owned(),
        token_path: "/private/token".to_owned(),
        permissions: PermissionMode::Full,
        disable_tools,
        user_config,
        instructions_path: None,
        skills_path: None,
    }
}

#[test]
fn opencode_config_merges_underneath_managed_keys() {
    let user_config: JsonObject =
        serde_json::from_str(r#"{"instructions":["user.md"],"keep":true}"#).unwrap();
    let config =
        super::config::build_opencode_config(&base_config_inputs(&user_config, &[])).unwrap();
    assert_eq!(config.get("keep"), Some(&serde_json::Value::Bool(true)));
    assert_eq!(
        config.get("model"),
        Some(&serde_json::Value::String("litellm/claude-x".to_owned()))
    );
    assert_eq!(
        config.get("autoupdate"),
        Some(&serde_json::Value::Bool(false))
    );
    let provider = config
        .get("provider")
        .and_then(|value| value.get("litellm"));
    assert!(provider.is_some());
}

#[test]
fn opencode_config_omits_empty_optional_sections() {
    let user_config = JsonObject::new();
    let config =
        super::config::build_opencode_config(&base_config_inputs(&user_config, &[])).unwrap();
    assert!(!config.contains_key("instructions"));
    assert!(!config.contains_key("skills"));
}

#[test]
fn opencode_config_preserves_skills_without_paths() {
    let user_config: JsonObject = serde_json::from_str(r#"{"skills":{"urls":["x"]}}"#).unwrap();
    let config =
        super::config::build_opencode_config(&base_config_inputs(&user_config, &[])).unwrap();
    assert_eq!(config["skills"]["urls"], serde_json::json!(["x"]));
    assert!(!config["skills"].as_object().unwrap().contains_key("paths"));
}

#[rstest]
#[case::instructions(r#"{"instructions":null}"#, "instructions")]
#[case::skill_paths(r#"{"skills":{"paths":null}}"#, "skills")]
#[case::skills(r#"{"skills":null}"#, "skills")]
fn opencode_config_preserves_null(#[case] raw: &str, #[case] key: &str) {
    let user_config: JsonObject = serde_json::from_str(raw).unwrap();
    let mut inputs = base_config_inputs(&user_config, &[]);
    let config = super::config::build_opencode_config(&inputs).unwrap();
    assert_eq!(config.get(key), user_config.get(key));
    inputs.instructions_path = Some("/private/instructions.md".to_owned());
    inputs.skills_path = Some("/private/skills".to_owned());
    let appended = super::config::build_opencode_config(&inputs).unwrap();
    assert_eq!(
        appended["instructions"],
        serde_json::json!(["/private/instructions.md"])
    );
    assert_eq!(
        appended["skills"]["paths"],
        serde_json::json!(["/private/skills"])
    );
}

#[rstest]
#[case::instructions(
    r#"{"instructions":"AGENTS.md"}"#,
    "OpenCodeOptions.config[instructions]"
)]
#[case::skill_paths(
    r#"{"skills":{"paths":"skills"}}"#,
    "OpenCodeOptions.config[skills.paths]"
)]
#[case::skills(r#"{"skills":"skills"}"#, "OpenCodeOptions.config[skills]")]
#[case::instructions_number(r#"{"instructions":1}"#, "OpenCodeOptions.config[instructions]")]
#[case::instructions_object(r#"{"instructions":{}}"#, "OpenCodeOptions.config[instructions]")]
#[case::instructions_bool(r#"{"instructions":false}"#, "OpenCodeOptions.config[instructions]")]
#[case::paths_number(r#"{"skills":{"paths":1}}"#, "OpenCodeOptions.config[skills.paths]")]
#[case::paths_object(r#"{"skills":{"paths":{}}}"#, "OpenCodeOptions.config[skills.paths]")]
#[case::paths_bool(
    r#"{"skills":{"paths":false}}"#,
    "OpenCodeOptions.config[skills.paths]"
)]
fn opencode_config_rejects_non_list_or_mapping(#[case] raw: &str, #[case] expected: &str) {
    let user_config: JsonObject = serde_json::from_str(raw).unwrap();
    assert!(matches!(
        super::config::build_opencode_config(&base_config_inputs(&user_config, &[])),
        Err(HarnessError::OptionsMismatch { given, .. }) if given == expected
    ));
}

#[test]
fn opencode_config_appends_extra_instructions_and_skills() {
    let user_config: JsonObject =
        serde_json::from_str(r#"{"instructions":["user.md"],"skills":{"paths":["user-skills"]}}"#)
            .unwrap();
    let disable_tools = Vec::new();
    let mut inputs = base_config_inputs(&user_config, &disable_tools);
    inputs.instructions_path = Some("/private/instructions.md".to_owned());
    inputs.skills_path = Some("/private/skills".to_owned());
    let config = super::config::build_opencode_config(&inputs).unwrap();
    let instructions = config["instructions"].as_array().unwrap();
    assert_eq!(instructions.len(), 2);
    assert_eq!(
        instructions[1],
        serde_json::Value::String("/private/instructions.md".to_owned())
    );
    let skill_paths = config["skills"]["paths"].as_array().unwrap();
    assert_eq!(skill_paths.len(), 2);
}

#[test]
fn opencode_config_rejects_managed_keys_before_merge() {
    let user_config: JsonObject = serde_json::from_str(r#"{"model":"other"}"#).unwrap();
    assert!(matches!(
        super::config::build_opencode_config(&base_config_inputs(&user_config, &[])),
        Err(HarnessError::OpenCodeManagedTopLevelKey { key }) if key == "model"
    ));
}

#[test]
fn opencode_config_build_instructions_appends_schema() {
    let (_root, mut context) = session_context();
    context.settings.instructions = Some("be terse".to_owned());
    context.settings.output_schema = Some(
        serde_json::from_str(r#"{"type":"object","properties":{"answer":{"type":"string"}}}"#)
            .unwrap(),
    );
    let instructions = super::config::build_instructions(&context)
        .unwrap()
        .unwrap();
    assert!(instructions.starts_with("be terse\n\n"));
    assert!(instructions.contains("JSON schema"));
    context.settings.output_schema = None;
    context.settings.instructions = None;
    assert!(
        super::config::build_instructions(&context)
            .unwrap()
            .is_none()
    );
}

#[test]
fn opencode_config_turn_prompt_repeats_schema() {
    let (_root, mut context) = session_context();
    context.settings.output_schema = Some(
        serde_json::from_str(r#"{"type":"object","properties":{"answer":{"type":"string"}}}"#)
            .unwrap(),
    );
    let prompt = super::config::turn_prompt(&context, "do work").unwrap();
    assert!(prompt.starts_with("do work\n\n"));
    assert!(prompt.contains("JSON schema"));
    context.settings.output_schema = None;
    assert_eq!(
        super::config::turn_prompt(&context, "do work").unwrap(),
        "do work"
    );
}

fn settings() -> SessionSettings {
    SessionSettings {
        model: Some("claude-x".to_owned()),
        gateway: None,
        api_key: None,
        api_base: None,
        instructions: None,
        skills: Vec::new(),
        disable_tools: Vec::new(),
        permissions: PermissionMode::Full,
        on_approval: None,
        output_schema: None,
        max_turns: None,
        timeout: None,
        metadata: JsonObject::new(),
        options: None,
    }
}

fn endpoint() -> EndpointAccess {
    EndpointAccess {
        url: "http://127.0.0.1:4321".to_owned(),
        port: 4321,
        token: secrecy::SecretString::from("private-token"),
        model: None,
    }
}

fn session_context() -> (tempfile::TempDir, SessionContext<LocalSandbox>) {
    let root = tempfile::tempdir().unwrap();
    let sandbox = LocalSandbox::new(
        root.path(),
        &BTreeMap::new(),
        root.path().to_path_buf(),
        PROCESS_KILL_GRACE,
    )
    .unwrap();
    let context = SessionContext {
        harness: Harness::OpenCode,
        sandbox,
        session_id: "session-1".to_owned(),
        settings: settings(),
        outcome: TurnOutcome::default(),
        endpoint: Some(endpoint()),
    };
    (root, context)
}

#[test]
fn opencode_setup_isolates_token_and_xdg() {
    use secrecy::ExposeSecret as _;

    let (_root, context) = session_context();
    let setup = OpenCodeHarnessConfig
        .transform_session_setup(&context, "/private")
        .unwrap();
    assert_eq!(
        setup.files.get("token").map(Vec::as_slice),
        Some(b"private-token".as_slice())
    );
    assert_eq!(setup.skills_dir.as_deref(), Some("skills"));
    assert_eq!(setup.persisted_dirs.first().unwrap().cache_path, "opencode");
    assert!(
        !setup.env["OPENCODE_CONFIG_CONTENT"]
            .expose_secret()
            .contains("private-token")
    );
    assert!(
        setup.env["OPENCODE_CONFIG_CONTENT"]
            .expose_secret()
            .contains("{file:/private/token}")
    );
}

#[rstest::rstest]
#[case::config("config")]
#[case::data("data")]
#[case::state("state")]
#[case::cache("cache")]
fn opencode_setup_isolates_xdg_subdir(#[case] sub: &str) {
    use secrecy::ExposeSecret as _;

    let (_root, context) = session_context();
    let setup = OpenCodeHarnessConfig
        .transform_session_setup(&context, "/private")
        .unwrap();
    let key = format!("XDG_{}_HOME", sub.to_uppercase());
    assert_eq!(
        setup.env[&key].expose_secret(),
        format!("/private/xdg/{sub}")
    );
}

#[test]
fn opencode_setup_writes_instructions_file_only_when_present() {
    let (_root, mut context) = session_context();
    let setup_without_instructions = OpenCodeHarnessConfig
        .transform_session_setup(&context, "/private")
        .unwrap();
    assert!(
        !setup_without_instructions
            .files
            .contains_key("instructions.md")
    );
    context.settings.instructions = Some("be terse".to_owned());
    let setup_with_instructions = OpenCodeHarnessConfig
        .transform_session_setup(&context, "/private")
        .unwrap();
    assert_eq!(
        setup_with_instructions
            .files
            .get("instructions.md")
            .map(Vec::as_slice),
        Some(b"be terse".as_slice())
    );
}

#[test]
fn endpoint_missing_fails() {
    let (_root, mut context) = session_context();
    context.endpoint = None;
    let error = OpenCodeHarnessConfig
        .transform_session_setup(&context, "/private")
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "OpenCode needs the session model endpoint"
    );
}

#[test]
fn endpoint_base_url_and_token() {
    use secrecy::ExposeSecret as _;

    let (_root, context) = session_context();
    let setup = OpenCodeHarnessConfig
        .transform_session_setup(&context, "/private")
        .unwrap();
    assert_eq!(
        setup.files.get("token").map(Vec::as_slice),
        Some(b"private-token".as_slice())
    );
    let config: JsonObject =
        serde_json::from_str(setup.env["OPENCODE_CONFIG_CONTENT"].expose_secret()).unwrap();
    assert_eq!(
        config["provider"]["litellm"]["options"]["baseURL"],
        "http://127.0.0.1:4321/v1"
    );
    assert_eq!(
        config["provider"]["litellm"]["options"]["apiKey"],
        "{file:/private/token}"
    );
}

#[test]
fn endpoint_docker_host() {
    use crate::sandbox::docker::DockerSandbox;
    use secrecy::ExposeSecret as _;

    let sandbox =
        DockerSandbox::new("python:3.12".to_owned(), Vec::new(), None, Vec::new(), None).unwrap();
    let context = SessionContext {
        harness: Harness::OpenCode,
        sandbox,
        session_id: "session-1".to_owned(),
        settings: settings(),
        outcome: TurnOutcome::default(),
        endpoint: Some(endpoint()),
    };
    let setup = OpenCodeHarnessConfig
        .transform_session_setup(&context, "/private")
        .unwrap();
    let config: JsonObject =
        serde_json::from_str(setup.env["OPENCODE_CONFIG_CONTENT"].expose_secret()).unwrap();
    assert_eq!(
        config["provider"]["litellm"]["options"]["baseURL"],
        "http://host.docker.internal:4321/v1"
    );
}

#[test]
fn endpoint_model_fallback() {
    use secrecy::ExposeSecret as _;

    let (_root, mut context) = session_context();
    context.settings.model = None;
    context.endpoint.as_mut().unwrap().model = Some("team-group".to_owned());
    let setup = OpenCodeHarnessConfig
        .transform_session_setup(&context, "/private")
        .unwrap();
    let config: JsonObject =
        serde_json::from_str(setup.env["OPENCODE_CONFIG_CONTENT"].expose_secret()).unwrap();
    assert_eq!(config["model"], "litellm/team-group");
    let request = OpenCodeHarnessConfig
        .transform_turn_request(
            &context,
            TurnInput {
                setup: &setup,
                private_dir: "/private",
                prompt: "do work",
                native_session_id: None,
            },
        )
        .unwrap();
    assert_eq!(
        request.argv.get(7).map(String::as_str),
        Some("litellm/team-group")
    );
    context.settings.model = Some("claude-x".to_owned());
    let second_setup = OpenCodeHarnessConfig
        .transform_session_setup(&context, "/private")
        .unwrap();
    let second_config: JsonObject =
        serde_json::from_str(second_setup.env["OPENCODE_CONFIG_CONTENT"].expose_secret()).unwrap();
    assert_eq!(second_config["model"], "litellm/claude-x");
}

#[test]
fn endpoint_needs_model() {
    let (_root, mut context) = session_context();
    context.settings.model = None;
    let error = OpenCodeHarnessConfig
        .transform_session_setup(&context, "/private")
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Harness.OPENCODE needs model= (a gateway model group or litellm model)"
    );
    let setup = HarnessSessionSetup::default();
    let turn_error = OpenCodeHarnessConfig
        .transform_turn_request(
            &context,
            TurnInput {
                setup: &setup,
                private_dir: "/private",
                prompt: "do work",
                native_session_id: None,
            },
        )
        .unwrap_err();
    assert_eq!(
        turn_error.to_string(),
        "Harness.OPENCODE needs model= (a gateway model group or litellm model)"
    );
}

#[rstest::rstest]
#[case::first(None)]
#[case::resume(Some("session-xyz"))]
fn opencode_argv_matches_turn_shape(#[case] native_session_id: Option<&str>) {
    let (_root, context) = session_context();
    let setup = OpenCodeHarnessConfig
        .transform_session_setup(&context, "/private")
        .unwrap();
    let request = OpenCodeHarnessConfig
        .transform_turn_request(
            &context,
            TurnInput {
                setup: &setup,
                private_dir: "/private",
                prompt: "do work",
                native_session_id,
            },
        )
        .unwrap();
    assert_eq!(
        &request.argv[..8],
        &[
            "opencode".to_owned(),
            "run".to_owned(),
            "--pure".to_owned(),
            "--format".to_owned(),
            "json".to_owned(),
            "--thinking".to_owned(),
            "-m".to_owned(),
            "litellm/claude-x".to_owned(),
        ]
    );
    assert!(request.argv.iter().any(|arg| arg == "--agent"));
    assert!(request.argv.iter().any(|arg| arg == "build"));
    assert_eq!(request.stdin, "do work");
    assert_eq!(request.cwd.as_deref(), Some(context.sandbox.workdir()));
    let mut trailing = request.argv.iter().rev();
    let last = trailing.next().map(String::as_str);
    let second_to_last = trailing.next().map(String::as_str);
    if let Some(id) = native_session_id {
        assert_eq!(last, Some(id));
        assert_eq!(second_to_last, Some("--session"));
    } else {
        assert_eq!(last, Some("litellm-harness"));
        assert_eq!(second_to_last, Some("--title"));
    }
}

#[test]
fn opencode_argv_omits_agent_flag_when_empty() {
    let (_root, mut context) = session_context();
    context.settings.options = Some(HarnessOptions::OpenCode(OpenCodeOptions {
        agent: String::new(),
        config: JsonObject::new(),
        env: BTreeMap::new(),
    }));
    let setup = OpenCodeHarnessConfig
        .transform_session_setup(&context, "/private")
        .unwrap();
    let request = OpenCodeHarnessConfig
        .transform_turn_request(
            &context,
            TurnInput {
                setup: &setup,
                private_dir: "/private",
                prompt: "do work",
                native_session_id: None,
            },
        )
        .unwrap();
    assert!(!request.argv.iter().any(|arg| arg == "--agent"));
}

#[test]
fn opencode_parsing_text_and_reasoning_deltas() {
    let mut state = OpenCodeStreamState::default();
    let start: JsonObject = serde_json::from_str(r#"{"type":"step_start"}"#).unwrap();
    assert!(super::stream::transform_line(&start, &mut state).is_empty());
    let text: JsonObject =
        serde_json::from_str(r#"{"type":"text","part":{"text":"hello"}}"#).unwrap();
    let text_events = super::stream::transform_line(&text, &mut state);
    assert!(matches!(text_events.as_slice(), [Event::Text { delta }] if delta == "hello"));
    assert_eq!(state.final_text, "hello");
    let reasoning: JsonObject =
        serde_json::from_str(r#"{"type":"reasoning","part":{"text":"thinking"}}"#).unwrap();
    let reasoning_events = super::stream::transform_line(&reasoning, &mut state);
    assert!(
        matches!(reasoning_events.as_slice(), [Event::Reasoning { delta }] if delta == "thinking")
    );
}

#[test]
fn opencode_parsing_empty_text_emits_nothing() {
    let mut state = OpenCodeStreamState::default();
    let text: JsonObject = serde_json::from_str(r#"{"type":"text","part":{"text":""}}"#).unwrap();
    assert!(super::stream::transform_line(&text, &mut state).is_empty());
}

#[test]
fn opencode_parsing_tool_call_precedes_result() {
    let mut state = OpenCodeStreamState::default();
    let line: JsonObject = serde_json::from_str(
        r#"{"type":"tool_use","part":{"tool":"edit","callID":"call-1","state":{"status":"completed","input":{"path":"a.py"},"output":"ok"}}}"#,
    )
    .unwrap();
    let events = super::stream::transform_line(&line, &mut state);
    assert!(matches!(
        events.first(),
        Some(Event::ToolCall { name, native_name, builtin: true, .. })
            if name == "edit" && native_name == "edit"
    ));
    assert!(matches!(
        events.get(1),
        Some(Event::ToolResult { output, is_error: false, .. }) if output == "ok"
    ));
}

#[test]
fn opencode_parsing_invalid_tool_is_error() {
    let mut state = OpenCodeStreamState::default();
    let line: JsonObject = serde_json::from_str(
        r#"{"type":"tool_use","part":{"tool":"invalid","callID":"call-1","state":{"status":"completed","output":"no such tool"}}}"#,
    )
    .unwrap();
    let events = super::stream::transform_line(&line, &mut state);
    assert!(matches!(
        events.get(1),
        Some(Event::ToolResult { is_error: true, .. })
    ));
}

#[test]
fn opencode_parsing_tool_error_status_sets_is_error() {
    let mut state = OpenCodeStreamState::default();
    let line: JsonObject = serde_json::from_str(
        r#"{"type":"tool_use","part":{"tool":"bash","callID":"call-1","state":{"status":"error","error":"boom"}}}"#,
    )
    .unwrap();
    let events = super::stream::transform_line(&line, &mut state);
    assert!(matches!(
        events.get(1),
        Some(Event::ToolResult { output, is_error: true, .. }) if output == "boom"
    ));
}

#[test]
fn opencode_parsing_accumulates_error_messages() {
    let mut state = OpenCodeStreamState::default();
    let first: JsonObject =
        serde_json::from_str(r#"{"type":"error","error":"first problem"}"#).unwrap();
    assert!(super::stream::transform_line(&first, &mut state).is_empty());
    let second: JsonObject =
        serde_json::from_str(r#"{"type":"error","error":{"name":"second problem"}}"#).unwrap();
    assert!(super::stream::transform_line(&second, &mut state).is_empty());
    assert_eq!(
        state.error.as_deref(),
        Some("first problem\nsecond problem")
    );
}

#[test]
fn opencode_parsing_appends_malformed_event_errors() {
    let mut state = OpenCodeStreamState::default();
    let error: JsonObject =
        serde_json::from_str(r#"{"type":"error","error":"first problem"}"#).unwrap();
    super::stream::transform_line(&error, &mut state);
    let malformed: JsonObject =
        serde_json::from_str(r#"{"type":"text","sessionID":7,"part":{"text":"ignored"}}"#).unwrap();
    super::stream::transform_line(&malformed, &mut state);
    let message = state.error.as_deref().unwrap();
    assert!(message.starts_with("first problem\nopencode line could not be parsed:"));
}

#[test]
fn opencode_response_error_fails_even_at_exit_zero() {
    let (_root, context) = session_context();
    let state = OpenCodeStreamState {
        session_id: None,
        final_text: "partial".to_owned(),
        error: Some("opencode broke".to_owned()),
        step_texts: Vec::new(),
    };
    assert!(matches!(
        OpenCodeHarnessConfig.transform_turn_response(&context, &state, 0, &[]),
        Err(HarnessError::TurnFailed { .. })
    ));
}

#[test]
fn opencode_response_nonzero_exit_fails() {
    let (_root, context) = session_context();
    let state = OpenCodeStreamState::default();
    assert!(matches!(
        OpenCodeHarnessConfig.transform_turn_response(&context, &state, 1, &["boom".to_owned()]),
        Err(HarnessError::TurnFailed { .. })
    ));
}

#[test]
fn opencode_response_extracts_output_json_only_with_schema() {
    let (_root, mut context) = session_context();
    let state = OpenCodeStreamState {
        session_id: None,
        final_text: r#"here: {"answer":"yes"}"#.to_owned(),
        error: None,
        step_texts: Vec::new(),
    };
    context.settings.output_schema = Some(
        serde_json::from_str(r#"{"type":"object","properties":{"answer":{"type":"string"}}}"#)
            .unwrap(),
    );
    let response_with_schema = OpenCodeHarnessConfig
        .transform_turn_response(&context, &state, 0, &[])
        .unwrap();
    assert_eq!(
        response_with_schema.output_json.as_deref(),
        Some(r#"{"answer": "yes"}"#)
    );
    context.settings.output_schema = None;
    let response_without_schema = OpenCodeHarnessConfig
        .transform_turn_response(&context, &state, 0, &[])
        .unwrap();
    assert!(response_without_schema.output_json.is_none());
}

#[test]
fn opencode_response_capabilities_match_litellm() {
    assert_eq!(
        OpenCodeHarnessConfig.capabilities(),
        Capabilities {
            supported: BTreeSet::from([
                Capability::StructuredOutput,
                Capability::ToolFiltering,
                Capability::Skills,
                Capability::Resume,
            ]),
            permission_modes: BTreeSet::from([
                PermissionMode::ReadOnly,
                PermissionMode::Edit,
                PermissionMode::Full,
            ]),
        }
    );
}
