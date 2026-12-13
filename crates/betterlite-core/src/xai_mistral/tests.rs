#![cfg(test)]
use rstest::rstest;
mod edges;
mod fim_prompts;
mod fim_transport;
mod stream_usage;
use super::fim::fim_target;
use super::native::hooks::{xai_connection, xai_session};
use super::native::native;
use super::oauth::xai_chat_target;
use super::resources::{read_resource, xai_batches, xai_event};
use super::*;
use betterlite_openai::mistral_embedding::MistralEmbeddingConfig;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::xai_realtime::normalizer::XaiRealtimeNormalizer;
use secrecy::ExposeSecret as _;

#[test]
fn fim_consumes_only_aliases_it_checks() {
    let settings = Settings {
        global_base: Some("global".to_owned()),
        fim_key: Some(SecretString::from("global-key")),
        chat_base: String::new(),
        chat_key: None,
    };
    let mut options: Object =
        serde_json::from_str(r#"{"api_base":"first","base_url":"second"}"#).unwrap();
    let explicit = SecretString::from("explicit-key");
    let (base, key) = fim_target(Some("explicit"), Some(&explicit), &mut options, &settings);
    assert_eq!(base, "explicit");
    assert_eq!(key.unwrap().expose_secret(), "explicit-key");
    assert_eq!(options.len(), 2);
    let mut next = || {
        let (url, token) = fim_target(None, None, &mut options, &settings);
        assert_eq!(token.unwrap().expose_secret(), "global-key");
        (url, options.len())
    };
    assert_eq!(next(), ("first".to_owned(), 1));
    assert_eq!(next(), ("second".to_owned(), 0));
    assert_eq!(next(), ("global".to_owned(), 0));
    let (url, key_default) = fim_target(None, None, &mut options, &Settings::default());
    assert_eq!(url, "https://codestral.mistral.ai/v1/fim/completions");
    assert!(key_default.is_none());
}

#[test]
fn effort_uses_the_mistral_entry() {
    let catalog = ModelCostMap::parse(br#"{"mistral/m":{"reasoning_effort_levels":["high"]},"m":{"reasoning_effort_levels":["low"]}}"#).unwrap();
    let selector = Efforts(Some(&catalog));
    assert_eq!(
        selector.accepted_effort("m", "medium").as_deref(),
        Some("high")
    );
    assert_eq!(selector.accepted_effort("unknown", "medium"), None);
    assert_eq!(selector.accepted_effort("m", "unknown"), None);
}

#[test]
fn encoding_only_including_null() {
    let mut target = Object::new();
    let request: Object =
        serde_json::from_str(r#"{"user":"a","encoding_format":"float","dimensions":2}"#).unwrap();
    assert_eq!(
        serde_json::to_string(&MistralEmbeddingConfig::default()).unwrap(),
        "{}"
    );
    MistralEmbeddingConfig::map_openai_params(&request, &mut target);
    assert_eq!(
        serde_json::to_string(&target).unwrap(),
        r#"{"encoding_format":"float"}"#
    );
    let null = serde_json::from_str(r#"{"encoding_format":null}"#).unwrap();
    MistralEmbeddingConfig::map_openai_params(&null, &mut target);
    MistralEmbeddingConfig::map_openai_params(&Object::new(), &mut target);
    assert_eq!(
        serde_json::to_string(&target).unwrap(),
        r#"{"encoding_format":null}"#
    );
}

use crate::dispatch::tests::support::{RecordingLog, Trace, context, deployment};
use crate::dispatch::{Dispatch, NoRules};
use betterlite_openai::chat::deployment::Provider;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

#[rstest]
#[case::mistral("mistral")]
#[case::codestral("codestral")]
#[case::xai("xai")]
fn shared_adapter_keeps_the_qualified_model(#[case] slug: &str) {
    let mut target = deployment("id", Duration::from_secs(8));
    target.litellm_model = format!("{slug}/org/m");
    target.provider = Provider::Unsupported {
        model: target.litellm_model.clone(),
    };
    let dispatch = Dispatch::new(
        vec![target],
        Arc::new(NoRules),
        Arc::new(RecordingLog::new(Trace::default())),
    );
    let call = dispatch
        .bounded_deployment("id", "call", &context(None, UNIX_EPOCH))
        .unwrap();
    let Provider::Unsupported { model } = call.provider else {
        panic!("expected a custom deployment")
    };
    assert_eq!(model, format!("{slug}/{slug}/org/m"));
    assert_eq!(call.litellm_model, format!("{slug}/org/m"));
}

use crate::api::responses_create::deps::{ConfigRequest, CreateConfigFactory as _};
use crate::api::responses_create_http::config::{CreateConfig, CreateParams, Headers};
use crate::api::responses_parameters::provider::ResponsesParamProvider as _;
use crate::api::responses_provider_selection::provider_config::ConfigLookup as _;
use crate::api::responses_routes::configs::{ResponsesConfigs, ResponsesProviderConfig};
use crate::api::subscription_dispatch::SubscriptionRuntime;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::api::batch_records::WireDecodeLimits;
use std::collections::BTreeMap;

fn proxied_client() -> ProxiedClient {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    ProxiedClient::outbound(&Arc::new(policy)).unwrap()
}

fn xai_responses_fixture() -> (BTreeMap<String, String>, Config, ProxiedClient) {
    let env = BTreeMap::from([
        ("XAI_API_KEY".to_owned(), "key".to_owned()),
        (
            "XAI_API_BASE".to_owned(),
            "https://example.test/grok/".to_owned(),
        ),
    ]);
    let config: Config = ConfigLoader {
        lookup: env.clone(),
    }
    .load("{}")
    .unwrap();
    (env, config, proxied_client())
}

fn responses_provider<'env>(
    lookup: &ResponsesConfigs<'env>,
    model: &str,
    provider: &str,
) -> ResponsesProviderConfig<'env> {
    lookup
        .create_config(&ConfigRequest {
            model,
            provider,
            api_base: None,
            model_info: &JsonValue::Null,
        })
        .unwrap()
}

#[tokio::test]
async fn native_responses_use_xai_settings() {
    let (env, config, client) = xai_responses_fixture();
    let runtime = SubscriptionRuntime::new(&config, &client);
    let lookup = ResponsesConfigs {
        environment: &env,
        subscription: &runtime,
        copilot_native: false,
        normalize: Ok,
    };
    assert!(
        !lookup
            .responses_api_config("grok", "xai", None)
            .unwrap()
            .encrypted_agent_messages
    );
    assert!(
        lookup
            .responses_api_config("gpt", "openai", None)
            .unwrap()
            .encrypted_agent_messages
    );
    assert!(
        lookup
            .responses_api_config("none", "unknown", None)
            .is_none()
    );
    let xai = responses_provider(&lookup, "grok", "xai");
    let openai = responses_provider(&lookup, "gpt", "openai");
    assert_eq!(xai.name(), "xai");
    assert_eq!(openai.name(), "openai");
    let ordinary = openai
        .validate_environment(Headers::new(), "gpt", &CreateParams::default())
        .await
        .unwrap();
    assert_eq!(
        ordinary.get("Authorization").map(String::as_str),
        Some("Bearer None")
    );
    assert_eq!(reported_cost(&openai), None);
    assert_eq!(reported_cost(&xai).as_deref(), Some("1.25"));
}

#[tokio::test]
async fn native_responses_use_the_xai_base_and_key() {
    let (env, config, client) = xai_responses_fixture();
    let runtime = SubscriptionRuntime::new(&config, &client);
    let lookup = ResponsesConfigs {
        environment: &env,
        subscription: &runtime,
        copilot_native: false,
        normalize: Ok,
    };
    let provider = responses_provider(&lookup, "grok", "xai");
    let params = CreateParams::default();
    assert_eq!(
        provider.complete_url(&params).await.unwrap(),
        "https://example.test/grok/responses"
    );
    let headers = provider
        .validate_environment(Headers::new(), "grok", &params)
        .await
        .unwrap();
    assert_eq!(
        headers.get("Authorization").map(String::as_str),
        Some("Bearer key")
    );
    let explicit = CreateParams {
        api_key: Some(SecretString::from("direct")),
        api_base: None,
        ssl_verify: None,
        extra: IndexMap::new(),
    };
    let selected = provider
        .validate_environment(Headers::new(), "grok", &explicit)
        .await
        .unwrap();
    assert_eq!(
        selected.get("Authorization").map(String::as_str),
        Some("Bearer direct")
    );
}

#[tokio::test]
async fn xai_responses_require_an_api_key() {
    let env = BTreeMap::<String, String>::new();
    let config = ConfigLoader {
        lookup: env.clone(),
    }
    .load("{}")
    .unwrap();
    let client = proxied_client();
    let runtime = SubscriptionRuntime::new(&config, &client);
    let lookup = ResponsesConfigs {
        environment: &env,
        subscription: &runtime,
        copilot_native: false,
        normalize: Ok,
    };
    let provider = responses_provider(&lookup, "grok", "xai");
    let failure = provider
        .validate_environment(Headers::new(), "grok", &CreateParams::default())
        .await
        .unwrap_err();
    assert!(failure.to_string().contains("XAI API key is required"));
}

#[test]
fn xai_responses_map_search_tools() {
    let (env, config, client) = xai_responses_fixture();
    let runtime = SubscriptionRuntime::new(&config, &client);
    let lookup = ResponsesConfigs {
        environment: &env,
        subscription: &runtime,
        copilot_native: false,
        normalize: Ok,
    };
    let provider = responses_provider(&lookup, "grok", "xai");
    let input = serde_json::from_str(
        r#"{"metadata":{"x":"y"},"tools":[{"type":"web_search","search_context_size":"low"}]}"#,
    )
    .unwrap();
    let mapped = provider.map_params(&input, "grok", false).unwrap();
    assert_eq!(
        serde_json::to_string(&mapped).unwrap(),
        r#"{"tools":[{"type":"web_search"}]}"#
    );
}

fn gateway(slug: &str) -> Dispatch {
    let mut entry = deployment("id", Duration::from_secs(8));
    entry.litellm_model = format!("{slug}/up");
    Dispatch::new(
        vec![entry],
        Arc::new(NoRules),
        Arc::new(RecordingLog::new(Trace::default())),
    )
}

#[tokio::test]
async fn normalizes_one_connection_and_closes_at_the_cache_bound() {
    let dispatch = gateway("xai");
    let mut session = XaiRealtimeNormalizer::default();
    let ping = serde_json::from_str(r#"{"type":"ping"}"#).unwrap();
    assert_eq!(
        xai_event(&dispatch, "id", &mut session, ping)
            .await
            .unwrap(),
        None
    );
    for id in 0..4096_usize {
        let wire = format!(
            r#"{{"type":"response.content_part.added","item_id":"i{id}","part":{{"type":"text"}}}}"#
        );
        assert!(
            xai_event(
                &dispatch,
                "id",
                &mut session,
                serde_json::from_str(&wire).unwrap(),
            )
            .await
            .unwrap()
            .is_some()
        );
    }
    let overflow =
        r#"{"type":"response.content_part.added","item_id":"i4096","part":{"type":"text"}}"#;
    assert!(matches!(
        xai_event(
            &dispatch,
            "id",
            &mut session,
            serde_json::from_str(overflow).unwrap(),
        )
        .await,
        Err(NativeError::Close(1009))
    ));
    assert!(matches!(
        xai_event(&gateway("mistral"), "id", &mut session, Json::Null).await,
        Err(NativeError::Unsupported)
    ));
}

#[rstest]
#[case::models("xai", Read::Models, "/v1/v1/models")]
#[case::xai_file("xai", Read::File(FilesTarget::File("f")), "/v1/files/f")]
#[case::mistral_file("mistral", Read::File(FilesTarget::File("f")), "/v1/files/f")]
#[case::xai_files("xai", Read::File(FilesTarget::Collection), "/v1/files")]
#[case::mistral_files("mistral", Read::File(FilesTarget::Collection), "/v1/files")]
#[case::xai_batch("xai", Read::Batch("j"), "/v1/batches/j")]
#[case::mistral_batch("mistral", Read::Batch("j"), "/v1/batch/jobs/j")]
#[case::xai_list("xai", Read::List(Some("user_data")), "/v1/files")]
#[case::mistral_list("mistral", Read::List(Some("user_data")), "/v1/files?purpose=ocr")]
#[case::mistral_list_all("mistral", Read::List(None), "/v1/files")]
#[case::mistral_content(
    "mistral",
    Read::File(FilesTarget::Content("f")),
    "/v1/files/f/content"
)]
#[case::xai_content("xai", Read::File(FilesTarget::Content("f")), "/v1/files/f/content")]
#[tokio::test]
async fn native_file_batch_and_model_plans(
    #[case] slug: &str,
    #[case] read: Read<'static>,
    #[case] path: &str,
) {
    let client = proxied_client();
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("{}")
    .unwrap();
    let server = serve(
        reply("200 OK", &[("x-request-id", "fixed")], "bytes"),
        Duration::ZERO,
    )
    .unwrap();
    let mut entry = deployment("id", Duration::from_secs(8));
    entry.litellm_model = format!("{slug}/up");
    entry.api_base = format!("http://{}/v1", server.address);
    let dispatch = Dispatch::new(
        vec![entry],
        Arc::new(NoRules),
        Arc::new(RecordingLog::new(Trace::default())),
    );
    let response = read_resource(&dispatch, "id", read, &config, &client)
        .await
        .unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(response.body, b"bytes");
    assert_eq!(response.headers.get("x-request-id").unwrap(), "fixed");
    let sent = server.finish().unwrap();
    assert!(sent.head.contains("Bearer configured-key"));
    assert!(sent.line.starts_with(&format!("GET {path} ")));
    assert!(matches!(
        read_resource(&gateway("mistral"), "id", Read::Models, &config, &client).await,
        Err(NativeError::Unsupported)
    ));
}

#[tokio::test]
async fn native_transport_failures_stay_typed() {
    let client = proxied_client();
    let target = deployment("id", Duration::from_secs(8));
    let address = (String::from("not a url"), HeaderMap::new(), Vec::new());
    let Err(error) = send(&target, &client, address, Method::GET, RequestBody::Empty).await else {
        panic!("expected a URL failure")
    };
    assert!(matches!(error, NativeError::Url(_)));
    assert!(!error.to_string().is_empty());
}

use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_openai::text_completion_request::CompletionRequest;
use betterlite_prompts::factory::hub::{Hub, builtin_entries};
use std::sync::Mutex;

fn fim_prompts() -> PromptFactory {
    PromptFactory {
        cache: Mutex::new(builtin_entries()),
        hub: Hub::Unreachable,
    }
}

fn fim_server(status: &str, headers: &[(&str, &str)], wire: &str) -> (Serving, String) {
    let server = serve(reply(status, headers, wire), Duration::ZERO).unwrap();
    let url = format!("http://{}/fill", server.address);
    (server, url)
}

#[tokio::test]
async fn fim_sends_the_resolved_target_and_suffix() {
    let wire = r#"{"id":"cmpl-fixed","created":42,"choices":[{"index":0,"message":{"content":"hi"},"finish_reason":"stop"}]}"#;
    let (server, url) = fim_server("200 OK", &[("content-type", "application/json")], wire);
    let mut target = deployment("id", Duration::from_secs(8));
    target.api_base = url;
    let input=CompletionRequest::parse(br#"{"model":"fim","prompt":"before","suffix":"after","seed":84,"max_completion_tokens":23}"#).unwrap();
    let call = TextCompletionCallInput {
        deployment: target,
        request: &input,
    };
    let answer = fim(
        &call,
        "codestral-latest",
        proxied_client(),
        &fim_prompts(),
        &Settings::default(),
    )
    .await
    .unwrap()
    .buffered()
    .unwrap();
    let result = answer.response;
    assert_eq!(result.choices.first().unwrap().text.as_deref(), Some("hi"));
    let sent = server.finish().unwrap();
    assert!(sent.line.starts_with("POST /fill "));
    assert!(sent.head.contains("Bearer configured-key"));
    let body: Object = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(body.get("suffix").unwrap(), "after");
    assert_eq!(body.get("random_seed").unwrap(), 84_i64);
    assert_eq!(body.get("max_tokens").unwrap(), 23_i64);
    assert_eq!(body.get("model").unwrap(), "codestral-latest");
    assert!(
        body.get("prompt")
            .unwrap()
            .as_str()
            .unwrap()
            .contains("before")
    );
}

#[tokio::test]
async fn fim_stream_skips_non_records_and_keeps_delta() {
    let event = r#"data: {"id":"fixed","model":"codestral","choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":"stop"}]}"#;
    let wire = format!(": ping\n\n{event}\n\ndata: [DONE]\n\n");
    let (server, url) = fim_server("200 OK", &[("content-type", "text/event-stream")], &wire);
    let mut target = deployment("id", Duration::from_secs(8));
    target.api_base = url;
    let input =
        CompletionRequest::parse(br#"{"prompt":"before","stream":true,"suffix":"after"}"#).unwrap();
    let call = TextCompletionCallInput {
        deployment: target,
        request: &input,
    };
    let stream = fim(
        &call,
        "codestral",
        proxied_client(),
        &fim_prompts(),
        &Settings::default(),
    )
    .await
    .unwrap()
    .streamed()
    .unwrap();
    let chunks: Vec<_> = stream.body.try_collect().await.unwrap();
    assert_eq!(chunks.len(), 1);
    let text = serde_json::to_string(&chunks).unwrap();
    assert!(text.contains(r#""content":"hi""#));
    assert!(text.contains(r#""finish_reason":"stop""#));
    let sent = server.finish().unwrap();
    let body: Object = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(body.get("stream").unwrap(), true);
    assert_eq!(body.get("suffix").unwrap(), "after");
}

#[rstest]
#[case::bad_request(400_u16, "400 Bad Request")]
#[case::unauthorized(401, "401 Unauthorized")]
#[case::rate_limit(429, "429 Too Many Requests")]
#[tokio::test]
async fn fim_returns_native_status(#[case] status: u16, #[case] line: &str) {
    let input = CompletionRequest::parse(br#"{"prompt":"before"}"#).unwrap();
    let (server, url) = fim_server(line, &[], "provider failure");
    let mut target = deployment("id", Duration::from_secs(8));
    target.api_base = url;
    let call = TextCompletionCallInput {
        deployment: target,
        request: &input,
    };
    let Err(error) = fim(
        &call,
        "codestral",
        proxied_client(),
        &fim_prompts(),
        &Settings::default(),
    )
    .await
    else {
        panic!("expected a rejection")
    };
    assert_eq!(error.status, status);
    assert!(error.error_type.is_none());
    assert!(error.param.is_none());
    server.finish().unwrap();
}

#[tokio::test]
async fn dispatch_binds_batch_lifecycle_to_the_xai_deployment() {
    let client = proxied_client();
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("{}")
    .unwrap();
    let limits = WireDecodeLimits {
        max_json_bytes: 1024,
        max_items: 128,
        max_event_bytes: 64,
    };
    assert!(matches!(
        xai_batches(&gateway("mistral"), "id", &config, client.clone(), limits),
        Err(NativeError::Unsupported)
    ));
    let dispatch = gateway("xai");
    let (service, context) = xai_batches(&dispatch, "id", &config, client, limits).unwrap();
    assert_eq!(context.timeout, Duration::from_secs(8));
    assert_eq!(context.api_base, Some("http://127.0.0.1:9/v1"));
    assert_eq!(service.limits, limits);
}

use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_openai::response_events::{RawResponse, ReplyBody};
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use indexmap::IndexMap;
use std::fs;
use tempfile::NamedTempFile;
use tracing::subscriber::with_default;

fn reported_cost<C>(provider: &C) -> Option<String>
where
    C: CreateConfig,
{
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let env = PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision {
            content: false,
            key_info: false,
        },
        redactor: &redactor,
        log: &TracingSink,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now: Utc::now().fixed_offset(),
    };
    let init=serde_json::from_str(r#"{"model":"grok","call_type":"responses","start_time":"2026-01-01T00:00:00+00:00","litellm_call_id":"call-1","function_id":"fn-1","litellm_trace_id":"trace-1"}"#).unwrap();
    let setup = CorrelationSetup {
        context: &mut CorrelationContext::default(),
        settings: CorrelationSettings::default(),
    };
    let mut state =
        LoggingState::new(init, setup, &redactor, String::new, Duration::default).unwrap();
    let raw = RawResponse {
        status: 200,
        headers: &IndexMap::new(),
        text: r#"{"id":"resp-1","created_at":7,"output":[],"usage":{"input_tokens":1,"output_tokens":2,"total_tokens":3,"cost_in_usd_ticks":12500000000}}"#,
    };
    let answer = provider.transform_response(&raw, &mut state, &env).unwrap();
    let ReplyBody::Typed(result) = answer.response else {
        panic!("expected typed Responses usage")
    };
    result.usage?.cost.map(|cost| cost.normalize().to_string())
}

#[test]
fn fim_logs_counts_without_the_prompt_or_key() {
    let output = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(Arc::new(output.reopen().unwrap()))
        .finish();
    with_default(subscriber, || {
        let mut logger = FimLog;
        logger.pre_call(PreCall {
            input: "secret-prompt",
            api_key: Some(&SecretString::from("secret-key")),
            body: &Object::new(),
            headers: &Headers::new(),
            api_base: "https://example.test",
            acompletion: true,
        });
        logger.post_call(PostCall {
            input: &[],
            api_key: "secret-key",
            original_response: "secret-result",
            request_data: &serde_json::from_str("{}").unwrap(),
        });
        logger.stream_post_call(StreamPostCall {
            input: &[],
            api_key: "secret-key",
            original_response: "lines",
            request_data: "secret-prompt",
        });
    });
    let text = fs::read_to_string(output.path()).unwrap();
    assert!(text.contains("Codestral prompt"), "{text}");
    assert!(text.contains("Codestral reply"), "{text}");
    assert!(text.contains("Codestral stream"), "{text}");
    assert!(text.contains("bytes=13"), "{text}");
    assert!(text.contains("messages=0"), "{text}");
    assert!(!text.contains("secret"));
}

#[test]
fn fim_keeps_rejecting_unknown_completion_fields() {
    let error = CompletionRequest::parse(br#"{"prompt":"x","unexpected":true}"#).unwrap_err();
    assert!(error.to_string().contains("unexpected"));
    let request =
        CompletionRequest::parse(br#"{"prompt":"x","api_version":"test","suffix":"end"}"#).unwrap();
    assert_eq!(request.passthrough.get("suffix").unwrap(), "end");
}

use super::native::{Action, Reply, Runtime};
use betterlite_openai::mistral_files::transformation::FileUploadRequest;
use betterlite_prompts::media_metadata::{FileBody, FileData};

enum Fixture {
    Upload,
    Create,
    Other(Action<'static>),
}
const JOB: &str =
    r#"{"id":"j","created_at":1,"endpoint":"/v1/chat/completions","status":"QUEUED"}"#;
const ITEM: &str = r#"{"id":"f"}"#;
const LIST: &str = r#"{"data":[{"id":"f"}]}"#;
#[rstest]
#[case::xai_upload("xai", Fixture::Upload, "POST /v1/files ", ITEM)]
#[case::mistral_upload("mistral", Fixture::Upload, "POST /v1/files ", ITEM)]
#[case::create("mistral", Fixture::Create, "POST /v1/batch/jobs ", JOB)]
#[case::retrieve(
    "mistral",
    Fixture::Other(Action::Retrieve("j")),
    "GET /v1/batch/jobs/j ",
    JOB
)]
#[case::xai_delete(
    "xai",
    Fixture::Other(Action::Delete("f")),
    "DELETE /v1/files/f ",
    ITEM
)]
#[case::mistral_delete(
    "mistral",
    Fixture::Other(Action::Delete("f")),
    "DELETE /v1/files/f ",
    ITEM
)]
#[case::mistral_list(
    "mistral",
    Fixture::Other(Action::Read(FilesTarget::Collection)),
    "GET /v1/files ",
    LIST
)]
#[case::xai_list(
    "xai",
    Fixture::Other(Action::Read(FilesTarget::Collection)),
    "GET /v1/files ",
    LIST
)]
#[case::mistral_purpose(
    "mistral",
    Fixture::Other(Action::List(Some("user_data"))),
    "GET /v1/files?purpose=ocr ",
    LIST
)]
#[case::xai_purpose(
    "xai",
    Fixture::Other(Action::List(Some("user_data"))),
    "GET /v1/files ",
    LIST
)]
#[case::content(
    "xai",
    Fixture::Other(Action::Read(FilesTarget::Content("f"))),
    "GET /v1/files/f/content ",
    "binary"
)]
#[case::file(
    "mistral",
    Fixture::Other(Action::Read(FilesTarget::File("f"))),
    "GET /v1/files/f ",
    ITEM
)]
#[tokio::test]
async fn native_writes_and_typed_replies(
    #[case] provider: &str,
    #[case] fixture: Fixture,
    #[case] path: &str,
    #[case] wire: &str,
) {
    let client = proxied_client();
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("{}")
    .unwrap();
    let runtime = Runtime {
        client: &client,
        config: &config,
        limits: WireDecodeLimits {
            max_json_bytes: 1024,
            max_items: 128,
            max_event_bytes: 64,
        },
    };
    let file = FileUploadRequest {
        file: FileData::Direct(FileBody::Bytes(b"content".to_vec())),
        purpose: Some("user_data".to_owned()),
    };
    let create =
        serde_json::from_str(r#"{"input_file_id":"f","endpoint":"/v1/chat/completions"}"#).unwrap();
    let action = match fixture {
        Fixture::Upload => Action::Upload(&file),
        Fixture::Create => Action::Create(&create),
        Fixture::Other(other) => other,
    };
    let server = serve(reply("200 OK", &[("x-id", "fixed")], wire), Duration::ZERO).unwrap();
    let mut target = deployment("id", Duration::from_secs(8));
    target.litellm_model = format!("{provider}/up");
    target.api_base = format!("http://{}/v1", server.address);
    let dispatch = Dispatch::new(
        vec![target],
        Arc::new(NoRules),
        Arc::new(RecordingLog::new(Trace::default())),
    );
    let answer = native(&dispatch, "id", action, &runtime).await.unwrap();
    assert_eq!(answer.headers.get("x-id").unwrap(), "fixed");
    assert_eq!(answer.status, 200);
    match (action, answer.body) {
        (Action::Create(_) | Action::Retrieve(_), Reply::Batch(batch)) => {
            assert_eq!(batch.id, "j");
        }
        (Action::Upload(_) | Action::Read(FilesTarget::File(_)), Reply::File(record)) => {
            assert_eq!(record.id, "f");
        }
        (Action::Delete(_), Reply::Deleted(deleted)) => assert!(deleted.deleted),
        (Action::List(_) | Action::Read(FilesTarget::Collection), Reply::List(records)) => {
            assert_eq!(records.first().unwrap().id, "f");
        }
        (Action::Read(FilesTarget::Content(_)), Reply::Bytes(bytes)) => {
            assert_eq!(bytes, b"binary");
        }
        _ => panic!("wrong reply"),
    }
    let sent = server.finish().unwrap();
    assert!(sent.head.contains("Bearer configured-key"));
    assert!(sent.line.starts_with(path), "{}", sent.line);
    if matches!(action, Action::Upload(_)) {
        assert!(sent.head.contains("multipart/form-data"));
        assert!(sent.body.contains("content"));
        assert!(sent.body.contains(if provider == "xai" {
            "user_data"
        } else {
            "ocr"
        }));
    }
    if matches!(action, Action::Create(_)) {
        let body: Object = serde_json::from_str(&sent.body).unwrap();
        assert_eq!(body.get("model").unwrap(), "up");
        assert_eq!(
            body.get("input_files")
                .unwrap()
                .as_array()
                .unwrap()
                .first()
                .unwrap(),
            "f"
        );
    }
    assert!(matches!(
        native(&gateway("codestral"), "id", Action::Upload(&file), &runtime).await,
        Err(NativeError::Unsupported)
    ));
}

#[rstest]
#[case::cached("cached", "oauth.example")]
#[case::direct("direct", "explicit.test")]
#[tokio::test]
async fn oauth_selects_cached_tokens_only_without_a_key(#[case] key: &str, #[case] base: &str) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    fs::write(
        &path,
        br#"{"access_token":"cached","expires_at":4102444800}"#,
    )
    .unwrap();
    let env = BTreeMap::from([
        (
            "XAI_OAUTH_TOKEN_DIR".to_owned(),
            dir.path().display().to_string(),
        ),
        (
            "XAI_OAUTH_API_BASE".to_owned(),
            "https://oauth.example/v1".to_owned(),
        ),
    ]);
    let config=ConfigLoader{lookup:env.clone()}.load("model_list:\n  - model_name: alias\n    litellm_params:\n      model: xai/up\n      use_xai_oauth: true\n    model_info:\n      id: id\n").unwrap();
    let client = proxied_client();
    let mut entry = deployment("id", Duration::from_secs(8));
    entry.litellm_model = "xai/up".to_owned();
    entry.model_group = "alias".to_owned();
    entry.api_key = None;
    let dispatch = Dispatch::new(
        vec![entry],
        Arc::new(NoRules),
        Arc::new(RecordingLog::new(Trace::default())),
    );
    let target = xai_chat_target(&dispatch, "id", &config, &client)
        .await
        .unwrap();
    assert_eq!(
        target.endpoint.as_str(),
        "https://oauth.example/v1/chat/completions"
    );
    assert_eq!(target.api_key.unwrap().expose_secret(), "cached");
    let runtime = SubscriptionRuntime::new(&config, &client);
    let lookup = ResponsesConfigs {
        environment: &env,
        subscription: &runtime,
        copilot_native: false,
        normalize: Ok,
    };
    let provider = lookup
        .create_config(&ConfigRequest {
            model: "up",
            provider: "xai",
            api_base: None,
            model_info: &JsonValue::Null,
        })
        .unwrap();
    let mut params = CreateParams {
        api_base: Some("https://explicit.test/v1".to_owned()),
        api_key: None,
        ssl_verify: None,
        extra: IndexMap::new(),
    };
    params
        .extra
        .insert("use_xai_oauth".to_owned(), Json::Bool(true));
    if key == "direct" {
        params.api_key = Some(SecretString::from("direct"));
    }
    assert_eq!(
        provider.complete_url(&params).await.unwrap(),
        format!("https://{base}/v1/responses")
    );
    let headers = provider
        .validate_environment(Headers::new(), "up", &params)
        .await
        .unwrap();
    assert_eq!(headers.get("Authorization"), Some(&format!("Bearer {key}")));
}

