#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::to_bytes;
use axum::http::StatusCode;
use betterlite_config::loader::ConfigLoader;
use betterlite_context::agentic_loop_plan::JsonMap;
use betterlite_core::routes::CallType;
use betterlite_error::error::ErrorClass;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::Provider;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::hooks::{DeploymentHook, HookError};
use betterlite_server_management::python_hooks::PythonHooks;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::{
    ANSWER, ASK, PATH, ProviderAttempt, Run, SEARCH, chat, install, post_chat, regional_attempt,
    upstream,
};
use crate::app::inference::completion_target::Client;
use crate::routes::chat::call_hooks::tests::{drain_tasks, hooked_app, posted};
use crate::server::application;
use crate::server::chat_setup::{chat_executor, legacy_providers::LegacyProviders};
use crate::server::shared_state::shared_from_process;
use crate::state::ServerState;
use crate::state::sdk_callbacks::list::SdkCallbackEntry;

pub(super) const REGIONAL: &str = "https://eu.api.openai.com/v1";
const SHARED_ID: &str = "    model_info: {id: shared}
  - model_name: other
    model_info: {id: shared}
    litellm_params:
      model: openai/gpt-4o-mini
      api_key: sk-test
      api_base: https://eu.api.openai.com/v1
";

// The in-memory server needs startup's configured flags and global headers for these calls.
pub(super) async fn configured_gateway(settings: &str, base: &str) -> (Router, Arc<ServerState>) {
    let source = format!(
        "model_list:
  - model_name: routed
    litellm_params:
      model: openai/gpt-4o-mini
      api_key: sk-test
{settings}"
    );
    let environment = BTreeMap::from([("OPENAI_BASE_URL".to_owned(), base.to_owned())]);
    let loader = ConfigLoader {
        lookup: environment.clone(),
    };
    let config = loader.load(&source).unwrap();
    let executor = chat_executor(&config, &environment, StdRng::seed_from_u64(5)).unwrap();
    let hooks = Arc::new(PythonHooks::new(None));
    let providers = LegacyProviders::load(&config, &executor.deployments, &environment, &hooks)
        .await
        .unwrap();
    let shared = shared_from_process(&config, &executor, hooks).unwrap();
    let mut memory = Arc::into_inner(shared).unwrap();
    memory.environment.extend(environment);
    memory.legacy_providers = Arc::new(providers);
    application(&config, executor, Arc::new(memory), &TaskTracker::new())
        .await
        .unwrap()
}

#[rstest]
#[case::environment("", Run::Nothing, "null", "null")]
#[case::main_plan_followup("", Run::MainPlan, "null", "null")]
#[case::shared_id(SHARED_ID, Run::Nothing, "null", "null")]
#[case::deployment(
    "      api_base: https://eu.api.openai.com/v1\n",
    Run::Nothing,
    r#""https://eu.api.openai.com/v1""#,
    r#""eu""#
)]
#[tokio::test]
async fn openai_environment_base_only_configures_transport(
    #[case] deployment: &str,
    #[case] run: Run,
    #[case] base: &str,
    #[case] residency: &str,
) {
    let settings = format!("{deployment}litellm_settings:\n  network_mock: true\n");
    let (app, state) = configured_gateway(&settings, REGIONAL).await;
    assert_eq!(state.executor.deployments[0].api_base, REGIONAL);
    let hook = install(&state, run);
    let answer = post_chat(app, &state, ASK).await;
    assert!(answer.contains("chatcmpl-mock-"));
    let gates = hook.gate_kwargs.lock().unwrap();
    assert_eq!(
        gates.len(),
        if matches!(run, Run::MainPlan) { 2 } else { 1 }
    );
    assert!(gates.iter().all(|gate| gate["api_base"].get() == base));
    assert!(
        gates
            .iter()
            .all(|gate| gate["data_residency"].get() == residency)
    );
}

