#![cfg(test)]

use betterlite_config::vertex::VertexDispatchSettings;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use crate::chat::MockSettings;
use crate::chat::deployment::{ChatDeployment, OpenAiDefaults, Provider};
use crate::chat::execution::ChatExecutor;
use crate::chat::response::ChatResponse;
use crate::openai_base_config::CatalogCapabilities;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::mock_response::failure::MockError;
use betterlite_config::sections::mock_response::selection::MockPlan;
use betterlite_config::sections::mock_response::{MockResponse, UsageDefaults};
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use serde_json::Number;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use uuid::Uuid;

use super::{
    EmbeddingError, EmbeddingInput, EmbeddingRecord, EmbeddingRequest, EmbeddingResponse,
    EmbeddingUsage, EmbeddingVector, EncodingFormat, PromptTokensDetails, ResponseRow, post,
};

#[rstest::rstest]
#[case::zero("0")]
#[case::negative("-0.375")]
#[case::precise("0.1234567890123456789")]
fn similarity_round_trips_as_a_number(#[case] wire: &str) {
    let embedding: EmbeddingVector = serde_json::from_str(wire).unwrap();
    let EmbeddingVector::Score(score) = &embedding else {
        panic!("a score must stay numeric");
    };
    assert_eq!(score.value, wire.parse::<Number>().unwrap());
    assert_eq!(serde_json::to_string(&embedding).unwrap(), wire);
}

#[test]
fn similarity_ids_are_independent_of_batch_positions() {
    let last = r#"{"object":"embedding","embedding":-0.375,"index":18446744073709551615}"#;
    let body = format!(
        r#"{{"object":"list","model":"m","data":[{{"object":"embedding","embedding":[1],"index":2}},{last}],"usage":{{"prompt_tokens":0,"total_tokens":0}}}}"#
    );
    let response: EmbeddingResponse = serde_json::from_str(&body).unwrap();
    let [vector, score] = response.data.as_slice() else {
        panic!("expected both rows");
    };
    assert_eq!(vector.index, 2);
    assert_eq!(score.wire().index, u64::MAX);
    let wide: ResponseRow<u64> = serde_json::from_str(last).unwrap();
    assert_eq!(serde_json::to_string(&wide).unwrap(), last);
    let single = EmbeddingRecord::try_from(wide).unwrap();
    assert_eq!(score, &single);
    let next = EmbeddingRecord::try_from(ResponseRow {
        object: single.object,
        embedding: single.embedding,
        index: 3_u64,
    })
    .unwrap();
    assert_eq!(next.index, 3);
    assert_eq!(next.wire().index, 3);
}

#[rstest::rstest]
#[case::above_u32(0x0001_0000_0000)]
#[case::with_low_bits(0x0001_0000_0009)]
#[case::maximum(u64::MAX)]
fn embedding_response_round_trips_wide_indices(#[case] index: u64) {
    let wire = format!(
        r#"{{"object":"list","data":[{{"object":"embedding","index":{index},"embedding":0.25}}],"model":"m","usage":{{"prompt_tokens":0,"total_tokens":0}}}}"#
    );
    let response: EmbeddingResponse = serde_json::from_str(&wire).unwrap();
    let round_trip = serde_json::to_string(&response).unwrap();
    let decoded: EmbeddingResponse = serde_json::from_str(&round_trip).unwrap();
    assert_eq!(decoded.data[0].wire().index, index);
    assert_eq!(decoded, response);
}

#[test]
fn vectors_still_require_a_batch_index() {
    let body = r#"{"object":"embedding","embedding":[1],"index":4294967296}"#;
    let row: ResponseRow<u64> = serde_json::from_str(body).unwrap();
    EmbeddingRecord::try_from(row).unwrap_err();
}

