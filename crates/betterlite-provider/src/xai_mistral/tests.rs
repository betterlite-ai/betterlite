#![cfg(test)]
mod account;
mod bindings;
mod contract;
mod failure_logging;
mod reasoning;

use super::*;
use crate::{operation::EmbeddingOperation, xai_mistral::contract::XaiMistralAuth};
use betterlite_http::proxy::UpstreamResponse;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::embedding::EmbeddingRequest;
use bindings::finish_server;
use http::HeaderMap;
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::net::SocketAddr;
use std::str::from_utf8;
use url::Url;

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
#[rstest]
#[case::mistral("mistral")]
#[case::codestral("codestral")]
#[case::xai("xai")]
fn prepares_all_chat_families(#[case] slug: &str) {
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
    let PreparedRequest::XaiMistral(XaiMistralPrepared::Http(plan)) = &prepared else {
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
    assert_buffered_chat(&prepared, &body, slug);
    let streaming = OperationRequest::Stream(Box::new(chat));
    let PreparedRequest::XaiMistral(XaiMistralPrepared::Http(stream)) = XaiMistral
        .prepare(&streaming, &deployment, &catalog())
        .unwrap()
    else {
        panic!("wrong provider")
    };
    assert!(stream.stream);
    let streamed: Object = serde_json::from_slice(&stream.chat.http.body).unwrap();
    assert_eq!(streamed.get("stream").unwrap(), true);
}

fn assert_buffered_chat(prepared: &PreparedRequest, body: &Object, slug: &str) {
    let upstream = Upstream::Buffered(UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: br#"{"id":"id","model":"up","object":"chat.completion","created":42,"choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3}}"#.to_vec(),
    });
    let OperationResult::Chat(reply) = XaiMistral.decode(prepared, upstream).unwrap() else {
        panic!("not a chat completion")
    };
    let wire: Object = convert(reply).unwrap();
    assert_eq!(wire["model"], "alias");
    let choice = wire["choices"].as_array().unwrap().first().unwrap();
    assert!(
        choice["provider_specific_fields"]
            .as_object()
            .unwrap()
            .is_empty()
    );
    assert!(choice["message"].get("provider_specific_fields").is_none());
    if slug == "xai" {
        assert_eq!(body["stream"], false);
    } else {
        assert!(!body.contains_key("stream"));
    }
}

fn embedding(model: &str, body: &'static [u8]) -> OperationRequest {
    OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: model.to_owned(),
        request: EmbeddingRequest::parse(body).unwrap(),
    }))
}

#[test]
fn embedding_uses_openai_transport() {
    let deployment = listed("mistral/vector");
    let operation = embedding(
        "alias",
        br#"{"model":"alias","input":"a","encoding_format":"float"}"#,
    );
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
        XaiMistral.prepare(
            &embedding("alias", br#"{"model":"alias","input":"a"}"#),
            &listed("xai/m"),
            &catalog()
        ),
        Err(OperationError::UnavailableAdapter { .. })
    ));
}

#[rstest]
#[case::free_text(
    br#"{"model":"alias","input":"a","encoding_format":"int8"}"#,
    Some("int8")
)]
#[case::none_literal(
    br#"{"model":"alias","input":"a","encoding_format":"none"}"#,
    Some("none")
)]
#[case::dropped(
    br#"{"model":"alias","input":"a","encoding_format":"int8","additional_drop_params":["encoding_format"]}"#,
    None
)]
fn embedding_sends_a_free_text_format_unless_dropped(
    #[case] body: &'static [u8],
    #[case] sent: Option<&str>,
) {
    let operation = embedding("alias", body);
    let prepared = XaiMistral
        .prepare(&operation, &listed("mistral/vector"), &catalog())
        .unwrap();
    let PreparedRequest::Embedding(plan) = prepared else {
        panic!("expected embedding")
    };
    let wire: Object = serde_json::from_slice(&plan.http.body).unwrap();
    match sent {
        Some(text) => assert_eq!(wire.get("encoding_format").unwrap(), text),
        None => assert!(!wire.contains_key("encoding_format")),
    }
}

