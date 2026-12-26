#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_http::error::HttpError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::nlp_cloud_chat::stream::StreamCleaner;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use futures_util::StreamExt as _;
use futures_util::stream;
use http::HeaderMap;
use secrecy::SecretString;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use url::Url;

use crate::operation::{ChatCompletion, ChatOperation, OperationRequest, OperationResult};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::provider::Provider;
use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;

use super::super::gateway::{Call, Regional, RegionalResult};

const CHAT: &[u8] = br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"max_tokens":5}"#;
const STREAM_CHAT: &[u8] =
    br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"stream":true}"#;
const BUFFERED_REPLY: &[u8] =
    br#"{"generated_text":"hello","nb_input_tokens":3,"nb_generated_tokens":2}"#;
const STREAM_REPLY: &str = "{\"generated_text\":\"hello\"}\u{0}";

// Two NUL-terminated pieces in one read, the way a buffered client may hand them over.
const COALESCED_STREAM_REPLY: &str =
    "{\"generated_text\":\"hello\"}\u{0}{\"generated_text\":\" world\"}\u{0}";

fn config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("model_list: []\n")
    .expect("the config")
}

fn client() -> ProxiedClient {
    let policy =
        ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).expect("the policy");
    ProxiedClient::outbound(&Arc::new(policy)).expect("the client")
}

fn catalog() -> CatalogCapabilities {
    CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    }
}

fn runtime() -> Arc<RegionalRuntime> {
    Arc::new(
        RegionalRuntime::new(
            &config(),
            &client(),
            Arc::new(ModelCatalog::default()),
            Arc::new(config().sections.user_url_policy.clone()),
            LiveSecrets {
                lookup: Arc::new(SecretLookup::environment_only()),
                environment: Arc::default(),
            },
        )
        .expect("the runtime"),
    )
}

fn entry(model: &str, api_base: &str) -> Deployment {
    Deployment {
        model: String::from(model),
        api_base: String::from(api_base),
        endpoint: Url::parse("https://host/v1/chats").expect("the endpoint"),
        api_key: Some(SecretString::from("route-key")),
        authorization: None,
        organization: None,
        timeout: Duration::from_secs(30),
        max_retries: None,
        drop_params: None,
        additional_drop_params: Vec::new(),
        global_drop_params: false,
        openai_system_messages_first: false,
        provider_affinity_header: None,
        legacy: None,
        anthropic: None,
        regional: Some(runtime()),
        self_hosted: None,
        subscription: None,
        model_id: Some(String::from("dep-nlp-cloud")),
    }
}

fn request(body: &'static [u8], stream: bool) -> OperationRequest {
    let operation = Box::new(ChatOperation {
        model: String::from("up"),
        request: ChatRequest::parse(body).expect("a chat request"),
        control: ControlOptions::default(),
    });
    if stream {
        return OperationRequest::Stream(operation);
    }
    OperationRequest::Chat(operation)
}

// The handler posts to {api_base}{model}/generation with the NLP Cloud token and the mapped options.
#[test]
fn the_nlp_cloud_url_carries_the_base_the_model_and_the_generation_path() {
    let entry = entry("chatdolphin", "https://host/");
    let prepared = Provider::Regional(Regional::NlpCloud)
        .prepare(&request(CHAT, false), &entry, &catalog())
        .expect("the prepared call");
    let PreparedRequest::Regional(regional) = prepared else {
        panic!("a regional prepared request");
    };
    let Call::NlpCloud(call) = &regional.call else {
        panic!("an NLP Cloud call");
    };
    assert_eq!(
        call.chat.http.url.as_str(),
        "https://host/chatdolphin/generation"
    );
    assert_eq!(
        call.chat
            .http
            .headers
            .get("authorization")
            .and_then(|value| value.to_str().ok()),
        Some("Token route-key")
    );
    let body = String::from_utf8(call.chat.http.body.clone()).expect("the body text");
    assert!(body.contains("\"text\":\"hi\""), "{body}");
    assert!(body.contains("\"max_length\":5"), "{body}");
    assert!(!body.contains("\"max_tokens\""), "{body}");
    // the proxy names the stream flag on every call, so the buffered body carries false
    assert!(body.contains("\"stream\":false"), "{body}");
}

