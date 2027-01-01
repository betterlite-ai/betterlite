use std::collections::BTreeMap;
use std::iter::repeat_n;
use std::str::from_utf8;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_http::error::HttpError;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::controls::call_params::DropParams;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::decisions::Json;
use betterlite_models::params::ParameterError;
use betterlite_openai::chat::deployment::{ChatDeployment, OpenAiDefaults};
use betterlite_openai::cohere_streams::CohereStreamVersion;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use futures_util::StreamExt as _;
use futures_util::stream;
use rstest::rstest;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::timeout;

use super::*;
use crate::azure_dispatch::call::Composition;
use crate::operation::{ChatOperation, EmbeddingOperation, OperationRequest};
use crate::provider::Provider;
use crate::regional_host_dispatch::gateway::RegionalResult;
use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;

// the client's own body names the model, so the answer is restamped to it
const CLIENT_CHAT: &str = r#"{"model":"g","messages":[{"role":"user","content":"hi"}]}"#;
const POLICY_CHAT: &[u8] =
    br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"logprobs":true}"#;
const PROVIDER_FIELD_CHAT: &[u8] =
    br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"k":5}"#;

const V1_STREAM: &str = concat!(
    "{\"text\":\"\"}\n",
    "{\"text\":\"hello\"}\n",
    "{\"is_finished\":true,\"finish_reason\":\"COMPLETE\"}\n",
);
// httpx's aiter_lines strips the CRLF that the v1 transport yields, so the decoder must see the JSON alone
const V1_CRLF_STREAM: &str = concat!(
    "{\"text\":\"\"}\r\n",
    "{\"text\":\"hello\"}\r\n",
    "{\"is_finished\":true,\"finish_reason\":\"COMPLETE\"}\r\n",
);
const V2_TEXT_STREAM: &str = concat!(
    "{\"type\":\"message-start\",\"delta\":{\"message\":{\"role\":\"assistant\"}}}\n",
    "{\"type\":\"content-delta\",\"delta\":{\"message\":{\"content\":{\"text\":\"hello\"}}}}\n",
    "{\"event\":\"message-end\",\"data\":{\"delta\":{\"finish_reason\":\"COMPLETE\",\"usage\":{\"tokens\":{\"input_tokens\":1,\"output_tokens\":2}}}}}\n",
);
const V2_TOOL_STREAM: &str = concat!(
    "{\"type\":\"message-start\",\"delta\":{\"message\":{\"role\":\"assistant\"}}}\n",
    "{\"type\":\"tool-call-delta\",\"delta\":{\"tool_calls\":[{\"id\":\"call-1\",\"name\":\"weather\",\"arguments\":\"{\\\"city\\\":\\\"Paris\\\"}\"}]}}\n",
    "{\"event\":\"message-end\",\"data\":{\"delta\":{\"finish_reason\":\"TOOL_CALL\",\"usage\":{\"tokens\":{\"input_tokens\":1,\"output_tokens\":2}}}}}\n",
);

const V1_CITED: &str = r#"{"text":"hi","citations":[{"start":0,"end":2,"text":"hi"}],"meta":{"billed_units":{"input_tokens":2,"output_tokens":1}}}"#;
const V1_NULL_CITATIONS: &str = r#"{"text":"hi","citations":null,"meta":{"billed_units":{"input_tokens":2,"output_tokens":1}}}"#;
const V2_TOOL_CALLS: &str = r#"{"message":{"tool_calls":[{"id":"call-1","type":"function","function":{"name":"f","arguments":"{}"},"custom":{"x":1}},{"id":"call-2","type":"function","function":{"arguments":"{}"}}]},"usage":{"tokens":{"input_tokens":1,"output_tokens":2}}}"#;
const V2_FINISH: &str = r#"{"message":{"content":[{"type":"text","text":"hi"}]},"usage":{"tokens":{"input_tokens":1,"output_tokens":2}}}"#;

fn composition() -> Arc<Composition> {
    Arc::new(Composition::default())
}

fn runtime_with(entries: &[(&str, &str)]) -> Arc<RegionalRuntime> {
    let lookup: BTreeMap<String, String> = entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let config = ConfigLoader {
        lookup: lookup.clone(),
    }
    .load("model_list: []\n")
    .unwrap();
    let secrets = LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(lookup)),
    };
    Arc::new(
        RegionalRuntime::new(
            &config,
            &client(),
            Arc::new(ModelCatalog::default()),
            secrets,
        )
        .unwrap(),
    )
}

