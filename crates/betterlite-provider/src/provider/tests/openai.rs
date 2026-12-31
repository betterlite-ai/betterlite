use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::embedding::{EmbeddingInput, EmbeddingRequest};
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use http::HeaderMap;
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::SecretString;
use tokio::runtime::Builder as RuntimeBuilder;
use url::Url;

use crate::hosted_platform_dispatch::gateway::HostedPlatform;
use crate::openai_dispatch::OpenAi;
use crate::operation::{
    ChatCompletion, ChatOperation, EmbeddingOperation, OperationError, OperationRequest,
    OperationResult,
};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::provider::{Adapter as _, Provider};
use crate::regional_host_dispatch::gateway::prepare::TEXT_COMPLETION_STREAM_ABSENT;
use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;

const STREAM_GIVEN: &str = r#"{"model":"g","messages":[],"stream":true}"#;

fn deployment() -> Deployment {
    Deployment {
        model: String::from("up"),
        api_base: String::from("http://127.0.0.1:9/v1"),
        endpoint: Url::parse("http://127.0.0.1:9/v1/chat/completions").expect("url"),
        api_key: Some(SecretString::from("configured-key")),
        authorization: None,
        organization: Some(String::from("org-1")),
        timeout: Duration::from_secs(30),
        max_retries: None,
        drop_params: None,
        additional_drop_params: Vec::new(),
        global_drop_params: false,
        openai_system_messages_first: false,
        provider_affinity_header: None,
        legacy: None,
        anthropic: None,
        regional: None,
        self_hosted: None,
        subscription: None,
        model_id: None,
        aws_environment: None,
    }
}

fn regional_runtime() -> RegionalRuntime {
    let proxy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).expect("a policy");
    let client = ProxiedClient::outbound(&Arc::new(proxy)).expect("a client");
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("model_list: []\n")
    .expect("a config");
    RegionalRuntime::new(
        &config,
        &client,
        Arc::new(ModelCatalog::default()),
        LiveSecrets {
            lookup: Arc::new(SecretLookup::environment_only()),
            environment: Arc::default(),
        },
    )
    .expect("runtime")
}

fn experimental_deployment() -> Deployment {
    let mut runtime = regional_runtime();
    runtime.hosted.experimental_handler = true;
    let mut entry = deployment();
    entry.regional = Some(Arc::new(runtime));
    entry
}

fn catalog() -> CatalogCapabilities {
    CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    }
}

fn parse(request: &str) -> ChatRequest {
    ChatRequest::parse(request.as_bytes()).expect("request")
}

fn header<'headers>(headers: &'headers HeaderMap, name: &str) -> Option<&'headers str> {
    headers.get(name)?.to_str().ok()
}

fn chat_prepared(entry: &Deployment, given: &str, stream: bool) -> PreparedRequest {
    let operation = if stream {
        OperationRequest::Stream(Box::new(ChatOperation {
            model: String::from("up"),
            request: parse(given),
            control: ControlOptions::default(),
        }))
    } else {
        OperationRequest::Chat(Box::new(ChatOperation {
            model: String::from("up"),
            request: parse(given),
            control: ControlOptions::default(),
        }))
    };
    OpenAi
        .prepare(&operation, entry, &catalog())
        .expect("prepared")
}

fn prepared_body(prepared: &PreparedRequest) -> JsonValue {
    let (PreparedRequest::Chat(sent) | PreparedRequest::Stream(sent)) = prepared else {
        panic!("a chat request prepares the chat request");
    };
    serde_json::from_slice(&sent.http.body).expect("body")
}

fn assert_body(given: &str, expected: &str) {
    let prepared = chat_prepared(&deployment(), given, false);
    let PreparedRequest::Chat(chat) = &prepared else {
        panic!("a buffered chat prepares the chat request");
    };
    let body: JsonValue = serde_json::from_slice(&chat.http.body).expect("body");
    let wanted: JsonValue = serde_json::from_str(expected).expect("expected");
    assert_eq!(body, wanted);
}

