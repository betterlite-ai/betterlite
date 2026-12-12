#![cfg(test)]
use super::*;
use crate::operation::EmbeddingOperation;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::embedding::EmbeddingRequest;
use http::HeaderMap;
use secrecy::ExposeSecret as _;
use std::collections::{BTreeMap, BTreeSet};

fn listed(model: &str) -> Deployment {
    let fields = [
        ("model", model),
        ("api_key", "secret"),
        ("api_base", "https://example.com/v1"),
    ];
    Deployment::from_params(
        fields
            .into_iter()
            .map(|(key, value)| (key.to_owned(), JsonValue::Text(value.to_owned())))
            .collect(),
    )
    .unwrap()
}
fn catalog() -> CatalogCapabilities {
    CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    }
}
#[test]
fn prepares_all_chat_families() {
    for slug in ["mistral", "codestral", "xai"] {
        let deployment = listed(&format!("{slug}/org/model"));
        let chat = ChatOperation {
            model: deployment.model.clone(),
            control: ControlOptions::default(),
            request: ChatRequest::parse(
                br#"{"model":"alias","messages":[{"role":"user","content":"hello"}]}"#,
            )
            .unwrap(),
        };
        let operation = OperationRequest::Chat(Box::new(chat.clone()));
        let prepared = XaiMistral
            .prepare(&operation, &deployment, &catalog())
            .unwrap();
        let PreparedRequest::XaiMistral(plan) = &prepared else {
            panic!("wrong provider")
        };
        let body: Object = serde_json::from_slice(&plan.chat.http.body).unwrap();
        assert_eq!(body.get("model").unwrap(), "org/model");
        assert_eq!(
            plan.chat.http.headers.get("authorization").unwrap(),
            "Bearer secret"
        );
        assert_eq!(plan.chat.http.url.path(), "/v1/chat/completions");
        assert_eq!(plan.xai, slug == "xai");
        assert!(!plan.stream);
        let upstream=Upstream::Buffered(UpstreamResponse{status:200,headers:HeaderMap::new(),body:br#"{"id":"id","model":"up","object":"chat.completion","created":42,"choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3}}"#.to_vec()});
        let OperationResult::Chat(ChatCompletion::OpenAi(reply)) =
            XaiMistral.decode(&prepared, upstream).unwrap()
        else {
            panic!("not a chat completion")
        };
        assert_eq!(reply.model, "alias");
        let streaming = OperationRequest::Stream(Box::new(chat));
        let PreparedRequest::XaiMistral(stream) = XaiMistral
            .prepare(&streaming, &deployment, &catalog())
            .unwrap()
        else {
            panic!("wrong provider")
        };
        assert!(stream.stream);
        let streamed: Object = serde_json::from_slice(&stream.chat.http.body).unwrap();
        assert_eq!(streamed.get("stream").unwrap(), true);
    }
}

#[test]
fn embedding_uses_openai_transport() {
    let deployment = listed("mistral/vector");
    let operation = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: deployment.model.clone(),
        request: EmbeddingRequest::parse(
            br#"{"model":"alias","input":"a","dimensions":2,"encoding_format":"float","user":"u"}"#,
        )
        .unwrap(),
    }));
    let prepared = XaiMistral
        .prepare(&operation, &deployment, &catalog())
        .unwrap();
    let PreparedRequest::Embedding(plan) = prepared else {
        panic!("expected embedding")
    };
    let body: Object = serde_json::from_slice(&plan.http.body).unwrap();
    assert_eq!(body.len(), 3);
    assert_eq!(body.get("model").unwrap(), "vector");
    assert_eq!(body.get("encoding_format").unwrap(), "float");
    assert_eq!(plan.http.url.path(), "/v1/embeddings");
    assert!(matches!(
        XaiMistral.prepare(&operation, &listed("xai/m"), &catalog()),
        Err(OperationError::UnavailableAdapter { .. })
    ));
}

