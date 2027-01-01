use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_core::api::subscription_dispatch::SubscriptionRuntime;
use betterlite_http::proxy::outbound::OutboundRequest;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Recorded;
use betterlite_http_fixture::server::serve;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::embedding::{EmbeddingInput, EmbeddingRequest};
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_openai::request::EmbeddingRow;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use http::HeaderMap;
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::SecretString;
use tokio::runtime::Builder as RuntimeBuilder;
use url::Url;

use crate::compatible_providers::Compatible;
use crate::embedding_rerank_providers::EmbeddingRerank;
use crate::hosted_platform_dispatch::gateway::HostedPlatform;
use crate::openai_dispatch::OpenAi;
use crate::openai_dispatch::headers::{Transport, merged_request};
use crate::operation::embedding::{Supported, checked_request};
use crate::operation::{
    ChatCompletion, ChatOperation, EmbeddingOperation, OperationError, OperationRequest,
    OperationResult,
};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::provider::subscription::Subscription;
use crate::provider::{Adapter as _, Provider};
use crate::regional_host_dispatch::gateway::Regional;
use crate::regional_host_dispatch::gateway::prepare::TEXT_COMPLETION_STREAM_ABSENT;
use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;
use crate::studio_dispatch::Gemini;
use crate::xai_mistral::XaiMistral;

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

fn prepared_embedding(
    entry: &Deployment,
    request: EmbeddingRequest,
) -> (HeaderMap, IndexMap<String, JsonValue>) {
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

// the transport alone, as Mistral, Nebius and Wandb reach it
fn gateway_embedding(entry: &Deployment, body: &str) -> (HeaderMap, IndexMap<String, JsonValue>) {
    let request: EmbeddingRequest = serde_json::from_str(body).expect("an embedding request");
    prepared_embedding(entry, request)
}

// the server's OpenAI order; carried is a row's format text the typed field cannot hold, which merged_request leaves in the passthrough
fn checked_embedding(entry: &Deployment, body: &str, carried: Option<&str>) -> Option<String> {
    let mut request: EmbeddingRequest = serde_json::from_str(body).expect("an embedding request");
    if let Some(text) = carried {
        let format = String::from("encoding_format");
        request.passthrough.insert(format, serde_json::json!(text));
    }
    let checked = checked_request(&request, "openai", entry).expect("the params pass");
    let (_headers, sent) = prepared_embedding(entry, checked);
    sent_format(&sent)
}

fn sent_format(sent: &IndexMap<String, JsonValue>) -> Option<String> {
    sent.get("encoding_format").map(|value| {
        let JsonValue::Text(text) = value else {
            panic!("the format is text");
        };
        text.clone()
    })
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
    let format = checked_embedding(&entry, body, carried);
    assert_eq!(format.as_deref(), expected);
}

// only main.py's openai branch reads LITELLM_DEFAULT_EMBEDDING_ENCODING_FORMAT, whatever the upstream model is called
#[rstest]
#[case::openai("text-embedding-3-small")]
#[case::openai_named_like_mistral("mistral/mistral-embed")]
fn an_openai_deployment_takes_the_configured_format(#[case] model: &str) {
    let mut entry = regional_deployment(Some("base64"));
    model.clone_into(&mut entry.model);
    let format = checked_embedding(&entry, r#"{"input":"a"}"#, None);
    assert_eq!(format.as_deref(), Some("base64"));
}

fn compatible_embedding(slug: &str, body: &str) -> IndexMap<String, JsonValue> {
    let operation = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: String::from("embed-model"),
        request: serde_json::from_str(body).expect("an embedding request"),
    }));
    let adapter = Compatible::from_slug(slug).expect("a compatible host");
    let entry = regional_deployment(Some("base64"));
    let prepared = adapter
        .prepare(&operation, &entry, &catalog())
        .expect("prepared");
    let PreparedRequest::Embedding(embedding) = prepared else {
        panic!("an embedding request prepares the embedding request");
    };
    serde_json::from_slice(&embedding.http.body).expect("body")
}

// main.py's nebius and wandb branches never read the configured format, and utils.py keeps extra_body from naming another model
#[rstest]
#[case::nebius("nebius")]
#[case::wandb("wandb")]
fn the_openai_compatible_hosts_skip_the_default_and_keep_their_model(#[case] slug: &str) {
    let sent = compatible_embedding(
        slug,
        r#"{"input":"a","extra_body":{"model":"other","custom":1}}"#,
    );
    assert_eq!(sent_format(&sent), None);
    assert!(matches!(sent.get("model"), Some(JsonValue::Text(model)) if model == "embed-model"));
    assert!(sent.contains_key("custom"));
}

