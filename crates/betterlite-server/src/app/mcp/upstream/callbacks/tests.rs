#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_core::api::request_destination::RequestData;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::promptguard::wire::apply_decision;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
use betterlite_mcp::request_context::legacy_callbacks::CallerCapture;
use betterlite_mcp::sampling_convert::model_preferences::resolve_model_from_preferences;
use betterlite_mcp::server_utils::synthetic::build_synthetic_mcp_request;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_wrapper::target::CallTarget as _;
use betterlite_server_mcp::mcp::sampling_handler::ports::{
    SamplingBudgetCheck as _, SamplingBudgetRequest, SamplingCallError, SamplingEntities as _,
    SamplingPipeline as _,
};
use rstest::rstest;
use secrecy::ExposeSecret as _;

use super::{Catalog, Gateway, Target, completion};
use crate::api::request_intake::IntakeCaller;
use crate::app::inference::chat_stream::tests::{booted, config};
use crate::app::start;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::routes::tests::{empty_config, state_over};
use crate::shared_ports::tests::support::AgentDatabase;
use crate::state::{ServerState, logging_wiring};

#[tokio::test]
async fn sampling_keeps_header_tags() {
    let token = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let caller = CallerCapture {
        user_api_key_auth: Some(token.clone()),
        raw_headers: None,
        client_ip: None,
    };
    let gateway = Gateway::new(state_over(&empty_config(), None), caller)
        .await
        .unwrap();
    let headers = [("X-LiteLLM-Tags".to_owned(), "docs,tools".to_owned())];
    let request =
        build_synthetic_mcp_request("/mcp/sampling/createMessage", Some(&headers), None, &[]);
    let input = serde_json::from_str(r#"{"model":"chat","metadata":{"tags":["docs"]}}"#).unwrap();
    let enriched = gateway.enrich(input, &request, &token).await.unwrap();
    let target = gateway.target.get().unwrap();
    assert_eq!(target.name(), "acompletion");
    let router = gateway.state.shared.router_completion.get().unwrap();
    assert!(Arc::ptr_eq(&target.clock, &router.completion.parts.clock));
    let guarded = gateway.guardrails(enriched, &token).await.unwrap();
    let data = serde_json::to_value(guarded).unwrap();
    let expected = serde_json::to_value(["docs", "tools"]).unwrap();
    assert_eq!(data["metadata"]["tags"], expected);
}

#[tokio::test]
async fn sampling_checks_stored_grants() {
    let db = AgentDatabase::start().await;
    db.run(
        r#"
        INSERT INTO "LiteLLM_TeamTable" (team_id,blocked) VALUES ('docs',true);
        INSERT INTO "LiteLLM_UserTable" (user_id,teams,models) VALUES ('amy','{}','{}');
        INSERT INTO "LiteLLM_ProjectTable" (project_id,created_by,updated_by,models)
            VALUES ('research','test','test','{}');
    "#,
    )
    .await;
    let stores = RoutedStores::writer_only(Arc::new(db.store()));
    let state = state_over(&empty_config(), Some(stores));
    let caller = CallerCapture {
        user_api_key_auth: None,
        raw_headers: None,
        client_ip: None,
    };
    let gateway = Gateway::new(state, caller).await.unwrap();
    let user = gateway.user("amy").await.unwrap().unwrap();
    assert_eq!(user.user_id, "amy");
    let project = gateway.project("research").await.unwrap().unwrap();
    assert_eq!(project.project_id, "research");
    let team = gateway.team("docs").await.unwrap().unwrap();
    assert!(team.fields.base.blocked);
    let mut body = RequestData::new();
    let request = build_synthetic_mcp_request("/mcp/sampling/createMessage", None, None, &[]);
    let token = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let error = gateway
        .common_checks(SamplingBudgetRequest {
            team: Some(&team),
            user: None,
            body: &mut body,
            request: &request,
            token: &token,
        })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("is blocked"), "{error}");
    drop(gateway);
    db.close().await;
}