fn plain_chat() {
    assert_body(
        r#"{"model":"g","messages":[{"role":"user","content":"hi"}]}"#,
        r#"{"model":"up","messages":[{"role":"user","content":"hi"}]}"#,
    );
    let prepared = chat_prepared(&deployment(), r#"{"model":"g","messages":[]}"#, false);
    let PreparedRequest::Chat(chat) = &prepared else {
        panic!("a buffered chat prepares the chat request");
    };
    assert_eq!(
        chat.http.url.as_str(),
        "http://127.0.0.1:9/v1/chat/completions"
    );
    assert_eq!(
        header(&chat.http.headers, "accept"),
        Some("application/json")
    );
    assert_eq!(
        header(&chat.http.headers, "openai-organization"),
        Some("org-1")
    );
    assert_eq!(
        header(&chat.http.headers, "authorization"),
        Some("Bearer configured-key")
    );
}

fn mapped_params() {
    assert_body(
        r#"{"model":"g","messages":[],"temperature":0.2,"top_p":0.9}"#,
        r#"{"model":"up","messages":[],"temperature":0.2,"top_p":0.9}"#,
    );
}

fn forwarded_params() {
    assert_body(
        r#"{"model":"g","messages":[],"custom_field":7}"#,
        r#"{"model":"up","messages":[],"custom_field":7}"#,
    );
}

fn control_not_forwarded() {
    assert_body(
        r#"{"model":"g","messages":[],"stream_chunk_size":4}"#,
        r#"{"model":"up","messages":[]}"#,
    );
}

fn stream_request() {
    let prepared = chat_prepared(
        &deployment(),
        r#"{"model":"g","messages":[{"role":"user","content":"hi"}],"stream":true}"#,
        true,
    );
    let PreparedRequest::Stream(stream) = &prepared else {
        panic!("a stream request prepares the stream request");
    };
    let body: JsonValue = serde_json::from_slice(&stream.http.body).expect("body");
    let wanted: JsonValue = serde_json::from_str(
        r#"{"model":"up","messages":[{"role":"user","content":"hi"}],"stream":true}"#,
    )
    .expect("expected");
    assert_eq!(body, wanted);
    assert_eq!(
        header(&stream.http.headers, "accept"),
        Some("application/json")
    );
}

fn openai_backed(mut entry: Deployment) -> Deployment {
    entry.api_base = String::from("https://api.openai.com/v1");
    entry.endpoint = Url::parse("https://api.openai.com/v1/chat/completions").expect("url");
    entry
}

fn stream_options_follow_the_base() {
    let openai = openai_backed(deployment());
    let experimental = openai_backed(experimental_deployment());
    let wanted =
        |expected: &str| -> JsonValue { serde_json::from_str(expected).expect("expected") };
    assert_eq!(
        prepared_body(&chat_prepared(&openai, STREAM_GIVEN, true)),
        wanted(
            r#"{"model":"up","messages":[],"stream":true,"stream_options":{"include_usage":true}}"#
        )
    );
    assert_eq!(
        prepared_body(&chat_prepared(
            &openai,
            r#"{"model":"g","messages":[],"stream":true,"stream_options":{"include_usage":false}}"#,
            true,
        )),
        wanted(
            r#"{"model":"up","messages":[],"stream":true,"stream_options":{"include_usage":false}}"#
        )
    );
    assert_eq!(
        prepared_body(&chat_prepared(
            &openai,
            r#"{"model":"g","messages":[]}"#,
            false,
        )),
        wanted(r#"{"model":"up","messages":[]}"#)
    );
    assert_eq!(
        prepared_body(&chat_prepared(&experimental, STREAM_GIVEN, true)),
        wanted(r#"{"model":"up","messages":[],"stream":true}"#)
    );
}

fn experimental_buffered_chat_sends_the_stream_flag() {
    let body = prepared_body(&chat_prepared(
        &experimental_deployment(),
        r#"{"model":"g","messages":[{"role":"user","content":"hi"}]}"#,
        false,
    ));
    let wanted: JsonValue = serde_json::from_str(
        r#"{"model":"up","messages":[{"role":"user","content":"hi"}],"stream":false}"#,
    )
    .expect("expected");
    assert_eq!(body, wanted);
}

fn experimental_text_bridge_chat_omits_the_stream_flag() {
    let body = prepared_body(&chat_prepared(
        &experimental_deployment(),
        r#"{"model":"g","messages":[{"role":"user","content":"hi"}],"text_completion_stream_absent":true}"#,
        false,
    ));
    let JsonValue::Object(object) = body else {
        panic!("the body is a json object");
    };
    assert!(!object.contains_key("stream"));
    assert!(!object.contains_key(TEXT_COMPLETION_STREAM_ABSENT));
    assert_eq!(
        object.get("model"),
        Some(&JsonValue::Text(String::from("up")))
    );
}

fn experimental_hosted_chat_has_no_accept() {
    let mut entry = experimental_deployment();
    entry.model = String::from("sonar");
    let operation = OperationRequest::Chat(Box::new(ChatOperation {
        model: String::from("sonar"),
        request: parse(r#"{"model":"sonar","messages":[]}"#),
        control: ControlOptions::default(),
    }));
    let prepared = Provider::HostedPlatform(HostedPlatform::Perplexity)
        .prepare(&operation, &entry, &catalog())
        .expect("prepared hosted chat");
    let PreparedRequest::HostedPlatform(hosted) = prepared else {
        panic!("a hosted chat prepares the hosted request");
    };
    assert!(hosted.chat.http.headers.get("accept").is_none());
}

fn embedding_request() {
    let request = EmbeddingRequest {
        model: Some(String::from("client-embed")),
        input: EmbeddingInput::Text(String::from("hello")),
        encoding_format: None,
        dimensions: None,
        user: None,
        passthrough: IndexMap::new(),
    };
    let operation = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: String::from("text-embedding-3-small"),
        request,
    }));
    let prepared = OpenAi
        .prepare(&operation, &deployment(), &catalog())
        .expect("prepared");
    let PreparedRequest::Embedding(embedding) = &prepared else {
        panic!("an embedding request prepares the embedding request");
    };
    assert_eq!(
        embedding.http.url.as_str(),
        "http://127.0.0.1:9/v1/embeddings"
    );
    let body: JsonValue = serde_json::from_slice(&embedding.http.body).expect("body");
    let wanted: JsonValue =
        serde_json::from_str(r#"{"input":"hello","model":"text-embedding-3-small"}"#)
            .expect("expected");
    assert_eq!(body, wanted);
}

fn regional_deployment(configured: Option<&str>) -> Deployment {
    let mut entry = deployment();
    let mut runtime = regional_runtime();
    runtime.hosted.embedding_format = configured.map(str::to_owned);
    entry.regional = Some(Arc::new(runtime));
    entry
}

// carried is a row's format text the typed field cannot hold, which merged_request leaves in the passthrough
fn gateway_embedding(
    entry: &Deployment,
    body: &str,
    carried: Option<&str>,
) -> (HeaderMap, IndexMap<String, JsonValue>) {
    let mut request: EmbeddingRequest = serde_json::from_str(body).expect("an embedding request");
    if let Some(text) = carried {
        let format = String::from("encoding_format");
        request.passthrough.insert(format, serde_json::json!(text));
    }
    let operation = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: String::from("text-embedding-3-small"),
        request,
    }));
    let prepared = OpenAi
        .prepare(&operation, entry, &catalog())
        .expect("prepared");
    let PreparedRequest::Embedding(embedding) = prepared else {
        panic!("an embedding request prepares the embedding request");
    };
    let sent = serde_json::from_slice(&embedding.http.body).expect("body");
    (embedding.http.headers, sent)
}