fn listed(litellm_model: &str, api_base: &str, api_key: Option<&str>) -> ChatDeployment {
    ChatDeployment::resolve(
        &ModelDeployment {
            model_name: String::from("g"),
            litellm_params: LiteLlmParams {
                ssl_verify: None,
                model: Some(litellm_model.to_owned()),
                api_base: Some(api_base.to_owned()),
                api_key: api_key.map(key),
                api_version: None,
                timeout: None,
                stream_timeout: None,
                max_retries: None,
                rpm: None,
                tpm: None,
                weight: None,
            },
            model_info: ModelInfo::default(),
        },
        &OpenAiDefaults::default(),
    )
    .expect("the deployment")
}

// the provider and deployment the server builds for a family slug, with the one runtime it owns
fn routed(
    litellm_model: &str,
    api_base: &str,
    api_key: Option<&str>,
    environment: &[(&str, &str)],
) -> (Provider, Deployment) {
    let resolved = listed(litellm_model, api_base, api_key);
    let provider =
        Provider::from_deployment(&resolved, &composition()).expect("the family provider");
    let mut deployed = Deployment::from_chat(&resolved);
    deployed.regional = Some(runtime_with(environment));
    (provider, deployed)
}

fn leaf_model(litellm_model: &str) -> &str {
    litellm_model.split_once('/').expect("the slug").1
}

async fn loopback() -> TcpListener {
    TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the loopback upstream")
}

fn base_for(listener: &TcpListener, suffix: &str) -> String {
    format!(
        "http://{}{suffix}",
        listener.local_addr().expect("the address")
    )
}

fn assert_request_line(sent: &str, path: &str) {
    assert!(
        sent.starts_with(&format!("POST {path} HTTP/1.1")),
        "the {path} request line"
    );
}

fn assert_bearer(sent: &str, api_key: &str) {
    let bearer = format!("authorization: bearer {api_key}");
    assert!(
        sent.to_ascii_lowercase().contains(&bearer),
        "the {api_key} bearer"
    );
}

fn chat_request(model: &str, body: &[u8], stream: bool) -> OperationRequest {
    let call = ChatOperation {
        model: model.to_owned(),
        request: ChatRequest::parse(body).expect("the chat request"),
        control: ControlOptions::default(),
    };
    if stream {
        OperationRequest::Stream(Box::new(call))
    } else {
        OperationRequest::Chat(Box::new(call))
    }
}

fn embedding_request(model: &str) -> OperationRequest {
    OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: model.to_owned(),
        request: serde_json::from_str(r#"{"model":"g","input":"hi"}"#)
            .expect("the embedding request"),
    }))
}

fn prepared_call(prepared: PreparedRequest) -> EmbeddingRerankPrepared {
    let PreparedRequest::EmbeddingRerank(call) = prepared else {
        panic!("the family prepared call");
    };
    call
}

async fn exchange(
    listener: &TcpListener,
    provider: &Provider,
    request: &OperationRequest,
    deployed: &Deployment,
    reply: &'static str,
) -> (String, OperationResult) {
    let prepared = provider
        .prepare(request, deployed, &catalog())
        .expect("the prepared request");
    let (sent, answer) = timeout(EXCHANGE, async {
        tokio::join!(serve(listener, 200, reply.as_bytes()), async {
            let upstream = provider
                .execute(&client(), &prepared, deployed)
                .await
                .expect("the upstream answer");
            provider.decode(&prepared, upstream)
        })
    })
    .await
    .expect("the exchange");
    (sent, answer.expect("the decoded answer"))
}

fn answered(litellm_model: &str, reply: &str) -> ChatResponse {
    let (provider, deployed) = routed(litellm_model, "https://host", Some("key"), &[]);
    let request = chat_request(&deployed.model, CLIENT_CHAT.as_bytes(), false);
    let prepared = provider
        .prepare(&request, &deployed, &catalog())
        .expect("the chat request");
    chat_answer(decode(&prepared_call(prepared), 200, reply).expect("the answer"))
}