#[rstest]
#[case::dimensions(r#"{"model":"alias","input":"a","dimensions":2}"#, "dimensions")]
#[case::user(r#"{"model":"alias","input":"a","user":"u"}"#, "user")]
fn embedding_refuses_names_mistral_does_not_take(#[case] wire: &'static str, #[case] name: &str) {
    let deployment = listed("mistral/vector");
    let Err(OperationError::Parameters {
        source: ParameterError::Unsupported { names, .. },
    }) = XaiMistral.prepare(
        &embedding("alias", wire.as_bytes()),
        &deployment,
        &catalog(),
    )
    else {
        panic!("expected an unsupported parameter")
    };
    assert_eq!(names, [name.to_owned()]);
    let mut dropped = listed("mistral/vector");
    dropped.global_drop_params = true;
    let prepared = XaiMistral
        .prepare(&embedding("alias", wire.as_bytes()), &dropped, &catalog())
        .unwrap();
    let PreparedRequest::Embedding(plan) = prepared else {
        panic!("expected embedding")
    };
    let body: Object = serde_json::from_slice(&plan.http.body).unwrap();
    assert!(!body.contains_key("dimensions"));
    assert!(!body.contains_key("user"));
}

#[rstest]
#[case::search("xai", "{}", true, false)]
#[case::null("xai", "null", false, false)]
// Mistral has no web_search_options, so the call prepares only when drop_params removes it
#[case::mistral("mistral", "{}", false, true)]
fn web_search_switches_only_non_null_xai_calls(
    #[case] provider: &str,
    #[case] options: &str,
    #[case] search: bool,
    #[case] dropped: bool,
) {
    let mut deployment = listed(&format!("{provider}/responses/org/responses/model"));
    deployment.global_drop_params = dropped;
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
    let PreparedRequest::XaiMistral(XaiMistralPrepared::Http(plan)) = prepared else {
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
        let input = bridge_input(&kwargs).unwrap();
        assert_eq!(input.model, "org/model");
        assert!(input.optional_params.contains_key("web_search_options"));
        assert_eq!(input.messages.len(), 1);
    }
}