#[tokio::test]
async fn cost_prefers_prefixed_model() {
    let source = "
model_list:
  - model_name: gpt-4o
    litellm_params: {model: openai/gpt-4o, api_key: sk-test}
  - model_name: openai/gpt-4o-mini
    litellm_params: {model: openai/gpt-4o-mini, api_key: sk-test}
";
    let settings = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap();
    let state = state_over(&settings, None);
    let catalog = Catalog::load(&state);
    let preferences = serde_json::from_str(r#"{"costPriority":1}"#).unwrap();
    let model = resolve_model_from_preferences(
        Some(&preferences),
        &catalog.names,
        None,
        None,
        &catalog.info,
    )
    .unwrap();
    assert_eq!(model, "openai/gpt-4o-mini");
}

async fn sampling_state() -> Arc<ServerState> {
    let yaml = config(
        "127.0.0.1:8080",
        "general_settings:
  missing_session_id: reject
  use_x_forwarded_for: false
  forward_llm_provider_auth_headers: true
  forward_openai_org_id: true
  litellm_key_header_name: X-Proxy-Key
  mcp_client_side_auth_header_name: X-Client-Key
  user_header_name: X-User
  user_header_mappings:
    - {header_name: X-Customer, litellm_user_role: customer}
litellm_settings:
  model_group_settings:
    forward_client_headers_to_llm_api: [chat]
",
    );
    let (_router, state) = Box::pin(booted(&yaml)).await;
    Box::pin(start(&state)).await.unwrap();
    let record = serde_json::from_str(
        r#"{"server_id":"docs","name":"docs","transport":"http","extra_headers":["X-Docs-Token","X-User","X-Customer","Authorization"]}"#,
    ).unwrap();
    let settings = RegistrySettings {
        public_mcp_servers: Vec::new(),
        public_hub_strict: false,
        internal_ip_ranges: None,
    };
    *state.shared.mcp_registry.servers.write().await =
        ServerRegistry::new(settings, Vec::new(), vec![record]);
    state
}

fn sampling_headers() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("x-docs-token".to_owned(), "orchid".to_owned()),
        ("X-MCP-Docs-Auth".to_owned(), "iris".to_owned()),
        ("X-Proxy-Key".to_owned(), "daisy".to_owned()),
        ("X-Client-Key".to_owned(), "tulip".to_owned()),
        ("X-User".to_owned(), "alice".to_owned()),
        ("X-Customer".to_owned(), "bob".to_owned()),
        ("X-MCP-Servers".to_owned(), "docs".to_owned()),
        ("X-MCP-Access-Groups".to_owned(), "team".to_owned()),
        ("X-Forwarded-For".to_owned(), "192.0.2.2".to_owned()),
        ("Host".to_owned(), "caller.invalid".to_owned()),
        ("X-LiteLLM-Api-Key".to_owned(), "sk-proxy".to_owned()),
        ("X-Api-Key".to_owned(), "sk-provider".to_owned()),
        ("OpenAI-Organization".to_owned(), "org-sample".to_owned()),
        ("X-LiteLLM-Timeout".to_owned(), "17".to_owned()),
    ])
}

#[tokio::test]
async fn sampling_metadata() {
    let state = Box::pin(sampling_state()).await;
    let token = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let caller = CallerCapture {
        user_api_key_auth: Some(token.clone()),
        raw_headers: Some(sampling_headers()),
        client_ip: Some("192.0.2.1".to_owned()),
    };
    let gateway = Gateway::new(Arc::clone(&state), caller).await.unwrap();
    assert!(
        !gateway
            .exclusions
            .iter()
            .any(|name| name == "authorization")
    );
    let data = serde_json::from_str(
        r#"{"model":"chat","messages":[{"role":"user","content":"Hello"}],"max_tokens":12}"#,
    )
    .unwrap();
    let request = build_synthetic_mcp_request(
        "/mcp/sampling/createMessage",
        Some(&gateway.headers),
        gateway.client_ip.as_deref(),
        &gateway.exclusions,
    );
    let intake = completion::intake(&gateway.state, &token, &request)
        .await
        .unwrap();
    check_intake(&intake);
    let data_for_hooks = gateway.enrich(data, &request, &token).await.unwrap();
    let target = gateway.target.get().unwrap();
    check_transport(target);
    let guarded = gateway.guardrails(data_for_hooks, &token).await.unwrap();
    check_metadata(&guarded);
    logging_wiring::Slot::wiring(&state)
        .unwrap()
        .pipeline
        .stop()
        .await;
}

fn check_intake(intake: &IntakeCaller) {
    assert_eq!(intake.uri.path(), "/mcp/sampling/createMessage");
    assert_eq!(intake.host.as_deref(), Some("127.0.0.1:4000"));
    assert_eq!(intake.client_host.as_deref(), Some("192.0.2.1"));
    assert_eq!(intake.headers["x-user"], "alice");
    assert_eq!(intake.headers["x-customer"], "bob");
    assert_eq!(intake.headers["x-mcp-servers"], "docs");
    assert_eq!(intake.headers["x-mcp-access-groups"], "team");
    assert!(!intake.headers.contains_key("x-docs-token"));
    assert!(!intake.headers.contains_key("x-mcp-docs-auth"));
    assert!(!intake.headers.contains_key("x-proxy-key"));
    assert!(!intake.headers.contains_key("x-client-key"));
    assert!(!intake.headers.contains_key("host"));
}

fn check_transport(target: &Target) {
    let forwarded = target.intake.backend.headers.as_ref().unwrap();
    assert_eq!(forwarded["x-api-key"].expose(), "sk-provider");
    assert!(!forwarded.contains_key("x-docs-token"));
    assert!(!forwarded.contains_key("x-proxy-key"));
    assert!(target.intake.secret_fields.raw_headers.is_empty());
    let chosen = target.pick(&attempt("new-row")).unwrap();
    assert_eq!(
        chosen.api_key.as_ref().unwrap().expose_secret(),
        "sk-provider"
    );
    assert_eq!(chosen.organization.as_deref(), Some("org-sample"));
    assert_eq!(chosen.timeout, Duration::from_secs(17));
}