// a chat answer read back as JSON, so a test checks what a client receives for these fields
fn serialized(response: &ChatResponse) -> Json {
    serde_json::from_str(&serde_json::to_string(response).expect("the answer text"))
        .expect("the answer json")
}

fn field<'json>(json: &'json Json, name: &str) -> &'json Json {
    let Json::Object(fields) = json else {
        panic!("the {name} object");
    };
    fields.get(name).unwrap_or_else(|| panic!("the {name} key"))
}

fn items(json: &Json) -> &[Json] {
    let Json::List(items) = json else {
        panic!("the items list");
    };
    items
}

fn text(json: &Json) -> &str {
    let Json::Text(text) = json else {
        panic!("the text value");
    };
    text
}

fn number(json: &Json) -> i64 {
    let Json::Number(number) = json else {
        panic!("the number value");
    };
    number.as_i64().expect("the integer value")
}

fn tool_calls(answer: &Json) -> &[Json] {
    let choice = &items(field(answer, "choices"))[0];
    items(field(field(choice, "message"), "tool_calls"))
}

fn delta_field(chunk: &Json) -> &Json {
    let choice = &items(field(chunk, "choices"))[0];
    field(choice, "delta")
}

fn chunk_content(chunk: &Json) -> Option<&str> {
    let Json::Object(delta) = delta_field(chunk) else {
        panic!("the chunk delta");
    };
    match delta.get("content") {
        None | Some(Json::Null) => None,
        Some(Json::Text(content)) => Some(content),
        Some(_) => panic!("the chunk content"),
    }
}

fn chunk_tool_names(chunk: &Json) -> Vec<&str> {
    let Json::Object(delta) = delta_field(chunk) else {
        panic!("the chunk delta");
    };
    let Some(Json::List(calls)) = delta.get("tool_calls") else {
        return Vec::new();
    };
    calls
        .iter()
        .filter_map(|call| {
            let Json::Object(fields) = call else {
                return None;
            };
            let Some(Json::Object(function)) = fields.get("function") else {
                return None;
            };
            match function.get("name") {
                Some(Json::Text(name)) => Some(name.as_str()),
                Some(_) | None => None,
            }
        })
        .collect()
}

fn frame_json(frame: &[u8]) -> Json {
    let line = from_utf8(frame).expect("the frame text");
    let payload = line
        .strip_prefix("data: ")
        .expect("the frame prefix")
        .trim_end();
    serde_json::from_str(payload).expect("the frame json")
}

async fn stream_frames(result: Result<OperationResult, OperationError>) -> Vec<Json> {
    let OperationResult::Regional(RegionalResult::Stream(frames)) =
        result.expect("the stream answer")
    else {
        panic!("the regional stream");
    };
    frames
        .map(|frame| frame_json(&frame.expect("the frame")))
        .collect()
        .await
}

fn check_stream(answers: &[Json], tool_call: bool) {
    assert!(!answers.is_empty(), "the stream frames");
    for chunk in answers {
        assert_eq!(text(field(chunk, "object")), "chat.completion.chunk");
    }
    let content: String = answers.iter().filter_map(chunk_content).collect();
    let names: Vec<&str> = answers.iter().flat_map(chunk_tool_names).collect();
    if tool_call {
        assert_eq!(content, "");
        assert!(names.contains(&"weather"), "the tool call name");
    } else {
        assert_eq!(content, "hello");
        assert!(names.is_empty(), "no tool calls");
    }
    let finish = answers.last().expect("the finish chunk");
    let choice = &items(field(finish, "choices"))[0];
    assert_eq!(text(field(choice, "finish_reason")), "stop");
}

#[rstest]
#[case::cohere("cohere")]
#[case::cohere_chat("cohere_chat")]
#[case::voyage("voyage")]
#[case::jina_ai("jina_ai")]
#[case::infinity("infinity")]
fn family_slugs(#[case] slug: &str) {
    let provider = Provider::from_slug(slug, &composition()).expect("the family slug");
    let Provider::EmbeddingRerank(adapter) = &provider else {
        panic!("the {slug} family");
    };
    assert_eq!(adapter.provider.to_string(), slug);
}

#[rstest]
#[case::mistral("mistral")]
#[case::voyage_ai("voyage_ai")]
#[case::uppercase("COHERE")]
fn foreign_slugs(#[case] slug: &str) {
    let provider = Provider::from_slug(slug, &composition());
    assert!(
        !matches!(provider, Ok(Provider::EmbeddingRerank(_))),
        "the {slug} slug stays outside the family"
    );
}