#[rstest]
#[case::codestral("codestral", "https://codestral.mistral.ai/v1")]
#[case::mistral("mistral", "https://api.mistral.ai/v1")]
#[case::xai("xai", "https://api.x.ai/v1")]
fn deployment_overrides_and_defaults_are_independent(#[case] slug: &str, #[case] base: &str) {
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

#[rstest]
#[case::bad_request(400_u16)]
#[case::unauthorized(401)]
#[case::rate_limit(429)]
fn preserves_the_native_failure(#[case] status: u16) {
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
    let upstream = Upstream::Buffered(UpstreamResponse {
        status,
        headers: HeaderMap::new(),
        body: b"rejected".to_vec(),
    });
    let Err(OperationError::Provider { response }) = XaiMistral.decode(&prepared, upstream) else {
        panic!("expected provider error")
    };
    assert_eq!(response.status, status);
    assert_eq!(response.body, b"rejected");
}

use super::audio::{Audio, AudioError};
use betterlite_config::{
    loader::ConfigLoader,
    proxy::ProxyPolicy,
    types::{Config, ProxyTrust},
};
use betterlite_core::api::response_chat_dispatch::input::input as bridge_input;
use betterlite_core::api::transcription_call::dispatch::TranscriptionAnswer;
use betterlite_http_fixture::{
    reply::reply,
    server::{Serving, serve},
};
use betterlite_openai::api::audio_file_input::ProcessedAudioFile;
use betterlite_openai::chat::deployment::{ChatDeployment, OpenAiDefaults};
use betterlite_openai::speech::request::{SpeechOptions, SpeechRequest};
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use std::sync::Arc;
use std::time::Duration;

#[rstest]
#[case::xai_stt("xai/grok-stt", "/v1/stt")]
#[case::mistral_stt("mistral/voxtral", "/v1/audio/transcriptions")]
#[case::speech("mistral/voice", "/v1/audio/speech")]
#[tokio::test]
async fn audio_uses_prepared_uploads_and_binary_speech(#[case] model: &str, #[case] path: &str) {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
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
        let options = SpeechOptions {
            response_format: None,
            speed: None,
            instructions: None,
            extra_headers: IndexMap::new(),
        };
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
        let upload = audio_clip();
        let data = if model == "mistral/voxtral" {
            serde_json::from_str(
                r#"{"model":"up","language":"en","temperature":0.4,"diarize":true,"user":"actor-7","litellm_call_id":"call-9","timeout":8,"base_url":"https://elsewhere.example/v1","api_key":"caller-key","metadata":{"trace":"x"}}"#,
            )
            .unwrap()
        } else {
            serde_json::from_str(
                r#"{"model":"up","language":"en","user":"actor-7","litellm_call_id":"call-9","timeout":8,"base_url":"https://elsewhere.example/v1","api_key":"caller-key","metadata":{"trace":"x"}}"#,
            )
            .unwrap()
        };
        let TranscriptionAnswer::Reply(answer) = provider.transcribe(&data, &upload).await.unwrap()
        else {
            panic!("expected a transcription")
        };
        assert_eq!(answer.response.text.as_deref(), Some("hello"));
        assert!(answer.response.extra.get("usage").unwrap().is_null());
    }
    let sent = finish_server(server).await;
    assert!(sent.head.contains("Bearer audio-key"));
    assert!(sent.line.starts_with(&format!("POST {path} ")));
    if speech {
        assert!(sent.body.contains(r#""model":"voice""#));
        assert!(sent.body.contains(r#""input":"hello""#));
        assert!(sent.body.contains(r#""voice_id":"en_paul_neutral""#));
    } else {
        assert!(sent.body.contains("clip bytes"));
        // exactly the mapped options, the deployment model and the upload; no proxy call field reaches a part
        let names: Vec<&str> = sent
            .body
            .split("Content-Disposition: form-data; name=\"")
            .skip(1)
            .filter_map(|part| part.split('"').next())
            .collect();
        let expected: &[&str] = if model == "mistral/voxtral" {
            &["model", "language", "temperature", "diarize", "file"]
        } else {
            &["model", "language", "file"]
        };
        assert_eq!(names.as_slice(), expected);
        if model == "mistral/voxtral" {
            // the mapped Mistral temperature travels in its own part with the caller's value
            assert!(
                sent.body.contains("name=\"temperature\"\r\n\r\n0.4"),
                "{}",
                sent.body
            );
        }
        assert!(!sent.body.contains("actor-7"));
        assert!(!sent.body.contains("call-9"));
        assert!(!sent.body.contains("caller-key"));
        assert!(!sent.body.contains("elsewhere"));
        assert!(!sent.body.contains("trace"));
    }
}

fn audio_clip() -> ProcessedAudioFile {
    ProcessedAudioFile {
        filename: "clip.mp3".to_owned(),
        content_type: "audio/mpeg".to_owned(),
        file_content: b"clip bytes".to_vec(),
    }
}

fn transcription_server() -> Serving {
    let response = reply(
        "200 OK",
        &[("content-type", "application/json")],
        r#"{"text":"hello","language":"en"}"#,
    );
    serve(response, Duration::ZERO).unwrap()
}

fn transcription_deployment(model: &str, drop_params: bool) -> (Config, ChatDeployment) {
    let yaml = format!(
        "model_list:\n  - model_name: voice\n    litellm_params: {{model: {model}, api_base: 'https://example.test/v1', api_key: audio-key}}"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&yaml)
    .unwrap();
    let mut deployment = ChatDeployment::resolve(
        config.model_list.first().unwrap(),
        &OpenAiDefaults::default(),
    )
    .unwrap();
    deployment.global_drop_params = drop_params;
    (config, deployment)
}

#[rstest]
#[case::xai("xai/grok-stt", "grok-stt", None, r#"{"prompt":"context"}"#)]
#[case::mistral("mistral/voxtral", "voxtral", None, r#"{"prompt":"context"}"#)]
#[case::override_deployment(
    "xai/grok-stt",
    "grok-stt",
    Some(true),
    r#"{"prompt":"context","drop_params":false}"#
)]
#[case::multipart_override(
    "xai/grok-stt",
    "grok-stt",
    Some(true),
    r#"{"prompt":"context","drop_params":"false"}"#
)]
#[tokio::test]
async fn transcription_refuses_a_parameter_the_provider_lacks(
    #[case] listed_model: &str,
    #[case] model: &str,
    #[case] drop_flag: Option<bool>,
    #[case] wire: &str,
) {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let (config, mut deployment) = transcription_deployment(listed_model, false);
    deployment.drop_policy.drop_params = drop_flag;
    let provider = Audio::bind(&client, &redactor, &config, &deployment);
    let upload = audio_clip();
    let data = serde_json::from_str(wire).unwrap();
    let Err(error) = provider.transcribe(&data, &upload).await else {
        panic!("expected a rejection")
    };
    let AudioError::UnsupportedParams {
        model: named,
        names,
    } = &error
    else {
        panic!("wrong failure: {error}")
    };
    assert_eq!(named, model);
    assert_eq!(names, &["prompt".to_owned()]);
    assert_eq!(provider.failure(&error).code, "400");
}

#[rstest]
#[case::global(true, false)]
#[case::additional(false, true)]
#[case::both(true, true)]
#[tokio::test]
async fn transcription_drops_an_unsupported_parameter(
    #[case] global_drop: bool,
    #[case] additional_drop: bool,
) {
    let server = transcription_server();
    let (config, mut deployment) = transcription_deployment("xai/grok-stt", global_drop);
    deployment.api_base = format!("http://{}/v1", server.address);
    if additional_drop {
        deployment
            .drop_policy
            .additional_drop_params
            .push(String::from("prompt"));
    }
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let provider = Audio::bind(&client, &redactor, &config, &deployment);
    let upload = audio_clip();
    let data = if additional_drop {
        r#"{"prompt":"context","language":"en"}"#
    } else {
        r#"{"response_format":"verbose_json","language":"en"}"#
    };
    let request = serde_json::from_str(data).unwrap();
    provider.transcribe(&request, &upload).await.unwrap();
    let sent = finish_server(server).await;
    assert!(sent.body.contains("name=\"language\""));
    assert!(!sent.body.contains("prompt"));
    assert!(!sent.body.contains("response_format"));
    assert!(!sent.body.contains("context"));
}

#[rstest]
#[case::call_flag(
    r#"{"prompt":"context","temperature":0.4,"language":"en","drop_params":true,"atranscription":true}"#,
    false,
    None
)]
#[case::multipart(
    r#"{"prompt":"context","language":"en","drop_params":"true"}"#,
    false,
    Some(false)
)]
#[case::null_flag(
    r#"{"prompt":"context","language":"en","drop_params":null}"#,
    true,
    None
)]
#[case::deployment(r#"{"prompt":"context","language":"en"}"#, false, Some(true))]
#[case::global(
    r#"{"prompt":"context","language":"en","drop_params":false}"#,
    true,
    None
)]
#[tokio::test]
async fn transcription_honours_a_request_level_drop_flag(
    #[case] wire: &str,
    #[case] global: bool,
    #[case] drop_flag: Option<bool>,
) {
    let server = transcription_server();
    let (config, mut deployment) = transcription_deployment("xai/grok-stt", global);
    deployment.api_base = format!("http://{}/v1", server.address);
    deployment.drop_policy.drop_params = drop_flag;
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let provider = Audio::bind(&client, &redactor, &config, &deployment);
    let upload = audio_clip();
    let data = serde_json::from_str(wire).unwrap();
    provider.transcribe(&data, &upload).await.unwrap();
    let sent = finish_server(server).await;
    let prompt = sent.body.find("name=\"prompt\"\r\n\r\ncontext").unwrap();
    let language = sent.body.find("name=\"language\"\r\n\r\nen").unwrap();
    assert!(prompt < language);
    if wire.contains("temperature") {
        let temperature = sent.body.find("name=\"temperature\"\r\n\r\n0.4").unwrap();
        assert!(prompt < temperature && temperature < language);
    }
    assert!(!sent.body.contains("drop_params"));
    assert!(!sent.body.contains("atranscription"));
}

