use betterlite_config::sections::agent_host_settings::Settings;
use betterlite_config::sections::drop_params::DeploymentDropPolicy;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use rstest::rstest;
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Map, Value};
use tokio::net::TcpListener;

use super::super::catalog::{CompletionRoute, route_for};
use super::super::failure::CompletionFailure;
use super::super::log::TracingCompletionLog;
use super::super::{CompletionCallAnswer, CompletionSend, TRANSFORMS};
use super::{catalog, executor, serve_text_completion, unsupported};
use crate::chat::deployment::ChatDeployment;
use crate::text_completion_request::CompletionRequest;
use crate::text_completion_transport::call::TextCompletionRequest;
use crate::text_completion_transport::error::TransformError;
use crate::together_ai_completion::TogetherCompletionError;

const TOGETHER_MODEL: &str = "together_ai/meta-llama/Llama-3.3-70B-Instruct-Turbo";
const FIREWORKS_MODEL: &str = "fireworks_ai/llama-v3p1-8b-instruct";
const INCEPTION_MODEL: &str = "text-completion-inception/mercury-coder";
const FIM_BODY: &str = r#"{"model":"hosted","prompt":"def f(","suffix":"return 1","max_tokens":5}"#;
const UNMAPPED_BODY: &str = r#"{"model":"hosted","prompt":"def f(","temperature":0.2,"n":1,"user":"u","seed":7,"max_tokens":5,"max_completion_tokens":9}"#;

#[rstest]
#[case::together(
    TOGETHER_MODEL,
    CompletionRoute::Text {
        model: String::from("meta-llama/Llama-3.3-70B-Instruct-Turbo"),
        provider: ProviderId::TogetherAi,
    }
)]
#[case::fireworks(
    FIREWORKS_MODEL,
    CompletionRoute::Text {
        model: String::from("llama-v3p1-8b-instruct"),
        provider: ProviderId::FireworksAi,
    }
)]
#[case::inception(
    INCEPTION_MODEL,
    CompletionRoute::Text {
        model: String::from("mercury-coder"),
        provider: ProviderId::TextCompletionInception,
    }
)]
#[case::groq_stays_on_chat(
    "groq/llama-3.1-8b-instant",
    CompletionRoute::Unsupported {
        provider: String::from("groq/llama-3.1-8b-instant"),
    }
)]
fn hosted_text_routes(#[case] model: &str, #[case] expected: CompletionRoute) {
    assert_eq!(route_for(&unsupported(model), &catalog()), expected);
}

#[rstest]
#[case::together(
    CompletionRoute::Text {
        model: String::from("m"),
        provider: ProviderId::TogetherAi,
    },
    ProviderId::TogetherAi
)]
#[case::chat(
    CompletionRoute::Chat {
        model: String::from("gpt-4o"),
    },
    ProviderId::TextCompletionOpenai
)]
#[case::unsupported(
    CompletionRoute::Unsupported {
        provider: String::from("codestral/x"),
    },
    ProviderId::TextCompletionOpenai
)]
fn the_chat_bridge_keeps_the_openai_text_config(
    #[case] route: CompletionRoute,
    #[case] expected: ProviderId,
) {
    assert_eq!(route.text_provider(), expected);
}

// the provider body the route's slot builds from the request text_transport produced
async fn hosted_body(model: &str, body: &str) -> Result<Map<String, Value>, TransformError> {
    let executor = executor();
    let deployment = unsupported(model);
    let request = CompletionRequest::parse(body.as_bytes()).expect("completion request");
    let built = executor
        .text_transport(&deployment, &request, false, &Settings::default())
        .await
        .expect("transport request");
    let transform = TRANSFORMS.selected(executor.route(&deployment).await.text_provider());
    transform(
        built.model.as_deref().expect("model"),
        built.messages.as_deref().expect("messages"),
        built.optional_params,
    )
}

#[rstest]
#[case::together_prompt(
    TOGETHER_MODEL,
    r#"{"model":"hosted","prompt":"hello"}"#,
    r#"{"model":"meta-llama/Llama-3.3-70B-Instruct-Turbo","prompt":"hello"}"#
)]
#[case::together_keeps_guided_json(
    TOGETHER_MODEL,
    r#"{"model":"hosted","prompt":"hello","guided_json":{"type":"object"}}"#,
    r#"{"model":"meta-llama/Llama-3.3-70B-Instruct-Turbo","prompt":"hello","extra_body":{"guided_json":{"type":"object"}}}"#
)]
#[case::together_drops_a_null_guided_param(
    TOGETHER_MODEL,
    r#"{"model":"hosted","prompt":"hello","guided_choice":null}"#,
    r#"{"model":"meta-llama/Llama-3.3-70B-Instruct-Turbo","prompt":"hello"}"#
)]
#[case::fireworks_translates_guided_json(
    FIREWORKS_MODEL,
    r#"{"model":"hosted","prompt":"hello","guided_json":{"type":"object"}}"#,
    r#"{"model":"accounts/fireworks/models/llama-v3p1-8b-instruct","prompt":"hello","extra_body":{"response_format":{"type":"json_schema","json_schema":{"name":"response","schema":{"type":"object"}}}}}"#
)]
#[tokio::test]
async fn hosted_text_bodies(#[case] model: &str, #[case] body: &str, #[case] expected: &str) {
    let sent = hosted_body(model, body).await.expect("provider body");
    let expected_body: Value = serde_json::from_str(expected).expect("expected body");
    assert_eq!(Value::Object(sent), expected_body);
}