#[tokio::test]
async fn openai_explicit_call_base_matching_the_environment_stays_in_kwargs() {
    let (_app, state) = configured_gateway("", REGIONAL).await;
    let client = Client::from_server(&state).unwrap();
    let mut deployment = state.executor.deployments[0].clone();
    let mut request: RequestMap = serde_json::from_str(ASK).unwrap();
    request.insert("api_base".to_owned(), Json::Text(REGIONAL.to_owned()));
    let attempt = ProviderAttempt::new(&mut deployment, &mut request, &client.calls, None)
        .await
        .unwrap();
    assert_eq!(
        attempt.kwargs["api_base"].get(),
        r#""https://eu.api.openai.com/v1""#
    );
    assert_eq!(attempt.kwargs["data_residency"].get(), r#""eu""#);
    drain_tasks(&state).await;
}

#[tokio::test]
async fn openai_global_aliases_reach_the_gate_and_search_followup() {
    let settings = "litellm_settings:\n  model_alias_map: {short: routed}\n";
    let (answer, sent, callback) = chat(ASK, &[SEARCH, ANSWER], settings, Some(Run::Forward)).await;
    assert!(answer.contains("sunny"));
    let hook = callback.unwrap();
    let gates = hook.gate_kwargs.lock().unwrap();
    let aliases = r#"{"short":"routed"}"#;
    assert_eq!(gates.len(), 2);
    assert_eq!(gates[0]["model_alias_map"].get(), aliases);
    assert_eq!(gates[1]["model_alias_map"].get(), aliases);
    assert_eq!(
        hook.runs.lock().unwrap()[0]["model_alias_map"].get(),
        aliases
    );
    assert_eq!(sent.len(), 2);
    assert!(!sent[0].contains("model_alias_map"));
    assert!(!sent[1].contains("model_alias_map"));
}

#[rstest]
#[case::absent("", None)]
#[case::valid(r#","stream_chunk_size":7"#, Some(r#"{"stream_chunk_size":7}"#))]
#[case::normalized(r#","stream_chunk_size":"007""#, Some(r#"{"stream_chunk_size":7}"#))]
#[case::dropped(r#","stream_chunk_size":0,"drop_params":true"#, None)]
#[case::untrusted(r#","_litellm_control":{"stream_chunk_size":7}"#, None)]
#[tokio::test]
async fn openai_gate_sees_only_validated_control_options(
    #[case] options: &str,
    #[case] expected: Option<&str>,
) {
    let ask = ASK.replace(r#""routed""#, &format!(r#""routed"{options}"#));
    let (answer, sent, callback) = chat(&ask, &[ANSWER], "", Some(Run::Nothing)).await;
    assert!(answer.contains("sunny"));
    let hook = callback.unwrap();
    let gates = hook.gate_kwargs.lock().unwrap();
    assert_eq!(
        gates[0].get("_litellm_control").map(|raw| raw.get()),
        expected
    );
    assert!(!gates[0].contains_key("stream_chunk_size"));
    assert!(!sent[0].contains("stream_chunk_size"));
}

#[derive(Default)]
struct Failures(Mutex<Vec<(ErrorClass, RequestMap)>>);

impl CallbackLogger for Failures {
    fn callback_name(&self) -> &'static str {
        "provider-failures"
    }
}

#[async_trait]
impl DeploymentHook for Failures {
    async fn failure_deployment_hook(
        &self,
        request_data: &RequestMap,
        error: &ErrorClass,
        call_type: Option<CallType>,
        _fallback_depth: Option<i64>,
    ) -> Result<(), HookError> {
        assert!(matches!(call_type, Some(CallType::Acompletion)));
        self.0
            .lock()
            .unwrap()
            .push((error.clone(), request_data.clone()));
        Ok(())
    }
}

fn register_deployment_hook(state: &ServerState, hook: Arc<dyn DeploymentHook>) {
    let name = hook.callback_name().to_owned();
    let entry = SdkCallbackEntry {
        name: name.clone(),
        deployment: Some(hook),
        agentic: None,
        pre_request: None,
        search: None,
    };
    state.sdk_callbacks.replace(&name, Some(entry)).unwrap();
}

#[tokio::test]
async fn openai_invalid_stream_chunk_size_reports_one_deployment_failure_before_send() {
    let provider = upstream(&[]).await;
    let base = format!("http://{}/v1", provider.address);
    let (app, state) = configured_gateway("", &base).await;
    assert_eq!(state.executor.deployments[0].api_base, base);
    let failures = Arc::new(Failures::default());
    register_deployment_hook(&state, Arc::<Failures>::clone(&failures));
    let ask = ASK.replace(
        r#""routed""#,
        r#""routed","drop_params":false,"stream_chunk_size":0"#,
    );
    let response = app.oneshot(posted(PATH, &ask)).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), 1_000_000).await.unwrap();
    drain_tasks(&state).await;
    let body: BTreeMap<String, JsonMap> = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["param"].get(), r#""stream_chunk_size""#);
    assert!(provider.sent.lock().unwrap().is_empty());
    let errors = failures.0.lock().unwrap();
    let [(ErrorClass::BadRequest(details), request_data)] = errors.as_slice() else {
        panic!("expected exactly one bad request");
    };
    assert!(!request_data.contains_key("api_base"));
    assert!(request_data.contains_key("stream_chunk_size"));
    assert_eq!(details.body_param.as_deref(), Some("stream_chunk_size"));
}

#[rstest]
#[case::bad_control(r#"{"stream_chunk_size":0}"#, Some("stream_chunk_size"))]
#[case::bad_temperature(r#"{"temperature":0.5}"#, None)]
#[tokio::test]
async fn openai_invalid_options_fail_before_dispatch(
    #[case] options: &str,
    #[case] param: Option<&str>,
) {
    let mut request = serde_json::from_str(options).unwrap();
    let provider = Provider::OpenAi {
        model: "o3".to_owned(),
    };
    let Err(failure) = regional_attempt(provider, &mut request).await else {
        panic!("invalid options must fail when drop_params is disabled");
    };
    let class = failure.classify("o3");
    assert_eq!(class.metadata().status_code, 400);
    if let Some(field) = param {
        let ErrorClass::BadRequest(details) = class else {
            panic!("expected an invalid control option");
        };
        assert_eq!(details.body_param.as_deref(), Some(field));
    } else {
        assert!(matches!(class, ErrorClass::UnsupportedParams(_)));
    }
}