use crate::anthropic_dispatch::tests::gateway::support::{environment_secrets, live_runtime};
use betterlite_core::api::subscription_dispatch::SubscriptionRuntime;
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::source::{CatalogProvenance, CatalogSnapshot, CatalogStore};
use betterlite_openai::xai_login::listener::PREFERRED_PORT;
use std::path::{Path, PathBuf};
use tokio::sync::Mutex;

fn shared_environment(
    lookup: BTreeMap<String, String>,
) -> (Config, Arc<ProxiedClient>, Arc<ModelCatalog>) {
    let config = ConfigLoader { lookup }.load("{}").unwrap();
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = Arc::new(ProxiedClient::outbound(&Arc::new(policy)).unwrap());
    (config, client, Arc::new(ModelCatalog::default()))
}

fn search_setup(address: SocketAddr) -> (Arc<ProxiedClient>, Deployment) {
    let (config, client, catalog) = shared_environment(BTreeMap::new());
    let secrets = environment_secrets(BTreeMap::new());
    let store = CatalogStore::from(Arc::new(CatalogSnapshot::from(catalog)));
    let runtime = live_runtime(&config, &client, Arc::new(store), secrets);
    let mut deployment = listed("xai/responses/grok");
    deployment.anthropic = Some(Arc::new(runtime));
    deployment.api_base = format!("http://{address}/v1");
    deployment.endpoint = Url::parse(&format!("{}/chat/completions", deployment.api_base)).unwrap();
    (client, deployment)
}