#[derive(Clone, Copy, Debug)]
enum Ask {
    Chat,
    Embedding,
}

impl Ask {
    fn request(self, model: &str) -> OperationRequest {
        match self {
            Self::Chat => chat_request(model, CLIENT_CHAT.as_bytes(), false),
            Self::Embedding => embedding_request(model),
        }
    }

    fn check(self, answer: OperationResult) {
        match self {
            Self::Chat => {
                let decoded = chat_answer(answer);
                assert_eq!(decoded.model, "g");
                assert_eq!(decoded.choices[0].message.content.as_deref(), Some("hello"));
            }
            Self::Embedding => {
                let decoded = embedding_answer(answer);
                assert_eq!(decoded.model, "g");
                assert!(!decoded.data.is_empty(), "the embedding records");
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Route {
    litellm_model: &'static str,
    suffix: &'static str,
    path: &'static str,
    api_key: &'static str,
    ask: Ask,
    reply: &'static str,
}

#[rstest]
#[case::cohere_chat_v2(Route {
    litellm_model: "cohere_chat/v2/command-r",
    suffix: "",
    path: "/",
    api_key: "key",
    ask: Ask::Chat,
    reply: V2_CHAT_REPLY,
})]
#[case::cohere_chat_v1(Route {
    litellm_model: "cohere_chat/v1/command-r",
    suffix: "/v1/chat",
    path: "/v1/chat",
    api_key: "key",
    ask: Ask::Chat,
    reply: V1_CHAT_REPLY,
})]
#[case::cohere_embedding(Route {
    litellm_model: "cohere/embed-v4.0",
    suffix: "/v2/embed",
    path: "/v2/embed",
    api_key: "key",
    ask: Ask::Embedding,
    reply: COHERE_EMBEDDING_REPLY,
})]
#[case::voyage_embedding(Route {
    litellm_model: "voyage/voyage-3",
    suffix: "",
    path: "/embeddings",
    api_key: "voyage-key",
    ask: Ask::Embedding,
    reply: VOYAGE_EMBEDDING_REPLY,
})]
#[case::jina_embedding(Route {
    litellm_model: "jina_ai/jina-embeddings-v3",
    suffix: "/v1",
    path: "/v1/embeddings",
    api_key: "jina-key",
    ask: Ask::Embedding,
    reply: JINA_EMBEDDING_REPLY,
})]
#[case::infinity_embedding(Route {
    litellm_model: "infinity/bge-small",
    suffix: "",
    path: "/embeddings",
    api_key: "infinity-key",
    ask: Ask::Embedding,
    reply: INFINITY_EMBEDDING_REPLY,
})]
#[tokio::test]
async fn routed_requests(#[case] route: Route) {
    let listener = loopback().await;
    let base = base_for(&listener, route.suffix);
    let (provider, deployed) = routed(route.litellm_model, &base, Some(route.api_key), &[]);
    assert!(matches!(&provider, Provider::EmbeddingRerank(_)));
    assert_eq!(deployed.model, leaf_model(route.litellm_model));
    let request = route.ask.request(&deployed.model);
    let (sent, answer) = exchange(&listener, &provider, &request, &deployed, route.reply).await;
    assert_request_line(&sent, route.path);
    assert_bearer(&sent, route.api_key);
    route.ask.check(answer);
}

// the shared embeddings usage has no field for Cohere's text and image token split, so it writes null
#[test]
fn cohere_embedding_usage_writes_null_prompt_details() {
    let (provider, deployed) = routed("cohere/embed-v4.0", "https://host", Some("key"), &[]);
    let request = embedding_request(&deployed.model);
    let prepared = prepared_call(
        provider
            .prepare(&request, &deployed, &catalog())
            .expect("the embedding request"),
    );
    let answer = embedding_answer(
        decode(&prepared, 200, COHERE_EMBEDDING_REPLY).expect("the embedding answer"),
    );
    let json: Json =
        serde_json::from_str(&serde_json::to_string(&answer).expect("the answer text"))
            .expect("the answer json");
    assert_eq!(
        field(field(&json, "usage"), "prompt_tokens_details"),
        &Json::Null
    );
}