// embedding()'s OpenAI branch: the request's format, then LITELLM_DEFAULT_EMBEDDING_ENCODING_FORMAT, and a none sentinel sends no field
#[rstest]
#[case::explicit_format(
    r#"{"input":"a","encoding_format":"base64"}"#,
    None,
    Some("float"),
    Some("base64")
)]
#[case::configured_default(r#"{"input":"a"}"#, None, Some("base64"), Some("base64"))]
#[case::configured_text_unchanged(r#"{"input":"a"}"#, None, Some("Float"), Some("Float"))]
#[case::none_sentinel(r#"{"input":"a"}"#, None, Some(" None "), None)]
#[case::unset_default(r#"{"input":"a"}"#, None, None, None)]
#[case::row_none_shadows_the_default(r#"{"input":"a"}"#, Some(" None "), Some("base64"), None)]
#[case::row_text_is_sent_as_given(
    r#"{"input":"a"}"#,
    Some("binary"),
    Some("base64"),
    Some("binary")
)]
#[case::empty_row_text_takes_the_default(
    r#"{"input":"a"}"#,
    Some(""),
    Some("base64"),
    Some("base64")
)]
fn the_gateway_embedding_resolves_the_encoding_format(
    #[case] body: &str,
    #[case] carried: Option<&str>,
    #[case] configured: Option<&str>,
    #[case] expected: Option<&str>,
) {
    let entry = regional_deployment(configured);
    let (_headers, sent) = gateway_embedding(&entry, body, carried);
    let format = sent.get("encoding_format").map(|value| {
        let JsonValue::Text(text) = value else {
            panic!("the format is text");
        };
        text.as_str()
    });
    assert_eq!(format, expected);
}

