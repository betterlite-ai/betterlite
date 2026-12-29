use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::agent_host_settings::Settings;
use betterlite_config::sections::drop_params::DeploymentDropPolicy;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use rstest::rstest;
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Map, Value};
use tokio::net::TcpListener;

use super::super::catalog::{CompletionRoute, route_for};
use super::super::failure::{CompletionFailure, PreparationError};
use super::super::http::headers::HeaderSecret;
use super::super::log::TracingCompletionLog;
use super::super::{CompletionCallAnswer, CompletionExecutor, CompletionSend, TRANSFORMS};
use super::{catalog, completion, executor, serve_text_completion, unsupported};
use crate::chat::deployment::{ChatDeployment, OpenAiDefaults};
use crate::text_completion_request::CompletionRequest;
use crate::text_completion_transport::call::TextCompletionRequest;
use crate::text_completion_transport::error::TransformError;
use crate::text_completion_transport::sdk::missing_api_key;
use betterlite_models::params::ParameterError;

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
    CompletionRoute::Chat { model: String::from("llama-3.1-8b-instant") }
)]
#[case::perplexity_stays_on_chat(
    "perplexity/sonar",
    CompletionRoute::Chat { model: String::from("sonar") }
)]
#[case::nvidia_stays_on_chat(
    "nvidia_nim/nvidia/nemotron-4-340b-instruct",
    CompletionRoute::Chat { model: String::from("nvidia/nemotron-4-340b-instruct") }
)]
#[case::cloudflare_stays_on_chat(
    "cloudflare/@cf/meta/llama-3.1-8b-instruct",
    CompletionRoute::Chat { model: String::from("@cf/meta/llama-3.1-8b-instruct") }
)]
fn hosted_text_routes(#[case] model: &str, #[case] expected: CompletionRoute) {
    let deployment = unsupported(model);
    let mut models = catalog();
    assert_eq!(route_for(&deployment, &models), expected);
    models.text_models.insert(model.to_owned());
    assert_eq!(route_for(&deployment, &models), expected);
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
    let transform = TRANSFORMS.selected(executor.route(&deployment).text_provider());
    transform(
        built.model.as_deref().expect("model"),
        built.messages.as_deref().expect("messages"),
        built.optional_params,
    )
}

