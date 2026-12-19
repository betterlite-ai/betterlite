#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_openai::embedding::EmbeddingRequest;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;
use rstest::rstest;
use secrecy::SecretString;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use url::Url;

use crate::operation::{
    ChatCompletion, ChatOperation, EmbeddingOperation, OperationError, OperationRequest,
    OperationResult,
};
use crate::prepared::deployment::Deployment;
use crate::provider::Provider;
use crate::self_hosted_dispatch::runtime::SelfHostedRuntime;
use crate::self_hosted_dispatch::{SelfHosted, SelfHostedResult};

const NO_SETTINGS: &str = "model_list: []\n";

fn server_runtime(source: &str, environment: &[(&str, &str)]) -> Arc<SelfHostedRuntime> {
    let variables: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let config = ConfigLoader {
        lookup: variables.clone(),
    }
    .load(source)
    .expect("the config");
    let client = Arc::new(client());
    let catalog = Arc::new(ModelCatalog::default());
    Arc::new(SelfHostedRuntime::new(&config, variables, &client, &catalog).expect("the runtime"))
}

fn deployment(
    api_base: &str,
    api_key: Option<&str>,
    runtime: Option<&Arc<SelfHostedRuntime>>,
) -> Deployment {
    Deployment {
        model: String::from("up-model"),
        api_base: api_base.to_owned(),
        endpoint: Url::parse("http://placeholder/v1/chat/completions").expect("the endpoint"),
        api_key: api_key.map(SecretString::from),
        authorization: None,
        organization: None,
        timeout: Duration::from_secs(30),
        max_retries: None,
        drop_params: None,
        additional_drop_params: Vec::new(),
        global_drop_params: false,
        provider_affinity_header: None,
        anthropic: None,
        regional: None,
        self_hosted: runtime.map(Arc::clone),
        subscription: None,
        model_id: Some(String::from("dep-1")),
    }
}

fn catalog() -> CatalogCapabilities {
    CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    }
}

fn client() -> ProxiedClient {
    let policy =
        ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).expect("the policy");
    ProxiedClient::outbound(&Arc::new(policy)).expect("the client")
}

fn chat(streamed: bool, member: SelfHosted) -> OperationRequest {
    let body: &[u8] = if member == SelfHosted::Triton {
        br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"max_tokens":17}"#
    } else {
        br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"temperature":0.25}"#
    };
    let request = ChatRequest::parse(body).expect("the chat request");
    let operation = ChatOperation {
        model: String::from("up-model"),
        request,
        control: ControlOptions::default(),
    };
    if streamed {
        return OperationRequest::Stream(Box::new(operation));
    }
    OperationRequest::Chat(Box::new(operation))
}

fn embedding() -> OperationRequest {
    let request = EmbeddingRequest::parse(br#"{"model":"emb","input":"hello"}"#)
        .expect("the embedding request");
    OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: String::from("emb"),
        request,
    }))
}

// One prepare, send and decode against a loopback reply, with the wire request the mock read back.
async fn exchange(
    member: SelfHosted,
    operation: OperationRequest,
    path: &str,
    reply: &str,
    content_type: &str,
) -> (OperationResult, String) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the listener");
    let address = listener.local_addr().expect("the address");
    let base = format!("http://{address}{path}");
    let runtime = server_runtime(NO_SETTINGS, &[]);
    let built = deployment(&base, Some("sk-key"), Some(&runtime));
    let provider = Provider::SelfHosted(member);
    let prepared = provider
        .prepare(&operation, &built, &catalog())
        .expect("the native prepare");
    let mut server = JoinSet::new();
    let reply_type = content_type.to_owned();
    let reply_body = reply.to_owned();
    server.spawn(async move { serve_reply(listener, &reply_type, &reply_body).await });
    let upstream = provider
        .execute(&client(), &prepared, &built)
        .await
        .expect("the native execute");
    let result = provider
        .decode(&prepared, upstream)
        .expect("the native decode");
    let wire = server
        .join_next()
        .await
        .expect("the mock task")
        .expect("the mock server");
    (result, wire)
}