#[rstest]
#[case::supported(
    br#"{"input":"a","encoding_format":"base64_int8"}"#,
    Some("base64_int8")
)]
#[case::removed(
    br#"{"input":"a","encoding_format":"base64_int8","additional_drop_params":["encoding_format"]}"#,
    None
)]
fn perplexity_sends_only_the_retained_format(#[case] body: &[u8], #[case] expected: Option<&str>) {
    let entry = regional_deployment(Some("float"));
    let request = EmbeddingRequest::parse(body).unwrap();
    let operation = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: entry.model.clone(),
        request: checked_request(&request, "perplexity", &entry).unwrap(),
    }));
    let prepared = Provider::HostedPlatform(HostedPlatform::Perplexity)
        .prepare(&operation, &entry, &catalog())
        .unwrap();
    let PreparedRequest::Embedding(embedding) = prepared else {
        panic!("Perplexity prepares an embedding");
    };
    let sent = serde_json::from_slice(&embedding.http.body).unwrap();
    assert_eq!(sent_format(&sent).as_deref(), expected);
}

#[test]
fn mistral_never_takes_the_configured_format() {
    let mut entry = regional_deployment(Some("base64"));
    entry.model = String::from("mistral/mistral-embed");
    let operation = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: String::from("mistral-embed"),
        request: serde_json::from_str(r#"{"input":"a"}"#).expect("an embedding request"),
    }));
    let prepared = XaiMistral
        .prepare(&operation, &entry, &catalog())
        .expect("prepared");
    let PreparedRequest::Embedding(embedding) = prepared else {
        panic!("a mistral embedding prepares the embedding request");
    };
    let sent = serde_json::from_slice(&embedding.http.body).expect("body");
    assert_eq!(sent_format(&sent), None);
}

// the SDK merges extra_body over the body it built, so its keys win over the typed fields
#[test]
fn the_extra_body_wins_over_the_typed_fields_on_the_openai_body() {
    let body = r#"{"input":"a","dimensions":4,"user":"call","extra_body":{"dimensions":8,"user":"extra"}}"#;
    let (_headers, sent) = gateway_embedding(&deployment(), body);
    let dimensions = sent
        .get("dimensions")
        .map(|value| serde_json::to_string(value).unwrap());
    assert_eq!(dimensions.as_deref(), Some("8"));
    assert!(matches!(sent.get("user"), Some(JsonValue::Text(text)) if text == "extra"));
    assert!(!sent.contains_key("extra_body"));
}