#[rstest]
#[case::declared_text_options(
    "text-completion-openai/instruct",
    r#"{"prompt":"hello","best_of":2,"echo":true}"#,
    Ok(r#"{"model":"instruct","prompt":"hello","extra_body":{"best_of":2,"echo":true}}"#)
)]
#[case::fireworks_context_length(
    FIREWORKS_MODEL,
    r#"{"prompt":"hello","context_length_exceeded_behavior":"truncate"}"#,
    Ok(r#"{"model":"accounts/fireworks/models/llama-v3p1-8b-instruct","prompt":"hello","extra_body":{"context_length_exceeded_behavior":"truncate"}}"#)
)]
#[case::fireworks_top_k(
    FIREWORKS_MODEL,
    r#"{"prompt":"hello","top_k":3}"#,
    Ok(r#"{"model":"accounts/fireworks/models/llama-v3p1-8b-instruct","prompt":"hello","extra_body":{"top_k":3}}"#)
)]
#[case::fireworks_safe_tokenization(
    FIREWORKS_MODEL,
    r#"{"prompt":"hello","safe_tokenization":false}"#,
    Ok(r#"{"model":"accounts/fireworks/models/llama-v3p1-8b-instruct","prompt":"hello","extra_body":{"safe_tokenization":false}}"#)
)]
#[case::together_prompt(
    TOGETHER_MODEL,
    r#"{"model":"hosted","prompt":"hello"}"#,
    Ok(r#"{"model":"meta-llama/Llama-3.3-70B-Instruct-Turbo","prompt":"hello"}"#)
)]
#[case::together_singleton(
    TOGETHER_MODEL,
    r#"{"model":"hosted","prompt":["hello"],"max_tokens":8}"#,
    Ok(r#"{"model":"meta-llama/Llama-3.3-70B-Instruct-Turbo","prompt":"hello","max_tokens":8}"#)
)]
#[case::together_multiple(
    TOGETHER_MODEL,
    r#"{"model":"hosted","prompt":["first","second"]}"#,
    Err("TogetherAI does not support multiple prompts.")
)]
#[case::together_token_lists(
    TOGETHER_MODEL,
    r#"{"model":"hosted","prompt":[[1,2],[3]]}"#,
    Err("TogetherAI does not support integers as input")
)]
#[case::together_token_ids(
    TOGETHER_MODEL,
    r#"{"model":"hosted","prompt":[1,2]}"#,
    Err("TogetherAI does not support integers as input")
)]
#[case::together_keeps_guided_json(
    TOGETHER_MODEL,
    r#"{"model":"hosted","prompt":"hello","guided_json":{"type":"object"}}"#,
    Ok(r#"{"model":"meta-llama/Llama-3.3-70B-Instruct-Turbo","prompt":"hello","extra_body":{"guided_json":{"type":"object"}}}"#)
)]
#[case::together_drops_a_null_guided_param(
    TOGETHER_MODEL,
    r#"{"model":"hosted","prompt":"hello","guided_choice":null}"#,
    Ok(r#"{"model":"meta-llama/Llama-3.3-70B-Instruct-Turbo","prompt":"hello"}"#)
)]
#[case::fireworks_translates_guided_json(
    FIREWORKS_MODEL,
    r#"{"model":"hosted","prompt":"hello","guided_json":{"type":"object"}}"#,
    Ok(r#"{"model":"accounts/fireworks/models/llama-v3p1-8b-instruct","prompt":"hello","extra_body":{"response_format":{"type":"json_schema","json_schema":{"name":"response","schema":{"type":"object"}}}}}"#)
)]
#[tokio::test]
async fn hosted_text_bodies(
    #[case] model: &str,
    #[case] body: &str,
    #[case] expected: Result<&str, &str>,
) {
    let result = hosted_body(model, body).await;
    match expected {
        Ok(json) => {
            let expected_body: Value = serde_json::from_str(json).expect("expected body");
            assert_eq!(Value::Object(result.expect("provider body")), expected_body);
        }
        Err(message) => {
            let refused = result.expect_err("unsupported prompt");
            assert!(matches!(refused, TransformError::Together(_)));
            assert_eq!(refused.to_string(), message);
        }
    }
}

async fn refused_call(
    executor: &CompletionExecutor,
    deployment: &ChatDeployment,
    request: TextCompletionRequest,
) -> CompletionFailure {
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("redactor");
    let mut logger = TracingCompletionLog;
    executor
        .send(CompletionSend {
            deployment,
            request,
            streamed: false,
            redactor: &redactor,
            logger: &mut logger,
        })
        .await
        .err()
        .expect("the call must fail before sending")
}

#[tokio::test]
async fn together_refuses_token_prompts() {
    let executor = executor();
    let deployment = unsupported(TOGETHER_MODEL);
    let request = completion("[1,2]");
    let built = executor
        .text_transport(&deployment, &request, false, &Settings::default())
        .await
        .expect("transport request");
    let refused = refused_call(&executor, &deployment, built).await;
    assert_eq!(
        refused.message,
        "TogetherAI does not support integers as input"
    );
}

