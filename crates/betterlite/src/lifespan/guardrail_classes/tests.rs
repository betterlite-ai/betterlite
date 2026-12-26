#![cfg(test)]

use std::fs;
use std::ptr;
use std::sync::Arc;
use std::time::SystemTime;

use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_config::sections::guardrail_params::records::GuardrailDefinitionLocation;
use betterlite_config::tls::{TlsPolicyError, Verification};
use betterlite_config::types::Config;
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_context::local_ttl_cache::dual::Ttl;
use betterlite_core::api::responses_tool_results::caller_store::ToolCallCaller;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_registry::handler::locked::initialize_guardrail;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_server::proxy_logging::state::callbacks::callbacks;
use betterlite_server_guardrails::guardrail_dispatch::ports::ClassPortInputs;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use uuid::Uuid;

use super::error::ClassPortsError;
use super::mcp_ports::McpSlot;
use super::{ClassInputs, build_classes};
use crate::config_boot::test_support::managed_state;
use crate::lifespan::ports::Env;
use crate::lifespan::router_boot::tests::support::{config_from, config_with_lookup, environment};
use crate::lifespan::started::Started;
use crate::lifespan::tests::handoff_support::{Extra, Handoff, HandoffSetup, PLAIN, start_handoff};

const TOOL: &str = "guardrails:\n  - guardrail_name: tools\n    litellm_params: {guardrail: tool_policy, mode: pre_call}\n";
const LEGACY: &str = "litellm_settings:\n  output_parse_pii: true\n  default_in_memory_ttl: 42\n  guardrails:\n    - prompt_injection:\n        callbacks: [lakera_prompt_injection]\n";
const LAKERA: &str = "general_settings: {master_key: sk-test}\nguardrails:\n  - guardrail_name: scan\n    litellm_params: {guardrail: lakera, mode: during_call, default_on: true, api_base: 'http://127.0.0.1:1'}\n";

fn ports_for(
    handoff: &Handoff,
    config: &Config,
    env: &Env,
    chat: &ChatExecutor,
    aws: &AwsCredentialChain,
) -> Result<ClassPortInputs, ClassPortsError> {
    let started = handoff.started();
    build_classes(ClassInputs {
        config,
        environment: env,
        chat,
        aws,
        logging: &started.proxy_logging,
        secrets: &started.secrets,
        live_environment: &started.environment,
        worker_prompt: false,
        tool_calls: &started.tool_calls,
        python_hooks: &started.python_hooks,
        mcp: &McpSlot::default(),
    })
}

fn aws_for(started: &Started, chat: &ChatExecutor, env: &Env) -> AwsCredentialChain {
    AwsCredentialChain::from_environment(env.clone(), &chat.client, Arc::clone(&started.secrets))
        .unwrap()
}

fn check_services(ports: &ClassPortInputs, chat: &ChatExecutor, started: &Started) {
    assert!(!ports.routes.routes.is_empty());
    assert!(ports.embedder.get().is_none());
    assert_eq!(ports.token.0.len(), 32);
    assert_eq!(
        Uuid::parse_str(&ports.token.0).unwrap().get_version_num(),
        4
    );
    let before = SystemTime::now();
    let observed = ports.clock.now();
    assert!((before..=SystemTime::now()).contains(&observed));
    assert!(Arc::ptr_eq(&ports.client.policy, &chat.client.policy));
    assert!(Arc::ptr_eq(
        &ports.client.deployments,
        &chat.client.deployments
    ));
    assert!(Arc::ptr_eq(&ports.catalog, &chat.model_cost.load().catalog));
    assert!(Arc::ptr_eq(
        &ports.usage_cache,
        &started.proxy_logging.internal_usage_cache()
    ));
    assert!(ptr::addr_eq(
        Arc::as_ptr(&ports.custom_code.module),
        Arc::as_ptr(&ports.custom_code.sandbox)
    ));
}