fn oauth_setup(address: SocketAddr, token_dir: &Path) -> (Arc<ProxiedClient>, Deployment) {
    let env = BTreeMap::from([
        (
            "XAI_OAUTH_API_BASE".to_owned(),
            format!("http://{address}/v1"),
        ),
        (
            "XAI_OAUTH_TOKEN_DIR".to_owned(),
            token_dir.display().to_string(),
        ),
    ]);
    let (config, client, catalog) = shared_environment(env.clone());
    let runtime = SelfHostedRuntime::new(&config, env, &client, &catalog).unwrap();
    let subscription = SubscriptionRuntime::new(&config, &client, Arc::default());
    let mut deployment = listed("xai/grok");
    deployment.api_key = None;
    deployment.self_hosted = Some(Arc::new(runtime));
    deployment.subscription = Some(Arc::new(subscription));
    (client, deployment)
}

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
        refresh_lock: Arc::new(Mutex::new(())),
    };
    let login = XaiMistral::auth(oauth, "browser", "output");
    assert_eq!(login.browser, "browser");
    assert_eq!(login.output, "output");
    assert_eq!(login.callbacks.preferred_port, PREFERRED_PORT);
    assert_eq!(login.oauth.auth_file, PathBuf::from("login.json"));
}

const SEARCH_REPLY: &str = r#"{"id":"resp-fixed","object":"response","created_at":42,"status":"completed","model":"grok","output":[{"type":"message","id":"msg-fixed","status":"completed","role":"assistant","content":[{"type":"output_text","text":"hello","annotations":[]}]}],"usage":{"input_tokens":2,"output_tokens":1,"total_tokens":3}}"#;