fn chat_of(result: &OperationResult) -> &ChatResponse {
    let OperationResult::Chat(ChatCompletion::OpenAi(chat)) = result else {
        panic!("the native member answers an OpenAI chat reply");
    };
    chat
}

fn body_of(wire: &str) -> String {
    wire.split("\r\n\r\n")
        .nth(1)
        .expect("the request body")
        .to_owned()
}

fn header_of(wire: &str, name: &str) -> Option<String> {
    wire.lines()
        .find_map(|line| line.strip_prefix(name))
        .map(|value| value.trim_start_matches(':').trim().to_owned())
}

async fn collect_frames(mut frames: BoxStream<'static, Result<Vec<u8>, HttpError>>) -> String {
    let mut collected = String::new();
    while let Some(frame) = frames.next().await {
        let bytes = frame.expect("the frame");
        collected.push_str(&String::from_utf8(bytes).expect("the frame text"));
    }
    collected
}

#[rstest]
#[case::ollama(
    SelfHosted::Ollama,
    "",
    r#"{"response":"hi","prompt_eval_count":2,"eval_count":1}"#,
    ("POST /api/generate HTTP/1.1", "\"prompt\""),
    Some("Bearer sk-key")
)]
#[case::ollama_chat(
    SelfHosted::OllamaChat,
    "",
    r#"{"message":{"role":"assistant","content":"hi"},"done":true,"done_reason":"stop","prompt_eval_count":2,"eval_count":1}"#,
    ("POST /api/chat HTTP/1.1", "\"messages\""),
    Some("Bearer sk-key")
)]
#[case::triton_generate(
    SelfHosted::Triton,
    "/generate",
    r#"{"text_output":"hi"}"#,
    ("POST /generate HTTP/1.1", "\"max_tokens\":17"),
    None
)]
#[case::triton_infer(
    SelfHosted::Triton,
    "/infer",
    r#"{"outputs":[{"data":["hi"]}]}"#,
    ("POST /infer HTTP/1.1", "\"data\":[17]"),
    None
)]
#[case::petals(
    SelfHosted::Petals,
    "/",
    r#"{"outputs":"hi"}"#,
    ("POST / HTTP/1.1", "temperature=0.25"),
    None
)]
#[tokio::test(flavor = "multi_thread")]
async fn native_chat_requests(
    #[case] member: SelfHosted,
    #[case] path: &str,
    #[case] reply: &str,
    #[case] expected: (&str, &str),
    #[case] authorization: Option<&str>,
) {
    let (result, wire) =
        exchange(member, chat(false, member), path, reply, "application/json").await;
    assert!(wire.starts_with(expected.0), "{wire}");
    assert!(body_of(&wire).contains(expected.1), "{wire}");
    assert!(body_of(&wire).contains("hi"), "{wire}");
    assert_eq!(
        header_of(&wire, "authorization").as_deref(),
        authorization,
        "{wire}"
    );
    assert_eq!(
        chat_of(&result).choices[0].message.content.as_deref(),
        Some("hi")
    );
}

// LiteLLM posts the Ollama chat bodies as raw content with no content-type; Triton and petals name theirs.
#[rstest]
#[case::ollama(
    SelfHosted::Ollama,
    "",
    r#"{"response":"hi","prompt_eval_count":2,"eval_count":1}"#,
    false
)]
#[case::ollama_chat(
    SelfHosted::OllamaChat,
    "",
    r#"{"message":{"role":"assistant","content":"hi"},"done":true,"done_reason":"stop"}"#,
    false
)]
#[case::triton(SelfHosted::Triton, "/generate", r#"{"text_output":"hi"}"#, true)]
#[case::petals(SelfHosted::Petals, "/", r#"{"outputs":"hi"}"#, true)]
#[tokio::test(flavor = "multi_thread")]
async fn native_chat_content_types(
    #[case] member: SelfHosted,
    #[case] path: &str,
    #[case] reply: &str,
    #[case] typed: bool,
) {
    let (_result, wire) =
        exchange(member, chat(false, member), path, reply, "application/json").await;
    assert_eq!(header_of(&wire, "content-type").is_some(), typed, "{wire}");
}

