#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::ptu_pricing::PTU_COST_ATTRIBUTION_ENV_VAR;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};
use betterlite_provider::bedrock_dispatch::runtime::identity;
use betterlite_router::deployment_catalog::error::CatalogLookupError;
use betterlite_router::deployment_catalog::lookup::CatalogResolver;
use betterlite_router::deployment_catalog::types::{Authority, CandidateView, LookupRequest};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::deployment_identity::stable_id::generated_ids;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::target::CallTarget as _;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_completion::types::{Deployment, Selection};
use rstest::rstest;
use serde_json::Number;

use super::identities::assert_provider_reply;
use super::{answering, attempt, target};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::completion_target::targets::DeploymentPick as _;
use crate::app::inference::router_completion::identity::STARTUP_INDEX;
use crate::app::inference::router_completion::identity::attempt_calls;
use crate::app::inference::router_completion::router_completion;
use crate::app::inference::router_completion::tests::{chat_request, install_router, state_from};
use crate::proxy_router::handle::restore_chat_params;
use crate::state::ServerState;

const MESSAGE: &str = r#"{"id":"answer","type":"message","role":"assistant","model":"openai/gpt-4o","content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":2,"output_tokens":1}}"#;

#[rstest]
#[case::ordinary(0)]
#[case::database(1)]
#[tokio::test]
async fn database_flag_distinguishes_startup_rows(#[case] index: usize) {
    let source = "model_list:
  - model_name: chat
    model_info: {id: shared, db_model: false}
    litellm_params: {model: bedrock/chat_completions/test, aws_region_name: us-east-1}
  - model_name: chat
    model_info: {id: shared, db_model: true}
    litellm_params: {model: bedrock/chat_completions/test, aws_region_name: us-east-1}";
    let state = state_from(source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    let row = &catalog.models[index];
    let picked = Deployment {
        model_name: row.model_name.clone(),
        litellm_params: row.litellm_params.clone(),
        model_info: row.model_info.clone(),
    };
    let router = router_completion(&state).unwrap().completion;
    let mut request = chat_request();
    router.parts.clients.update(&picked, &mut request).unwrap();
    assert_eq!(request[STARTUP_INDEX], Json::Number(Number::from(index)));
}

#[test]
fn router_uses_loaded_numbers_and_only_fills_omitted_limits() {
    let source = "model_list:
  - model_name: chat
    rpm: 900
    tpm: 800
    litellm_params: {model: openai/gpt-4o, timeout: os.environ/SECONDS, rpm: os.environ/LIMIT, itpm: os.environ/LIMIT, otpm: os.environ/LIMIT}";
    let variables = BTreeMap::from([
        ("SECONDS".to_owned(), "1.25".to_owned()),
        ("LIMIT".to_owned(), "7".to_owned()),
    ]);
    let state = state_from(source, &variables);
    assert!(install_router(&state, false));
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    let params = &catalog.models[0].litellm_params;
    assert_eq!(
        params["timeout"],
        Json::Number(Number::from_f64(1.25_f64).unwrap())
    );
    let loaded_limit = Json::Number(Number::from(7_u32));
    assert_eq!(params["rpm"], loaded_limit);
    assert_eq!(params["itpm"], loaded_limit);
    assert_eq!(params["otpm"], loaded_limit);
    assert_eq!(params["tpm"], Json::Number(Number::from(800_u32)));
}

#[rstest]
#[case::bare("gpt-4o")]
#[case::alias("short")]
#[tokio::test]
async fn bare_model_keeps_the_provider_wildcard_row(#[case] model: &str) {
    let upstream = answering();
    let source = format!("model_list:
  - model_name: 'openai/*'
    model_info: {{id: wildcard}}
    litellm_params: {{model: openai/*, ssl_verify: false, api_base: 'http://{}/v1', api_key: trusted}}
router_settings:
  model_group_alias: {{short: gpt-4o}}", upstream.address);
    let state = state_from(&source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let mut request = named_request(model);
    let assembled_request = request.clone();
    let selection = Selection(model, &request["messages"], None, &request, None, None);
    let selected = router.parts.routing.select(&selection).await.unwrap();
    assert_eq!(
        selected.litellm_params["model"],
        Json::Text("openai/gpt-4o".to_owned())
    );
    router
        .parts
        .clients
        .update(&selected, &mut request)
        .unwrap();
    assert_eq!(request[STARTUP_INDEX], Json::Number(Number::from(0_u32)));
    let handle = logging(0.0);
    let answer = router
        .acompletion(assembled_request, Some(&handle), None)
        .await
        .unwrap();
    assert_provider_reply(answer, "wildcard");
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/chat/completions HTTP/1.1");
    assert!(sent.body.contains(r#""model":"gpt-4o""#));
    let logged = handle.state.lock().unwrap();
    assert!(!logged.optional_params.contains_key(STARTUP_INDEX));
    assert_eq!(logged.custom_llm_provider.as_deref(), Some("openai"));
}

#[tokio::test]
async fn wildcard_provider_override() {
    let body = override_on_wildcard("openai/*", "openai/*", "gpt-4o").await;
    assert!(body.contains(r#""model":"openai/gpt-4o""#));
}

#[rstest]
#[case::fixed_backend("openai/*", "openai/gpt-4o")]
#[case::captures_over_wildcards("openai/*-*", "anthropic/*")]
#[tokio::test]
async fn wildcard_backends_take_the_provider_override(#[case] group: &str, #[case] backend: &str) {
    let body = override_on_wildcard(group, backend, "openai/gpt-4o").await;
    assert!(body.contains(r#""model":"openai/gpt-4o""#));
}

// The caller's api_base and custom_llm_provider ride along, and only the selected row's upstream may answer.
async fn override_on_wildcard(group: &str, backend: &str, requested: &str) -> String {
    let headers = [("content-type", "application/json")];
    let upstream = serve(reply("200 OK", &headers, MESSAGE), Duration::ZERO).unwrap();
    let sibling = answering();
    let caller = answering();
    let wildcard = format!("model_list:
  - model_name: '{group}'
    litellm_params: {{model: '{backend}', ssl_verify: false, api_base: 'http://{}', api_key: trusted}}", upstream.address);
    let shared = generated_id(&wildcard);
    let source = format!(
        "{wildcard}
  - model_name: sibling
    model_info: {{id: '{shared}'}}
    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{}/v1', api_key: sibling}}",
        sibling.address
    );
    let state = state_from(&source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let assembled_request = checked_override_request(&router, requested, caller.address).await;
    let handle = logging(0.0);
    let answer = router
        .acompletion(assembled_request, Some(&handle), None)
        .await
        .unwrap();
    assert_provider_reply(answer, &shared);
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/messages HTTP/1.1");
    assert!(matches!(sibling.finish(), Err(FixtureError::NoRequest)));
    assert!(matches!(caller.finish(), Err(FixtureError::NoRequest)));
    assert_eq!(state.executor.deployments[0].litellm_model, backend);
    let logged = handle.state.lock().unwrap();
    assert!(!logged.optional_params.contains_key(STARTUP_INDEX));
    assert_eq!(logged.custom_llm_provider.as_deref(), Some("anthropic"));
    sent.body
}

async fn checked_override_request(
    router: &RouterCompletion,
    requested: &str,
    caller: SocketAddr,
) -> RequestMap {
    let mut request = named_request(requested);
    request.insert(
        "api_base".to_owned(),
        Json::Text(format!("http://{caller}/v1")),
    );
    request.insert(
        "custom_llm_provider".to_owned(),
        Json::Text("anthropic".to_owned()),
    );
    let assembled_request = request.clone();
    let messages = &request["messages"];
    let selection = Selection(requested, messages, None, &request, None, None);
    let selected = router.parts.routing.select(&selection).await.unwrap();
    assert_eq!(
        selected.litellm_params["model"],
        Json::Text("openai/gpt-4o".to_owned())
    );
    router
        .parts
        .clients
        .update(&selected, &mut request)
        .unwrap();
    assert_eq!(request[STARTUP_INDEX], Json::Number(Number::from(0_u32)));
    assert!(!request.contains_key("api_base"));
    assembled_request
}

// azure_ai resolves with the selected row's api_base, so only an OpenAI model leaves for the Azure OpenAI handler
#[tokio::test]
async fn azure_ai_override_base() {
    let keyed = ", api_base: 'BASE', api_key: trusted";
    let azure = azure_ai_override_sent("openai/*", "gpt-4o", keyed, &[]).await;
    let qualified = "POST /openai/deployments/openai/gpt-4o/chat/completions";
    assert!(azure.line.starts_with(qualified), "{}", azure.line);
    let kept = azure_ai_override_sent("openai/*", "m", keyed, &[]).await;
    let line = kept.line;
    assert!(line.starts_with("POST /"), "{line}");
    assert!(!line.contains("/openai/deployments/"), "{line}");
    assert!(kept.body.contains(r#""model":"openai/m""#), "{}", kept.body);
    // an azure_ai row stays azure_ai without a base, so only the row's base reaches the Azure OpenAI handler
    let own = azure_ai_override_sent("azure_ai/*", "azure_ai/gpt-4o", keyed, &[]).await;
    let deployment = "POST /openai/deployments/gpt-4o/chat/completions";
    assert!(own.line.starts_with(deployment), "{}", own.line);
}

// The rebuilt row resolves azure_ai again, so AZURE_AI_API_KEY and AZURE_AI_API_BASE fill what the row leaves out, and a row key still wins.
#[tokio::test]
async fn azure_ai_override_keeps_the_environment_credentials() {
    let deployment = "POST /openai/deployments/openai/gpt-4o/chat/completions";
    let key = ("AZURE_AI_API_KEY", "azure-ai-env-key");
    let keyless = azure_ai_override_sent("openai/*", "gpt-4o", ", api_base: 'BASE'", &[key]).await;
    assert!(keyless.line.starts_with(deployment), "{}", keyless.line);
    let signed = keyless.head.to_ascii_lowercase();
    assert!(signed.contains("api-key: azure-ai-env-key"), "{signed}");
    let environment = [("AZURE_AI_API_BASE", "BASE"), key];
    let baseless =
        azure_ai_override_sent("openai/*", "gpt-4o", ", api_key: trusted", &environment).await;
    assert!(baseless.line.starts_with(deployment), "{}", baseless.line);
    let row_signed = baseless.head.to_ascii_lowercase();
    assert!(row_signed.contains("api-key: trusted"), "{row_signed}");
}

#[tokio::test]
async fn azure_ai_override_supplies_the_key_on_an_azure_wildcard() {
    let params = ", custom_llm_provider: azure, api_base: 'BASE'";
    let env = [("AZURE_AI_API_KEY", "override-key")];
    let sent = azure_ai_override_sent("*", "gpt-4o", params, &env).await;
    let deployment = "POST /openai/deployments/gpt-4o/chat/completions";
    assert!(sent.line.starts_with(deployment), "{}", sent.line);
    let signed = sent.head.to_ascii_lowercase();
    assert!(signed.contains("api-key: override-key"), "{signed}");
}

// BASE in the row's params and in the environment stands for the row's mock origin.
async fn azure_ai_override_sent(
    backend: &str,
    requested: &str,
    params: &str,
    environment: &[(&str, &str)],
) -> Request {
    let row = answering();
    let caller = answering();
    let base = format!("http://{}", row.address);
    let row_params = params.replace("BASE", &base);
    // The router cannot infer the openai/* group for the unknown model m.
    let source = format!(
        "litellm_settings: {{api_version: '2024-06-01'}}
router_settings: {{model_group_alias: {{m: openai/m}}}}
model_list:
  - model_name: '{backend}'
    litellm_params: {{model: '{backend}', ssl_verify: false{row_params}}}"
    );
    let variables: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.replace("BASE", &base)))
        .collect();
    let state = state_from(&source, &variables);
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let mut request = named_request(requested);
    let caller_base = Json::Text(format!("http://{}", caller.address));
    request.insert("api_base".to_owned(), caller_base);
    let provider = Json::Text("azure_ai".to_owned());
    request.insert("custom_llm_provider".to_owned(), provider);
    router.acompletion(request, None, None).await.unwrap();
    assert!(matches!(caller.finish(), Err(FixtureError::NoRequest)));
    row.finish().unwrap()
}

// get_llm_provider reads the current model sets on every call, so a startup azure_ai row renames without a caller override.
#[tokio::test]
async fn azure_ai_startup_rows_follow_the_model_sets() {
    let pattern = "azure_ai/*";
    let (wildcard, _) = startup_sent(pattern, pattern, "azure_ai/gpt-4o").await;
    let azure = "POST /openai/deployments/gpt-4o/chat/completions";
    assert!(wildcard.line.starts_with(azure), "{}", wildcard.line);
}

#[tokio::test]
async fn wildcard_backend_uses_the_captured_provider() {
    let (azure, _) = startup_sent("alias/*", "*", "alias/azure_ai/gpt-4o").await;
    let path = "POST /openai/deployments/gpt-4o/chat/completions";
    assert!(azure.line.starts_with(path), "{}", azure.line);
    let (ai21, provider) = startup_sent("alias/*", "*", "alias/ai21/jamba-1.5-mini").await;
    assert_eq!(provider.as_deref(), Some("ai21_chat"));
    assert!(ai21.head.to_ascii_lowercase().contains("bearer ai21-key"));
    assert!(ai21.body.contains(r#""model":"jamba-1.5-mini""#));
}

#[tokio::test]
async fn excess_captures_replace_the_implicit_provider() {
    let (sent, provider) = startup_sent("openai/*-*", "azure_ai/*", "openai/gpt-4o").await;
    assert_eq!(provider.as_deref(), Some("openai"));
    assert!(sent.head.to_ascii_lowercase().contains("bearer openai-key"));
    assert_eq!(sent.line, "POST /chat/completions HTTP/1.1");
    assert!(sent.body.contains(r#""model":"gpt-4o""#));
}

#[tokio::test]
async fn excess_captures_preserve_the_inferred_ai21_chat_provider() {
    let (sent, provider) = startup_sent("jamba-*-*", "ai21/*", "jamba-1.5-mini").await;
    assert_eq!(provider.as_deref(), Some("ai21_chat"));
    assert!(sent.head.to_ascii_lowercase().contains("bearer ai21-key"));
    assert_eq!(sent.line, "POST /chat/completions HTTP/1.1");
    assert!(sent.body.contains(r#""model":"jamba-1.5-mini""#));
}

#[tokio::test]
async fn azure_ai_rename_strips_only_one_provider_prefix() {
    let model = "azure_ai/azure_ai/gpt-4o";
    let (sent, _) = startup_sent("azure_ai/*", "azure_ai/*", model).await;
    let deployment = "POST /openai/deployments/azure_ai/gpt-4o/chat/completions";
    assert!(sent.line.starts_with(deployment), "{}", sent.line);
    let keyed = ", api_base: 'BASE', api_key: trusted";
    let explicit = azure_ai_override_sent("azure_ai/*", model, keyed, &[]).await;
    assert!(explicit.line.starts_with(deployment), "{}", explicit.line);
}

async fn startup_sent(group: &str, row: &str, requested: &str) -> (Request, Option<String>) {
    let upstream = answering();
    let source = format!(
        "litellm_settings: {{api_version: '2024-06-01'}}
model_list:
  - model_name: '{group}'
    litellm_params: {{model: '{row}', ssl_verify: false, api_base: 'http://{}'}}",
        upstream.address
    );
    let env = BTreeMap::from([
        ("AZURE_AI_API_KEY".to_owned(), "azure-ai-key".to_owned()),
        ("AI21_API_KEY".to_owned(), "ai21-key".to_owned()),
        ("OPENAI_API_KEY".to_owned(), "openai-key".to_owned()),
    ]);
    let state = state_from(&source, &env);
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let handle = logging(0.0);
    router
        .acompletion(named_request(requested), Some(&handle), None)
        .await
        .unwrap();
    let provider = handle.state.lock().unwrap().custom_llm_provider.clone();
    (upstream.finish().unwrap(), provider)
}

// Unrelated providers must keep the startup row and its limits.
#[tokio::test]
async fn startup_pattern_resolves_again_only_for_azure_ai_and_ai21() {
    let kept = pattern_pick("cohere", "cohere/command-r-08-2024");
    let cohere = "cohere/command-r-08-2024".to_owned();
    assert_eq!(kept.provider, Provider::Unsupported { model: cohere });
    assert_eq!(kept.rpm, 7);
    let completion = pattern_pick("ai21", "ai21/j2-light");
    assert_eq!(completion.rpm, 7);
    let renamed = pattern_pick("ai21", "ai21/jamba-1.5-mini");
    let chat = "ai21_chat/jamba-1.5-mini".to_owned();
    assert_eq!(renamed.provider, Provider::Unsupported { model: chat });
}

// A pattern call that names the row's own provider resolves to the same adapter, so the startup row and its limits serve it.
#[tokio::test]
async fn startup_pattern_keeps_its_row_for_its_own_provider() {
    let source = "model_list:
  - model_name: 'openai/*'
    model_info: {id: pinned}
    litellm_params: {model: 'openai/*', custom_llm_provider: openai, api_key: trusted, rpm: 7}";
    let state = state_from(source, &BTreeMap::new());
    let request = attempt(r#","model_info":{"id":"pinned"},"custom_llm_provider":"openai""#);
    assert_eq!(target(&state).picker.pick(&request).unwrap().rpm, 7);
}

fn pattern_pick(provider: &str, requested: &str) -> ChatDeployment {
    let source = format!(
        "model_list:
  - model_name: '{provider}/*'
    model_info: {{id: pattern}}
    litellm_params: {{model: '{provider}/*', api_key: trusted, rpm: 7}}"
    );
    let state = state_from(&source, &BTreeMap::new());
    let mut request = attempt(r#","model_info":{"id":"pattern"}"#);
    request.insert("model".to_owned(), Json::Text(requested.to_owned()));
    target(&state).picker.pick(&request).unwrap()
}

#[tokio::test]
async fn team_pattern_takes_the_provider_override() {
    let headers = [("content-type", "application/json")];
    let upstream = serve(reply("200 OK", &headers, MESSAGE), Duration::ZERO).unwrap();
    let source = format!("model_list:
  - model_name: private
    model_info: {{id: fixed}}
    litellm_params: {{model: openai/gpt-4o, ssl_verify: false, api_base: 'http://{}', api_key: trusted}}", upstream.address);
    let state = state_from(&source, &BTreeMap::new());
    install_team_pattern(&state, &[0_usize]);
    let proxy = state.shared.router.get().unwrap();
    let picked = resolve_for_team(&proxy, "openai/gpt-4o");
    let router = router_completion(&state).unwrap().completion;
    let mut request = named_request("openai/gpt-4o");
    router.parts.clients.update(&picked, &mut request).unwrap();
    assert_eq!(request[STARTUP_INDEX], Json::Number(Number::from(0_u32)));
    request.extend(picked.litellm_params);
    request.insert(
        "custom_llm_provider".to_owned(),
        Json::Text("anthropic".to_owned()),
    );
    let CallOutcome::Response(Json::Object(fields)) =
        target(&state).call(request, None).await.unwrap()
    else {
        panic!("expected a buffered reply");
    };
    assert_eq!(fields["id"], Json::Text("answer".to_owned()));
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/messages HTTP/1.1");
    assert!(sent.body.contains(r#""model":"openai/gpt-4o""#));
}

#[rstest]
#[case::fixed_row_with_its_provider("chat", "openai/gpt-4o", r#","custom_llm_provider":"openai""#)]
#[case::fixed_row_with_another_provider(
    "chat",
    "openai/gpt-4o",
    r#","custom_llm_provider":"anthropic""#
)]
#[case::wildcard_row_without_a_provider("openai/*", "openai/*", "")]
#[case::wildcard_row_with_its_own_provider(
    "openai/*",
    "openai/*', custom_llm_provider: 'openai",
    r#","custom_llm_provider":"openai""#
)]
#[tokio::test]
async fn startup_row_serves_unless_a_wildcard_meets_a_provider(
    #[case] group: &str,
    #[case] backend: &str,
    #[case] extra: &str,
) {
    let source = format!(
        "model_list:
  - model_name: '{group}'
    model_info: {{id: pinned}}
    litellm_params: {{model: '{backend}', api_key: trusted, rpm: 7}}"
    );
    let state = state_from(&source, &BTreeMap::new());
    let request = attempt(&format!(r#","model_info":{{"id":"pinned"}}{extra}"#));
    let picked = target(&state).picker.pick(&request).unwrap();
    assert_eq!(picked.rpm, 7);
    assert_eq!(picked.litellm_model, "openai/gpt-4o");
}

#[tokio::test]
async fn configured_provider_keeps_the_startup_wildcard() {
    let upstream = answering();
    let source = format!("model_list:
  - model_name: 'openai/*'
    model_info: {{id: wildcard}}
    litellm_params: {{model: openai/*, custom_llm_provider: openai, ssl_verify: false, api_base: 'http://{}/v1', api_key: trusted, rpm: 7}}", upstream.address);
    let state = state_from(&source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let mut request = named_request("openai/gpt-4o");
    let user = Json::Text("os.environ/UNSET_USER".to_owned());
    request.insert("user".to_owned(), user);
    let assembled_request = request.clone();
    let messages = &request["messages"];
    let selection = Selection("openai/gpt-4o", messages, None, &request, None, None);
    let selected = router.parts.routing.select(&selection).await.unwrap();
    router
        .parts
        .clients
        .update(&selected, &mut request)
        .unwrap();
    assert_eq!(request[STARTUP_INDEX], Json::Number(Number::from(0_u32)));
    assert_eq!(target(&state).picker.pick(&request).unwrap().rpm, 7);
    let handle = logging(0.0);
    let answer = router
        .acompletion(assembled_request, Some(&handle), None)
        .await
        .unwrap();
    assert_provider_reply(answer, "wildcard");
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/chat/completions HTTP/1.1");
    assert!(sent.body.contains(r#""user":"os.environ/UNSET_USER""#));
}

#[rstest]
#[case::flag(r#","azure":true"#, "gpt-4o")]
#[case::deployment_id(r#","deployment_id":"production""#, "production")]
#[tokio::test]
async fn azure_switch_overrides_the_wildcard_provider(
    #[case] extra: &str,
    #[case] deployment: &str,
) {
    let source = "model_list:
  - model_name: 'openai/*'
    model_info: {id: pattern}
    litellm_params: {model: 'openai/*', api_base: 'https://example.openai.azure.com', api_key: trusted, drop_params: true}";
    let state = state_from(source, &BTreeMap::new());
    let mut request = attempt(&format!(
        r#","model_info":{{"id":"pattern"}},"custom_llm_provider":"anthropic","api_base":"https://example.openai.azure.com","user":"os.environ/UNSET_USER"{extra}"#
    ));
    request.insert("model".to_owned(), Json::Text("gpt-4o".to_owned()));
    let picked = target(&state).picker.pick(&request).unwrap();
    assert_eq!(picked.drop_policy.drop_params, Some(true));
    let Provider::Unsupported { model } = picked.provider else {
        panic!("Azure leaves the OpenAI adapter");
    };
    assert_eq!(model, format!("azure/{deployment}"));
    assert_eq!(picked.litellm_model, deployment);
}

#[tokio::test]
async fn matching_provider_keeps_the_qualified_model() {
    let source = "model_list:
  - model_name: 'openai/*'
    model_info: {id: pattern}
    litellm_params: {model: 'anthropic/*', api_key: trusted}";
    let state = state_from(source, &BTreeMap::new());
    let request = attempt(r#","model_info":{"id":"pattern"},"custom_llm_provider":"openai""#);
    let picked = target(&state).picker.pick(&request).unwrap();
    assert_eq!(picked.litellm_model, "openai/gpt-4o");
}

struct ExpectedTarget {
    provider: &'static str,
    model: &'static str,
}

#[rstest]
#[case::anthropic_text(
    "alias/*",
    "'*', custom_llm_provider: openai",
    "claude-2",
    "anthropic",
    &ExpectedTarget { provider: "anthropic_text", model: "claude-2" }
)]
#[case::cohere_chat(
    "cohere/*",
    "cohere/*",
    "cohere/command-r-08-2024",
    "cohere",
    &ExpectedTarget { provider: "cohere_chat", model: "command-r-08-2024" }
)]
#[case::cohere_chat_override(
    "cohere/*",
    "cohere/*",
    "cohere/command-r-08-2024",
    "cohere_chat",
    &ExpectedTarget { provider: "cohere_chat", model: "command-r-08-2024" }
)]
#[tokio::test]
async fn wildcard_override_takes_the_renamed_provider(
    #[case] group: &str,
    #[case] backend: &str,
    #[case] requested: &str,
    #[case] provider: &str,
    #[case] expected: &ExpectedTarget,
) {
    let source = format!(
        "model_list:
  - model_name: '{group}'
    model_info: {{id: pattern}}
    litellm_params: {{model: {backend}, api_key: trusted}}"
    );
    let state = state_from(&source, &BTreeMap::new());
    let mut request = attempt(&format!(
        r#","model_info":{{"id":"pattern"}},"custom_llm_provider":"{provider}","user":"os.environ/UNSET_USER""#
    ));
    request.insert("model".to_owned(), Json::Text(requested.to_owned()));
    let picked = target(&state).picker.pick(&request).unwrap();
    let Provider::Unsupported { model } = picked.provider else {
        panic!("the override leaves the OpenAI adapter");
    };
    assert_eq!(model, format!("{}/{}", expected.provider, expected.model));
    assert_eq!(picked.litellm_model, expected.model);
}

#[tokio::test]
async fn renamed_provider_without_a_startup_row() {
    let source = "model_list:
  - model_name: chat
    model_info: {id: elsewhere}
    litellm_params: {model: openai/gpt-4o, api_key: trusted}";
    let state = state_from(source, &BTreeMap::new());
    let mut request =
        attempt(r#","model_info":{"id":"database-row"},"custom_llm_provider":"anthropic""#);
    request.insert("model".to_owned(), Json::Text("claude-2".to_owned()));
    let picked = target(&state).picker.pick(&request).unwrap();
    let Provider::Unsupported { model } = picked.provider else {
        panic!("the override leaves the OpenAI adapter");
    };
    assert_eq!(model, "anthropic_text/claude-2");
}

#[rstest]
#[case::ordinary(0)]
#[case::reservation(1)]
#[tokio::test]
async fn reservation_leaves_the_ordinary_rows_fingerprint(#[case] index: usize) {
    let ordinary = "model_list:
  - model_name: chat
    litellm_params: {model: bedrock/chat_completions/test, aws_region_name: us-east-1}";
    let shared = generated_id(ordinary);
    let source = format!(
        "{ordinary}
  - model_name: chat
    model_info: {{id: '{shared}', {RESERVATION}}}
    litellm_params: {{model: bedrock/chat_completions/test, aws_region_name: us-east-1}}"
    );
    let state = state_from(&source, &ptu_environment(true));
    install_reserved(&state, true);
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    assert_eq!(catalog.models.len(), 2);
    let router = router_completion(&state).unwrap().completion;
    let row = &catalog.models[index];
    assert_eq!(row.model_info["id"], Json::Text(shared));
    let picked = Deployment {
        model_name: row.model_name.clone(),
        litellm_params: row.litellm_params.clone(),
        model_info: row.model_info.clone(),
    };
    let mut request = chat_request();
    router.parts.clients.update(&picked, &mut request).unwrap();
    assert_eq!(request[STARTUP_INDEX], Json::Number(Number::from(index)));
}

#[tokio::test]
async fn ptu_keeps_startup_runtime() {
    let reserved = reserved_runtime(true).await;
    let zero = serde_json::from_str::<Json>("0.0").unwrap();
    assert_eq!(reserved["cost_per_second"], zero);
    assert_eq!(reserved["input_cost_per_token"], zero);
    assert_eq!(reserved["tiered_pricing"], Json::List(Vec::new()));
    let search = serde_json::from_str::<Json>(
        r#"{"search_context_size_low":0.0,"search_context_size_medium":0.0,"search_context_size_high":0.0}"#,
    )
    .unwrap();
    assert_eq!(reserved["search_context_cost_per_query"], search);
}

#[tokio::test]
async fn ptu_without_attribution_keeps_its_rates() {
    let reserved = reserved_runtime(false).await;
    let rate = serde_json::from_str::<Json>("0.25").unwrap();
    assert_eq!(reserved["cost_per_second"], rate);
    assert!(!reserved.contains_key("input_cost_per_token"));
}

// The reservation shares the public row's generated ID but keeps its own index, TLS client, region and upstream.
async fn reserved_runtime(attributed: bool) -> JsonObject {
    let upstream = answering();
    let other = answering();
    let public = format!("model_list:
  - model_name: public
    litellm_params: {{model: bedrock/chat_completions/test, ssl_verify: true, api_base: 'http://{}', aws_access_key_id: public-access, aws_secret_access_key: public-secret, aws_region_name: us-west-2}}", other.address);
    let shared = generated_id(&public);
    let source = format!("{public}
  - model_name: reserved
    model_info: {{id: '{shared}', {RESERVATION}}}
    litellm_params: {{model: bedrock/chat_completions/test, ssl_verify: false, cost_per_second: 0.25, api_base: 'http://{}', aws_access_key_id: file-access, aws_secret_access_key: file-secret, aws_region_name: us-east-1}}
router_settings: {{num_retries: 0}}", upstream.address);
    let state = state_from(&source, &ptu_environment(attributed));
    install_reserved(&state, attributed);
    let proxy = state.shared.router.get().unwrap();
    let catalog = proxy.catalog_snapshot();
    assert_eq!(catalog.models.len(), 2);
    let picked = resolve_for_team(&proxy, "reserved");
    assert_eq!(picked.model_info["id"], Json::Text(shared.clone()));
    let router = router_completion(&state).unwrap().completion;
    let mut request = named_request("reserved");
    router.parts.clients.update(&picked, &mut request).unwrap();
    assert_eq!(request[STARTUP_INDEX], Json::Number(Number::from(1_u32)));
    request.extend(picked.litellm_params);
    assert_reserved_runtime(&state, request, &shared).await;
    let sent = upstream.finish().unwrap();
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("credential=file-access/")
    );
    assert!(matches!(other.finish(), Err(FixtureError::NoRequest)));
    catalog.models[1].litellm_params.clone()
}

async fn assert_reserved_runtime(state: &ServerState, request: RequestMap, shared: &str) {
    let chat = target(state);
    let selected = chat.picker.pick(&request).unwrap();
    assert_eq!(selected.model_id, shared);
    let calls = attempt_calls(&chat.picker, &selected, &request)
        .await
        .unwrap();
    let configured = &state.executor.client.deployments[shared].deployments;
    let attempted = &calls.executor.client.deployments;
    assert!(Arc::ptr_eq(attempted, &configured["1"].deployments));
    assert!(!Arc::ptr_eq(attempted, &configured["0"].deployments));
    let runtime = calls.anthropic.bedrock.as_ref().unwrap();
    let position = identity(&runtime.ids, calls.bedrock_key.as_deref()).unwrap();
    assert_eq!(position, 1);
    let region = runtime.settings.deployments[position]
        .region_name
        .as_deref();
    assert_eq!(region, Some("us-east-1"));
    let CallOutcome::Response(Json::Object(fields)) = chat.call(request, None).await.unwrap()
    else {
        panic!("expected a buffered reply");
    };
    assert_eq!(fields["id"], Json::Text("answer".to_owned()));
}

const RESERVATION: &str = "team_id: owner, ptu_count: 2, cost_per_ptu_per_hour: 3.5, ptu_effective_from: '2026-01-01T00:00:00Z'";

fn ptu_environment(attributed: bool) -> BTreeMap<String, String> {
    let flag = (PTU_COST_ATTRIBUTION_ENV_VAR.to_owned(), "true".to_owned());
    attributed.then_some(flag).into_iter().collect()
}

// RouterParts keeps only id and access_groups, so the reservation's terms go back on as the database stores them.
fn install_reserved(state: &ServerState, attributed: bool) {
    let construction = RouterConstruction::read(&state.shared.secrets, &state.shared.environment);
    assert_eq!(construction.ptu_cost_attribution, attributed);
    let mut parts = RouterParts::from_config(&state.config, false, construction);
    restore_chat_params(&mut parts, &state.config);
    let terms: JsonObject = serde_json::from_str(
        r#"{"team_id":"owner","ptu_count":2,"cost_per_ptu_per_hour":3.5,"ptu_effective_from":"2026-01-01T00:00:00Z"}"#,
    )
    .unwrap();
    parts.entries[1].model_info.extend(terms);
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
}

fn generated_id(source: &str) -> String {
    let lookup = BTreeMap::new();
    let config = ConfigLoader { lookup }.load(source).unwrap();
    generated_ids(&config)[0].clone().unwrap()
}

#[tokio::test]
async fn team_wildcard_keeps_its_startup_runtime() {
    let upstream = answering();
    let source = format!("model_list:
  - model_name: private
    model_info: {{id: wildcard}}
    litellm_params: {{model: openai/*, ssl_verify: false, api_base: 'http://{}/v1', api_key: trusted}}", upstream.address);
    let state = state_from(&source, &BTreeMap::new());
    install_team_pattern(&state, &[0_usize]);
    let proxy = state.shared.router.get().unwrap();
    let picked = resolve_for_team(&proxy, "gpt-4o");
    let router = router_completion(&state).unwrap().completion;
    let mut request = named_request("gpt-4o");
    router.parts.clients.update(&picked, &mut request).unwrap();
    assert_eq!(request[STARTUP_INDEX], Json::Number(Number::from(0_u32)));
    request.extend(picked.litellm_params);
    let CallOutcome::Response(Json::Object(fields)) =
        target(&state).call(request, None).await.unwrap()
    else {
        panic!("expected a buffered reply");
    };
    assert_eq!(fields["id"], Json::Text("answer".to_owned()));
    assert!(
        upstream
            .finish()
            .unwrap()
            .body
            .contains(r#""model":"gpt-4o""#)
    );
}

fn resolve_for_team(proxy: &ProxyRouter, model: &str) -> Deployment {
    let catalog = proxy.catalog_snapshot();
    let resolver = CatalogResolver {
        catalog: &catalog,
        model_group_alias: &BTreeMap::new(),
        model_alias_map: &BTreeMap::new(),
        view: &TeamLookup(proxy),
    };
    let matched = resolver
        .resolve(&LookupRequest {
            model,
            specific_deployment: false,
            authority: Authority {
                team_id: Some("owner"),
                proxy_admin: false,
            },
        })
        .unwrap();
    let [row] = matched.candidates.deployments() else {
        panic!("expected one team row");
    };
    Deployment {
        model_name: row.model_name.clone(),
        model_info: row.model_info.clone(),
        litellm_params: row.litellm_params.clone(),
    }
}

struct TeamLookup<'router>(&'router ProxyRouter);

impl CandidateView for TeamLookup<'_> {
    fn routing_group(&self, _model: &str, _team_id: Option<&str>) -> Option<Vec<DeploymentSpec>> {
        None
    }

    fn filter_access_groups(
        &self,
        _model: &str,
        deployments: Vec<DeploymentSpec>,
        _team_id: Option<&str>,
    ) -> Vec<DeploymentSpec> {
        deployments
    }

    fn filter_reserved(
        &self,
        deployments: Vec<DeploymentSpec>,
        _team_id: Option<&str>,
    ) -> Result<Vec<DeploymentSpec>, CatalogLookupError> {
        Ok(deployments)
    }

    fn default_fallback(&self) -> Option<String> {
        None
    }

    fn inferred_provider(&self, model: &str) -> Option<String> {
        (self.0.inferred)(model)
    }
}

#[rstest]
#[case::group("priority")]
#[case::alias("priority-alias")]
#[tokio::test]
async fn priority_group_keeps_the_bedrock_startup_row(#[case] model: &str) {
    let upstream = answering();
    let source = format!("model_list:
  - model_name: chat
    model_info: {{id: configured}}
    litellm_params: {{model: bedrock/chat_completions/test, mock_response: sibling, order: 5, weight: 0}}
  - model_name: chat
    model_info: {{id: configured}}
    litellm_params: {{model: bedrock/chat_completions/test, api_base: 'http://{}', api_key: trusted, aws_region_name: us-east-1, aws_sts_endpoint: 'https://sts.example.test', order: 9, weight: 1}}
router_settings:
  num_retries: 0
  model_group_alias: {{priority-alias: priority}}
  routing_groups:
    - group_name: priority
      models: [chat]
      routing_strategy: priority
      model_priorities: {{chat: 2}}", upstream.address);
    let state = state_from(&source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let mut request = named_request(model);
    let selection = Selection(model, &request["messages"], None, &request, None, None);
    let selected = router.parts.routing.select(&selection).await.unwrap();
    assert_eq!(
        selected.litellm_params["order"],
        Json::Number(Number::from(2_u32))
    );
    router
        .parts
        .clients
        .update(&selected, &mut request)
        .unwrap();
    assert_eq!(request[STARTUP_INDEX], Json::Number(Number::from(1_u32)));
    let answer = router
        .acompletion(named_request(model), None, None)
        .await
        .unwrap();
    assert_provider_reply(answer, "configured");
    upstream.finish().unwrap();
}

fn named_request(model: &str) -> RequestMap {
    let mut request = chat_request();
    request.insert("model".to_owned(), Json::Text(model.to_owned()));
    request
}

fn install_team_pattern(state: &ServerState, team_rows: &[usize]) {
    let mut parts = RouterParts::from_config(&state.config, false, RouterConstruction::default());
    restore_chat_params(&mut parts, &state.config);
    for index in team_rows {
        let info = &mut parts.entries[*index].model_info;
        info.insert("team_id".to_owned(), Json::Text("owner".to_owned()));
        info.insert(
            "team_public_model_name".to_owned(),
            Json::Text("openai/*".to_owned()),
        );
    }
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
}

#[rstest]
#[case::api_base("api_base")]
#[case::base_url("base_url")]
#[case::runtime_endpoint("aws_bedrock_runtime_endpoint")]
#[case::sts_endpoint("aws_sts_endpoint")]
#[tokio::test]
async fn selected_bedrock_row_keeps_the_trusted_runtime_endpoint(#[case] field: &str) {
    let upstream = answering();
    let other = answering();
    let source = "model_list:
  - model_name: chat
    model_info: {id: shared}
    litellm_params: {model: bedrock/chat_completions/test, aws_region_name: us-east-1, aws_access_key_id: file-access, aws_secret_access_key: file-secret}
  - model_name: sibling
    model_info: {id: shared}
    litellm_params: {model: bedrock/chat_completions/test, mock_response: sibling}
router_settings: {num_retries: 0}";
    let environment = BTreeMap::from([(
        "AWS_BEDROCK_RUNTIME_ENDPOINT".to_owned(),
        format!("http://{}", upstream.address),
    )]);
    let state = state_from(source, &environment);
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let mut request = chat_request();
    request.insert(
        field.to_owned(),
        Json::Text(format!("http://{}", other.address)),
    );
    let selection = Selection("chat", &request["messages"], None, &request, None, None);
    let picked = router.parts.routing.select(&selection).await.unwrap();
    let mut updated = request.clone();
    router.parts.clients.update(&picked, &mut updated).unwrap();
    assert!(!updated.contains_key(field));
    let answer = router.acompletion(request, None, None).await.unwrap();
    assert_provider_reply(answer, "shared");
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.line, "POST /openai/v1/chat/completions HTTP/1.1");
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("credential=file-access/")
    );
    assert!(matches!(other.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn wildcard_source_must_belong_to_the_selected_group() {
    let source = "model_list:
  - model_name: openai/gpt-*
    model_info: {id: shared}
    litellm_params: {model: openai/gpt-*}
  - model_name: private
    model_info: {id: shared}
    litellm_params: {model: openai/gpt-*}
  - model_name: private
    model_info: {id: shared}
    litellm_params: {model: openai/*}";
    let state = state_from(source, &BTreeMap::new());
    install_team_pattern(&state, &[0_usize, 2_usize]);
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    let source_row = &catalog.models[2];
    let mut picked = Deployment {
        model_name: source_row.model_name.clone(),
        litellm_params: source_row.litellm_params.clone(),
        model_info: source_row.model_info.clone(),
    };
    picked
        .litellm_params
        .insert("model".to_owned(), Json::Text("openai/gpt-4o".to_owned()));
    let router = router_completion(&state).unwrap().completion;
    let mut request = named_request("gpt-4o");
    router.parts.clients.update(&picked, &mut request).unwrap();
    assert_eq!(request[STARTUP_INDEX], Json::Number(Number::from(2_u32)));
}