// The text bridge marks a buffered text call whose client named no stream, and that body carries no stream flag.
#[test]
fn the_text_marker_keeps_the_stream_flag_out_of_a_buffered_body() {
    let marked = br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"max_tokens":5,"text_completion_stream_absent":true}"#;
    let entry = entry("chatdolphin", "https://host/");
    let prepared = Provider::Regional(Regional::NlpCloud)
        .prepare(&request(marked, false), &entry, &catalog())
        .expect("the prepared call");
    let PreparedRequest::Regional(regional) = prepared else {
        panic!("a regional prepared request");
    };
    let Call::NlpCloud(call) = &regional.call else {
        panic!("an NLP Cloud call");
    };
    let body = String::from_utf8(call.chat.http.body.clone()).expect("the body text");
    assert!(!body.contains("\"stream\":"), "{body}");
    assert!(!body.contains("text_completion_stream_absent"), "{body}");
}

// A streamed call that carries the text mark still names its stream flag.
#[test]
fn a_streamed_call_names_its_stream_flag_despite_the_text_marker() {
    let marked_stream = br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"stream":true,"text_completion_stream_absent":true}"#;
    let entry = entry("chatdolphin", "https://host/");
    let prepared = Provider::Regional(Regional::NlpCloud)
        .prepare(&request(marked_stream, true), &entry, &catalog())
        .expect("the prepared stream");
    let PreparedRequest::Regional(regional) = prepared else {
        panic!("a regional prepared request");
    };
    let Call::NlpCloud(call) = &regional.call else {
        panic!("an NLP Cloud call");
    };
    let body = String::from_utf8(call.chat.http.body.clone()).expect("the body text");
    assert!(body.contains("\"stream\":true"), "{body}");
}

// transform_response reads generated_text and the two token counts into the OpenAI chat shape.
#[test]
fn a_buffered_nlp_cloud_reply_decodes_into_the_openai_chat_response() {
    let entry = entry("chatdolphin", "https://host/");
    let provider = Provider::Regional(Regional::NlpCloud);
    let prepared = provider
        .prepare(&request(CHAT, false), &entry, &catalog())
        .expect("the prepared call");
    let upstream = UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: BUFFERED_REPLY.to_vec(),
    };
    let OperationResult::Chat(ChatCompletion::AiohttpOpenAi(reply)) = provider
        .decode(&prepared, Upstream::Buffered(upstream))
        .expect("the decoded reply")
    else {
        panic!("an aiohttp OpenAI chat reply");
    };
    assert_eq!(reply.choices[0].message.content.as_deref(), Some("hello"));
    assert_eq!(reply.usage.total_tokens, 5);
    assert_eq!(reply.model.as_deref(), Some("g"));
    // _complete_nlp_cloud builds no provider-specific map, so neither the choice's empty one nor the message's refusal goes out
    assert!(
        reply.choices[0].provider_specific_fields.is_none(),
        "{:?}",
        reply.choices[0].provider_specific_fields
    );
    assert!(
        !reply.choices[0]
            .message
            .extra
            .contains_key("provider_specific_fields"),
        "{:?}",
        reply.choices[0].message.extra
    );
}

async fn loopback() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the listener");
    let address = listener.local_addr().expect("the address");
    (listener, format!("http://{address}"))
}

async fn serve_once(listener: TcpListener, response: &str) -> (String, Vec<u8>) {
    let (mut stream, _peer) = timeout(Duration::from_secs(5), listener.accept())
        .await
        .expect("the connection wait")
        .expect("the connection");
    let (head, body) = read_request(&mut stream).await;
    stream
        .write_all(response.as_bytes())
        .await
        .expect("the reply");
    (head, body)
}

async fn read_request(stream: &mut TcpStream) -> (String, Vec<u8>) {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await.expect("the request head"));
    }
    let text = String::from_utf8(head).expect("the request head text");
    let length = text
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0_u8; length];
    stream
        .read_exact(&mut body)
        .await
        .expect("the request body");
    (text, body)
}

fn reply(status: u16, content_type: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status} X\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

// clean_and_iterate_chunks hands each NUL-terminated piece to the shared frames writer as one text delta.
#[tokio::test]
async fn the_nlp_cloud_stream_flushes_each_nul_separated_piece() {
    let (listener, api_base) = loopback().await;
    let entry = entry("finetuned-llama-3-70b", &format!("{api_base}/"));
    let provider = Provider::Regional(Regional::NlpCloud);
    let prepared = provider
        .prepare(&request(STREAM_CHAT, true), &entry, &catalog())
        .expect("the prepared stream");
    let client = client();
    let response = reply(200, "text/event-stream", STREAM_REPLY);
    let (upstream, sent) = tokio::join!(
        provider.execute(&client, &prepared, &entry),
        serve_once(listener, &response),
    );
    let stream = upstream.expect("the upstream stream");
    let OperationResult::Regional(RegionalResult::Stream(mut frames)) = provider
        .decode(&prepared, stream)
        .expect("the regional stream")
    else {
        panic!("a regional stream");
    };
    let written = timeout(Duration::from_secs(5), async {
        let mut written = Vec::new();
        while let Some(frame) = frames.next().await {
            written.extend_from_slice(&frame.expect("a frame"));
        }
        written
    })
    .await
    .expect("the stream ends");
    let text = String::from_utf8(written).expect("the frame text");
    assert!(text.contains("hello"), "{text}");
    let (_, request_body) = sent;
    let request_text = String::from_utf8(request_body).expect("the request body text");
    assert!(request_text.contains("\"stream\":true"), "{request_text}");
}