#[rstest::rstest]
#[case::floats("[1,0.25]")]
#[case::base64(r#""AQID""#)]
fn vector_records_round_trip(#[case] embedding: &str) {
    let wire = format!(r#"{{"object":"embedding","embedding":{embedding},"index":4294967295}}"#);
    let record: EmbeddingRecord = serde_json::from_str(&wire).unwrap();
    assert_eq!(record.index, u32::MAX);
    assert_eq!(serde_json::to_string(&record).unwrap(), wire);
}

#[rstest::rstest]
#[case::legacy(r#"{"cached_tokens":2,"audio_tokens":0}"#)]
#[case::image(r#"{"cached_tokens":null,"audio_tokens":null,"text_tokens":null,"image_tokens":null,"video_tokens":null,"image_count":1}"#)]
#[case::query(r#"{"cached_tokens":null,"audio_tokens":null,"text_tokens":null,"image_tokens":null,"video_tokens":null,"query_count":2}"#)]
#[case::both(r#"{"cached_tokens":null,"audio_tokens":null,"text_tokens":null,"image_tokens":null,"video_tokens":null,"image_count":0,"query_count":0}"#)]
#[case::tokens(r#"{"cached_tokens":0,"audio_tokens":1,"text_tokens":2,"image_tokens":3,"video_tokens":4,"image_count":1}"#)]
fn prompt_details_omit_only_absent_counts(#[case] wire: &str) {
    let details: PromptTokensDetails = serde_json::from_str(wire).unwrap();
    assert_eq!(serde_json::to_string(&details).unwrap(), wire);
}

#[test]
fn null_counts_keep_legacy_details() {
    let wire = r#"{"cached_tokens":2,"audio_tokens":0,"image_count":null,"query_count":null}"#;
    let details: PromptTokensDetails = serde_json::from_str(wire).unwrap();
    assert_eq!(
        serde_json::to_string(&details).unwrap(),
        r#"{"cached_tokens":2,"audio_tokens":0}"#
    );
}

#[test]
fn parses_embedding_response_vectors() {
    let floats: EmbeddingVector = serde_json::from_str("[0.1,0.2]").expect("float vector");
    let base64: EmbeddingVector = serde_json::from_str("\"AQID\"").expect("base64 vector");
    assert!(matches!(floats, EmbeddingVector::Floats(values) if values.len() == 2));
    assert!(matches!(base64, EmbeddingVector::Base64(value) if value == "AQID"));
}

#[rstest::rstest]
#[case::mock_delay("mock_delay")]
#[case::mock_timeout("mock_timeout")]
fn refuses_the_gated_mock_testing_params(#[case] name: &str) {
    let body = format!(r#"{{"input":"x","{name}":true}}"#);
    let error = EmbeddingRequest::parse(body.as_bytes()).expect_err("gated parameter");
    assert!(matches!(error, EmbeddingError::Unsupported { name: refused } if refused == name));
}

#[test]
fn parses_embedding_string_input() {
    let request =
        EmbeddingRequest::parse(br#"{"model":"m","input":"hello","encoding_format":"base64"}"#)
            .expect("embedding request");
    assert_eq!(request.input, EmbeddingInput::Text(String::from("hello")));
    assert_eq!(request.encoding_format, Some(EncodingFormat::Base64));
}

#[test]
fn parses_embedding_arrays_and_tokens() {
    let strings = EmbeddingRequest::parse(br#"{"input":["a","b"]}"#).expect("string array request");
    assert_eq!(
        strings.input,
        EmbeddingInput::Texts(vec![String::from("a"), String::from("b")])
    );
    let tokens = EmbeddingRequest::parse(br#"{"input":[[1,2],[3]]}"#).expect("token array request");
    assert_eq!(
        tokens.input,
        EmbeddingInput::TokenLists(vec![vec![1, 2], vec![3]])
    );
}

#[test]
fn rejects_embedding_deployments_without_openai_support_or_keys() {
    let loader = ConfigLoader {
        lookup: BTreeMap::new(),
    };
    let config = loader
        .load(
            "model_list:\n  - model_name: unsupported\n    litellm_params: {model: anthropic/claude}\n  - model_name: missing-key\n    litellm_params: {model: openai/embed}\n",
        )
        .expect("embedding deployment config");
    let deployments: Vec<ChatDeployment> = config
        .model_list
        .iter()
        .map(|entry| {
            ChatDeployment::resolve(entry, &OpenAiDefaults::default()).expect("deployment")
        })
        .collect();
    let request = EmbeddingRequest::parse(br#"{"input":"hello"}"#).unwrap();
    assert!(matches!(
        post(&deployments[0], &request),
        Err(EmbeddingError::UnsupportedProvider { .. })
    ));
    assert!(matches!(
        post(&deployments[1], &request),
        Err(EmbeddingError::MissingApiKey)
    ));
}

#[test]
fn accepts_embedding_openai_deployment_with_key() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(
        "model_list:\n  - model_name: embed\n    litellm_params: {model: openai/embed, api_key: key}\n",
    )
    .expect("embedding deployment config");
    let deployment = ChatDeployment::resolve(
        config.model_list.first().expect("deployment"),
        &OpenAiDefaults::default(),
    )
    .expect("deployment");
    let request = EmbeddingRequest::parse(br#"{"input":"hello"}"#).unwrap();
    let outgoing = post(&deployment, &request).expect("servable embedding");
    let body: EmbeddingRequest = serde_json::from_slice(&outgoing.body).unwrap();
    assert_eq!(body.model.as_deref(), Some("embed"));
    assert!(matches!(deployment.provider, Provider::OpenAi { .. }));
}

#[tokio::test]
async fn reports_embedding_provider_failures() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let base = format!("http://{}", listener.local_addr().expect("address"));
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("connection");
        stream
            .write_all(
                b"HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}",
            )
            .await
            .expect("response");
    });
    let (executor, deployment) = embedding_executor(&base, ", api_key: key");
    let request = EmbeddingRequest::parse(br#"{"input":"hello"}"#).expect("request");
    let result = super::send(&executor, &deployment, &request).await;
    assert!(matches!(result, Err(EmbeddingError::Provider { .. })));
    tasks
        .join_next()
        .await
        .expect("responder")
        .expect("responder");
}

// the executor tests own the mock decision; the real content builders live in betterlite-core
fn unused_chat(
    _plan: &MockPlan<'_>,
    _usage: UsageDefaults,
    _model: &str,
    _id: &str,
    _created: u64,
) -> Result<ChatResponse, MockError> {
    Err(MockError::InternalServerError)
}

fn unused_embedding(
    _response: Option<&MockResponse>,
    _model: &str,
) -> Result<EmbeddingResponse, MockError> {
    Err(MockError::EmbeddingFailure)
}

fn fixed_clock() -> u64 {
    1_700_000_000
}

fn fixed_id() -> Uuid {
    Uuid::from_u128(7)
}

fn embedding_executor(base: &str, api_key: &str) -> (ChatExecutor, ChatDeployment) {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&format!(
        "model_list:\n  - model_name: embed\n    litellm_params: {{model: openai/embed, api_base: {base}{api_key}}}\n"
    ))
    .expect("config");
    let deployment = ChatDeployment::resolve(
        config.model_list.first().expect("deployment"),
        &OpenAiDefaults::default(),
    )
    .expect("deployment");
    let policy = Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap());
    let executor = ChatExecutor {
        vertex_dispatch_settings: VertexDispatchSettings::default(),
        vertex_chat: None,
        client: ProxiedClient::outbound(&policy).expect("client"),
        deployments: vec![deployment.clone()],
        catalog: CatalogCapabilities {
            chat_models: BTreeSet::new(),
            text_models: BTreeSet::new(),
        },
        random: Mutex::new(StdRng::seed_from_u64(1)),
        clock: fixed_clock,
        next_id: fixed_id,
        mock: MockSettings::default(),
        mock_chat: unused_chat,
        mock_embedding: unused_embedding,
        redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("redactor"),
        model_cost: Arc::default(),
    };
    (executor, deployment)
}

async fn reply_to_request(listener: TcpListener, response: &str) -> String {
    let (mut stream, _) = listener.accept().await.expect("connection");
    let mut received = Vec::new();
    let mut chunk = [0_u8; 1024];
    while !received.windows(4).any(|window| window == b"\r\n\r\n") {
        let read = stream.read(&mut chunk).await.expect("request");
        received.extend_from_slice(&chunk[..read]);
    }
    stream
        .write_all(response.as_bytes())
        .await
        .expect("response");
    String::from_utf8(received).expect("head")
}

#[rstest::rstest]
#[case::basic_beats_the_api_key("user:pass@", ", api_key: key", None, "Basic dXNlcjpwYXNz")]
#[case::userinfo_needs_no_api_key("user:pass@", "", None, "Basic dXNlcjpwYXNz")]
#[case::the_api_key_is_the_bearer_without_userinfo("", ", api_key: key", None, "Bearer key")]
#[case::a_plain_override_drops_the_basic_header(
    "user:pass@",
    ", api_key: key",
    Some(""),
    "Bearer key"
)]
#[case::an_override_brings_its_own_basic_header(
    "",
    ", api_key: key",
    Some("other:pass@"),
    "Basic b3RoZXI6cGFzcw=="
)]
#[tokio::test]
async fn http_boundaries_url_boundary_tests_behavior(
    #[case] userinfo: &str,
    #[case] api_key: &str,
    #[case] override_userinfo: Option<&str>,
    #[case] expected: &str,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let (executor, mut deployment) =
        embedding_executor(&format!("http://{userinfo}{address}/v1"), api_key);
    if let Some(prefix) = override_userinfo {
        deployment
            .override_base(&format!("http://{prefix}{address}/v2"))
            .expect("override");
    }
    let request = EmbeddingRequest::parse(br#"{"input":"hello"}"#).expect("request");
    let (head, result) = tokio::join!(
        reply_to_request(
            listener,
            "HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        ),
        super::send(&executor, &deployment, &request)
    );
    assert!(matches!(result, Err(EmbeddingError::Provider { .. })));
    let path = if override_userinfo.is_some() {
        "/v2"
    } else {
        "/v1"
    };
    assert!(
        head.starts_with(&format!("POST {path}/embeddings HTTP/1.1")),
        "{head}"
    );
    assert_eq!(head.matches("authorization:").count(), 1, "{head}");
    assert!(
        head.contains(&format!("authorization: {expected}")),
        "{head}"
    );
}

#[test]
fn embedding_post_preserves_fields() {
    let (_, deployment) = embedding_executor("https://provider.test/v1/", ", api_key: key");
    let mut request = EmbeddingRequest::parse(
        br#"{"model":"alias","input":[1,2],"dimensions":2,"user":"reader","encoding_format":"float",
             "mock_response":"local","mock_tool_calls":[],"extra":"kept"}"#,
    )
    .expect("request");
    request
        .passthrough
        .insert(String::from("model"), serde_json::json!("shadow"));
    let original = request.clone();
    let outgoing = post(&deployment, &request).expect("post");
    assert_eq!(request, original);
    assert_eq!(outgoing.url.as_str(), "https://provider.test/v1/embeddings");
    let body: EmbeddingRequest = serde_json::from_slice(&outgoing.body).expect("upstream body");
    assert_eq!(body.model.as_deref(), Some("embed"));
    assert_eq!(body.input, request.input);
    assert_eq!(body.dimensions, Some(2));
    assert_eq!(body.user.as_deref(), Some("reader"));
    assert_eq!(body.encoding_format, Some(EncodingFormat::Float));
    assert_eq!(body.passthrough.len(), 1);
    assert_eq!(body.passthrough.get("extra").unwrap(), "kept");
}

#[rstest::rstest]
#[case::alias(Some("alias"), "alias")]
#[case::provider(None, "upstream")]
#[tokio::test]
async fn embedding_response_model_mapping(#[case] requested: Option<&str>, #[case] expected: &str) {
    let wire = r#"{"object":"list","data":[{"object":"embedding","index":0,"embedding":[0.25,-1]}],"model":"upstream","usage":{"prompt_tokens":2,"total_tokens":2}}"#;
    let response: EmbeddingResponse = serde_json::from_str(wire).expect("response");
    let reply = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{wire}",
        wire.len()
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (executor, deployment) = embedding_executor(&base, ", api_key: key");
    let mut request = EmbeddingRequest::parse(br#"{"input":"hello"}"#).unwrap();
    request.model = requested.map(str::to_owned);
    let (_, outcome) = tokio::join!(
        reply_to_request(listener, &reply),
        super::send(&executor, &deployment, &request)
    );
    let mapped = outcome.unwrap().response;
    assert_eq!(mapped.model, expected);
    assert_eq!(mapped.data, response.data);
    assert_eq!(mapped.usage, response.usage);
    assert_eq!(mapped.object, "list");
    assert_eq!(mapped.usage.completion_tokens, 0);
    assert_eq!(mapped.usage.completion_tokens_details, None);
    assert_eq!(mapped.usage.prompt_tokens_details, None);
}

#[tokio::test]
async fn configured_embedding_mock_keeps_the_requested_model() {
    let (mut executor, deployment) = embedding_executor("http://127.0.0.1:1", ", api_key: key");
    let scores = vec![Number::from(2_u32)];
    executor.mock.responses.insert(
        deployment.model_id.clone(),
        MockResponse::Numbers(scores.clone()),
    );
    executor.mock_embedding = |mock, model| {
        let Some(MockResponse::Numbers(values)) = mock else {
            return Err(MockError::EmbeddingFailure);
        };
        Ok(EmbeddingResponse {
            object: String::from("list"),
            data: vec![EmbeddingRecord {
                object: String::from("embedding"),
                embedding: EmbeddingVector::Floats(values.clone()),
                index: 0,
            }],
            model: model.to_owned(),
            usage: EmbeddingUsage {
                prompt_tokens: 0,
                completion_tokens: 0,
                completion_tokens_details: None,
                prompt_tokens_details: None,
                total_tokens: 0,
            },
        })
    };
    let request = EmbeddingRequest::parse(br#"{"model":"alias","input":"hello"}"#).unwrap();
    let outcome = super::send(&executor, &deployment, &request).await.unwrap();
    assert_eq!(outcome.response.model, "alias");
    assert_eq!(
        outcome.response.data[0].embedding,
        EmbeddingVector::Floats(scores)
    );
    assert_eq!(outcome.upstream.status, 200);
    assert_eq!(outcome.upstream_time, Duration::ZERO);
}

#[rstest::rstest]
fn replays_the_embedding_corpus(#[files("fuzz/corpus/embedding/*")] path: PathBuf) {
    let bytes = fs::read(path).expect("corpus file");
    let _request = EmbeddingRequest::parse(&bytes);
    let _response = serde_json::from_slice::<EmbeddingResponse>(&bytes);
}

#[rstest::rstest]
#[case::malformed("{")]
#[case::missing_input(r#"{"model":"embed"}"#)]
#[case::mixed_input(r#"{"input":["text",2]}"#)]
#[case::negative_token(r#"{"input":[-1]}"#)]
#[case::overflow_token(r#"{"input":[4294967296]}"#)]
#[case::bad_encoding(r#"{"input":"text","encoding_format":false}"#)]
fn rejects_invalid_embedding_input(#[case] body: &str) {
    assert!(matches!(
        EmbeddingRequest::parse(body.as_bytes()),
        Err(EmbeddingError::Body { .. })
    ));
}

#[test]
fn preserves_custom_embedding_format() {
    let body = r#"{"input":"text","encoding_format":"binary"}"#;
    let request = EmbeddingRequest::parse(body.as_bytes()).unwrap();
    assert_eq!(request.encoding_format, None);
    assert_eq!(serde_json::to_string(&request).unwrap(), body);
}