#[tokio::test]
async fn oauth_keeps_a_configured_key_over_the_login() {
    let dir = tempfile::tempdir().unwrap();
    let env = BTreeMap::from([
        (
            "XAI_OAUTH_TOKEN_DIR".to_owned(),
            dir.path().display().to_string(),
        ),
        (
            "XAI_OAUTH_API_BASE".to_owned(),
            "https://oauth.example/v1".to_owned(),
        ),
    ]);
    let config=ConfigLoader{lookup:env}.load("model_list:\n  - model_name: alias\n    litellm_params:\n      model: xai/up\n      use_xai_oauth: true\n    model_info:\n      id: id\n").unwrap();
    let client = proxied_client();
    let mut entry = deployment("id", Duration::from_secs(8));
    entry.litellm_model = "xai/up".to_owned();
    entry.model_group = "alias".to_owned();
    let dispatch = Dispatch::new(
        vec![entry],
        Arc::new(NoRules),
        Arc::new(RecordingLog::new(Trace::default())),
    );
    let target = xai_chat_target(&dispatch, "id", &config, &client)
        .await
        .unwrap();
    assert_eq!(
        target.endpoint.as_str(),
        "http://127.0.0.1:9/v1/chat/completions"
    );
    assert_eq!(target.api_key.unwrap().expose_secret(), "configured-key");
}