#[tokio::test]
async fn handoff_vendor_ports_filled() {
    let vars = [
        ("LITELLM_STRICT_GUARDRAIL_MODES", "false"),
        ("XECGUARD_API_BASE", "https://guard.example"),
        ("SSL_VERIFY", "false"),
    ];
    let config = config_with_lookup(LEGACY, &vars);
    let env = environment(&vars);
    let handoff = start_handoff(PLAIN).await;
    let started = handoff.started();
    let chat = &handoff.startup.as_ref().unwrap().chat;
    let aws = aws_for(started, chat, &env);
    let ports = ports_for(&handoff, &config, &env, chat, &aws).unwrap();
    check_services(&ports, chat, started);
    assert!(!ports.strict_modes);
    assert!(!ports.add_function_to_prompt);
    let legacy = &ports.legacy_guardrails.by_name;
    assert_eq!(
        legacy["prompt_injection"].callbacks,
        ["lakera_prompt_injection"]
    );
    assert_eq!(
        ports.environment.lookup("XECGUARD_API_BASE"),
        ports.xecguard.api_base
    );
    assert_eq!(
        ports.xecguard.api_base.as_deref(),
        Some("https://guard.example")
    );
    assert!(ports.presidio.output_parse_pii);
    assert_eq!(ports.tls.verification, Verification::Disabled);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_live_secret_lookup() {
    let handoff = start_handoff(PLAIN).await;
    let started = handoff.started();
    let env = environment(&[]);
    let config = config_from("{}");
    let chat = &handoff.startup.as_ref().unwrap().chat;
    let aws = aws_for(started, chat, &env);
    let ports = ports_for(&handoff, &config, &env, chat, &aws).unwrap();
    assert!(ports.strict_modes);
    assert!(Arc::ptr_eq(&started.secrets, &ports.aws.secrets));
    let lookup = &ports.secrets;
    assert!(lookup.secret_str("GUARD_VALUE").await.unwrap().is_none());
    let mut live = started.environment.lock().await;
    live.insert("GUARD_VALUE".to_owned(), "late".to_owned());
    drop(live);
    let plain = lookup.secret_str("GUARD_VALUE").await.unwrap().unwrap();
    assert_eq!(plain.expose_secret(), "late");
    let value = lookup
        .secret_str("os.environ/GUARD_VALUE")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(value.expose_secret(), "late");
    assert!(matches!(
        lookup.secret_str("oidc/missing-audience").await,
        Err(SecretLookupError::MissingOidcAudience)
    ));
    *started.secrets.manager.write().unwrap() = Some(Arc::new(managed_state(Some("managed"))));
    let managed = lookup.secret_str("GUARD_VALUE").await.unwrap().unwrap();
    assert_eq!(managed.expose_secret(), "managed");
    *started.secrets.manager.write().unwrap() = None;
    handoff.stop().await;
}

#[tokio::test]
async fn class_ports_share_the_started_secrets() {
    let handoff = start_handoff(PLAIN).await;
    let started = handoff.started();
    let env = environment(&[]);
    let config = config_from("{}");
    let chat = &handoff.startup.as_ref().unwrap().chat;
    let aws = aws_for(started, chat, &env);
    let ports = ports_for(&handoff, &config, &env, chat, &aws).unwrap();
    assert!(Arc::ptr_eq(&ports.secrets.lookup, &started.secrets));
    assert!(Arc::ptr_eq(
        &ports.secrets.environment,
        &started.environment
    ));
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_tool_calls_class_ports_read_the_started_store() {
    let handoff = start_handoff(PLAIN).await;
    let started = handoff.started();
    let env = environment(&[]);
    let chat = &handoff.startup.as_ref().unwrap().chat;
    let aws = aws_for(started, chat, &env);
    let ports = ports_for(&handoff, &config_from("{}"), &env, chat, &aws).unwrap();
    let probe = CacheValue::Integer(1_i64);
    ports
        .tool_calls
        .for_key(None)
        .set("probe", probe.clone(), Ttl::Absent);
    let open = started
        .tool_calls
        .for_caller(&ToolCallCaller::Unauthenticated);
    assert_eq!(open.get("probe"), Some(probe));
    assert!(Arc::ptr_eq(
        &started.outputs().tool_calls,
        &started.tool_calls
    ));
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_tool_calls_port_follows_the_master_key_setting() {
    let handoff = start_handoff(PLAIN).await;
    let started = handoff.started();
    let env = environment(&[]);
    let chat = &handoff.startup.as_ref().unwrap().chat;
    let aws = aws_for(started, chat, &env);
    let config = config_from("general_settings: {master_key: sk-test}");
    let ports = ports_for(&handoff, &config, &env, chat, &aws).unwrap();
    ports
        .tool_calls
        .for_key(None)
        .set("probe", CacheValue::Integer(1_i64), Ttl::Absent);
    let open = started
        .tool_calls
        .for_caller(&ToolCallCaller::Unauthenticated);
    assert_eq!(open.get("probe"), None);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_live_callbacks() {
    let handoff = start_handoff(PLAIN).await;
    let started = handoff.started();
    assert!(started.router_guardrails.is_empty());
    assert_eq!(Arc::strong_count(&started.guardrail_classes), 2);
    let source = started.guardrail_classes.callbacks();
    assert!(source.callbacks().await.is_empty());
    let handler = started.guardrail_runtime.handler();
    let config = config_from(TOOL);
    let entry = config.sections.guardrail_params.guardrails[0].clone();
    let added = initialize_guardrail(handler, entry, GuardrailDefinitionLocation::Db)
        .await
        .unwrap();
    let direct = source.callbacks().await;
    assert_eq!(direct.len(), 1);
    let logged = callbacks(&started.proxy_logging).await;
    let matches = logged
        .iter()
        .filter(|callback| Arc::ptr_eq(callback, &direct[0]))
        .count();
    assert_eq!(matches, 1);
    assert_eq!(
        direct[0].guardrail().unwrap().guardrail_name(),
        Some("tools")
    );
    let id = added.guardrail_id.unwrap();
    assert!(started.guardrail_classes.live(&id).await.is_some());
    handler.write().await.delete_in_memory_guardrail(&id);
    assert!(
        !callbacks(&started.proxy_logging)
            .await
            .iter()
            .any(|callback| Arc::ptr_eq(callback, &direct[0]))
    );
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_configured_policy() {
    let config = format!(
        "{}{}policies:\n  strict: {{guardrails: [tools]}}\npolicy_attachments:\n  - policy: strict\n    teams: [eng]\n",
        PLAIN.config, TOOL
    );
    let handoff = start_handoff(HandoffSetup {
        config: &config,
        ..PLAIN
    })
    .await;
    let started = handoff.started();
    assert_eq!(started.router_guardrails.len(), 1);
    let id = started.router_guardrails[0].id.as_deref().unwrap();
    assert!(started.guardrail_classes.live(id).await.is_some());
    assert!(
        started
            .policy_registry
            .lock()
            .unwrap()
            .policies
            .contains_key("strict")
    );
    assert_eq!(
        started.attachment_registry.lock().unwrap().attachments[0].policy,
        "strict"
    );
    assert!(Arc::ptr_eq(
        &started.policies.policies,
        &started.policy_registry
    ));
    assert!(Arc::ptr_eq(
        &started.policies.attachments,
        &started.attachment_registry
    ));
    check_outputs(started);
    handoff.stop().await;
}

fn check_outputs(started: &Started) {
    let outputs = started.outputs();
    assert!(Arc::ptr_eq(
        &outputs.guardrails.runtime,
        &started.guardrail_runtime
    ));
    assert!(Arc::ptr_eq(
        &outputs.guardrails.classes,
        &started.guardrail_classes
    ));
    assert!(Arc::ptr_eq(
        &outputs.guardrails.router_list,
        &started.router_guardrails
    ));
    assert!(Arc::ptr_eq(&outputs.policies, &started.policies));
    assert!(Arc::ptr_eq(
        &outputs.policies.policies,
        &started.policy_registry
    ));
    assert!(Arc::ptr_eq(
        &outputs.policies.attachments,
        &started.attachment_registry
    ));
}

#[tokio::test]
async fn handoff_tls_failure() {
    let handoff = start_handoff(PLAIN).await;
    let env = environment(&[("SSL_SECURITY_LEVEL", "1")]);
    let started = handoff.started();
    let chat = &handoff.startup.as_ref().unwrap().chat;
    let aws = aws_for(started, chat, &env);
    let result = ports_for(&handoff, &config_from("{}"), &env, chat, &aws);
    assert!(matches!(
        result,
        Err(ClassPortsError::Tls(TlsPolicyError::SecurityLevel))
    ));
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_custom_code_without_code_is_skipped() {
    let config = format!(
        "{}guardrails:\n  - guardrail_name: inspect-code\n    litellm_params: {{guardrail: custom_code, mode: pre_call}}\n",
        PLAIN.config
    );
    let handoff = start_handoff(HandoffSetup {
        config: &config,
        ..PLAIN
    })
    .await;
    // LiteLLM's initializer raises a ValueError for the missing custom_code, and startup logs it and goes on
    handoff.started();
    handoff.stop().await;
}

#[rstest]
#[case::absent(None, "", false)]
#[case::worker_default(Some("{}"), "false", true)]
#[case::worker_on(Some(r#"{"add_function_to_prompt":true}"#), "false", true)]
#[case::worker_off(Some(r#"{"add_function_to_prompt":false}"#), "false", false)]
#[case::file(None, "true", true)]
#[case::file_and_worker_off(Some(r#"{"add_function_to_prompt":false}"#), "true", true)]
#[tokio::test]
async fn handoff_prompt_flag(
    #[case] worker: Option<&str>,
    #[case] file_prompt: &str,
    #[case] expected: bool,
) {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("guard.yaml");
    let yaml = if file_prompt.is_empty() {
        LAKERA.to_owned()
    } else {
        format!("{LAKERA}litellm_settings: {{add_function_to_prompt: {file_prompt}}}\n")
    };
    fs::write(&path, &yaml).unwrap();
    let mut vars = Vec::new();
    if let Some(raw) = worker {
        vars.push(("WORKER_CONFIG", raw));
    } else {
        vars.push(("CONFIG_FILE_PATH", path.to_str().unwrap()));
    }
    let handoff = start_handoff(HandoffSetup {
        config: &yaml,
        environment: &vars,
        ..PLAIN
    })
    .await;
    let scan = handoff
        .started()
        .guardrail_classes
        .by_name("scan")
        .await
        .unwrap();
    // Only the system entry needs text to append arguments, and the prompt flag omits that entry.
    let mut data = serde_json::from_str(r#"{"messages":[{"role":"system","content":null,"tool_calls":[{"function":{"arguments":"args"}}]}]}"#).unwrap();
    let result = scan.moderation(None, &mut data, "completion").await;
    if expected {
        result.unwrap();
    } else {
        assert!(
            matches!(result, Err(GuardrailFailure::Http { detail, .. }) if detail.contains("messages.content"))
        );
    }
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_object_store_with_db() {
    let handoff = start_handoff(HandoffSetup {
        extras: &[Extra::Database],
        ..PLAIN
    })
    .await;
    let started = handoff.started();
    assert!(started.database.is_some());
    assert!(started.config_sync.object_sync.database.is_some());
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_object_store_no_db() {
    let handoff = start_handoff(PLAIN).await;
    let started = handoff.started();
    assert!(started.database.is_none());
    assert!(started.config_sync.object_sync.database.is_none());
    handoff.stop().await;
}