// not one of the four transforms reports response headers, so a buffered answer carries none for the routes to forward
#[tokio::test]
async fn buffered_answers_carry_no_provider_headers() {
    let listener = loopback().await;
    let base = base_for(&listener, "/v2/chat");
    let (provider, deployed) = routed("cohere/command-r", &base, Some("key"), &[]);
    let request = chat_request(&deployed.model, CLIENT_CHAT.as_bytes(), false);
    let prepared = provider
        .prepare(&request, &deployed, &catalog())
        .expect("the chat request");
    let (_, upstream) = timeout(EXCHANGE, async {
        tokio::join!(serve(&listener, 200, V2_FINISH.as_bytes()), async {
            provider.execute(&client(), &prepared, &deployed).await
        })
    })
    .await
    .expect("the exchange");
    assert!(
        upstream.expect("the upstream answer").headers().is_empty(),
        "a buffered family answer forwards no provider headers"
    );
}

#[test]
fn a_deployment_without_the_gateway_runtime_stays_unavailable() {
    let resolved = listed("cohere/command-r", "https://host/v2/chat", Some("key"));
    let chosen = Provider::from_deployment(&resolved, &composition()).expect("the family provider");
    let deployed = Deployment::from_chat(&resolved);
    assert!(deployed.regional.is_none());
    let request = chat_request(&deployed.model, CLIENT_CHAT.as_bytes(), false);
    let refused = chosen.prepare(&request, &deployed, &catalog());
    assert!(
        matches!(
            refused,
            Err(OperationError::UnavailableAdapter { provider }) if provider == "cohere"
        ),
        "the cohere refusal"
    );
}

#[rstest]
#[case::v1_text("v1/command-r", "/v1/chat", "/v1/chat", V1_STREAM, false)]
#[case::v1_crlf("v1/command-r", "/v1/chat", "/v1/chat", V1_CRLF_STREAM, false)]
#[case::v2_text("v2/command-r", "", "/", V2_TEXT_STREAM, false)]
#[case::v2_tool_call("v2/command-r", "", "/", V2_TOOL_STREAM, true)]
#[tokio::test]
async fn streamed_chat(
    #[case] model: &str,
    #[case] suffix: &str,
    #[case] path: &str,
    #[case] reply: &'static str,
    #[case] tool_call: bool,
) {
    let listener = loopback().await;
    let base = base_for(&listener, suffix);
    let litellm_model = format!("cohere_chat/{model}");
    let (provider, deployed) = routed(&litellm_model, &base, Some("key"), &[]);
    let request = chat_request(&deployed.model, CLIENT_CHAT.as_bytes(), true);
    let prepared = provider
        .prepare(&request, &deployed, &catalog())
        .expect("the stream request");
    let (sent, result) = timeout(EXCHANGE, async {
        tokio::join!(serve(&listener, 200, reply.as_bytes()), async {
            let upstream = provider
                .execute(&client(), &prepared, &deployed)
                .await
                .expect("the upstream stream");
            provider.decode(&prepared, upstream)
        })
    })
    .await
    .expect("the exchange");
    assert_request_line(&sent, path);
    assert!(sent.contains("\"stream\":true"), "the stream flag");
    check_stream(&stream_frames(result).await, tool_call);
}

// a provider that never sends a newline cannot grow the gateway's buffer past the decoder's 1 MiB line
#[tokio::test]
async fn a_line_over_the_byte_limit_ends_the_stream() {
    let line = vec![b'x'; 0x0010_0001_usize];
    let body = stream::iter([Ok::<Vec<u8>, HttpError>(line)])
        .chain(stream::pending())
        .boxed();
    let mut chunks = super::super::stream::chunks(CohereStreamVersion::V1, body);
    let first = timeout(EXCHANGE, chunks.next())
        .await
        .expect("the over-long line ends the read");
    let Some(Err(error)) = first else {
        panic!("the over-long line is refused");
    };
    assert!(error.to_string().contains("1048576"), "{error}");
}

// a line is answered as soon as its read completes, without waiting for the rest of the body
#[tokio::test]
async fn a_completed_line_arrives_before_the_body_ends() {
    let body = stream::iter([Ok::<Vec<u8>, HttpError>(b"{\"text\":\"hello\"}\n".to_vec())])
        .chain(stream::pending())
        .boxed();
    let mut chunks = super::super::stream::chunks(CohereStreamVersion::V1, body);
    let first = timeout(EXCHANGE, chunks.next())
        .await
        .expect("the completed line arrives before the body ends");
    assert!(matches!(first, Some(Ok(_))), "the completed line");
}

