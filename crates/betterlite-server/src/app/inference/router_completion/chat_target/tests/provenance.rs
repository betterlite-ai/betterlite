#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::decisions::Json;
use betterlite_provider::bedrock_dispatch::BedrockChat;
use betterlite_provider::operation::{ChatOperation, OperationRequest};
use betterlite_provider::prepared::deployment::Deployment as ProviderDeployment;
use betterlite_provider::provider::Adapter as _;
use betterlite_router::deployment_catalog::error::CatalogLookupError;
use betterlite_router::deployment_catalog::lookup::CatalogResolver;
use betterlite_router::deployment_catalog::types::{Authority, CandidateView, LookupRequest};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::target::CallTarget as _;
use betterlite_sdk::router_completion::types::{AsyncAnswer, Deployment, Selection};
use rstest::rstest;
use serde_json::Number;

use super::identities::assert_provider_reply;
use super::{answering, target, upsert};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::router_completion::identity::STARTUP_INDEX;
use crate::app::inference::router_completion::router_completion;
use crate::app::inference::router_completion::tests::{chat_request, install_router, state_from};
use crate::proxy_router::handle::restore_chat_params;
use crate::state::ServerState;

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
#[case::bare("gpt-4o", None)]
#[case::alias("short", None)]
#[case::override_provider("gpt-4o", Some("anthropic"))]
#[tokio::test]
async fn bare_model_keeps_the_provider_wildcard_row(
    #[case] model: &str,
    #[case] provider_override: Option<&str>,
) {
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
    let advertised_upstream = provider_override.map(|provider| {
        let alternate = answering();
        request.insert(
            "api_base".to_owned(),
            Json::Text(format!("http://{}/v1", alternate.address)),
        );
        request.insert(
            "custom_llm_provider".to_owned(),
            Json::Text(provider.to_owned()),
        );
        alternate
    });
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
    assert!(!request.contains_key("api_base"));
    let handle = logging(0.0);
    let answer = router
        .acompletion(assembled_request, Some(&handle), None)
        .await
        .unwrap();
    assert_provider_reply(answer, "wildcard");
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/chat/completions HTTP/1.1");
    assert!(sent.body.contains(r#""model":"gpt-4o""#));
    if let Some(alternate) = advertised_upstream {
        assert!(matches!(alternate.finish(), Err(FixtureError::NoRequest)));
    }
    let logged = handle.state.lock().unwrap();
    assert!(!logged.optional_params.contains_key(STARTUP_INDEX));
    assert_eq!(
        logged.custom_llm_provider.as_deref(),
        Some(provider_override.unwrap_or("openai"))
    );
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
    let picked = resolve_team_wildcard(&proxy);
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

fn resolve_team_wildcard(proxy: &ProxyRouter) -> Deployment {
    let catalog = proxy.catalog_snapshot();
    let resolver = CatalogResolver {
        catalog: &catalog,
        model_group_alias: &BTreeMap::new(),
        model_alias_map: &BTreeMap::new(),
        view: &TeamLookup(proxy),
    };
    let matched = resolver
        .resolve(&LookupRequest {
            model: "gpt-4o",
            specific_deployment: false,
            authority: Authority {
                team_id: Some("owner"),
                proxy_admin: false,
            },
        })
        .unwrap();
    let [row] = matched.candidates.deployments() else {
        panic!("expected one team wildcard row");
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

#[rstest]
#[case::stream(r#""eu-west-1""#, true)]
#[case::malformed("[]", true)]
#[case::buffered(r#""eu-west-1""#, false)]
#[tokio::test]
async fn bedrock_provider_reads_only_the_region_the_call_needs(
    #[case] region: &str,
    #[case] stream: bool,
) {
    let upstream = answering();
    let source = format!(
        "model_list:
  - model_name: chat
    model_info: {{id: configured}}
    litellm_params: {{model: bedrock/chat_completions/test, api_base: 'http://{}/openai/v1/chat/completions', aws_access_key_id: file-access, aws_secret_access_key: file-secret}}",
        upstream.address
    );
    let variables = BTreeMap::from([
        ("AWS_REGION".to_owned(), "us-east-1".to_owned()),
        (
            "AWS_BEDROCK_RUNTIME_ENDPOINT".to_owned(),
            "https://bedrock.example.test".to_owned(),
        ),
    ]);
    let state = state_from(&source, &variables);
    let executor = &state.executor;
    let mut deployment = ProviderDeployment::from_chat(&executor.deployments[0]);
    deployment.anthropic = state.anthropic_runtime.runtime.clone().ok();
    let chat = Box::new(ChatOperation {
        model: deployment.model.clone(),
        request: serde_json::from_str(&format!(
            r#"{{"messages":[{{"role":"user","content":"hi"}}],"aws_bedrock_client":false,"aws_access_key_id":"override-access","aws_region_name":{region}}}"#
        ))
        .unwrap(),
        control: ControlOptions::new(None).unwrap(),
    });
    let operation = if stream {
        OperationRequest::Stream(chat)
    } else {
        OperationRequest::Chat(chat)
    };
    let provider = BedrockChat::Runtime;
    provider
        .credentials(&operation, &mut deployment)
        .await
        .unwrap();
    let live = deployment.aws_environment.as_ref().unwrap();
    assert_eq!(live.region.as_deref(), stream.then_some("us-east-1"));
    assert_eq!(
        live.runtime_endpoint.as_deref(),
        Some("https://bedrock.example.test")
    );
    let prepared = provider
        .prepare(&operation, &deployment, &executor.catalog)
        .unwrap();
    drop(
        provider
            .execute(&executor.client, &prepared, &deployment)
            .await
            .unwrap(),
    );
    let request = upstream.finish().unwrap();
    let headers = request.head.to_ascii_lowercase();
    let (credential, signed_region) = if stream {
        ("file-access", "us-east-1")
    } else {
        ("override-access", "eu-west-1")
    };
    assert!(headers.contains(&format!("credential={credential}/")));
    assert!(headers.contains(&format!("/{signed_region}/bedrock/aws4_request")));
    assert!(!request.body.contains("aws_bedrock_client"));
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
async fn live_bedrock_uses_its_runtime_and_sts_endpoints() {
    let runtime = answering();
    let other = answering();
    let sts = assume_role_fixture();
    let alternate = format!("http://{}", other.address);
    let environment = BTreeMap::from([
        ("AWS_BEDROCK_RUNTIME_ENDPOINT".to_owned(), alternate.clone()),
        ("AWS_STS_ENDPOINT".to_owned(), alternate.clone()),
    ]);
    let state = bedrock_live_state(
        &environment,
        live_bedrock_role(
            "bedrock/chat_completions/test",
            runtime.address,
            sts.address,
        ),
    );
    let router = router_completion(&state).unwrap().completion;
    let mut request = named_request("live");
    let injected = Json::Text(alternate);
    request.insert("aws_bedrock_runtime_endpoint".to_owned(), injected.clone());
    request.insert("aws_sts_endpoint".to_owned(), injected);
    let answer = router.acompletion(request, None, None).await.unwrap();
    assert_provider_reply(answer, "shared");
    assert!(sts.finish().unwrap().body.contains("Action=AssumeRole"));
    let sent = runtime.finish().unwrap();
    assert_eq!(sent.line, "POST /openai/v1/chat/completions HTTP/1.1");
    let headers = sent.head.to_ascii_lowercase();
    assert!(headers.contains("credential=asiafixture/"));
    assert!(headers.contains("x-amz-security-token: assumed-token"));
    assert!(matches!(other.finish(), Err(FixtureError::NoRequest)));
}

fn assume_role_fixture() -> Serving {
    let xml = "<AssumeRoleResponse><AssumeRoleResult><Credentials><AccessKeyId>ASIAFIXTURE</AccessKeyId><SecretAccessKey>assumed-secret</SecretAccessKey><SessionToken>assumed-token</SessionToken><Expiration>2099-01-01T00:00:00Z</Expiration></Credentials></AssumeRoleResult></AssumeRoleResponse>";
    serve(
        reply("200 OK", &[("content-type", "text/xml")], xml),
        Duration::ZERO,
    )
    .unwrap()
}

fn live_bedrock_role(model: &str, runtime: SocketAddr, sts: SocketAddr) -> DeploymentSpec {
    let params = format!(
        r#"{{"model":"{model}","aws_region_name":"us-east-1","aws_access_key_id":"base-access","aws_secret_access_key":"base-secret","aws_role_name":"arn:aws:iam::123456789012:role/test","aws_session_name":"live","aws_bedrock_runtime_endpoint":"http://{runtime}","aws_sts_endpoint":"http://{sts}"}}"#
    );
    live_bedrock_spec(&params)
}

fn live_bedrock_spec(params: &str) -> DeploymentSpec {
    let info = r#"{"id":"shared","db_model":true}"#;
    DeploymentSpec {
        model_name: "live".to_owned(),
        model_info: serde_json::from_str(info).unwrap(),
        litellm_params: serde_json::from_str(params).unwrap(),
        extra: RequestMap::new(),
    }
}

fn bedrock_live_state(
    environment: &BTreeMap<String, String>,
    spec: DeploymentSpec,
) -> Arc<ServerState> {
    let source = "model_list:
  - model_name: chat
    model_info: {id: shared}
    litellm_params: {model: openai/gpt-4o, mock_response: startup}
router_settings: {num_retries: 0}";
    let state = state_from(source, environment);
    assert!(install_router(&state, false));
    upsert(&state.shared.router, spec);
    state
}

fn live_bedrock_bearer_row(model: &str, endpoint: SocketAddr) -> DeploymentSpec {
    let params = format!(
        r#"{{"model":"{model}","api_key":"live-key","aws_region_name":"us-east-1","aws_bedrock_runtime_endpoint":"http://{endpoint}"}}"#
    );
    live_bedrock_spec(&params)
}

#[rstest]
#[case::deployment_key(true)]
#[case::environment_key(false)]
#[tokio::test]
async fn live_converse_stream_uses_the_selected_endpoint(#[case] deployment_key: bool) {
    let selected = serve(
        reply(
            "200 OK",
            &[("content-type", "application/vnd.amazon.eventstream")],
            "",
        ),
        Duration::ZERO,
    )
    .unwrap();
    let environment = answering();
    let caller = answering();
    let mut variables = BTreeMap::from([
        ("AWS_REGION_NAME".to_owned(), "us-east-1".to_owned()),
        (
            "AWS_BEDROCK_RUNTIME_ENDPOINT".to_owned(),
            format!("http://{}", environment.address),
        ),
    ]);
    let mut spec = live_bedrock_bearer_row("bedrock/converse/test", selected.address);
    if !deployment_key {
        spec.litellm_params.shift_remove("api_key");
        variables.insert("AWS_BEARER_TOKEN_BEDROCK".to_owned(), "live-key".to_owned());
    }
    let state = bedrock_live_state(&variables, spec);
    let router = router_completion(&state).unwrap().completion;
    let mut request = named_request("live");
    request.insert("stream".to_owned(), Json::Bool(true));
    request.insert(
        "aws_bedrock_runtime_endpoint".to_owned(),
        Json::Text(format!("http://{}", caller.address)),
    );
    let AsyncAnswer::Stream(mut stream) = router.acompletion(request, None, None).await.unwrap()
    else {
        panic!("expected a Converse stream");
    };
    stream.close().await;
    let sent = selected.finish().unwrap();
    assert_eq!(sent.line, "POST /model/test/converse-stream HTTP/1.1");
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer live-key")
    );
    assert!(matches!(environment.finish(), Err(FixtureError::NoRequest)));
    assert!(matches!(caller.finish(), Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::configured(false)]
#[case::api_base(true)]
#[tokio::test]
async fn live_mantle_uses_the_selected_endpoint(#[case] api_base: bool) {
    let body = r#"{"id":"mantle-answer","type":"message","model":"anthropic.claude-mythos-preview","role":"assistant","content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":2}}"#;
    let selected = serve(
        reply("200 OK", &[("content-type", "application/json")], body),
        Duration::ZERO,
    )
    .unwrap();
    let environment = answering();
    let ignored = answering();
    let endpoint = if api_base {
        ignored.address
    } else {
        selected.address
    };
    let mut spec =
        live_bedrock_bearer_row("bedrock/mantle/anthropic.claude-mythos-preview", endpoint);
    spec.litellm_params.insert(
        "aws_bedrock_runtime_endpoint".to_owned(),
        Json::Text(format!("http://{endpoint}/v1")),
    );
    if api_base {
        spec.litellm_params.insert(
            "api_base".to_owned(),
            Json::Text(format!("http://{}", selected.address)),
        );
    }
    let variables = BTreeMap::from([(
        "BEDROCK_MANTLE_API_BASE".to_owned(),
        format!("http://{}", environment.address),
    )]);
    let state = bedrock_live_state(&variables, spec);
    let router = router_completion(&state).unwrap().completion;
    router
        .acompletion(named_request("live"), None, None)
        .await
        .unwrap();
    let sent = selected.finish().unwrap();
    let prefix = if api_base { "" } else { "/v1" };
    assert_eq!(
        sent.line,
        format!("POST {prefix}/anthropic/v1/messages HTTP/1.1")
    );
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer live-key")
    );
    assert!(matches!(environment.finish(), Err(FixtureError::NoRequest)));
    assert!(matches!(ignored.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn openai_mantle_uses_its_own_environment_base() {
    let upstream = answering();
    let unused = answering();
    let variables = BTreeMap::from([(
        "BEDROCK_MANTLE_API_BASE".to_owned(),
        format!("http://{}/v1", upstream.address),
    )]);
    let spec = live_bedrock_bearer_row("bedrock_mantle/test", unused.address);
    let state = bedrock_live_state(&variables, spec);
    let router = router_completion(&state).unwrap().completion;
    let answer = router
        .acompletion(named_request("live"), None, None)
        .await
        .unwrap();
    assert_provider_reply(answer, "shared");
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/chat/completions HTTP/1.1");
    assert!(matches!(unused.finish(), Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::deployment_drops(true, false)]
#[case::caller_clears_drops(true, true)]
#[case::startup_drops(false, false)]
#[tokio::test]
async fn converse_drops_configured_endpoints(#[case] live: bool, #[case] clear_drops: bool) {
    let body = r#"{"output":{"message":{"role":"assistant","content":[{"text":"hello"}]}},"stopReason":"end_turn","usage":{"inputTokens":3,"outputTokens":2,"totalTokens":5}}"#;
    let runtime = serve(
        reply("200 OK", &[("content-type", "application/json")], body),
        Duration::ZERO,
    )
    .unwrap();
    let sts = assume_role_fixture();
    let unused = answering();
    let (environment, configured) = if clear_drops {
        (
            (unused.address, unused.address),
            (runtime.address, sts.address),
        )
    } else {
        (
            (runtime.address, sts.address),
            (unused.address, unused.address),
        )
    };
    let variables = BTreeMap::from([
        (
            "AWS_BEDROCK_RUNTIME_ENDPOINT".to_owned(),
            format!("http://{}", environment.0),
        ),
        (
            "AWS_STS_ENDPOINT".to_owned(),
            format!("http://{}", environment.1),
        ),
    ]);
    let mut spec = live_bedrock_role("bedrock/converse/test", configured.0, configured.1);
    let fields =
        serde_json::from_str(r#"["aws_bedrock_runtime_endpoint","aws_sts_endpoint"]"#).unwrap();
    spec.litellm_params
        .insert("additional_drop_params".to_owned(), fields);
    let state = if live {
        bedrock_live_state(&variables, spec)
    } else {
        spec.litellm_params
            .shift_remove("aws_bedrock_runtime_endpoint");
        let params = serde_json::to_string(&spec.litellm_params).unwrap();
        let source = format!(
            "model_list:\n  - model_name: live\n    litellm_params: {params}\nrouter_settings: {{num_retries: 0}}"
        );
        let state = state_from(&source, &variables);
        assert!(install_router(&state, false));
        state
    };
    let router = router_completion(&state).unwrap().completion;
    let mut request = named_request("live");
    if !live {
        request.insert("aws_access_key_id".to_owned(), Json::Null);
    }
    if clear_drops {
        request.insert("additional_drop_params".to_owned(), Json::List(Vec::new()));
    }
    router.acompletion(request, None, None).await.unwrap();
    let sent = runtime.finish().unwrap();
    assert_eq!(sent.line, "POST /model/test/converse HTTP/1.1");
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("x-amz-security-token: assumed-token")
    );
    assert!(sts.finish().unwrap().body.contains("Action=AssumeRole"));
    assert!(matches!(unused.finish(), Err(FixtureError::NoRequest)));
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