// main.py's mistral branch never reads LITELLM_DEFAULT_EMBEDDING_ENCODING_FORMAT, though Mistral sends through this transport
#[rstest]
#[case::mistral("mistral/mistral-embed", None)]
#[case::openai("text-embedding-3-small", Some("base64"))]
fn only_the_openai_branch_takes_the_configured_format(
    #[case] model: &str,
    #[case] expected: Option<&str>,
) {
    let mut entry = regional_deployment(Some("base64"));
    model.clone_into(&mut entry.model);
    let (_headers, sent) = gateway_embedding(&entry, r#"{"input":"a"}"#, None);
    let format = sent.get("encoding_format").map(|value| {
        let JsonValue::Text(text) = value else {
            panic!("the format is text");
        };
        text.as_str()
    });
    assert_eq!(format, expected);
}

// the SDK merges extra_body over the body it built, so its keys win over the typed fields
#[test]
fn the_extra_body_wins_over_the_typed_fields_on_the_openai_body() {
    let body = r#"{"input":"a","dimensions":4,"user":"call","extra_body":{"dimensions":8,"user":"extra"}}"#;
    let (_headers, sent) = gateway_embedding(&deployment(), body, None);
    let dimensions = sent
        .get("dimensions")
        .map(|value| serde_json::to_string(value).unwrap());
    assert_eq!(dimensions.as_deref(), Some("8"));
    assert!(matches!(sent.get("user"), Some(JsonValue::Text(text)) if text == "extra"));
    assert!(!sent.contains_key("extra_body"));
}

#[test]
fn a_gateway_embedding_without_a_regional_runtime_sends_only_the_requested_format() {
    let (_headers, sent) = gateway_embedding(&deployment(), r#"{"input":"a"}"#, None);
    assert!(!sent.contains_key("encoding_format"));
}

#[test]
fn the_gateway_embedding_sends_both_header_maps_as_headers_with_the_extra_map_winning() {
    let (headers, sent) = gateway_embedding(
        &deployment(),
        r#"{"input":"a","headers":{"x-shared":"base","x-base":"1"},"extra_headers":{"x-shared":"extra","x-extra":"2"},"default_headers":{"x-default":"3"}}"#,
        None,
    );
    assert_eq!(header(&headers, "x-shared"), Some("extra"));
    assert_eq!(header(&headers, "x-base"), Some("1"));
    assert_eq!(header(&headers, "x-extra"), Some("2"));
    assert_eq!(header(&headers, "x-default"), None);
    assert_eq!(
        header(&headers, "authorization"),
        Some("Bearer configured-key")
    );
    assert_eq!(
        sent.keys().map(String::as_str).collect::<Vec<_>>(),
        ["input", "model"]
    );
}

fn answer(status: u16, body: &str) -> Upstream {
    Upstream::Buffered(UpstreamResponse {
        status,
        headers: HeaderMap::new(),
        body: body.as_bytes().to_vec(),
    })
}

fn decode_chat() {
    let prepared = chat_prepared(&deployment(), r#"{"model":"g","messages":[]}"#, false);
    let decoded = OpenAi
        .decode(
            &prepared,
            answer(
                200,
                r#"{"id":"c1","object":"chat.completion","created":7,"model":"upstream","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":2,"total_tokens":3}}"#,
            ),
        )
        .expect("decoded");
    let OperationResult::Chat(ChatCompletion::OpenAi(completion)) = decoded else {
        panic!("the openai projection decodes to a chat completion");
    };
    assert_eq!(completion.model, "g");
    assert_eq!(completion.usage.total_tokens, 3);
}

fn decode_error() {
    let prepared = chat_prepared(&deployment(), r#"{"model":"g","messages":[]}"#, false);
    let refused = match OpenAi.decode(&prepared, answer(429, r#"{"error":{"message":"slow"}}"#)) {
        Ok(_answer) => panic!("an error status is a provider error"),
        Err(error) => error,
    };
    if let OperationError::Provider { response } = refused {
        assert_eq!(response.status, 429);
    } else {
        panic!("a provider status turns into a provider error");
    }
}

fn the_debug_text_hides_the_key() {
    let shown = format!(
        "{:?}",
        chat_prepared(&deployment(), r#"{"model":"g","messages":[]}"#, false)
    );
    assert!(!shown.contains("configured-key"));
    assert!(shown.contains("Sensitive"));
}

fn parallel_prepares_do_not_share_state() {
    let runtime = RuntimeBuilder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let (first, second) = runtime.block_on(async {
        tokio::join!(
            async {
                chat_prepared(
                    &deployment(),
                    r#"{"model":"client-a","messages":[{"role":"user","content":"a"}]}"#,
                    false,
                )
            },
            async {
                chat_prepared(
                    &deployment(),
                    r#"{"model":"client-b","messages":[{"role":"user","content":"b"}]}"#,
                    false,
                )
            },
        )
    });
    let PreparedRequest::Chat(first_chat) = &first else {
        panic!("the first request prepares a chat");
    };
    let PreparedRequest::Chat(second_chat) = &second else {
        panic!("the second request prepares a chat");
    };
    assert_eq!(first_chat.client_model.as_deref(), Some("client-a"));
    assert_eq!(second_chat.client_model.as_deref(), Some("client-b"));
    assert_ne!(first_chat.http.body, second_chat.http.body);
}

#[rstest]
#[case::plain_chat(plain_chat)]
#[case::mapped_params(mapped_params)]
#[case::forwarded_params(forwarded_params)]
#[case::control_not_forwarded(control_not_forwarded)]
#[case::stream_request(stream_request)]
#[case::stream_options_follow_the_base(stream_options_follow_the_base)]
#[case::experimental_stream_flag(experimental_buffered_chat_sends_the_stream_flag)]
#[case::experimental_text_bridge(experimental_text_bridge_chat_omits_the_stream_flag)]
#[case::experimental_hosted_accept(experimental_hosted_chat_has_no_accept)]
#[case::embedding_request(embedding_request)]
#[case::decode_chat(decode_chat)]
#[case::decode_error(decode_error)]
#[case::debug_hides_key(the_debug_text_hides_the_key)]
#[case::parallel_prepares(parallel_prepares_do_not_share_state)]
fn provider_framework_tests_behavior(#[case] check: fn()) {
    check();
}