#[test]
fn web_search_switches_only_non_null_xai_calls() {
    for (provider, options, search) in [
        ("xai", "{}", true),
        ("xai", "null", false),
        ("mistral", "{}", false),
    ] {
        let deployment = listed(&format!("{provider}/responses/org/responses/model"));
        let text = format!(
            r#"{{"model":"alias","messages":[{{"role":"user","content":"hello"}}],"web_search_options":{options}}}"#
        );
        let operation = OperationRequest::Chat(Box::new(ChatOperation {
            model: deployment.model.clone(),
            control: ControlOptions::default(),
            request: ChatRequest::parse(text.as_bytes()).unwrap(),
        }));
        let prepared = XaiMistral
            .prepare(&operation, &deployment, &catalog())
            .unwrap();
        let PreparedRequest::XaiMistral(plan) = prepared else {
            panic!("wrong provider")
        };
        assert_eq!(plan.search.as_deref(), search.then_some("org/model"));
        assert_eq!(plan.failure.is_some(), provider == "xai" && !search);
        assert_eq!(
            plan.chat.http.url.path(),
            if search {
                "/v1/responses"
            } else {
                "/v1/chat/completions"
            }
        );
        if search {
            let kwargs = serde_json::from_slice(&plan.chat.http.body).unwrap();
            let input =
                betterlite_core::api::response_chat_dispatch::input::input(&kwargs).unwrap();
            assert_eq!(input.model, "org/model");
            assert!(input.optional_params.contains_key("web_search_options"));
            assert_eq!(input.messages.len(), 1);
        }
    }
}

#[test]
fn deployment_overrides_and_defaults_are_independent() {
    for (slug, base) in [
        ("codestral", "https://codestral.mistral.ai/v1"),
        ("mistral", "https://api.mistral.ai/v1"),
        ("xai", "https://api.x.ai/v1"),
    ] {
        let mut deployment = listed(&format!("{slug}/a"));
        deployment.api_base.clear();
        let fallback = target::resolve(&deployment, slug).unwrap();
        assert_eq!(fallback.api_base, base);
        assert_eq!(
            fallback.endpoint.as_str(),
            format!("{base}/chat/completions")
        );
        assert_eq!(fallback.api_key.unwrap().expose_secret(), "secret");
        let mut custom = listed(&format!("{slug}/a"));
        custom.api_key = None;
        let explicit = target::resolve(&custom, slug).unwrap();
        assert_eq!(explicit.api_base, "https://example.com/v1");
        assert!(explicit.api_key.is_none());
    }
}

#[test]
fn preserves_the_native_failure() {
    let deployment = listed("xai/grok");
    let operation = OperationRequest::Chat(Box::new(ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(
            br#"{"model":"alias","messages":[{"role":"user","content":"hello"}]}"#,
        )
        .unwrap(),
    }));
    let prepared = XaiMistral
        .prepare(&operation, &deployment, &catalog())
        .unwrap();
    for status in [400_u16, 401, 429] {
        let upstream = Upstream::Buffered(UpstreamResponse {
            status,
            headers: HeaderMap::new(),
            body: b"rejected".to_vec(),
        });
        let Err(OperationError::Provider { response }) = XaiMistral.decode(&prepared, upstream)
        else {
            panic!("expected provider error")
        };
        assert_eq!(response.status, status);
        assert_eq!(response.body, b"rejected");
    }
}

use super::audio::{Audio, AudioError};
use betterlite_config::{loader::ConfigLoader, proxy::ProxyPolicy, types::ProxyTrust};
use betterlite_core::api::transcription_call::dispatch::TranscriptionAnswer;
use betterlite_http_fixture::{reply::reply, server::serve};
use betterlite_openai::api::audio_file_input::ProcessedAudioFile;
use betterlite_openai::chat::deployment::{ChatDeployment, OpenAiDefaults};
use betterlite_openai::speech::request::{SpeechOptions, SpeechRequest};
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use std::sync::Arc;
use std::time::Duration;