#[derive(Clone, Copy)]
enum UsageCheck {
    Exact(u64, u64),
    Counted,
    Unchecked,
}

#[rstest]
#[case::ollama(
    SelfHosted::Ollama,
    "",
    r#"{"response":"hi","prompt_eval_count":2,"eval_count":1}"#,
    Some("stop"),
    UsageCheck::Exact(2, 1)
)]
#[case::ollama_chat(
    SelfHosted::OllamaChat,
    "",
    r#"{"message":{"role":"assistant","content":"hi"},"done":true,"done_reason":"stop","prompt_eval_count":2,"eval_count":1}"#,
    Some("stop"),
    UsageCheck::Exact(2, 1)
)]
#[case::ollama_chat_without_counts(
    SelfHosted::OllamaChat,
    "",
    r#"{"message":{"role":"assistant","content":"hi"},"done":true,"done_reason":"stop"}"#,
    Some("stop"),
    UsageCheck::Counted
)]
#[case::triton(
    SelfHosted::Triton,
    "/generate",
    r#"{"text_output":"hi"}"#,
    Some("stop"),
    UsageCheck::Exact(0, 0)
)]
#[case::petals(
    SelfHosted::Petals,
    "/",
    r#"{"outputs":"hi"}"#,
    Some("stop"),
    UsageCheck::Unchecked
)]
#[tokio::test(flavor = "multi_thread")]
async fn native_replies(
    #[case] member: SelfHosted,
    #[case] path: &str,
    #[case] reply: &str,
    #[case] finish_reason: Option<&str>,
    #[case] usage: UsageCheck,
) {
    let (result, _wire) =
        exchange(member, chat(false, member), path, reply, "application/json").await;
    let chat = chat_of(&result);
    assert_eq!(chat.choices[0].message.content.as_deref(), Some("hi"));
    assert_eq!(chat.choices[0].finish_reason.as_deref(), finish_reason);
    match usage {
        UsageCheck::Exact(prompt_tokens, completion_tokens) => {
            assert_eq!(chat.usage.prompt_tokens, prompt_tokens);
            assert_eq!(chat.usage.completion_tokens, completion_tokens);
        }
        UsageCheck::Counted => {
            assert!(chat.usage.prompt_tokens > 0, "{chat:?}");
            assert!(chat.usage.completion_tokens > 0, "{chat:?}");
            assert_eq!(
                chat.usage.total_tokens,
                chat.usage
                    .prompt_tokens
                    .saturating_add(chat.usage.completion_tokens)
            );
        }
        UsageCheck::Unchecked => {}
    }
}

#[rstest]
#[case::ollama_chat(
    SelfHosted::OllamaChat,
    "",
    r#"{"message":{"role":"assistant","thinking":"check","content":"hi"},"done":true,"done_reason":"stop","prompt_eval_count":2,"eval_count":1}"#,
    Some("check")
)]
#[case::ollama_generate(
    SelfHosted::Ollama,
    "",
    r#"{"response":"hi","thinking":"plan","done":true,"prompt_eval_count":2,"eval_count":1}"#,
    Some("plan")
)]
#[case::triton(SelfHosted::Triton, "/generate", r#"{"text_output":"hi"}"#, None)]
#[case::petals(SelfHosted::Petals, "/", r#"{"outputs":"hi"}"#, None)]
#[tokio::test(flavor = "multi_thread")]
async fn native_reasoning_content(
    #[case] member: SelfHosted,
    #[case] path: &str,
    #[case] reply: &str,
    #[case] reasoning: Option<&str>,
) {
    let (result, _wire) =
        exchange(member, chat(false, member), path, reply, "application/json").await;
    let chat = chat_of(&result);
    assert_eq!(
        chat.choices[0].message.reasoning_content.as_deref(),
        reasoning
    );
    if let Some(expected) = reasoning {
        assert_eq!(chat.choices[0].message.content.as_deref(), Some("hi"));
        let encoded = serde_json::to_string(chat).expect("the serialized reply");
        assert!(
            encoded.contains(&format!("\"reasoning_content\":\"{expected}\"")),
            "{encoded}"
        );
    } else {
        let encoded = serde_json::to_string(chat).expect("the serialized reply");
        assert!(!encoded.contains("reasoning_content"), "{encoded}");
    }
}