#[rstest]
#[case::untiered(None)]
#[case::tiered(Some("default"))]
#[tokio::test]
async fn executes_the_search_bridge(#[case] tier: Option<&str>) {
    let mut fixture: Object = serde_json::from_str(SEARCH_REPLY).unwrap();
    if let Some(value) = tier {
        fixture.insert("service_tier".to_owned(), convert(value).unwrap());
    }
    let wire = serde_json::to_string(&fixture).unwrap();
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], &wire),
        Duration::ZERO,
    )
    .unwrap();
    let (client, deployment) = search_setup(server.address);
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
    let sent = finish_server(server).await;
    assert_search_response(XaiMistral.decode(&prepared, answer).unwrap(), tier);
    assert!(sent.line.starts_with("POST /v1/responses "));
    assert!(sent.head.contains("Bearer secret"));
    let fields: Object = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(fields.get("model").unwrap(), "grok");
    assert!(fields.contains_key("input"));
    assert_eq!(fields["stream"], false);
}

fn assert_search_response(result: OperationResult, tier: Option<&str>) {
    let OperationResult::Chat(reply) = result else {
        panic!("expected a chat reply")
    };
    let chat: Object = convert(reply).unwrap();
    assert_eq!(chat["model"], "alias");
    assert_eq!(chat.contains_key("service_tier"), tier.is_some());
    let actual: Option<String> = convert(chat.get("service_tier")).unwrap();
    assert_eq!(actual.as_deref(), tier);
    let choice = chat["choices"].as_array().unwrap().first().unwrap();
    assert!(choice.get("provider_specific_fields").is_none());
    assert!(choice["message"].get("provider_specific_fields").is_none());
    assert_eq!(chat["usage"]["total_tokens"], 3_u64);
    assert_eq!(choice["message"]["content"], "hello");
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
    // a deployment with no key still prepares; the upstream decides what a keyless call means
    target.model = "mistral/m".to_owned();
    target.api_key = None;
    let PreparedRequest::XaiMistral(XaiMistralPrepared::Http(plan)) =
        XaiMistral.prepare(&operation, &target, &catalog()).unwrap()
    else {
        panic!("wrong provider")
    };
    assert!(!plan.chat.http.headers.contains_key("authorization"));
}

#[test]
fn xai_model_discovery() {
    let op = OperationRequest::XaiMistral(XaiMistralRequest::Models);
    let prepared = XaiMistral
        .prepare(&op, &listed("xai/grok"), &catalog())
        .unwrap();
    let PreparedRequest::XaiMistral(XaiMistralPrepared::Http(plan)) = &prepared else {
        panic!("missing models")
    };
    assert_eq!(plan.chat.http.method, Method::GET);
    // LiteLLM appends /v1/models to the configured base verbatim
    assert_eq!(plan.chat.http.url.path(), "/v1/v1/models");
    let mut defaults = listed("xai/grok");
    defaults.api_base.clear();
    let PreparedRequest::XaiMistral(XaiMistralPrepared::Http(default_plan)) =
        XaiMistral.prepare(&op, &defaults, &catalog()).unwrap()
    else {
        panic!("missing models")
    };
    assert_eq!(
        default_plan.chat.http.url.as_str(),
        "https://api.x.ai/v1/models"
    );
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
    let (client, deployment) = search_setup(server.address);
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
    let sent = finish_server(server).await;
    assert!(sent.line.starts_with("POST /v1/responses "));
    let fields: Object = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(fields.get("stream").unwrap(), true);
}

use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;
use crate::self_hosted_dispatch::runtime::SelfHostedRuntime;