#[tokio::test]
async fn together_refuses_token_prompts() {
    let refused = hosted_body(TOGETHER_MODEL, r#"{"model":"hosted","prompt":[1,2]}"#)
        .await
        .expect_err("token prompt");
    assert!(matches!(
        refused,
        TransformError::Together(TogetherCompletionError::Integers)
    ));
    assert_eq!(
        refused.to_string(),
        "TogetherAI does not support integers as input"
    );
}

// litellm.inception_key and INCEPTION_API_BASE, the two server values main.py's inception branch reads
fn inception_hosts(base: String) -> Settings {
    Settings {
        gradient_ai_agent_endpoint: None,
        gradient_ai_api_key: None,
        heroku_api_base: None,
        heroku_api_key: None,
        hyperbolic_api_base: None,
        hyperbolic_api_key: None,
        lambda_api_base: None,
        lambda_api_key: None,
        inception_api_base: Some(base),
        inception_api_key: None,
        inception_key: Some(SecretString::from("global-key")),
    }
}

// a text-completion-inception deployment with this base and key, "" being a deployment that names no base
fn inception_deployment(base: &str, key: Option<&str>) -> ChatDeployment {
    let mut deployment = unsupported(INCEPTION_MODEL);
    base.clone_into(&mut deployment.api_base);
    deployment.api_key = key.map(SecretString::from);
    deployment
}

#[rstest]
#[case::configured_base_keeps_its_key(
    "http://127.0.0.1:9/v1",
    Some("configured-key"),
    "http://127.0.0.1:9/v1/fim",
    Some("configured-key")
)]
#[case::server_base_takes_the_server_key("", None, "https://env.test/v1/fim", Some("global-key"))]
#[case::configured_base_without_a_key_gets_none(
    "http://127.0.0.1:9/v1/fim/",
    None,
    "http://127.0.0.1:9/v1/fim",
    None
)]
#[tokio::test]
async fn inception_fim_requests(
    #[case] base: &str,
    #[case] key: Option<&str>,
    #[case] endpoint: &str,
    #[case] sent_key: Option<&str>,
) {
    let request = CompletionRequest::parse(FIM_BODY.as_bytes()).expect("completion request");
    let hosts = inception_hosts(String::from("https://env.test/v1"));
    let built = executor()
        .text_transport(&inception_deployment(base, key), &request, false, &hosts)
        .await
        .expect("transport request");
    assert_eq!(built.api_base.as_deref(), Some(endpoint));
    assert_eq!(
        built.api_key.as_ref().map(ExposeSecret::expose_secret),
        sent_key
    );
    assert_eq!(
        built.optional_params.get("suffix"),
        Some(&Value::from("return 1"))
    );
    assert_eq!(
        built.optional_params.get("max_tokens"),
        Some(&Value::from(5_i64))
    );
}

// the inception text_transport call, with the server base INCEPTION_API_BASE sets
async fn inception_transport(
    deployment: &ChatDeployment,
    body: &str,
) -> Result<TextCompletionRequest, CompletionFailure> {
    let request = CompletionRequest::parse(body.as_bytes()).expect("completion request");
    let hosts = inception_hosts(String::from("https://env.test/v1"));
    executor()
        .text_transport(deployment, &request, false, &hosts)
        .await
}

// text_completion leaves a null suffix out of the params it hands main.py
#[tokio::test]
async fn a_null_suffix_stays_out_of_the_fim_request() {
    let body = r#"{"model":"hosted","prompt":"def f(","suffix":null}"#;
    let built = inception_transport(&inception_deployment("", None), body)
        .await
        .expect("transport request");
    assert!(!built.optional_params.contains_key("suffix"));
}