#[rstest]
#[case::ollama(
    SelfHosted::Ollama,
    "",
    "{\"model\":\"m\",\"response\":\"he\",\"done\":false}\n{\"model\":\"m\",\"response\":\"llo\",\"done\":false}\n{\"model\":\"m\",\"response\":\"\",\"done\":true,\"prompt_eval_count\":1,\"eval_count\":2}\n",
    "\"content\":\"he\""
)]
#[case::ollama_chat(
    SelfHosted::OllamaChat,
    "",
    "{\"model\":\"m\",\"message\":{\"content\":\"he\"},\"done\":false}\n{\"model\":\"m\",\"message\":{\"content\":\"llo\"},\"done\":true,\"done_reason\":\"stop\"}\n",
    "\"content\":\"he\""
)]
#[case::triton(
    SelfHosted::Triton,
    "/generate",
    "{\"text_output\":\"he\",\"is_finished\":false,\"stop_reason\":\"\",\"index\":0}\n{\"text_output\":\"llo\",\"is_finished\":true,\"stop_reason\":\"stop\",\"index\":0}\n",
    "\"content\":\"he\""
)]
#[case::oobabooga(
    SelfHosted::Oobabooga,
    "",
    "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"created\":7,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\ndata: [DONE]\n\n",
    "\"content\":\"hi\""
)]
#[case::petals(SelfHosted::Petals, "/", r#"{"outputs":"hi"}"#, "\"content\":\"hi\"")]
#[tokio::test(flavor = "multi_thread")]
async fn native_streams(
    #[case] member: SelfHosted,
    #[case] path: &str,
    #[case] reply: &str,
    #[case] expected_content: &str,
) {
    let (result, wire) = exchange(
        member,
        chat(true, member),
        path,
        reply,
        "application/x-ndjson",
    )
    .await;
    assert!(wire.starts_with("POST "), "{wire}");
    let OperationResult::SelfHosted(SelfHostedResult::Stream(frames)) = result else {
        panic!("the native stream answers frames");
    };
    let collected = collect_frames(frames).await;
    assert!(collected.contains(expected_content), "{collected}");
    assert!(collected.contains("data: "), "{collected}");
}

#[rstest]
#[case::ollama(
    SelfHosted::Ollama,
    "",
    r#"{"embeddings":[[0.1,0.2]],"prompt_eval_count":2}"#,
    "POST /api/embed HTTP/1.1",
    r#"{"model":"up-model","input":["hello"]}"#
)]
#[case::triton(
    SelfHosted::Triton,
    "/infer",
    r#"{"outputs":[{"shape":[1,2],"data":[0.1,0.2]}],"model_name":"m"}"#,
    "POST /infer HTTP/1.1",
    r#"{"inputs":[{"name":"input_text","shape":[5],"datatype":"BYTES","data":"hello"}]}"#
)]
#[tokio::test(flavor = "multi_thread")]
async fn native_embeddings(
    #[case] member: SelfHosted,
    #[case] path: &str,
    #[case] reply: &str,
    #[case] expected_path: &str,
    #[case] expected_body: &str,
) {
    let (result, wire) = exchange(member, embedding(), path, reply, "application/json").await;
    assert!(wire.starts_with(expected_path), "{wire}");
    assert_eq!(body_of(&wire), expected_body, "{wire}");
    assert_eq!(
        header_of(&wire, "content-type").as_deref(),
        Some("application/json"),
        "{wire}"
    );
    let OperationResult::Embedding(decoded) = result else {
        panic!("the native member answers an embedding reply");
    };
    assert_eq!(decoded.model, "emb");
    assert_eq!(decoded.data.len(), 1_usize);
}