#[test]
fn the_transport_alone_sends_only_the_requested_format() {
    let (_headers, sent) =
        gateway_embedding(&regional_deployment(Some("base64")), r#"{"input":"a"}"#);
    assert!(!sent.contains_key("encoding_format"));
}

#[test]
fn the_gateway_embedding_sends_both_header_maps_as_headers_with_the_extra_map_winning() {
    let (headers, sent) = gateway_embedding(
        &deployment(),
        r#"{"input":"a","headers":{"x-shared":"base","x-base":"1"},"extra_headers":{"x-shared":"extra","x-extra":"2"},"default_headers":{"x-default":"3"}}"#,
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

// main.py hands the SDK the row's merged headers, so the transport writes them over the prepared request's own
#[test]
fn the_transport_headers_reach_the_prepared_embedding() {
    let operation = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: String::from("text-embedding-3-small"),
        request: serde_json::from_str(r#"{"input":"a"}"#).expect("an embedding request"),
    }));
    let prepared = OpenAi
        .prepare(&operation, &deployment(), &catalog())
        .expect("prepared");
    let transport = Transport {
        token: None,
        extra_headers: None,
        headers: BTreeMap::from([(String::from("x-row"), String::from("1"))]),
        caller: BTreeMap::new(),
    };
    let applied = transport.apply(prepared).expect("the headers apply");
    let PreparedRequest::Embedding(embedding) = applied else {
        panic!("the embedding stays an embedding");
    };
    assert_eq!(header(&embedding.http.headers, "x-row"), Some("1"));
    assert_eq!(
        header(&embedding.http.headers, "authorization"),
        Some("Bearer configured-key")
    );
}

#[test]
fn embedding_headers_leave_prepared_chat_requests_unchanged() {
    let prepared = chat_prepared(&deployment(), r#"{"model":"g","messages":[]}"#, false);
    let transport = Transport {
        token: None,
        extra_headers: None,
        headers: BTreeMap::from([(String::from("x-row"), String::from("1"))]),
        caller: BTreeMap::new(),
    };
    let PreparedRequest::Chat(chat) = transport.apply(prepared).unwrap() else {
        panic!("expected the original chat request");
    };
    assert_eq!(header(&chat.http.headers, "x-row"), None);
    assert_eq!(
        header(&chat.http.headers, "authorization"),
        Some("Bearer configured-key")
    );
}

#[rstest]
#[case::cohere("cohere", "embed-v4.0", true)]
#[case::cohere_chat("cohere_chat", "embed-v4.0", true)]
#[case::voyage_ignores_caller_headers("voyage", "voyage-3", false)]
#[tokio::test]
async fn embedding_adapter_redacts_credentials_in_prepared_and_http_request_logs(
    #[case] slug: &str,
    #[case] model: &str,
    #[case] forwarded: bool,
) {
    let adapter = EmbeddingRerank::from_slug(slug).unwrap();
    let provider = Provider::EmbeddingRerank(adapter);
    let mut entry = regional_deployment(None);
    model.clone_into(&mut entry.model);
    let given = EmbeddingRequest::parse(
        br#"{"input":"hi","headers":{"x-api-key":"caller-secret","X-Auth-Token":"caller-token","x-trace":"visible"}}"#,
    )
    .unwrap();
    let (merged, transport) = merged_request(&given, EmbeddingRow::default()).unwrap();
    let operation = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: entry.model.clone(),
        request: checked_request(&merged, slug, &entry).unwrap(),
    }));
    let prepared = transport
        .prepare(&provider, &operation, &mut entry, &catalog())
        .await
        .unwrap();
    let PreparedRequest::EmbeddingRerank(call) = prepared else {
        panic!("expected an embedding family request");
    };
    let debug = format!("{call:?}");
    assert!(!debug.contains("headers"));
    assert!(!debug.contains("x-trace"));
    check_embedding_log(&debug, OutboundRequest::from(&call), forwarded);
}

fn check_embedding_log(debug: &str, outbound: OutboundRequest, forwarded: bool) {
    assert_eq!(
        header(&outbound.headers, "x-api-key"),
        forwarded.then_some("caller-secret")
    );
    assert_eq!(
        header(&outbound.headers, "x-auth-token"),
        forwarded.then_some("caller-token")
    );
    assert!(
        outbound
            .headers
            .get("authorization")
            .unwrap()
            .is_sensitive()
    );
    if forwarded {
        assert!(outbound.headers.get("x-api-key").unwrap().is_sensitive());
        assert!(outbound.headers.get("x-auth-token").unwrap().is_sensitive());
    }
    let log = format!("{outbound:?}");
    assert_eq!(log.contains("visible"), forwarded);
    let http = outbound.into_http().unwrap();
    let body = str::from_utf8(http.body()).unwrap();
    assert!(!body.contains("headers"));
    let messages = format!("{debug} {log} {http:?} {body}");
    assert!(!messages.contains("configured-key"));
    assert!(!messages.contains("caller-secret"));
    assert!(!messages.contains("caller-token"));
}

#[test]
fn cohere_native_options_override_mapped_names_without_sending_client_controls() {
    let adapter = EmbeddingRerank::from_slug("cohere").unwrap();
    let mut entry = regional_deployment(None);
    entry.model = String::from("embed-v4.0");
    let request = EmbeddingRequest::parse(
        br#"{"input":"hi","dimensions":768,"output_dimension":512,"encoding_format":"int8",
             "embedding_types":["uint8"],"input_type":"search_query","truncate":"START",
             "user":"ignored","drop_params":true,"additional_drop_params":["user"],"api_type":"custom",
             "client_secret":"private","azure_ad_token":"token","default_headers":{"x-trace":"1"}}"#,
    )
    .unwrap();
    let operation = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: entry.model.clone(),
        request,
    }));
    let prepared = adapter.prepare(&operation, &entry, &catalog()).unwrap();
    let PreparedRequest::EmbeddingRerank(call) = prepared else {
        panic!("expected Cohere embedding");
    };
    let http = OutboundRequest::from(&call).into_http().unwrap();
    let sent: JsonValue = serde_json::from_slice(http.body()).unwrap();
    let expected: JsonValue = serde_json::from_str(
        r#"{"model":"embed-v4.0","texts":["hi"],"output_dimension":512,
            "embedding_types":["uint8"],"input_type":"search_query","truncate":"START"}"#,
    )
    .unwrap();
    assert_eq!(sent, expected);
}