#[rstest]
#[case::together(TOGETHER_MODEL, "https://api.together.ai/v1")]
#[case::fireworks(FIREWORKS_MODEL, "https://api.fireworks.ai/inference/v1")]
#[tokio::test]
async fn hosted_text_never_inherits_openai_credentials(#[case] model: &str, #[case] base: &str) {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let config = loader
        .load(&format!(
            "model_list:\n  - model_name: hosted\n    litellm_params: {{model: {model}}}\n"
        ))
        .expect("hosted config");
    let defaults = OpenAiDefaults {
        request_timeout: None,
        api_bases: vec![String::from("https://openai.example/v1")],
        api_keys: vec![SecretString::from("openai-only")],
        organization: Some(String::from("openai-org")),
        global_drop_params: false,
    };
    let listed = config.model_list.first().expect("deployment");
    let deployment = ChatDeployment::resolve(listed, &defaults).expect("hosted deployment");
    let executor = executor();
    let request = completion(r#""hello""#);
    let built = executor
        .text_transport(&deployment, &request, false, &Settings::default())
        .await
        .expect("transport request");
    assert_eq!(built.api_base.as_deref(), Some(base));
    assert!(built.api_key.is_none());
    assert!(built.organization.is_none());
    assert!(deployment.credential().is_none());
    let failure = refused_call(&executor, &deployment, built).await;
    assert_eq!(failure.message, missing_api_key().to_string());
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
    assert!(failure.message.contains("mercury-coder"));
    assert!(failure.message.contains("temperature"));
    assert!(failure.message.contains("seed"));
    assert!(!failure.message.contains("litellm."));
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
    let failure = refused_call(&executor, &deployment, built).await;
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

#[rstest]
#[case::openai("text-completion-openai/gpt-3.5-turbo-instruct")]
#[case::together(TOGETHER_MODEL)]
#[case::inception(INCEPTION_MODEL)]
#[case::fireworks(FIREWORKS_MODEL)]
#[tokio::test]
async fn complete_stream_options(#[case] model: &str, #[values(false, true)] drop_params: bool) {
    let options = r#"{"include_usage":true,"include_obfuscation":false,"custom":0}"#;
    let input =
        format!(r#"{{"prompt":"hello","stream_options":{options},"drop_params":{drop_params}}}"#);
    let request = if drop_params {
        serde_json::from_slice(input.as_bytes()).unwrap()
    } else {
        CompletionRequest::parse(input.as_bytes()).unwrap()
    };
    assert_eq!(
        request.stream_options.as_ref().unwrap().include_usage,
        Some(true)
    );
    let built = executor()
        .text_transport(&unsupported(model), &request, true, &Settings::default())
        .await
        .unwrap();
    let expected = serde_json::from_str::<Value>(options).unwrap();
    assert_eq!(built.optional_params.get("stream_options"), Some(&expected));
    assert_eq!(
        built.optional_params.get("stream"),
        Some(&Value::Bool(true))
    );
}

#[rstest]
#[case::call(false, Some(false), "true", None)]
#[case::global(true, Some(false), "false", None)]
#[case::deployment(false, Some(true), "null", None)]
#[case::override_default(false, Some(true), "false", Some(400))]
#[case::neither(false, None, "null", Some(400))]
#[tokio::test]
async fn drop_precedence(
    #[case] global: bool,
    #[case] default: Option<bool>,
    #[case] call: &str,
    #[case] status: Option<u16>,
) {
    let mut deployment = unsupported("text-completion-openai/gpt-3.5-turbo-instruct");
    deployment.global_drop_params = global;
    deployment.drop_policy.drop_params = default;
    let input = format!(
        r#"{{"prompt":"cat","max_completion_tokens":5,"drop_params":{call},"logprobs":3}}"#
    );
    let request = CompletionRequest::parse(input.as_bytes()).unwrap();
    let result = executor()
        .text_transport(&deployment, &request, false, &Settings::default())
        .await;
    if status.is_none() {
        let options = result.unwrap().optional_params;
        assert_eq!(options.len(), 1);
        assert_eq!(options.get("logprobs"), Some(&Value::from(3_i64)));
    } else {
        let failure = result.err().unwrap();
        assert_eq!(Some(failure.status), status);
        assert_eq!(failure.error_type.as_deref(), Some("None"));
        assert_eq!(failure.param, None);
        assert!(failure.message.contains("max_completion_tokens"));
    }
}

#[rstest]
#[case::zero(0)]
#[case::many(2)]
#[tokio::test]
async fn only_default_count_is_exempt(#[case] count: i64) {
    let input = format!(r#"{{"prompt":"cat","n":{count}}}"#);
    let failure = inception_transport(&inception_deployment("", None), &input)
        .await
        .err()
        .unwrap();
    assert_eq!(failure.status, 400);
    assert!(failure.message.contains(r#""n""#));
}

#[rstest]
#[case::inception(
    INCEPTION_MODEL,
    r#"{"max_tokens":5,"max_completion_tokens":5,"temperature":0}"#
)]
#[case::fireworks(
    FIREWORKS_MODEL,
    r#"{"max_tokens":5,"max_completion_tokens":5,"temperature":0}"#
)]
#[case::together(
    TOGETHER_MODEL,
    r#"{"max_tokens":3,"max_completion_tokens":5,"temperature":0}"#
)]
#[tokio::test]
async fn limits_and_allowed_parameters(#[case] model: &str, #[case] expected: &str) {
    let request = CompletionRequest::parse(
        br#"{"prompt":"cat","max_completion_tokens":5,"max_tokens":3,"temperature":0,"allowed_openai_params":["temperature","max_completion_tokens"],"drop_params":true}"#,
    ).unwrap();
    let built = executor()
        .text_transport(&unsupported(model), &request, false, &Settings::default())
        .await
        .unwrap();
    assert_eq!(
        built.optional_params,
        serde_json::from_str::<Map<String, Value>>(expected).unwrap()
    );
}

