#![cfg(test)]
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
use crate::api::responses_create_http::config::{CreateConfig as _, CreateParams, Headers};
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
    assert!(headers.values().any(|value| value == "Bearer key"));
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

#[test]
fn native_file_batch_and_model_plans() {
    let config: Config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("{}")
    .unwrap();
    for (slug, job) in [("xai", "/v1/batches/j"), ("mistral", "/v1/batch/jobs/j")] {
        let dispatch = gateway(slug);
        for (resource, path) in [(Read::File("f"), "/v1/files/f"), (Read::Batch("j"), job)] {
            let request = dispatch.native_read("id", resource, &config).unwrap();
            assert_eq!(request.url.path(), path);
            assert_eq!(request.url.host_str(), Some("127.0.0.1"));
            assert_eq!(
                request.headers.get("authorization").unwrap(),
                "Bearer configured-key"
            );
            assert!(request.headers.get("authorization").unwrap().is_sensitive());
            assert_eq!(request.deadline, Duration::from_secs(8));
        }
    }
    let models = gateway("xai")
        .native_read("id", Read::Models, &config)
        .unwrap();
    assert_eq!(models.url.path(), "/v1/models");
    assert!(matches!(
        gateway("mistral").native_read("id", Read::Models, &config),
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
        &client,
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
            .read_resource("id", Read::File("f"), &config, &client)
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
    let reply = fim(&call, "codestral", &client, &prompts, &Settings::default())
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
        let Err(error) = fim(&call, "codestral", &client, &prompts, &Settings::default()).await
        else {
            panic!("expected a rejection")
        };
        assert_eq!(error.status, status);
        assert!(error.error_type.is_none());
        assert!(error.param.is_none());
        server.finish().unwrap();
    }
}
