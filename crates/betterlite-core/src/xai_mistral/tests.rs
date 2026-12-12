#![cfg(test)]
use super::fim::fim_target;
use super::*;
use betterlite_openai::mistral_embedding::MistralEmbeddingConfig;
use secrecy::ExposeSecret as _;

#[test]
fn fim_consumes_only_aliases_it_checks() {
    let settings = Settings {
        global_base: Some("global".to_owned()),
        fim_key: Some(SecretString::from("global-key")),
        ..Settings::default()
    };
    let mut options: Object =
        serde_json::from_str(r#"{"api_base":"first","base_url":"second"}"#).unwrap();
    let explicit = SecretString::from("explicit-key");
    let (base, key) = fim_target(Some("explicit"), Some(&explicit), &mut options, &settings);
    assert_eq!(base, "explicit");
    assert_eq!(key.unwrap().expose_secret(), "explicit-key");
    assert_eq!(options.len(), 2);
    for (expected, count) in [("first", 1_usize), ("second", 0), ("global", 0)] {
        let (url, token) = fim_target(None, None, &mut options, &settings);
        assert_eq!(url, expected);
        assert_eq!(token.unwrap().expose_secret(), "global-key");
        assert_eq!(options.len(), count);
    }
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

#[test]
fn shared_adapter_keeps_the_qualified_model() {
    for slug in ["mistral", "codestral", "xai"] {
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
}

use crate::api::responses_create::deps::{ConfigRequest, CreateConfigFactory as _};
use crate::api::responses_create_http::config::{CreateConfig, CreateParams, Headers};
use crate::api::responses_parameters::provider::ResponsesParamProvider as _;
use crate::api::responses_provider_selection::provider_config::ConfigLookup as _;
use crate::api::responses_routes::configs::ResponsesConfigs;
use crate::api::subscription_dispatch::SubscriptionRuntime;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::controls::json_value::JsonValue;
use std::collections::BTreeMap;

#[tokio::test]
async fn native_responses_use_xai_settings() {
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
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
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
    let provider = lookup
        .create_config(&ConfigRequest {
            model: "grok",
            provider: "xai",
            api_base: None,
            model_info: &JsonValue::Null,
        })
        .unwrap();
    assert_eq!(provider.name(), "xai");
    let other = lookup
        .create_config(&ConfigRequest {
            model: "gpt",
            provider: "openai",
            api_base: None,
            model_info: &JsonValue::Null,
        })
        .unwrap();
    assert_eq!(other.name(), "openai");
    let ordinary = other
        .validate_environment(Headers::new(), "gpt", &CreateParams::default())
        .await
        .unwrap();
    assert_eq!(ordinary.get("Authorization").unwrap(), "Bearer None");
    assert_eq!(reported_cost(&other), None);
    assert_eq!(reported_cost(&provider).as_deref(), Some("1.25"));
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
    let params = CreateParams::default();
    assert_eq!(
        provider.complete_url(&params).await.unwrap(),
        "https://example.test/grok/responses"
    );
    let headers = provider
        .validate_environment(Headers::new(), "grok", &params)
        .await
        .unwrap();
    assert_eq!(headers.get("Authorization").unwrap(), "Bearer key");
    let explicit = CreateParams {
        api_key: Some(SecretString::from("direct")),
        ..CreateParams::default()
    };
    let selected = provider
        .validate_environment(Headers::new(), "grok", &explicit)
        .await
        .unwrap();
    assert_eq!(selected.get("Authorization").unwrap(), "Bearer direct");
    let empty = BTreeMap::<String, String>::new();
    let no_key = ResponsesConfigs {
        environment: &empty,
        ..lookup
    };
    let missing = no_key
        .create_config(&ConfigRequest {
            model: "grok",
            provider: "xai",
            api_base: None,
            model_info: &JsonValue::Null,
        })
        .unwrap();
    let failure = missing
        .validate_environment(Headers::new(), "grok", &params)
        .await
        .unwrap_err();
    assert!(failure.to_string().contains("XAI API key is required"));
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

#[test]
fn normalizes_one_connection_and_closes_at_the_cache_bound() {
    let dispatch = gateway("xai");
    let mut session = XaiRealtimeNormalizer::default();
    let ping = serde_json::from_str(r#"{"type":"ping"}"#).unwrap();
    assert_eq!(dispatch.xai_event("id", &mut session, ping).unwrap(), None);
    for id in 0..=4096_usize {
        let wire = format!(
            r#"{{"type":"response.content_part.added","item_id":"i{id}","part":{{"type":"text"}}}}"#
        );
        let event = serde_json::from_str(&wire).unwrap();
        let reply = dispatch.xai_event("id", &mut session, event);
        if id == 4096 {
            assert!(matches!(reply, Err(NativeError::Close(1009))));
        } else {
            assert!(reply.unwrap().is_some());
        }
    }
    assert!(matches!(
        gateway("mistral").xai_event("id", &mut session, Json::Null),
        Err(NativeError::Unsupported)
    ));
}

#[tokio::test]
async fn native_file_batch_and_model_plans() {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("{}")
    .unwrap();
    for (slug, read, path) in [
        ("xai", Read::Models, "/v1/models"),
        ("xai", Read::File(FilesTarget::Collection), "/v1/files"),
        ("mistral", Read::File(FilesTarget::Collection), "/v1/files"),
        ("xai", Read::Batch("j"), "/v1/batches/j"),
        ("mistral", Read::Batch("j"), "/v1/batch/jobs/j"),
        (
            "mistral",
            Read::File(FilesTarget::Content("f")),
            "/v1/files/f/content",
        ),
        (
            "xai",
            Read::File(FilesTarget::Content("f")),
            "/v1/files/f/content",
        ),
    ] {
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
        let response = dispatch
            .read_resource("id", read, &config, &client)
            .await
            .unwrap();
        assert_eq!(response.body, b"bytes");
        assert_eq!(response.headers.get("x-request-id").unwrap(), "fixed");
        let sent = server.finish().unwrap();
        assert!(sent.head.contains("Bearer configured-key"));
        assert!(sent.line.starts_with(&format!("GET {path} ")));
    }
    assert!(matches!(
        gateway("mistral")
            .read_resource("id", Read::Models, &config, &client)
            .await,
        Err(NativeError::Unsupported)
    ));
}

use betterlite_http_fixture::{reply::reply, server::serve};
use betterlite_openai::text_completion_request::CompletionRequest;
use betterlite_prompts::factory::hub::{Hub, builtin_entries};
use std::sync::Mutex;

#[tokio::test]
async fn fim_sends_the_resolved_target_and_suffix() {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let wire = r#"{"id":"cmpl-fixed","created":42,"choices":[{"index":0,"message":{"content":"hi"},"finish_reason":"stop"}]}"#;
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], wire),
        Duration::ZERO,
    )
    .unwrap();
    let url = format!("http://{}/fill", server.address);
    let mut target = deployment("id", Duration::from_secs(8));
    target.api_base = url;
    let input=CompletionRequest::parse(br#"{"model":"fim","prompt":"before","suffix":"after","seed":84,"max_completion_tokens":23}"#).unwrap();
    let call = TextCompletionCallInput {
        deployment: target,
        request: &input,
    };
    let prompts = PromptFactory {
        cache: Mutex::new(builtin_entries()),
        hub: Hub::Unreachable,
    };
    let answer = fim(
        &call,
        "codestral-latest",
        client,
        &prompts,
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
async fn dispatch_reads_the_requested_native_resource() {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("{}")
    .unwrap();
    for slug in ["mistral", "xai"] {
        let server = serve(reply("200 OK", &[], r#"{"id":"f"}"#), Duration::ZERO).unwrap();
        let mut entry = deployment("id", Duration::from_secs(8));
        entry.litellm_model = format!("{slug}/up");
        entry.api_base = format!("http://{}/v1", server.address);
        let dispatch = Dispatch::new(
            vec![entry],
            Arc::new(NoRules),
            Arc::new(RecordingLog::new(Trace::default())),
        );
        let answer = dispatch
            .read_resource("id", Read::File(FilesTarget::File("f")), &config, &client)
            .await
            .unwrap();
        assert_eq!(answer.status, 200);
        assert_eq!(answer.body, br#"{"id":"f"}"#);
        let sent = server.finish().unwrap();
        assert!(sent.line.starts_with("GET /v1/files/f "));
        assert!(sent.head.contains("Bearer configured-key"));
    }
}

#[tokio::test]
async fn fim_stream_skips_non_records_and_keeps_delta() {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let event = r#"data: {"id":"fixed","model":"codestral","choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":"stop"}]}"#;
    let wire = format!(": ping\n\n{event}\n\ndata: [DONE]\n\n");
    let server = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], &wire),
        Duration::ZERO,
    )
    .unwrap();
    let mut target = deployment("id", Duration::from_secs(8));
    target.api_base = format!("http://{}/fill", server.address);
    let input =
        CompletionRequest::parse(br#"{"prompt":"before","stream":true,"suffix":"after"}"#).unwrap();
    let call = TextCompletionCallInput {
        deployment: target,
        request: &input,
    };
    let prompts = PromptFactory {
        cache: Mutex::new(builtin_entries()),
        hub: Hub::Unreachable,
    };
    let reply = fim(&call, "codestral", client, &prompts, &Settings::default())
        .await
        .unwrap()
        .streamed()
        .unwrap();
    let chunks: Vec<_> = reply.body.try_collect().await.unwrap();
    assert_eq!(chunks.len(), 1);
    let text = serde_json::to_string(&chunks).unwrap();
    assert!(text.contains(r#""content":"hi""#));
    assert!(text.contains(r#""finish_reason":"stop""#));
    let sent = server.finish().unwrap();
    let body: Object = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(body.get("stream").unwrap(), true);
    assert_eq!(body.get("suffix").unwrap(), "after");
}

#[tokio::test]
async fn fim_returns_native_status() {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let input = CompletionRequest::parse(br#"{"prompt":"before"}"#).unwrap();
    let prompts = PromptFactory {
        cache: Mutex::new(builtin_entries()),
        hub: Hub::Unreachable,
    };
    for (status, line) in [
        (400_u16, "400 Bad Request"),
        (401, "401 Unauthorized"),
        (429, "429 Too Many Requests"),
    ] {
        let server = serve(reply(line, &[], "provider failure"), Duration::ZERO).unwrap();
        let mut target = deployment("id", Duration::from_secs(8));
        target.api_base = format!("http://{}/fill", server.address);
        let call = TextCompletionCallInput {
            deployment: target,
            request: &input,
        };
        let Err(error) = fim(
            &call,
            "codestral",
            client.clone(),
            &prompts,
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
}

use betterlite_openai::api::batch_records::CreateBatchRequest;

#[tokio::test]
async fn dispatch_binds_batch_lifecycle_to_the_xai_deployment() {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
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
        gateway("mistral").xai_batches("id", &config, client.clone(), limits),
        Err(NativeError::Unsupported)
    ));
    let batch = r#"{"batch_id":"batch_a"}"#;
    let page = r#"{"batches":[{"batch_id":"batch_a"}]}"#;
    let content = r#"{"results":[{"batch_request_id":"b","batch_result":{"error":{"code":400,"message":"invalid"}}}]}"#;
    for (path, wire) in [
        ("POST /v1/batches ", batch),
        ("GET /v1/batches/batch_a ", batch),
        ("POST /v1/batches/batch_a:cancel ", batch),
        ("GET /v1/batches?limit=2 ", page),
        ("GET /v1/batches/batch_a/results?limit=1000 ", content),
    ] {
        let server = serve(
            reply("200 OK", &[("content-type", "application/json")], wire),
            Duration::ZERO,
        )
        .unwrap();
        let mut entry = deployment("id", Duration::from_secs(8));
        entry.litellm_model = "xai/up".to_owned();
        entry.api_base = format!("http://{}/v1", server.address);
        let dispatch = Dispatch::new(
            vec![entry],
            Arc::new(NoRules),
            Arc::new(RecordingLog::new(Trace::default())),
        );
        let (service, context) = dispatch
            .xai_batches("id", &config, client.clone(), limits)
            .unwrap();
        assert_eq!(context.timeout, Duration::from_secs(8));
        assert_eq!(service.limits, limits);
        match path {
            "POST /v1/batches " => {
                let request: CreateBatchRequest =
                    serde_json::from_str(r#"{"input_file_id":"file-1"}"#).unwrap();
                assert_eq!(
                    service.create_batch(&request, context).await.unwrap().id,
                    "batch_a"
                );
            }
            "GET /v1/batches/batch_a " => assert_eq!(
                service.retrieve_batch("batch_a", context).await.unwrap().id,
                "batch_a"
            ),
            "POST /v1/batches/batch_a:cancel " => assert_eq!(
                service.cancel_batch("batch_a", context).await.unwrap().id,
                "batch_a"
            ),
            "GET /v1/batches?limit=2 " => assert_eq!(
                service
                    .list_batches(context, None, Some(2))
                    .await
                    .unwrap()
                    .first_id
                    .as_deref(),
                Some("batch_a")
            ),
            _ => {
                let data = service
                    .batch_results_content("batch_a", context)
                    .await
                    .unwrap();
                assert!(String::from_utf8(data.body).unwrap().contains("invalid"));
            }
        }
        let sent = server.finish().unwrap();
        assert!(sent.head.contains("Bearer configured-key"));
        assert!(sent.line.starts_with(path), "{}", sent.line);
    }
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
use tempfile::NamedTempFile;

fn reported_cost<C: CreateConfig>(provider: &C) -> Option<String> {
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
    result
        .usage
        .unwrap()
        .cost
        .map(|cost| cost.normalize().to_string())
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
    tracing::subscriber::with_default(subscriber, || {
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
    let text = std::fs::read_to_string(output.path()).unwrap();
    for event in [
        "Codestral prompt",
        "Codestral reply",
        "Codestral stream",
        "bytes=13",
        "messages=0",
    ] {
        assert!(text.contains(event), "{text}");
    }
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

#[tokio::test]
async fn native_writes_and_typed_replies() {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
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
    let job = r#"{"id":"j","created_at":1,"endpoint":"/v1/chat/completions","status":"QUEUED"}"#;
    let item = r#"{"id":"f"}"#;
    let list = r#"{"data":[{"id":"f"}]}"#;
    for (provider, action, path, wire) in [
        ("xai", Action::Upload(&file), "POST /v1/files ", item),
        ("mistral", Action::Upload(&file), "POST /v1/files ", item),
        (
            "mistral",
            Action::Create(&create),
            "POST /v1/batch/jobs ",
            job,
        ),
        (
            "mistral",
            Action::Retrieve("j"),
            "GET /v1/batch/jobs/j ",
            job,
        ),
        ("xai", Action::Delete("f"), "DELETE /v1/files/f ", item),
        ("mistral", Action::Delete("f"), "DELETE /v1/files/f ", item),
        (
            "mistral",
            Action::Read(FilesTarget::Collection),
            "GET /v1/files ",
            list,
        ),
        (
            "xai",
            Action::Read(FilesTarget::Collection),
            "GET /v1/files ",
            list,
        ),
        (
            "xai",
            Action::Read(FilesTarget::Content("f")),
            "GET /v1/files/f/content ",
            "binary",
        ),
        (
            "mistral",
            Action::Read(FilesTarget::File("f")),
            "GET /v1/files/f ",
            item,
        ),
    ] {
        let server = serve(reply("200 OK", &[("x-id", "fixed")], wire), Duration::ZERO).unwrap();
        let mut target = deployment("id", Duration::from_secs(8));
        target.litellm_model = format!("{provider}/up");
        target.api_base = format!("http://{}/v1", server.address);
        let dispatch = Dispatch::new(
            vec![target],
            Arc::new(NoRules),
            Arc::new(RecordingLog::new(Trace::default())),
        );
        let answer = dispatch.native("id", action, &runtime).await.unwrap();
        assert_eq!(answer.headers.get("x-id").unwrap(), "fixed");
        assert_eq!(answer.status, 200);
        match (action, answer.body) {
            (Action::Create(_) | Action::Retrieve(_), Reply::Batch(batch)) => {
                assert_eq!(batch.id, "j")
            }
            (Action::Upload(_) | Action::Read(FilesTarget::File(_)), Reply::File(record)) => {
                assert_eq!(record.id, "f")
            }
            (Action::Delete(_), Reply::Deleted(deleted)) => assert!(deleted.deleted),
            (Action::Read(FilesTarget::Collection), Reply::List(records)) => {
                assert_eq!(records.first().unwrap().id, "f")
            }
            (Action::Read(FilesTarget::Content(_)), Reply::Bytes(bytes)) => {
                assert_eq!(bytes, b"binary")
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
        } else if matches!(action, Action::Create(_)) {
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
    }
    assert!(matches!(
        gateway("codestral")
            .native("id", Action::Upload(&file), &runtime)
            .await,
        Err(NativeError::Unsupported)
    ));
}

#[tokio::test]
async fn oauth_selects_cached_tokens_only_without_a_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    std::fs::write(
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
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let mut entry = deployment("id", Duration::from_secs(8));
    entry.litellm_model = "xai/up".to_owned();
    entry.model_group = "alias".to_owned();
    entry.api_key = None;
    let dispatch = Dispatch::new(
        vec![entry],
        Arc::new(NoRules),
        Arc::new(RecordingLog::new(Trace::default())),
    );
    let target = dispatch
        .xai_chat_target("id", &config, &client)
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
        ..CreateParams::default()
    };
    params
        .extra
        .insert("use_xai_oauth".to_owned(), Json::Bool(true));
    for (key, base) in [("cached", "oauth.example"), ("direct", "explicit.test")] {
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
        assert_eq!(
            headers.get("Authorization").unwrap(),
            &format!("Bearer {key}")
        );
    }
}

use betterlite_config::tls::Verification;
use betterlite_logging::logging_pre_post::error::PrePostError;
use betterlite_openai::realtime::connect::RealtimeConnectSettings;
use betterlite_openai::realtime::logging::{RealtimeLogRecord, RealtimeLogger};

struct RealtimeLog;
impl RealtimeLogger for RealtimeLog {
    fn pre_call(&mut self, record: RealtimeLogRecord<'_>) -> Result<(), PrePostError> {
        assert_eq!(
            record.headers.get("Authorization").unwrap(),
            "Bearer configured-key"
        );
        assert_eq!(
            record.query_params.get("model").unwrap().as_deref(),
            Some("up")
        );
        Ok(())
    }
}

#[test]
fn realtime_uses_the_deployment_and_patches_sessions() {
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
    let plan = dispatch
        .xai_connection("id", &settings, &mut RealtimeLog)
        .unwrap();
    assert!(!plan.headers.contains_key("OpenAI-Beta"));
    assert!(plan.url.contains("127.0.0.1:9"));
    assert_eq!(plan.max_message_size_bytes, 1024);
    let session = serde_json::from_str(r#"{"turn_detection":{"type":"server_vad"}}"#).unwrap();
    let patched = dispatch.xai_session("id", session).unwrap();
    assert!(
        serde_json::to_string(&patched)
            .unwrap()
            .contains(r#""create_response":true"#)
    );
    let mistral = gateway("mistral");
    assert!(matches!(
        mistral.xai_session("id", Json::Null),
        Err(NativeError::Unsupported)
    ));
    assert!(matches!(
        mistral.xai_connection("id", &settings, &mut RealtimeLog),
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

#[test]
fn fim_never_sends_deployment_secrets_to_an_untrusted_alias() {
    let settings = Settings {
        global_base: Some("https://codestral.test/fim".to_owned()),
        ..Settings::default()
    };
    let request =
        CompletionRequest::parse(br#"{"prompt":"p","base_url":"https://other.test"}"#).unwrap();
    let mut params = options(&request).unwrap();
    assert_eq!(
        fim::proxy_target(None, None, &mut params, &settings)
            .unwrap_err()
            .status,
        400
    );
    let mut same: Object =
        serde_json::from_str(r#"{"api_base":"https://codestral.test/custom"}"#).unwrap();
    let (url, _) = fim::proxy_target(None, None, &mut same, &settings).unwrap();
    assert_eq!(url, "https://codestral.test/custom");
}