// A deployment without the server's slot keeps the slug's 501, as every other member does.
#[rstest]
#[case::ollama(SelfHosted::Ollama)]
#[case::ollama_chat(SelfHosted::OllamaChat)]
#[case::triton(SelfHosted::Triton)]
#[case::petals(SelfHosted::Petals)]
#[tokio::test(flavor = "multi_thread")]
async fn no_runtime(#[case] member: SelfHosted) {
    let built = deployment("http://host:8000", Some("sk-key"), None);
    let provider = Provider::SelfHosted(member);
    let error = provider
        .prepare(&chat(false, member), &built, &catalog())
        .expect_err("the member needs the runtime");
    let OperationError::UnavailableAdapter { provider: slug } = error else {
        panic!("the member answers UnavailableAdapter");
    };
    assert_eq!(slug, member.slug());
}

async fn read_wire_request(socket: &mut TcpStream) -> String {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(socket.read_u8().await.expect("the request head"));
    }
    let text = String::from_utf8(head).expect("the request head text");
    let length: usize = text
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .expect("the content length")
        .parse()
        .expect("a numeric length");
    let mut body = vec![0_u8; length];
    socket
        .read_exact(&mut body)
        .await
        .expect("the request body");
    format!(
        "{text}{}",
        String::from_utf8(body).expect("the request body text")
    )
}

async fn serve_reply(listener: TcpListener, content_type: &str, reply: &str) -> String {
    let (mut socket, _) = listener.accept().await.expect("the connection");
    let request = read_wire_request(&mut socket).await;
    let head = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        reply.len()
    );
    socket
        .write_all(format!("{head}{reply}").as_bytes())
        .await
        .expect("the reply");
    socket.shutdown().await.expect("the close");
    request
}

#[tokio::test(flavor = "multi_thread")]
async fn counters_count_full_inputs() {
    use super::counter::RuntimeCount;
    use crate::ollama_chat::usage::TokenCounter as ChatCounter;
    use crate::ollama_generate::embed::TokenEncoder;
    use crate::petals::reply::TokenCounter as PetalsCounter;
    use crate::triton::embedding::TextTokenCounter;
    use betterlite_prompts::message_content::Message;

    let runtime = server_runtime(NO_SETTINGS, &[]);
    let counter = RuntimeCount {
        counter: runtime.counter.as_ref(),
        model: "gpt-4o",
    };
    let text = "Count every token in this complete sentence about a purple bicycle.";
    let messages: Vec<Message> = serde_json::from_str(
        r#"[{"role":"user","content":"Count every token in this complete sentence about a purple bicycle."}]"#,
    ).unwrap();
    assert!(
        ChatCounter::count_messages(&counter, &messages)
            .await
            .unwrap()
            > 1_u64
    );
    assert!(ChatCounter::count_text(&counter, text).await.unwrap() > 1_u64);
    assert!(TokenEncoder::encode(&counter, text).await.unwrap().len() > 1_usize);
    assert!(PetalsCounter::count_text(&counter, text).await.unwrap() > 1_i64);
    assert!(TextTokenCounter::count_text(&counter, "gpt-4o", text).unwrap() > 1_usize);
}

#[test]
fn native_authorization_is_sensitive() {
    let supplied = BTreeMap::from([(String::from("Authorization"), String::from("Bearer sk-key"))]);
    let headers = super::header_map(Some(&supplied)).unwrap();
    let value = headers.get("authorization").unwrap();
    assert_eq!(value.to_str().unwrap(), "Bearer sk-key");
    assert!(value.is_sensitive());
}

#[tokio::test(flavor = "multi_thread")]
async fn ollama_embedding_options() {
    let request = EmbeddingRequest::parse(
        br#"{"model":"emb","input":["hello"],"truncate":false,"options":{"temperature":0.25},"keep_alive":"5m","dimensions":2}"#,
    )
    .unwrap();
    let operation = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: String::from("emb"),
        request,
    }));
    let (_result, wire) = exchange(
        SelfHosted::Ollama,
        operation,
        "",
        r#"{"embeddings":[[0.1,0.2]],"prompt_eval_count":2}"#,
        "application/json",
    )
    .await;
    assert_eq!(
        body_of(&wire),
        r#"{"model":"up-model","input":["hello"],"truncate":false,"options":{"temperature":0.25},"keep_alive":"5m","dimensions":2}"#
    );
}