#[tokio::test]
async fn chat_oauth_uses_the_configured_origin() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("auth.json"),
        br#"{"access_token":"stored","expires_at":4102444800}"#,
    )
    .unwrap();
    let server = serve(reply("401 Unauthorized", &[], "denied"), Duration::ZERO).unwrap();
    let (client, deployment) = oauth_setup(server.address, dir.path());
    let chat=ChatOperation{
        model:deployment.model.clone(),control:ControlOptions::default(),
        request:ChatRequest::parse(br#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"use_xai_oauth":true,"headers":{"Authorization":"Bearer caller"}}"#).unwrap(),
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
    let sent = finish_server(server).await;
    assert!(sent.line.starts_with("POST /v1/chat/completions "));
    assert!(sent.head.contains("Bearer stored"));
    assert!(!sent.head.contains("Bearer caller"));
    assert!(!sent.body.contains("use_xai_oauth"));
}

#[rstest]
#[case::xai("xai/grok", r#"{"id":"fixed","model":"grok","choices":[],"usage":{"prompt_tokens":1,"completion_tokens":2,"total_tokens":3}}"#, r#""index":0"#)]
#[case::mistral("mistral/m", r#"{"id":"fixed","model":"m","choices":[{"index":0,"delta":{"content":[{"type":"text","text":"hello"}]}}]}"#, r#""content":"hello""#)]
#[tokio::test]
async fn native_chat_streams_repair_provider_chunks(
    #[case] model: &str,
    #[case] chunk: &str,
    #[case] expected: &str,
) {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let wire = format!("data: {chunk}\n\ndata: [DONE]\n\n");
    let server = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], &wire),
        Duration::ZERO,
    )
    .unwrap();
    let mut deployment = listed(model);
    deployment.api_base = format!("http://{}/v1", server.address);
    deployment.endpoint =
        Url::parse(&format!("http://{}/v1/chat/completions", server.address)).unwrap();
    let op = OperationRequest::Stream(Box::new(ChatOperation {
        model: model.to_owned(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(
            br#"{"model":"alias","stream":true,"messages":[{"role":"user","content":"hello"}]}"#,
        )
        .unwrap(),
    }));
    let prepared = XaiMistral.prepare(&op, &deployment, &catalog()).unwrap();
    let answer = XaiMistral
        .execute(&client, &prepared, &deployment)
        .await
        .unwrap();
    let OperationResult::Stream(mut stream) = XaiMistral.decode(&prepared, answer).unwrap() else {
        panic!("missing stream")
    };
    let first = stream.response.chunk().await.unwrap().unwrap();
    let text = from_utf8(&first).unwrap();
    assert!(text.contains(expected), "{text}");
    let last = stream.response.chunk().await.unwrap().unwrap();
    assert_eq!(last.as_ref(), b"data: [DONE]\n\n");
    let sent = finish_server(server).await;
    assert!(sent.head.contains("Bearer secret"));
}

#[rstest]
#[case::mistral("mistral")]
#[case::xai("xai")]
fn missing_credential_does_not_enable_oauth(#[case] slug: &str) {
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
    let prepared = XaiMistral
        .prepare(&OperationRequest::Chat(Box::new(chat)), &target, &catalog())
        .unwrap();
    let PreparedRequest::XaiMistral(XaiMistralPrepared::Http(plan)) = prepared else {
        panic!("wrong provider")
    };
    assert_eq!(plan.auth, XaiMistralAuth::ApiKey);
    assert!(!plan.chat.http.headers.contains_key("authorization"));
}

#[test]
fn xai_preserves_refusals_and_service_tiers() {
    let reply: ChatResponse = serde_json::from_str(
        r#"{"id":"id","model":"up","object":"chat.completion","created":42,"choices":[{"index":0,"message":{"role":"assistant","content":null,"refusal":"declined"},"finish_reason":"stop"}]}"#,
    ).unwrap();
    let mut result = reply.for_client(None);
    let response: Object = convert(client_completion(result.clone(), false).unwrap()).unwrap();
    let choice = response["choices"].as_array().unwrap().first().unwrap();
    assert_eq!(
        choice["message"]["provider_specific_fields"]["refusal"],
        "declined"
    );
    result.service_tier = Some("priority".to_owned());
    let tiered: Object = convert(client_completion(result, false).unwrap()).unwrap();
    assert_eq!(tiered["service_tier"], "priority");
}