#[tokio::test]
async fn audio_uses_prepared_uploads_and_binary_speech() {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    for (model, path) in [
        ("xai/grok-stt", "/v1/stt"),
        ("mistral/voxtral", "/v1/audio/transcriptions"),
        ("mistral/voice", "/v1/audio/speech"),
    ] {
        let speech = path.ends_with("/speech");
        let body = if speech {
            r#"{"audio_data":"YWJj"}"#
        } else {
            r#"{"text":"hello","language":"en"}"#
        };
        let server = serve(
            reply("200 OK", &[("content-type", "application/json")], body),
            Duration::ZERO,
        )
        .unwrap();
        let yaml = format!(
            "model_list:\n  - model_name: voice\n    litellm_params: {{model: {model}, api_base: 'http://{}/v1', api_key: audio-key}}",
            server.address
        );
        let config = ConfigLoader {
            lookup: BTreeMap::<String, String>::new(),
        }
        .load(&yaml)
        .unwrap();
        let deployment = ChatDeployment::resolve(
            config.model_list.first().unwrap(),
            &OpenAiDefaults::default(),
        )
        .unwrap();
        let provider = Audio::bind(&client, &redactor, &config, &deployment);
        let error = AudioError::Operation(OperationError::Provider {
            response: Box::new(UpstreamResponse {
                status: 429,
                headers: HeaderMap::new(),
                body: b"too many requests".to_vec(),
            }),
        });
        assert_eq!(provider.failure(&error).code, "429");
        if speech {
            let options = SpeechOptions::default();
            let response = provider
                .speak(SpeechRequest {
                    input: "hello",
                    model: "voice",
                    voice: "alloy",
                    options: &options,
                })
                .await
                .unwrap();
            assert_eq!(response.content(64).await.unwrap(), b"abc");
        } else {
            let upload = ProcessedAudioFile {
                filename: "clip.mp3".to_owned(),
                content_type: "audio/mpeg".to_owned(),
                file_content: b"clip bytes".to_vec(),
            };
            let data = serde_json::from_str(r#"{"language":"en"}"#).unwrap();
            let TranscriptionAnswer::Reply(answer) =
                provider.transcribe(&data, &upload).await.unwrap()
            else {
                panic!("expected a transcription")
            };
            assert_eq!(answer.response.text.as_deref(), Some("hello"));
        }
        let sent = server.finish().unwrap();
        assert!(sent.head.contains("Bearer audio-key"));
        assert!(sent.line.starts_with(&format!("POST {path} ")));
        if !speech {
            assert!(sent.body.contains("clip bytes"));
        }
    }
}

use crate::anthropic_dispatch::gateway::runtime::AnthropicRuntime;
use betterlite_models::catalog::ModelCatalog;
use betterlite_openai::xai_login::listener::PREFERRED_PORT;
use std::path::PathBuf;
use tokio::sync::Mutex;

#[test]
fn login_keeps_the_injected_ports() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("{}")
    .unwrap();
    let oauth = XaiOauth {
        settings: config.sections.xai_oauth_settings,
        files: (),
        clock: (),
        transport: (),
        deadline: Duration::from_secs(8),
        auth_file: PathBuf::from("login.json"),
        refresh_lock: Mutex::new(()),
    };
    let login = XaiMistral::auth(oauth, "browser", "output");
    assert_eq!(login.browser, "browser");
    assert_eq!(login.output, "output");
    assert_eq!(login.callbacks.preferred_port, PREFERRED_PORT);
    assert_eq!(login.oauth.auth_file, PathBuf::from("login.json"));
}