// The router has already selected the local transport. Give the SDK the base it checks for bridging.
struct SdkBase(&'static str);

impl CallbackLogger for SdkBase {
    fn callback_name(&self) -> &'static str {
        "sdk-base"
    }
}

#[async_trait]
impl DeploymentHook for SdkBase {
    async fn pre_call_deployment_hook(
        &self,
        request: &mut RequestMap,
        _call_type: Option<CallType>,
    ) -> Result<Option<RequestMap>, HookError> {
        request.insert("api_base".to_owned(), Json::Text(self.0.to_owned()));
        Ok(None)
    }
}

#[tokio::test]
async fn openai_dropped_none_effort_keeps_function_tools_on_chat_completions() {
    let provider = upstream(&[SEARCH]).await;
    let settings = "      additional_drop_params: [reasoning_effort]\n";
    let (app, state, _logging) = hooked_app("openai/gpt-5.4", provider.address, settings).await;
    register_deployment_hook(&state, Arc::new(SdkBase("https://api.openai.com/v1")));
    let hook = install(&state, Run::Nothing);
    let ask = ASK.replace(r#""routed""#, r#""routed","reasoning_effort":"none""#);
    let answer = post_chat(app, &state, &ask).await;
    assert!(answer.contains("litellm_web_search"));
    assert_eq!(*provider.paths.lock().unwrap(), [PATH]);
    assert!(!provider.sent.lock().unwrap()[0].contains("reasoning_effort"));
    assert_eq!(*hook.gate_tools.lock().unwrap(), [1]);
    let params = hook.params.lock().unwrap();
    assert_eq!(params.len(), 1);
    assert!(!params[0].contains_key("reasoning_effort"));
}

#[rstest]
#[case::conflicting_extra(
    "openai/gpt-5",
    "      additional_drop_params: [max_completion_tokens]\n",
    r#""max_tokens":64,"extra_body":{"max_completion_tokens":23,"keep":1}"#,
    "max_completion_tokens",
    Some("64")
)]
#[case::converted(
    "openai/gpt-5",
    "      additional_drop_params: [max_completion_tokens]\n",
    r#""max_tokens":64"#,
    "max_completion_tokens",
    Some("64")
)]
#[case::both("openai/gpt-5", "", r#""max_tokens":64,"max_completion_tokens":23,"additional_drop_params":["max_completion_tokens"]"#, "max_completion_tokens", Some("64"))]
#[case::legacy_dropped(
    "openai/gpt-5",
    "      additional_drop_params: [max_tokens]\n",
    r#""max_tokens":64"#,
    "max_completion_tokens",
    None
)]
#[case::unsupported(
    "openai/o3",
    "      drop_params: true\n",
    r#""temperature":0.5"#,
    "temperature",
    None
)]
#[case::allowed(
    "openai/o3",
    "      drop_params: true\n",
    r#""temperature":1"#,
    "temperature",
    Some("1")
)]
#[tokio::test]
async fn openai_reasoning_parameters_match_on_both_requests_and_in_the_callback(
    #[case] model: &str,
    #[case] settings: &str,
    #[case] options: &str,
    #[case] field: &str,
    #[case] expected: Option<&str>,
) {
    let provider = upstream(&[SEARCH, ANSWER]).await;
    let (app, state, _logging) = hooked_app(model, provider.address, settings).await;
    let hook = install(&state, Run::Forward);
    let ask = ASK.replace(r#""routed""#, &format!(r#""routed",{options}"#));
    let answer = post_chat(app, &state, &ask).await;
    assert!(answer.contains("sunny"), "{answer}");
    let sent = provider.sent.lock().unwrap();
    assert_eq!(sent.len(), 2);
    let first: JsonMap = serde_json::from_str(&sent[0]).unwrap();
    let followup: JsonMap = serde_json::from_str(&sent[1]).unwrap();
    let params = hook.params.lock().unwrap();
    assert_eq!(params.len(), 1);
    assert_eq!(params[0].get(field).map(|raw| raw.get()), expected);
    assert_eq!(first.get(field).map(|raw| raw.get()), expected);
    assert_eq!(followup.get(field).map(|raw| raw.get()), expected);
    assert!(!first.contains_key("max_tokens"));
    assert!(!params[0].contains_key("max_tokens"));
    assert!(!followup.contains_key("max_tokens"));
    if options.contains("extra_body") {
        let extra: JsonMap = serde_json::from_str(params[0]["extra_body"].get()).unwrap();
        assert_eq!(extra["keep"].get(), "1");
        assert!(!extra.contains_key("max_completion_tokens"));
        assert_eq!(first["keep"].get(), "1");
        assert_eq!(followup["keep"].get(), "1");
        assert!(!first.contains_key("extra_body"));
        assert!(!followup.contains_key("extra_body"));
    }
}