use betterlite_config::tls::Verification;
use betterlite_logging::logging_pre_post::error::PrePostError;
use betterlite_openai::realtime::connect::RealtimeConnectSettings;
use betterlite_openai::realtime::logging::{RealtimeLogRecord, RealtimeLogger};

#[derive(Default)]
struct RealtimeLog {
    authorization: Option<String>,
    model: Option<String>,
}
impl RealtimeLogger for RealtimeLog {
    fn pre_call(&mut self, record: RealtimeLogRecord<'_>) -> Result<(), PrePostError> {
        self.authorization = record.headers.get("Authorization").cloned();
        self.model = record.query_params.get("model").cloned().flatten();
        Ok(())
    }
}

#[tokio::test]
async fn realtime_uses_the_deployment_and_patches_sessions() {
    let settings = RealtimeConnectSettings {
        api_base: None,
        api_key: None,
        model: "alias",
        query_params: None,
        beta_realtime: true,
        ssl_verification: &Verification::Enabled,
        max_message_size_bytes: 1024,
    };
    let dispatch = gateway("xai");
    let mut log = RealtimeLog::default();
    let plan = xai_connection(&dispatch, "id", &settings, &mut log).unwrap();
    assert_eq!(log.authorization.as_deref(), Some("Bearer configured-key"));
    assert_eq!(log.model.as_deref(), Some("up"));
    assert!(!plan.headers.contains_key("OpenAI-Beta"));
    assert!(plan.url.contains("127.0.0.1:9"));
    assert_eq!(plan.max_message_size_bytes, 1024);
    let session = serde_json::from_str(r#"{"turn_detection":{"type":"server_vad"}}"#).unwrap();
    let patched = xai_session(&dispatch, "id", session).await.unwrap();
    assert!(
        serde_json::to_string(&patched)
            .unwrap()
            .contains(r#""create_response":true"#)
    );
    let mistral = gateway("mistral");
    assert!(matches!(
        xai_session(&mistral, "id", Json::Null).await,
        Err(NativeError::Unsupported)
    ));
    assert!(matches!(
        xai_connection(&mistral, "id", &settings, &mut log),
        Err(NativeError::Unsupported)
    ));
}

#[test]
fn fim_preserves_unused_request_aliases() {
    let request = CompletionRequest::parse(
        br#"{"prompt":"p","api_base":"a","base_url":"b","suffix":"end","metadata":{"id":2}}"#,
    )
    .unwrap();
    let mut params = options(&request).unwrap();
    assert_eq!(params.len(), 3);
    assert_eq!(params.get("suffix").unwrap(), "end");
    let (url, _) = fim_target(None, None, &mut params, &Settings::default());
    assert_eq!(url, "a");
    assert_eq!(params.get("base_url").unwrap(), "b");
}