#[tokio::test]
async fn executes_the_search_bridge() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("{}")
    .unwrap();
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let runtime =
        AnthropicRuntime::new(&config, &client, Arc::new(ModelCatalog::default())).unwrap();
    let wire = r#"{"id":"resp-fixed","object":"response","created_at":42,"status":"completed","model":"grok","output":[{"type":"message","id":"msg-fixed","status":"completed","role":"assistant","content":[{"type":"output_text","text":"hello","annotations":[]}]}],"usage":{"input_tokens":2,"output_tokens":1,"total_tokens":3}}"#;
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], wire),
        Duration::ZERO,
    )
    .unwrap();
    let mut deployment = listed("xai/responses/grok");
    deployment.anthropic = Some(Arc::new(runtime));
    deployment.api_base = format!("http://{}/v1", server.address);
    deployment.endpoint = Url::parse(&format!("{}/chat/completions", deployment.api_base)).unwrap();
    let operation=OperationRequest::Chat(Box::new(ChatOperation{
        model:deployment.model.clone(),control:ControlOptions::default(),
        request:ChatRequest::parse(br#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"web_search_options":{}}"#).unwrap(),
    }));
    let prepared = XaiMistral
        .prepare(&operation, &deployment, &catalog())
        .unwrap();
    let answer = XaiMistral
        .execute(&client, &prepared, &deployment)
        .await
        .unwrap();
    let OperationResult::Chat(ChatCompletion::OpenAi(chat)) =
        XaiMistral.decode(&prepared, answer).unwrap()
    else {
        panic!("expected a chat reply")
    };
    assert_eq!(chat.model, "alias");
    assert_eq!(
        chat.choices.first().unwrap().message.content.as_deref(),
        Some("hello")
    );
    let sent = server.finish().unwrap();
    assert!(sent.line.starts_with("POST /v1/responses "));
    assert!(sent.head.contains("Bearer secret"));
    let fields: Object = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(fields.get("model").unwrap(), "grok");
    assert!(fields.contains_key("input"));
}

#[test]
fn rejects_an_invalid_dispatched_name() {
    let mut target = listed("unregistered/m");
    let operation = OperationRequest::Chat(Box::new(ChatOperation {
        model: target.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(br#"{"model":"alias","messages":[]}"#).unwrap(),
    }));
    assert!(matches!(
        XaiMistral.prepare(&operation, &target, &catalog()),
        Err(OperationError::UnavailableAdapter { .. })
    ));
    target.model = "mistral/m".to_owned();
    target.api_key = None;
    assert!(matches!(
        XaiMistral.prepare(&operation, &target, &catalog()),
        Err(OperationError::MissingApiKey)
    ));
    let error = failed("provider rejected the input");
    assert!(error.to_string().contains("provider rejected the input"));
}

#[test]
fn xai_failure_records_supplied_headers_and_original_input() {
    let deployment = listed("xai/grok");
    let chat = ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(br#"{"model":"alias","messages":[{"role":"user","content":"original"}],"headers":{"x-id":"supplied"}}"#).unwrap(),
    };
    let messages = convert(&chat.request.messages).unwrap();
    let op = OperationRequest::Chat(Box::new(chat));
    let prepared = XaiMistral.prepare(&op, &deployment, &catalog()).unwrap();
    let PreparedRequest::XaiMistral(plan) = &prepared else {
        panic!("missing xai")
    };
    let raw = UpstreamResponse {
        status: 429,
        headers: HeaderMap::new(),
        body: b"quota".to_vec(),
    };
    let Err(OperationError::Provider { response }) =
        XaiMistral.decode(&prepared, Upstream::Buffered(raw))
    else {
        panic!("lost upstream error")
    };
    assert_eq!(response.body, b"quota");
    let debug = format!("{:?}", plan.failure.as_ref().unwrap());
    assert!(debug.contains("grok"));
    assert_eq!(plan.chat.http.headers.get("x-id").unwrap(), "supplied");
    assert!(!debug.contains("original"));
    assert!(!debug.contains("supplied"));
    let details = plan.failure.as_ref().unwrap().recorded.get().unwrap();
    assert_eq!(details.get("input"), Some(&messages));
    assert_eq!(
        details.get("original_response"),
        Some(&convert("quota").unwrap())
    );
    let args: Object = convert(details.get("additional_args").unwrap()).unwrap();
    let headers = args.get("headers").unwrap().as_object().unwrap();
    assert_eq!(headers.len(), 1);
    assert_eq!(headers.get("x-id").unwrap(), "supplied");
}

#[test]
fn xai_model_discovery() {
    let op = OperationRequest::XaiMistral(XaiMistralRequest);
    let prepared = XaiMistral
        .prepare(&op, &listed("xai/grok"), &catalog())
        .unwrap();
    let PreparedRequest::XaiMistral(plan) = &prepared else {
        panic!("missing models")
    };
    assert_eq!(plan.chat.http.method, Method::GET);
    assert_eq!(plan.chat.http.url.path(), "/v1/models");
    let raw = UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: br#"{"data":[{"id":"grok"}]}"#.to_vec(),
    };
    let OperationResult::XaiMistral(XaiMistralResult::Models(names)) = XaiMistral
        .decode(&prepared, Upstream::Buffered(raw))
        .unwrap()
    else {
        panic!("missing models")
    };
    assert_eq!(names, ["xai/grok"]);
    assert!(matches!(
        XaiMistral.prepare(&op, &listed("mistral/m"), &catalog()),
        Err(OperationError::UnavailableAdapter { .. })
    ));
}