// the line the read completed still reaches the client before the error for the line it left open
#[tokio::test]
async fn a_line_before_the_over_long_one_still_arrives() {
    let mut read = b"{\"text\":\"hello\"}\n".to_vec();
    read.extend(repeat_n(b'x', 0x0010_0001_usize));
    let body = stream::iter([Ok::<Vec<u8>, HttpError>(read)]).boxed();
    let mut chunks = super::super::stream::chunks(CohereStreamVersion::V1, body);
    let ahead = timeout(EXCHANGE, chunks.next())
        .await
        .expect("the completed line arrives");
    assert!(matches!(ahead, Some(Ok(_))), "the completed line");
    let after = timeout(EXCHANGE, chunks.next())
        .await
        .expect("the over-long line is refused");
    assert!(matches!(after, Some(Err(_))), "the over-long line");
}

#[rstest]
#[case::voyage("voyage/voyage-3", "voyage")]
#[case::jina_ai("jina_ai/jina-embeddings-v3", "jina_ai")]
#[case::infinity("infinity/bge-small", "infinity")]
#[tokio::test]
async fn chat_on_an_embedding_provider(#[case] litellm_model: &str, #[case] slug: &str) {
    let listener = loopback().await;
    let base = base_for(&listener, "");
    let (chosen, deployed) = routed(litellm_model, &base, Some("key"), &[]);
    let request = chat_request(&deployed.model, CLIENT_CHAT.as_bytes(), false);
    let refused = chosen.prepare(&request, &deployed, &catalog());
    assert!(
        matches!(
            refused,
            Err(OperationError::UnknownProvider { provider }) if provider == slug
        ),
        "the {slug} chat refusal"
    );
    let accepted = timeout(Duration::from_millis(50), listener.accept()).await;
    assert!(accepted.is_err(), "no upstream call for the {slug} chat");
}

#[derive(Clone, Copy, Debug)]
enum Policy {
    Unsupported,
    Dropped,
    Forwarded,
}

fn check_policy(prepared: Result<PreparedRequest, OperationError>, policy: Policy) {
    match policy {
        Policy::Unsupported => {
            let Err(OperationError::Parameters {
                source: ParameterError::Unsupported { names, .. },
            }) = prepared
            else {
                panic!("the refused parameter");
            };
            assert_eq!(names, vec![String::from("logprobs")]);
        }
        Policy::Dropped => {
            let call = prepared_call(prepared.expect("the dropped parameter"));
            assert!(
                body_of(&call).get("logprobs").is_none(),
                "the dropped logprobs"
            );
        }
        Policy::Forwarded => {
            let call = prepared_call(prepared.expect("the provider field"));
            assert_eq!(number_field(&body_of(&call), "k"), Some(5));
        }
    }
}

#[rstest]
#[case::unsupported_refused(Policy::Unsupported)]
#[case::dropped_with_drop_params(Policy::Dropped)]
#[case::provider_field_forwarded(Policy::Forwarded)]
#[test]
fn chat_parameter_policy(#[case] policy: Policy) {
    let (provider, mut deployed) =
        routed("cohere_chat/v2/command-r", "https://host", Some("key"), &[]);
    let body: &[u8] = match policy {
        Policy::Unsupported | Policy::Dropped => POLICY_CHAT,
        Policy::Forwarded => PROVIDER_FIELD_CHAT,
    };
    if matches!(policy, Policy::Dropped) {
        deployed.drop_params = Some(DropParams::Flag(true));
    }
    let request = chat_request(&deployed.model, body, false);
    let prepared = provider.prepare(&request, &deployed, &catalog());
    check_policy(prepared, policy);
}

#[derive(Clone, Copy, Debug)]
enum Answer {
    V1Citations,
    V1NullCitations,
    V2ToolCallIndex,
    V2ToolCallExtraKeys,
    V2ToolCallWithoutName,
    FinishReasonStop,
}