#[test]
fn copilot_maps_only_dimensions_left_after_call_drops() {
    let proxy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(proxy)).unwrap();
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("{}")
    .unwrap();
    let mut entry = deployment();
    entry.subscription = Some(Arc::new(SubscriptionRuntime::new(
        &config,
        &client,
        Arc::default(),
    )));
    let adapter = Subscription::GithubCopilot;
    assert!(Supported::should_check(adapter.slug(), &entry.model, false));
    let given = EmbeddingRequest::parse(
        br#"{"input":"hi","dimensions":8,"additional_drop_params":["dimensions"]}"#,
    )
    .unwrap();
    let operation = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: entry.model.clone(),
        request: checked_request(&given, adapter.slug(), &entry).unwrap(),
    }));
    let prepared = adapter.prepare(&operation, &entry, &catalog()).unwrap();
    let PreparedRequest::Subscription(call) = prepared else {
        panic!("expected Copilot embedding");
    };
    let sent: BTreeMap<String, JsonValue> = serde_json::from_slice(&call.body).unwrap();
    assert!(sent.contains_key("input"));
    assert!(!sent.contains_key("dimensions"));
}

// utils.py lays native options over the mapped dimensions, and llm_http_handler.py merges extra_body over the finished body
#[rstest]
#[case::contextual_query(
    br#"{"input":"hi","input_type":"query","dimensions":8}"#,
    r#"{"model":"voyage-context-3","inputs":["hi"],"input_type":"query","output_dimension":8}"#
)]
#[case::native_dimension_wins(
    br#"{"input":"hi","input_type":"query","dimensions":1024,"output_dimension":512}"#,
    r#"{"model":"voyage-context-3","inputs":["hi"],"input_type":"query","output_dimension":512}"#
)]
#[case::extra_body_at_the_top(
    br#"{"input":"hi","extra_body":{"chunk_size":1024}}"#,
    r#"{"model":"voyage-context-3","inputs":["hi"],"enable_auto_chunking":true,"chunk_size":1024,"input_type":"document"}"#
)]
fn voyage_lays_native_options_and_extra_body_over_the_request(
    #[case] input: &[u8],
    #[case] wire: &str,
) {
    let adapter = EmbeddingRerank::from_slug("voyage").unwrap();
    let mut entry = regional_deployment(None);
    entry.model = String::from("voyage-context-3");
    let given = EmbeddingRequest::parse(input).unwrap();
    let operation = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: entry.model.clone(),
        request: checked_request(&given, "voyage", &entry).unwrap(),
    }));
    let prepared = adapter.prepare(&operation, &entry, &catalog()).unwrap();
    let PreparedRequest::EmbeddingRerank(call) = prepared else {
        panic!("expected Voyage embedding");
    };
    let http = OutboundRequest::from(&call).into_http().unwrap();
    let sent: JsonValue = serde_json::from_slice(http.body()).unwrap();
    assert_eq!(sent, serde_json::from_str::<JsonValue>(wire).unwrap());
}

async fn recorded_embedding(
    provider: &Provider,
    slug: &str,
    model: &str,
    input: &[u8],
) -> Recorded {
    let upstream = serve(reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let mut entry = regional_deployment(None);
    entry.api_base = format!("http://{}/v1", upstream.address);
    entry.endpoint = Url::parse(&format!("{}/chat/completions", entry.api_base)).unwrap();
    model.clone_into(&mut entry.model);
    let request = EmbeddingRequest::parse(input).unwrap();
    let (merged, mut transport) = merged_request(&request, EmbeddingRow::default()).unwrap();
    let mut checked = checked_request(&merged, slug, &entry).unwrap();
    transport.route(slug, &mut checked).unwrap();
    let operation = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: entry.model.clone(),
        request: checked,
    }));
    let prepared = transport
        .prepare(provider, &operation, &mut entry, &catalog())
        .await
        .unwrap();
    let proxy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(proxy)).unwrap();
    provider.execute(&client, &prepared, &entry).await.unwrap();
    upstream.finish().unwrap()
}