#[tokio::test]
async fn streams_the_search_bridge() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("{}")
    .unwrap();
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let runtime =
        AnthropicRuntime::new(&config, &client, Arc::new(ModelCatalog::default())).unwrap();
    let wire = "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hello\",\"output_index\":0,\"content_index\":0,\"item_id\":\"i\"}\n\ndata: [DONE]\n\n";
    let server = serve(
        reply(
            "200 OK",
            &[("content-type", "text/event-stream"), ("x-id", "stream")],
            wire,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let mut deployment = listed("xai/responses/grok");
    deployment.anthropic = Some(Arc::new(runtime));
    deployment.api_base = format!("http://{}/v1", server.address);
    deployment.endpoint = Url::parse(&format!("{}/chat/completions", deployment.api_base)).unwrap();
    let operation=OperationRequest::Stream(Box::new(ChatOperation{
        model:deployment.model.clone(),control:ControlOptions::default(),
        request:ChatRequest::parse(br#"{"model":"alias","stream":true,"messages":[{"role":"user","content":"hello"}],"web_search_options":{}}"#).unwrap(),
    }));
    let prepared = XaiMistral
        .prepare(&operation, &deployment, &catalog())
        .unwrap();
    let answer = XaiMistral
        .execute(&client, &prepared, &deployment)
        .await
        .unwrap();
    let OperationResult::Stream(stream) = XaiMistral.decode(&prepared, answer).unwrap() else {
        panic!("missing stream")
    };
    assert_eq!(stream.response.headers().get("x-id").unwrap(), "stream");
    let text = stream.response.text().await.unwrap();
    assert!(text.contains(r#""content":"hello""#), "{text}");
    assert!(text.ends_with("data: [DONE]\n\n"));
    let sent = server.finish().unwrap();
    assert!(sent.line.starts_with("POST /v1/responses "));
    let fields: Object = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(fields.get("stream").unwrap(), true);
}

use crate::self_hosted_dispatch::runtime::SelfHostedRuntime;

#[tokio::test]
async fn chat_oauth_uses_the_configured_origin() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("auth.json"),
        br#"{"access_token":"stored","expires_at":4102444800}"#,
    )
    .unwrap();
    let server = serve(reply("401 Unauthorized", &[], "denied"), Duration::ZERO).unwrap();
    let env = BTreeMap::from([
        (
            "XAI_OAUTH_API_BASE".to_owned(),
            format!("http://{}/v1", server.address),
        ),
        (
            "XAI_OAUTH_TOKEN_DIR".to_owned(),
            dir.path().display().to_string(),
        ),
    ]);
    let config = ConfigLoader {
        lookup: env.clone(),
    }
    .load("{}")
    .unwrap();
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = Arc::new(ProxiedClient::outbound(&Arc::new(policy)).unwrap());
    let runtime =
        SelfHostedRuntime::new(&config, env, &client, &Arc::new(ModelCatalog::default())).unwrap();
    let mut deployment = listed("xai/grok");
    deployment.api_key = None;
    deployment.self_hosted = Some(Arc::new(runtime));
    let chat=ChatOperation{
        model:deployment.model.clone(),control:ControlOptions::default(),
        request:ChatRequest::parse(br#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"use_xai_oauth":true}"#).unwrap(),
    };
    let operation = OperationRequest::Chat(Box::new(chat));
    let prepared = XaiMistral
        .prepare(&operation, &deployment, &catalog())
        .unwrap();
    let raw = XaiMistral
        .execute(&client, &prepared, &deployment)
        .await
        .unwrap();
    let Err(OperationError::Provider { response }) = XaiMistral.decode(&prepared, raw) else {
        panic!("missing error")
    };
    assert_eq!(response.status, 401);
    let sent = server.finish().unwrap();
    assert!(sent.line.starts_with("POST /v1/chat/completions "));
    assert!(sent.head.contains("Bearer stored"));
    assert!(!sent.body.contains("use_xai_oauth"));
}

#[tokio::test]
async fn native_chat_streams_repair_provider_chunks() {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    for (model, chunk, expected) in [
        (
            "xai/grok",
            r#"{"id":"fixed","model":"grok","choices":[],"usage":{"prompt_tokens":1,"completion_tokens":2,"total_tokens":3}}"#,
            r#""index":0"#,
        ),
        (
            "mistral/m",
            r#"{"id":"fixed","model":"m","choices":[{"index":0,"delta":{"content":[{"type":"text","text":"hello"}]}}]}"#,
            r#""content":"hello""#,
        ),
    ] {
        let wire = format!("data: {chunk}\n\ndata: [DONE]\n\n");
        let server = serve(
            reply("200 OK", &[("content-type", "text/event-stream")], &wire),
            Duration::ZERO,
        )
        .unwrap();
        let mut deployment = listed(model);
        deployment.endpoint =
            Url::parse(&format!("http://{}/v1/chat/completions", server.address)).unwrap();
        let op=OperationRequest::Stream(Box::new(ChatOperation{
            model:model.to_owned(),control:ControlOptions::default(),
            request:ChatRequest::parse(br#"{"model":"alias","stream":true,"messages":[{"role":"user","content":"hello"}]}"#).unwrap(),
        }));
        let prepared = XaiMistral.prepare(&op, &deployment, &catalog()).unwrap();
        let answer = XaiMistral
            .execute(&client, &prepared, &deployment)
            .await
            .unwrap();
        let OperationResult::Stream(mut stream) = XaiMistral.decode(&prepared, answer).unwrap()
        else {
            panic!("missing stream")
        };
        let first = stream.response.chunk().await.unwrap().unwrap();
        let text = std::str::from_utf8(&first).unwrap();
        assert!(text.contains(expected), "{text}");
        let last = stream.response.chunk().await.unwrap().unwrap();
        assert_eq!(last.as_ref(), b"data: [DONE]\n\n");
        let sent = server.finish().unwrap();
        assert!(sent.head.contains("Bearer secret"));
    }
}

#[test]
fn missing_credential_does_not_enable_oauth() {
    for slug in ["mistral", "xai"] {
        let mut target = listed(&format!("{slug}/up"));
        target.api_key = None;
        let chat = ChatOperation {
            model: target.model.clone(),
            control: ControlOptions::default(),
            request: ChatRequest::parse(
                br#"{"model":"alias","messages":[{"role":"user","content":"hello"}]}"#,
            )
            .unwrap(),
        };
        assert!(matches!(
            XaiMistral.prepare(&OperationRequest::Chat(Box::new(chat)), &target, &catalog()),
            Err(OperationError::MissingApiKey)
        ));
    }
}

#[test]
fn invalid_response_records_original_exception() {
    let deployment = listed("xai/up");
    let operation = OperationRequest::Chat(Box::new(ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(br#"{"messages":[{"role":"user","content":"hello"}]}"#)
            .unwrap(),
    }));
    let prepared = XaiMistral
        .prepare(&operation, &deployment, &catalog())
        .unwrap();
    let raw = UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: b"invalid".to_vec(),
    };
    let Err(error) = XaiMistral.decode(&prepared, Upstream::Buffered(raw)) else {
        panic!("expected a decode failure")
    };
    let PreparedRequest::XaiMistral(plan) = &prepared else {
        panic!("wrong deployment")
    };
    let details = plan.failure.as_ref().unwrap().recorded.get().unwrap();
    assert_eq!(
        details.get("original_response"),
        Some(&convert(error.to_string()).unwrap())
    );
}