const ALIAS: &str = r#","aliases":["mistral/mistral-live"]"#;
const ALIAS_AND_BARE: &str = r#","aliases":["mistral/mistral-live"]},"mistral-live":{"litellm_provider":"mistral","mode":"chat","supports_reasoning":true"#;

fn live_mistral() -> (Arc<CatalogStore>, Deployment) {
    let (config, client, _catalog) = shared_environment(BTreeMap::new());
    let store = Arc::new(CatalogStore::default());
    let secrets = || environment_secrets(BTreeMap::new());
    let regional = RegionalRuntime::new(&config, &*client, Arc::clone(&store), secrets()).unwrap();
    let anthropic = live_runtime(&config, &client, Arc::clone(&store), secrets());
    let mut deployment = listed("mistral/mistral-live");
    deployment.anthropic = Some(Arc::new(anthropic));
    deployment.regional = Some(Arc::new(regional));
    (store, deployment)
}

fn swapped_chat(store: &CatalogStore, deployment: &Deployment, source: &str) -> OperationRequest {
    store.store(Arc::new(CatalogSnapshot {
        catalog: Arc::new(ModelCatalog::parse(source.as_bytes(), UnknownFields::Reject).unwrap()),
        cost_map: Arc::new(ModelCostMap::parse(source.as_bytes()).unwrap()),
        provenance: CatalogProvenance::default(),
    }));
    OperationRequest::Chat(Box::new(ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(br#"{"model":"alias","messages":[{"role":"user","content":"hi"}],"reasoning_effort":"medium"}"#).unwrap(),
    }))
}

fn swapped_body(store: &CatalogStore, deployment: &Deployment, source: &str) -> Object {
    let chat = swapped_chat(store, deployment, source);
    let prepared = XaiMistral.prepare(&chat, deployment, &catalog()).unwrap();
    let PreparedRequest::XaiMistral(XaiMistralPrepared::Http(plan)) = prepared else {
        panic!("wrong provider")
    };
    serde_json::from_slice(&plan.chat.http.body).unwrap()
}

// supports_reasoning and the effort selector read one swapped map with its aliases expanded; a qualified entry without the flag falls back to the bare one
#[rstest]
#[case::own_key(r#""mistral/mistral-live":{"supports_reasoning":true,"#, "")]
#[case::alias(r#""mistral/mistral-canonical":{"supports_reasoning":true,"#, ALIAS)]
#[case::bare_fallback(r#""mistral/mistral-canonical":{"#, ALIAS_AND_BARE)]
fn mistral_effort_follows_a_swapped_cost_map(#[case] head: &str, #[case] tail: &str) {
    let (store, deployment) = live_mistral();
    let source = |level: &str| {
        format!(
            r#"{{{head}"litellm_provider":"mistral","mode":"chat","reasoning_effort_levels":["{level}"]{tail}}}}}"#
        )
    };
    let high = swapped_body(&store, &deployment, &source("high"));
    assert_eq!(high["reasoning_effort"], "high");
    let low = swapped_body(&store, &deployment, &source("low"));
    assert_eq!(low["reasoning_effort"], "low");
}

#[test]
fn mistral_refuses_reasoning_effort_a_qualified_entry_turns_off() {
    let (store, deployment) = live_mistral();
    let source = r#"{"mistral/mistral-canonical":{"litellm_provider":"mistral","mode":"chat","supports_reasoning":false,"aliases":["mistral/mistral-live"]},"mistral-live":{"litellm_provider":"mistral","mode":"chat","supports_reasoning":true}}"#;
    let chat = swapped_chat(&store, &deployment, source);
    let Err(OperationError::Parameters {
        source: ParameterError::Unsupported { names, .. },
    }) = XaiMistral.prepare(&chat, &deployment, &catalog())
    else {
        panic!("an explicit false must not fall back to the bare entry")
    };
    assert_eq!(names, ["reasoning_effort".to_owned()]);
}