impl Answer {
    fn respond(self) -> ChatResponse {
        match self {
            Self::V1Citations => answered("cohere_chat/v1/command-r", V1_CITED),
            Self::V1NullCitations => answered("cohere_chat/v1/command-r", V1_NULL_CITATIONS),
            Self::V2ToolCallIndex | Self::V2ToolCallExtraKeys | Self::V2ToolCallWithoutName => {
                answered("cohere_chat/v2/command-r", V2_TOOL_CALLS)
            }
            Self::FinishReasonStop => answered("cohere_chat/v2/command-r", V2_FINISH),
        }
    }

    fn check(self, json: &Json) {
        match self {
            Self::V1Citations => {
                let citations = items(field(json, "citations"));
                assert_eq!(citations.len(), 1);
                assert_eq!(text(field(&citations[0], "text")), "hi");
            }
            Self::V1NullCitations => assert_eq!(field(json, "citations"), &Json::Null),
            Self::V2ToolCallIndex => {
                let calls = tool_calls(json);
                assert!(calls.len() > 1, "the two tool calls");
                assert_eq!(number(field(&calls[0], "index")), 0);
                assert_eq!(number(field(&calls[1], "index")), 1);
            }
            Self::V2ToolCallExtraKeys => {
                let calls = tool_calls(json);
                assert_eq!(number(field(field(&calls[0], "custom"), "x")), 1);
            }
            Self::V2ToolCallWithoutName => {
                let calls = tool_calls(json);
                let Json::Object(function) = field(&calls[1], "function") else {
                    panic!("the function object");
                };
                // the proxy serializes with exclude_none, so the name the transform left out writes no key
                assert!(!function.contains_key("name"), "{:?}", calls[1]);
            }
            Self::FinishReasonStop => {
                let choice = &items(field(json, "choices"))[0];
                assert_eq!(text(field(choice, "finish_reason")), "stop");
                // the shared answer types always write these holders, and the Cohere transforms never set one
                let Json::Object(choice_fields) = field(choice, "provider_specific_fields") else {
                    panic!("the choice provider fields");
                };
                assert!(choice_fields.is_empty(), "the empty choice provider fields");
                let message = field(choice, "message");
                let refusal = field(field(message, "provider_specific_fields"), "refusal");
                assert_eq!(refusal, &Json::Null);
            }
        }
    }
}

#[rstest]
#[case::v1_citations(Answer::V1Citations)]
#[case::v1_null_citations(Answer::V1NullCitations)]
#[case::v2_tool_call_index(Answer::V2ToolCallIndex)]
#[case::v2_tool_call_extra_keys(Answer::V2ToolCallExtraKeys)]
#[case::v2_tool_call_without_name(Answer::V2ToolCallWithoutName)]
#[case::finish_reason_stop(Answer::FinishReasonStop)]
#[test]
fn cohere_answer_fields(#[case] answer: Answer) {
    let response = answer.respond();
    answer.check(&serialized(&response));
}

#[rstest]
#[case::cohere("cohere/command-r", "COHERE_API_KEY", "cohere-env", false)]
#[case::voyage("voyage/voyage-3", "VOYAGE_API_KEY", "voyage-env", true)]
#[case::jina("jina_ai/jina-embeddings-v3", "JINA_AI_API_KEY", "jina-env", true)]
#[case::infinity("infinity/bge-small", "INFINITY_API_KEY", "infinity-env", true)]
#[tokio::test]
async fn family_key_chains(
    #[case] litellm_model: &str,
    #[case] name: &str,
    #[case] value: &str,
    #[case] embedding: bool,
) {
    let environment = [("OPENAI_API_KEY", "openai-env"), (name, value)];
    let (provider, mut deployed) = routed(litellm_model, "https://host", None, &environment);
    let request = if embedding {
        embedding_request(&deployed.model)
    } else {
        chat_request(&deployed.model, CLIENT_CHAT.as_bytes(), false)
    };
    // prepare_with_secrets runs the credentials stage first, where the Voyage key chain is read
    provider
        .credentials(&request, &mut deployed)
        .await
        .expect("the family credentials");
    let prepared = prepared_call(
        provider
            .prepare(&request, &deployed, &catalog())
            .expect("the family request"),
    );
    let bearer = format!("Bearer {value}");
    assert_eq!(
        header_of(&prepared, "authorization").as_deref(),
        Some(bearer.as_str()),
        "the {name} bearer"
    );
}