// get_optional_params refuses the text params InceptionTextCompletionConfig does not list, in its own argument order
#[tokio::test]
async fn inception_refuses_the_text_params_it_does_not_map() {
    let failure = inception_transport(&inception_deployment("", None), UNMAPPED_BODY)
        .await
        .err()
        .expect("unsupported params");
    assert_eq!(failure.status, 400);
    assert_eq!(failure.error_type.as_deref(), Some("None"));
    assert_eq!(failure.param, None);
    assert!(
        failure.message.starts_with(
            "litellm.UnsupportedParamsError: text-completion-inception does not support parameters: ['temperature', 'seed'], for model=mercury-coder."
        ),
        "{}",
        failure.message
    );
}

// drop_params, or additional_drop_params naming the refused params, leaves only the FIM options; a named FIM param is not sent either
#[rstest]
#[case::drop_params(Some(true), &[], Some(9))]
#[case::additional_drop_params(None, &["temperature", "seed"], Some(9))]
#[case::named_completion_limit(None, &["temperature", "seed", "max_completion_tokens"], Some(5))]
#[case::named_limits(None, &["temperature", "seed", "max_tokens", "max_completion_tokens"], None)]
#[tokio::test]
async fn dropped_params_leave_only_the_fim_options(
    #[case] drop_params: Option<bool>,
    #[case] named: &[&str],
    #[case] limit: Option<i64>,
) {
    let mut deployment = inception_deployment("", None);
    deployment.drop_policy = DeploymentDropPolicy {
        drop_params,
        additional_drop_params: named.iter().copied().map(String::from).collect(),
    };
    let built = inception_transport(&deployment, UNMAPPED_BODY)
        .await
        .expect("transport request");
    let mut expected = Map::new();
    if let Some(tokens) = limit {
        expected.insert(String::from("max_tokens"), Value::from(tokens));
    }
    assert_eq!(built.optional_params, expected);
}

const GUIDED_BODY: &str = r#"{"model":"hosted","prompt":"def f(","guided_json":{"type":"object"}}"#;

// text-completion-inception is not in openai_compatible_providers, so the guided param stays top-level and no extra_body is built
#[tokio::test]
async fn the_guided_params_stay_top_level_in_the_fim_request() {
    let built = inception_transport(&inception_deployment("", None), GUIDED_BODY)
        .await
        .expect("transport request");
    assert!(!built.optional_params.contains_key("extra_body"));
    assert!(built.optional_params.contains_key("guided_json"));
}

// completions.create(**data) has no guided_json keyword, so the call fails with the SDK's TypeError before any request
#[tokio::test]
async fn a_guided_param_fails_the_fim_call_as_the_sdk_keyword_error() {
    let executor = executor();
    let deployment = inception_deployment("http://127.0.0.1:9/v1", Some("configured-key"));
    let built = inception_transport(&deployment, GUIDED_BODY)
        .await
        .expect("transport request");
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("redactor");
    let mut logger = TracingCompletionLog;
    let failure = executor
        .send(CompletionSend {
            deployment: &deployment,
            request: built,
            streamed: false,
            redactor: &redactor,
            logger: &mut logger,
        })
        .await
        .err()
        .expect("unexpected keyword");
    assert_eq!(
        failure.message,
        "AsyncCompletions.create() got an unexpected keyword argument 'guided_json'"
    );
}

// text_completion takes token ids only for the openai, azure and codestral text providers
#[rstest]
#[case::tokens(r#"{"model":"hosted","prompt":[1,2]}"#)]
#[case::token_lists(r#"{"model":"hosted","prompt":[[1,2]]}"#)]
#[tokio::test]
async fn inception_refuses_token_prompts(#[case] body: &str) {
    let failure = inception_transport(&inception_deployment("", None), body)
        .await
        .err()
        .expect("token prompt");
    assert_eq!((failure.status, failure.error_type), (500, None));
}

// the key the inception branch resolved authorizes the call, though the deployment itself has none
#[tokio::test]
async fn the_resolved_inception_key_reaches_the_fim_endpoint() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let executor = executor();
    let deployment = inception_deployment("", None);
    let request = CompletionRequest::parse(FIM_BODY.as_bytes()).expect("completion request");
    let hosts = inception_hosts(format!("http://{address}/v1"));
    let built = executor
        .text_transport(&deployment, &request, false, &hosts)
        .await
        .expect("transport request");
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("redactor");
    let mut logger = TracingCompletionLog;
    let (answer, head) = tokio::join!(
        executor.send(CompletionSend {
            deployment: &deployment,
            request: built,
            streamed: false,
            redactor: &redactor,
            logger: &mut logger,
        }),
        serve_text_completion(listener)
    );
    assert!(matches!(answer, Ok(CompletionCallAnswer::Buffered(_))));
    assert!(head.starts_with("POST /v1/fim/completions "), "{head}");
    assert!(
        head.to_ascii_lowercase()
            .contains("authorization: bearer global-key"),
        "{head}"
    );
}