fn check_metadata(guarded: &RequestData) {
    let prepared = serde_json::to_value(guarded).unwrap();
    assert!(prepared.get("api_key").is_none());
    assert!(prepared.get("headers").is_none());
    assert!(prepared.get("secret_fields").is_none());
    assert_eq!(prepared["timeout"].as_f64(), Some(17.0_f64));
    let proxy = &prepared["proxy_server_request"];
    assert_eq!(
        proxy["url"],
        "http://127.0.0.1:4000/mcp/sampling/createMessage"
    );
    assert!(!proxy["headers"].as_object().unwrap().contains_key("host"));
    let metadata = &prepared["metadata"];
    assert!(
        !metadata["headers"]
            .as_object()
            .unwrap()
            .contains_key("host")
    );
    assert_eq!(metadata["requester_ip_address"], "192.0.2.1");
    assert!(!prepared.to_string().contains("orchid"));
    assert!(!prepared.to_string().contains("sk-provider"));
    assert!(!prepared.to_string().contains("sk-proxy"));
}

fn attempt(id: &str) -> RequestData {
    let mut request: RequestData = serde_json::from_str(
        r#"{"model":"openai/gpt-4o-mini","api_base":"https://docs.example.org/v1","api_key":"sk-row","metadata":{"model_group":"chat"},"timeout":9,"stream_timeout":15}"#,
    )
    .unwrap();
    let info = RequestData::from([("id".to_owned(), Json::Text(id.to_owned()))]);
    request.insert("model_info".to_owned(), Json::Object(info));
    request
}

#[rstest]
#[case::organization("OpenAI-Organization", "org-caller", Some("org-caller"), None)]
#[case::timeout("X-LiteLLM-Timeout", "23", None, Some(23))]
#[tokio::test]
async fn isolated_transport_overrides(
    #[case] name: &str,
    #[case] value: &str,
    #[case] organization: Option<&str>,
    #[case] seconds: Option<u64>,
) {
    let state = Box::pin(sampling_state()).await;
    let token = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let headers = [(name.to_owned(), value.to_owned())];
    let request =
        build_synthetic_mcp_request("/mcp/sampling/createMessage", Some(&headers), None, &[]);
    let data = serde_json::from_str(r#"{"model":"chat","messages":[]}"#).unwrap();
    let caller = CallerCapture {
        user_api_key_auth: Some(token.clone()),
        raw_headers: None,
        client_ip: None,
    };
    let gateway = Gateway::new(Arc::clone(&state), caller).await.unwrap();
    let enriched = gateway.enrich(data, &request, &token).await.unwrap();
    assert_eq!(enriched.get("model"), Some(&Json::Text("chat".to_owned())));
    let original = &state.executor.deployments[0];
    let scoped = gateway.target.get().unwrap();
    assert_eq!(scoped.name(), "acompletion");
    let chosen = scoped.pick(&attempt(&original.model_id)).unwrap();
    assert_eq!(chosen.api_base, original.api_base);
    assert_eq!(chosen.organization.as_deref(), organization);
    assert_eq!(
        chosen.timeout,
        seconds.map_or(original.timeout, Duration::from_secs)
    );
    assert_eq!(chosen.api_key.as_ref().unwrap().expose_secret(), "sk-test");
    let added = scoped.pick(&attempt("added")).unwrap();
    assert_eq!(added.model_id, "added");
    assert_eq!(added.model_group, "chat");
    assert_eq!(added.api_key.as_ref().unwrap().expose_secret(), "sk-row");
    assert_eq!(added.timeout, Duration::from_secs(seconds.unwrap_or(9)));
    let Err(error) = scoped.retry(RequestData::new(), None).await else {
        panic!("a retry without a model cannot identify a deployment");
    };
    assert!(error.to_string().contains("model"));
    logging_wiring::Slot::wiring(&state)
        .unwrap()
        .pipeline
        .stop()
        .await;
}

#[test]
fn promptguard_block_and_http_refusal() {
    let response = serde_json::from_str(
        r#"{"decision":"block","threat_type":"injection","event_id":"e1","confidence":0.9}"#,
    )
    .unwrap();
    let blocked = apply_decision(GuardrailApiInputs::default(), response).unwrap_err();
    let raised = blocked.raised();
    let hook = ProxyHookError::GuardrailRaised {
        message: blocked.to_string(),
        guardrail_name: Some("promptguard".to_owned()),
        status: raised.status,
        blocked_content: raised.blocked_content,
    };
    let SamplingCallError::Failed(message) = completion::hook_error(hook) else {
        panic!("PromptGuard blocks are sampling failures");
    };
    assert!(message.contains("injection"));
    let refusal = ProxyHookError::Http {
        status: 403,
        detail: "access denied".to_owned(),
    };
    let SamplingCallError::Propagated(error) = completion::hook_error(refusal) else {
        panic!("HTTP refusals propagate through MCP");
    };
    assert_eq!(error.code, "403");
    assert_eq!(error.message, "access denied");
}