#[rstest]
#[case::openai("text-completion-openai/gpt-3.5-turbo-instruct")]
#[case::fireworks(FIREWORKS_MODEL)]
#[case::together(TOGETHER_MODEL)]
#[tokio::test]
async fn headers_and_body_options(#[case] model: &str) {
    let request = CompletionRequest::parse(
        br#"{"prompt":"cat","headers":{"x-demo":"base"},"extra_headers":{"X-Demo":"extra"},"provider_affinity_header":"x-session","session_id":"abc","extra_query":{"foo":"bar"},"additional_drop_params":["seed","extra_body.foo.hidden"],"seed":3,"extra_body":{"foo":{"hidden":3,"kept":4}}}"#,
    ).unwrap();
    let built = executor()
        .text_transport(&unsupported(model), &request, false, &Settings::default())
        .await
        .unwrap();
    let expected = r#"{"extra_headers":[["x-demo","base"],["X-Demo","extra"],["x-session","abc"]],"extra_body":{"session_id":"abc","extra_query":{"foo":"bar"},"foo":{"kept":4}}}"#;
    assert_eq!(
        built.optional_params,
        serde_json::from_str::<Map<String, Value>>(expected).unwrap()
    );
}

#[rstest]
#[case::maximum_count(256, 0, true)]
#[case::too_many(257, 0, false)]
#[case::maximum_bytes(1, 0xFFFD, true)]
#[case::too_many_bytes(1, 0xFFFE, false)]
#[tokio::test]
async fn merged_header_limits(#[case] count: usize, #[case] length: usize, #[case] accepted: bool) {
    let mut request = completion(r#""hello""#);
    request.extra_headers = Some(
        (0..count)
            .map(|id| {
                (
                    format!("x-{id}"),
                    HeaderSecret(SecretString::from("x".repeat(length))),
                )
            })
            .collect(),
    );
    let result = executor()
        .text_transport(
            &unsupported(TOGETHER_MODEL),
            &request,
            false,
            &Settings::default(),
        )
        .await;
    if accepted {
        let options = result.unwrap().optional_params;
        let pairs = options.get("extra_headers").unwrap().as_array().unwrap();
        assert_eq!(pairs.len(), count);
    } else {
        let Err(failure) = result else {
            panic!("oversized headers")
        };
        assert_eq!(failure.status, 400);
        assert_eq!(failure.error_type.as_deref(), Some("invalid_request_error"));
        assert_eq!(failure.param, None);
        assert!(failure.message.contains("extra_headers"));
    }
}

#[tokio::test]
async fn provider_header_order() {
    let request = CompletionRequest::parse(br#"{"prompt":"cat","headers":{"z":"base","Z":"case","a":"one"},"extra_headers":{"z":"extra","b":"two"},"provider_specific_header":[{"custom_llm_provider":"together_ai","extra_headers":{"z":"scoped"}},{"custom_llm_provider":"openai","extra_headers":{"a":"ignored"}}],"provider_affinity_header":"x-session","metadata":{"session_id":"abc"}}"#).unwrap();
    let built = executor()
        .text_transport(
            &unsupported(TOGETHER_MODEL),
            &request,
            false,
            &Settings::default(),
        )
        .await
        .unwrap();
    let pairs: Value = serde_json::from_str(
        r#"[["z","scoped"],["Z","case"],["a","one"],["b","two"],["x-session","abc"]]"#,
    )
    .unwrap();
    assert_eq!(built.optional_params.get("extra_headers"), Some(&pairs));
    assert_eq!(built.optional_params.len(), 1);
}

#[tokio::test]
async fn inception_query_and_headers() {
    let input = r#"{"prompt":"cat","headers":{"z":"base"},"extra_query":{"audit":1},"user":"u","n":1,"stream_options":null}"#;
    let built = inception_transport(&inception_deployment("", None), input)
        .await
        .unwrap();
    let expected =
        serde_json::from_str::<Map<String, Value>>(r#"{"extra_query":{"audit":1}}"#).unwrap();
    assert_eq!(built.optional_params, expected);
}

#[tokio::test]
async fn fireworks_promotes_aliases() {
    let request =
        CompletionRequest::parse(br#"{"prompt":"cat","tool_choice":"required"}"#).unwrap();
    let model = unsupported("fireworks_ai/firerouter/long-context");
    let built = executor()
        .text_transport(&model, &request, false, &Settings::default())
        .await
        .unwrap();
    assert_eq!(
        built.optional_params.get("tool_choice"),
        Some(&Value::from("any"))
    );
}

#[tokio::test]
async fn named_drop_before_validation() {
    let request = CompletionRequest::parse(br#"{"prompt":"cat","n":2,"stream":true,"max_tokens":3,"additional_drop_params":["n","stream"]}"#).unwrap();
    let deployment = inception_deployment("", None);
    let built = executor()
        .text_transport(&deployment, &request, true, &Settings::default())
        .await
        .unwrap();
    assert_eq!(built.optional_params.len(), 1);
    assert_eq!(
        built.optional_params.get("max_tokens"),
        Some(&Value::from(3_i64))
    );
}

#[tokio::test]
async fn transport_only_controls() {
    let request = CompletionRequest::parse(
        br#"{"model":"hosted","prompt":"cat","api_base":"https://unused.test","timeout":8,"max_tokens":3,"roles":{"user":"me"}}"#,
    )
    .unwrap();
    let built = executor()
        .text_transport(
            &unsupported(TOGETHER_MODEL),
            &request,
            false,
            &Settings::default(),
        )
        .await
        .unwrap();
    assert_eq!(built.optional_params.len(), 1);
    assert_eq!(
        built.optional_params.get("max_tokens"),
        Some(&Value::from(3_i64))
    );
}

#[test]
fn prepared_options_are_internal() {
    let result = CompletionRequest::parse(br#"{"prompt":"cat","prepared":{"model":"other"}}"#);
    assert!(result.unwrap_err().to_string().contains("prepared"));
}

#[tokio::test]
async fn prepared_options_are_final() {
    let request = completion(r#""hello""#);
    let options = Map::from_iter([("max_completion_tokens".to_owned(), Value::from(2_i64))]);
    let built = executor()
        .prepare_text(
            &unsupported("text-completion-openai/gpt-3.5-turbo-instruct"),
            &request,
            &Settings::default(),
            (true, Some(&options)),
        )
        .await
        .unwrap();
    assert_eq!(built.optional_params, options);
}

#[tokio::test]
async fn together_checks_before_mapping() {
    let request =
        CompletionRequest::parse(br#"{"prompt":"cat","context_management":{"edits":[]}}"#).unwrap();
    let result = executor()
        .text_transport(
            &unsupported(TOGETHER_MODEL),
            &request,
            false,
            &Settings::default(),
        )
        .await;
    let Err(failure) = result else {
        panic!("expected unsupported parameter")
    };
    assert_eq!(failure.status, 400);
    assert!(failure.message.contains("context_management"));
}

#[tokio::test]
async fn allowed_only_if_supplied() {
    let request = CompletionRequest::parse(
        br#"{"prompt":"cat","allowed_openai_params":["max_completion_tokens","tool_choice"],"tool_choice":"required"}"#,
    ).unwrap();
    let model = unsupported("fireworks_ai/firerouter/long-context");
    let built = executor()
        .text_transport(&model, &request, false, &Settings::default())
        .await
        .unwrap();
    assert_eq!(built.optional_params.len(), 1);
    assert_eq!(
        built.optional_params.get("tool_choice"),
        Some(&Value::from("any"))
    );
}

#[tokio::test]
async fn fireworks_reasoning_conflict_is_a_bad_request() {
    let request = CompletionRequest::parse(
        br#"{"prompt":"cat","thinking":{"type":"enabled","budget_tokens":1024},"reasoning_effort":"low"}"#,
    ).unwrap();
    let deployment = unsupported("fireworks_ai/firerouter/long-context");
    let error = executor()
        .text_transport(&deployment, &request, false, &Settings::default())
        .await
        .err()
        .expect("conflicting reasoning controls");
    assert_eq!(error.status, 400);
    assert_eq!(error.error_type, None);
    assert_eq!(error.param, None);
    assert!(error.message.contains("thinking"));
    assert!(error.message.contains("reasoning_effort"));
}

#[test]
fn request_debug_redacts_headers() {
    let request = CompletionRequest::parse(
        br#"{"prompt":"cat","headers":{"Authorization":"Bearer private-marker"},"extra_headers":{"api-key":"extra-marker"}}"#,
    ).unwrap();
    let again = request.clone();
    assert_eq!(request, again);
    let auth = request
        .headers
        .as_ref()
        .unwrap()
        .get("Authorization")
        .unwrap();
    let key = request
        .extra_headers
        .as_ref()
        .unwrap()
        .get("api-key")
        .unwrap();
    assert_ne!(auth, key);
    assert!(!format!("{:?}", request.headers).contains("marker"));
    let debug = format!("{request:?}");
    assert!(debug.contains("CompletionRequest"));
    assert!(!debug.contains("marker"), "{debug}");
    let wire = serde_json::to_value(&request).unwrap();
    assert_eq!(
        wire.pointer("/headers/Authorization")
            .and_then(Value::as_str),
        Some("Bearer private-marker")
    );
    assert_eq!(
        wire.pointer("/extra_headers/api-key")
            .and_then(Value::as_str),
        Some("extra-marker")
    );
}

#[rstest]
#[case::deployment(r#"{"prompt":"hello"}"#, Some(32))]
#[case::explicit(r#"{"prompt":"hello","max_tokens":7}"#, Some(7))]
#[case::removed(r#"{"prompt":"hello","additional_drop_params":["max_tokens"]}"#, None)]
#[tokio::test]
async fn deployment_options(#[case] options: &str, #[case] limit: Option<u32>) {
    let mut deployment = unsupported("text-completion-openai/instruct");
    deployment.request_params.max_tokens = Some(32);
    let request = CompletionRequest::parse(options.as_bytes()).unwrap();
    let built = executor()
        .text_transport(&deployment, &request, false, &Settings::default())
        .await
        .unwrap();
    assert_eq!(
        built.optional_params.get("max_tokens"),
        limit.map(Value::from).as_ref()
    );
}

#[rstest]
#[case::missing(None, "", false)]
#[case::configured(Some("openai/gpt-oss-20b"), "", true)]
#[case::caller(Some("other"), r#","base_model":"Qwen/Qwen3.6-Plus""#, true)]
#[case::info(None, r#","model_info":{"base_model":"openai/gpt-oss-20b"}"#, true)]
#[case::precedence(Some("openai/gpt-oss-20b"), r#","base_model":"other""#, false)]
#[tokio::test]
async fn base_model_support(#[case] hint: Option<&str>, #[case] extra: &str, #[case] valid: bool) {
    let mut deployment = unsupported("together_ai/other");
    deployment.base_model = hint.map(|name| Json::Text(name.to_owned()));
    let body = format!(r#"{{"prompt":"hello","reasoning_effort":"low"{extra}}}"#);
    let request = CompletionRequest::parse(body.as_bytes()).unwrap();
    let result = executor()
        .text_transport(&deployment, &request, false, &Settings::default())
        .await;
    if valid {
        let options = result.unwrap().optional_params;
        assert!(options.is_empty(), "{options:?}");
    } else {
        let error = result.err().unwrap();
        assert_eq!(error.status, 400);
        assert!(error.message.contains("reasoning_effort"));
    }
}

#[rstest]
#[case::entries(256, 1, true)]
#[case::over_count(257, 1, false)]
#[case::bytes(1, 0x0001_0000, true)]
#[case::over_bytes(1, 0x0001_0001, false)]
#[tokio::test]
async fn parameter_list_limits(
    #[values("allowed_openai_params", "additional_drop_params")] key: &str,
    #[case] count: usize,
    #[case] size: usize,
    #[case] accepted: bool,
) {
    let values = serde_json::to_string(&vec!["x".repeat(size); count]).unwrap();
    let body = format!(r#"{{"prompt":"hello","{key}":{values}}}"#);
    let result = async {
        let request =
            CompletionRequest::parse(body.as_bytes()).map_err(|error| error.to_string())?;
        executor()
            .text_transport(
                &unsupported(TOGETHER_MODEL),
                &request,
                false,
                &Settings::default(),
            )
            .await
            .map_err(|error| error.message)
    }
    .await;
    if accepted {
        assert!(result.unwrap().optional_params.is_empty());
    } else {
        assert!(result.err().unwrap().contains(key));
    }
}

#[rstest]
#[case::exact(16, true)]
#[case::over(17, false)]
#[tokio::test]
async fn nested_work_limit(#[case] paths: usize, #[case] accepted: bool) {
    let overhead = r#"{"extra_body":{"item":""}}"#.len();
    let extra = "x".repeat(0x0010_0000_usize.checked_sub(overhead).unwrap());
    let list: Vec<_> = (0..paths)
        .map(|id| format!("extra_body.field{id}"))
        .collect();
    let encoded = serde_json::to_string(&list).unwrap();
    let input = format!(
        r#"{{"prompt":"hi","extra_body":{{"item":"{extra}"}},"additional_drop_params":{encoded}}}"#
    );
    let request = CompletionRequest::parse(input.as_bytes()).unwrap();
    let result = executor()
        .text_transport(
            &unsupported(TOGETHER_MODEL),
            &request,
            false,
            &Settings::default(),
        )
        .await;
    if accepted {
        assert!(result.unwrap().optional_params.contains_key("extra_body"));
    } else {
        assert!(
            result
                .err()
                .unwrap()
                .message
                .contains("additional_drop_params")
        );
    }
}

#[tokio::test]
async fn forbidden_affinity_is_a_bad_request() {
    let request = CompletionRequest::parse(
        br#"{"prompt":"cat","provider_affinity_header":"Authorization","session_id":"abc"}"#,
    )
    .unwrap();
    let error = executor()
        .text_transport(
            &unsupported(TOGETHER_MODEL),
            &request,
            false,
            &Settings::default(),
        )
        .await
        .err()
        .unwrap();
    assert_eq!(error.status, 400);
    assert_eq!(error.error_type, None);
    assert_eq!(error.param, None);
    assert!(error.message.contains("provider_affinity_header"));
}

#[tokio::test]
async fn unsupported_source_retains_model_and_fields() {
    let request =
        CompletionRequest::parse(br#"{"prompt":"cat","max_completion_tokens":2}"#).unwrap();
    let result = executor()
        .prepare_text(
            &unsupported("text-completion-openai/instruct"),
            &request,
            &Settings::default(),
            (false, None),
        )
        .await;
    let Err(PreparationError::Unsupported(ParameterError::Unsupported { model, names })) = result
    else {
        panic!("missing structured unsupported parameter error");
    };
    assert_eq!(model, "instruct");
    assert_eq!(names, ["max_completion_tokens"]);
}