#[rstest]
#[case::fireworks(
    Provider::HostedPlatform(HostedPlatform::FireworksAi),
    "fireworks_ai",
    "nomic-embed-text-v1"
)]
#[case::mistral(Provider::XaiMistral(XaiMistral), "mistral", "mistral/mistral-embed")]
#[tokio::test]
async fn shared_embedding_transports_omit_headers_for_fireworks_and_mistral(
    #[case] provider: Provider,
    #[case] slug: &str,
    #[case] model: &str,
) {
    let input =
        br#"{"input":"hi","headers":{"x-base":"base"},"extra_headers":{"x-trace":"extra"}}"#;
    let sent = recorded_embedding(&provider, slug, model, input).await;
    let head = sent.head.to_lowercase();
    assert!(!head.contains("x-base"), "{head}");
    assert!(!head.contains("x-trace"), "{head}");
    assert!(!sent.body.contains("headers"), "{}", sent.body);
}

#[tokio::test]
async fn volcengine_drops_the_invalid_format_under_the_calls_policy() {
    let provider = Provider::Regional(Regional::Volcengine);
    let input = br#"{"input":"hi","encoding_format":"int8","drop_params":true,"extra_headers":{"x-api-key":"regional-value"}}"#;
    let sent = recorded_embedding(&provider, "volcengine", "doubao-embedding", input).await;
    let head = sent.head.to_lowercase();
    assert!(head.contains("x-api-key: regional-value"));
    assert!(!sent.body.contains("encoding_format"), "{}", sent.body);
    assert!(!sent.body.contains("drop_params"), "{}", sent.body);
}

// utils.py checks Volcengine's OpenAI names only, and llm_http_handler.py merges extra_body over the finished body
#[rstest]
#[case::strict("")]
#[case::dropping(r#","drop_params":true"#)]
#[tokio::test]
async fn volcengine_lays_extra_body_over_the_checked_request(#[case] policy: &str) {
    let provider = Provider::Regional(Regional::Volcengine);
    let input = format!(r#"{{"input":"hi","user":"call","extra_body":{{"user":"u"}}{policy}}}"#);
    let sent = recorded_embedding(
        &provider,
        "volcengine",
        "doubao-embedding",
        input.as_bytes(),
    )
    .await;
    let body: JsonValue = serde_json::from_str(&sent.body).unwrap();
    let expected = r#"{"model":"doubao-embedding","input":["hi"],"user":"u"}"#;
    assert_eq!(body, serde_json::from_str::<JsonValue>(expected).unwrap());
}

// main.py's Mistral arm sends the mapped format text as given, so the OpenAI none sentinel never applies
#[tokio::test]
async fn mistral_sends_a_literal_none_format() {
    let provider = Provider::XaiMistral(XaiMistral);
    let input = br#"{"input":"hi","encoding_format":"none"}"#;
    let sent = recorded_embedding(&provider, "mistral", "mistral/mistral-embed", input).await;
    assert!(
        sent.body.contains(r#""encoding_format":"none""#),
        "{}",
        sent.body
    );
    assert!(!sent.body.contains("extra_body"), "{}", sent.body);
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

#[rstest]
#[case::studio(Provider::Gemini(Gemini), "text-embedding-004")]
#[case::regional(Provider::Regional(Regional::Dashscope), "text-embedding-v4")]
fn prepared_embeddings_hide_all_header_values(#[case] provider: Provider, #[case] model: &str) {
    let mut entry = regional_deployment(None);
    model.clone_into(&mut entry.model);
    let operation = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: model.to_owned(),
        request: EmbeddingRequest::parse(br#"{"input":"hi","extra_headers":{"x-api-key":"sensitive-key","x-trace":"sensitive-trace"}}"#).unwrap(),
    }));
    let prepared = provider.prepare(&operation, &entry, &catalog()).unwrap();
    let printed = format!("{prepared:?}");
    assert!(printed.contains("x-api-key"));
    assert!(printed.contains("x-trace"));
    assert!(!printed.contains("sensitive-key"));
    assert!(!printed.contains("sensitive-trace"));
}

#[test]
fn openai_like_debug_omits_the_encoded_header_map() {
    let operation = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: String::from("embed"),
        request: EmbeddingRequest::parse(br#"{"input":"hi","headers":{"x-trace":"private"}}"#)
            .unwrap(),
    }));
    let prepared = Compatible::from_slug("openai_like")
        .unwrap()
        .prepare(&operation, &deployment(), &catalog())
        .unwrap();
    let printed = format!("{prepared:?}");
    assert!(printed.contains("provider"));
    assert!(!printed.contains("private"));
    assert!(!printed.contains("body"));
}