// A read that carries several pieces is split at each NUL, so every piece reaches the frames writer as its own delta.
#[tokio::test]
async fn the_nlp_cloud_stream_flushes_every_piece_of_a_coalesced_read() {
    let (listener, api_base) = loopback().await;
    let entry = entry("finetuned-llama-3-70b", &format!("{api_base}/"));
    let provider = Provider::Regional(Regional::NlpCloud);
    let prepared = provider
        .prepare(&request(STREAM_CHAT, true), &entry, &catalog())
        .expect("the prepared stream");
    let client = client();
    let response = reply(200, "text/event-stream", COALESCED_STREAM_REPLY);
    let (upstream, _sent) = tokio::join!(
        provider.execute(&client, &prepared, &entry),
        serve_once(listener, &response),
    );
    let stream = upstream.expect("the upstream stream");
    let OperationResult::Regional(RegionalResult::Stream(mut frames)) = provider
        .decode(&prepared, stream)
        .expect("the regional stream")
    else {
        panic!("a regional stream");
    };
    let written = timeout(Duration::from_secs(5), async {
        let mut written = Vec::new();
        while let Some(frame) = frames.next().await {
            written.extend_from_slice(&frame.expect("a frame"));
        }
        written
    })
    .await
    .expect("the stream ends");
    let text = String::from_utf8(written).expect("the frame text");
    assert!(text.contains("hello"), "{text}");
    assert!(text.contains(" world"), "{text}");
}

// A source over the given reads, so the carry and the cleaner can be driven without a network.
fn source_of(chunks: Vec<&'static [u8]>) -> super::Source {
    let reads: Vec<Result<Vec<u8>, HttpError>> =
        chunks.into_iter().map(|chunk| Ok(chunk.to_vec())).collect();
    super::Source {
        upstream: stream::iter(reads).boxed(),
        cleaner: StreamCleaner::default(),
        carry: Vec::new(),
        pending: VecDeque::new(),
        finished: false,
    }
}

// Every piece the source hands over, as text or as the error that stopped it.
async fn collected(mut state: super::Source) -> Vec<Result<String, String>> {
    let mut items = Vec::new();
    while let Some(item) = super::next_chunk(&mut state).await {
        let entry = match item {
            Ok(chunk) => Ok(chunk.text().expect("a text piece").to_owned()),
            Err(error) => Err(error.to_string()),
        };
        items.push(entry);
    }
    items
}

// A character split across two reads waits in the carry for the rest of its bytes.
#[tokio::test]
async fn the_nlp_cloud_stream_waits_for_a_character_split_across_reads() {
    let items = collected(source_of(vec![b"hi\xc3", b"\xa9llo\x00"])).await;
    assert_eq!(items, vec![Ok(String::from("hi\u{e9}llo"))]);
}

// An invalid byte ends the stream at once, so the text before it never goes out as a piece.
#[tokio::test]
async fn the_nlp_cloud_stream_rejects_an_invalid_byte() {
    let mut source = source_of(vec![b"ok\x00\xff"]);
    let Some(item) = super::next_chunk(&mut source).await else {
        panic!("the invalid byte ends the stream");
    };
    let Err(error) = item else {
        panic!("the valid prefix must not go out before the invalid byte");
    };
    assert!(error.to_string().contains("UTF-8"), "{error}");
}

// A character the stream ends inside is an error rather than a silent finish.
#[tokio::test]
async fn the_nlp_cloud_stream_rejects_a_truncated_character_at_the_end() {
    let items = collected(source_of(vec![b"hello\xc3"])).await;
    let Some(Err(error)) = items.first() else {
        panic!("a truncated character ends the stream: {items:?}");
    };
    assert!(error.contains("UTF-8"), "{error}");
}

// A read without a separator stays in the cleaner until the NUL that closes its piece arrives.
#[tokio::test]
async fn the_nlp_cloud_stream_holds_a_read_without_a_separator() {
    let items = collected(source_of(vec![b"{\"generated_text\":", b"\"hello\"}\x00"])).await;
    assert_eq!(
        items,
        vec![Ok(String::from("{\"generated_text\":\"hello\"}"))]
    );
}
