use super::{
    GatewayMessagesConfig, GatewayMessagesDispatch, GatewaySelector, MESSAGE, STREAM, answer_of,
    clock, failure_of, load, no_interceptors, object, text_of,
};
use crate::messages_call::outcome::{MessagesDispatch as _, MessagesOutcome};
use crate::routes::tests::state_for;
use crate::stream_chunks::StreamItem;
use betterlite_core::api::messages_native_call::MessagesConfigSelector as _;
use betterlite_models::decisions::Json;
use betterlite_vertex::credential_sources::sdk::{CredentialClock, GoogleAuth, HttpPolicy};
use futures_util::StreamExt as _;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;

struct VertexMessagesRequest {
    line: String,
    head: String,
    body: String,
}

struct FixedCredentialClock;

impl CredentialClock for FixedCredentialClock {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH
            .checked_add(Duration::from_secs(1_700_000_000))
            .unwrap()
    }
}

async fn vertex_messages_upstream() -> (String, JoinSet<Vec<VertexMessagesRequest>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut server = JoinSet::new();
    server.spawn(async move {
        let mut requests = Vec::new();
        for _ in 0_u8..4_u8 {
            let (stream, _peer) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let captured = read_request(&mut reader).await;
            let (status, content_type, body) = if captured.line.contains("/token ") {
                (
                    "200 OK",
                    "application/json",
                    r#"{"access_token":"vertex-access-token","expires_in":3600,"token_type":"Bearer"}"#,
                )
            } else if captured.line.contains("streamRawPredict") {
                ("200 OK", "text/event-stream", STREAM)
            } else {
                ("200 OK", "application/json", MESSAGE)
            };
            let response = format!(
                "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            reader
                .get_mut()
                .write_all(response.as_bytes())
                .await
                .unwrap();
            requests.push(captured);
        }
        requests
    });
    (format!("http://{address}"), server)
}

async fn read_request(reader: &mut BufReader<TcpStream>) -> VertexMessagesRequest {
    let mut raw_head = Vec::new();
    loop {
        let mut line = Vec::new();
        reader.read_until(b'\n', &mut line).await.unwrap();
        let ended = line == b"\r\n";
        raw_head.extend_from_slice(&line);
        if ended {
            break;
        }
    }
    let head = String::from_utf8(raw_head).unwrap();
    let length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())?
        })
        .unwrap_or_default();
    let mut body_bytes = vec![0_u8; length];
    reader.read_exact(&mut body_bytes).await.unwrap();
    let request_body = String::from_utf8(body_bytes).unwrap();
    let line = head.lines().next().unwrap_or_default().to_owned();
    VertexMessagesRequest {
        line,
        head,
        body: request_body,
    }
}

#[test]
fn the_selector_answers_none_for_bedrock_converse_and_vertex_gemini() {
    assert!(
        GatewaySelector::new()
            .select(
                "bedrock",
                "converse/anthropic.claude-3-5-sonnet-20240620-v1:0"
            )
            .is_none()
    );
    assert!(
        GatewaySelector::new()
            .select("vertex_ai", "gemini-2.0-flash")
            .is_none()
    );
}

#[test]
fn the_selector_routes_vertex_claude_to_the_native_adapter() {
    let selector = GatewaySelector::new();
    let vertex = selector.select("vertex_ai", "claude-3-5-sonnet@20240620");
    assert!(matches!(vertex, Some(GatewayMessagesConfig::VertexAi)));
    let bedrock = selector.select("bedrock", "anthropic.claude-3-haiku-20240307-v1:0");
    assert!(matches!(
        bedrock,
        Some(GatewayMessagesConfig::Unbuilt("anthropic_messages_bedrock"))
    ));
}

#[test]
fn the_selector_keeps_unbuilt_claude_providers_model_gated() {
    assert!(
        GatewaySelector::new()
            .select("azure_ai", "gpt-4o")
            .is_none()
    );
}

#[rstest::rstest]
#[case::meta("meta", "anthropic_messages_meta")]
#[case::prism("prism", "anthropic_messages_prism")]
#[case::cortecs("cortecs", "anthropic_messages_cortecs")]
#[case::sail("sail", "anthropic_messages_sail")]
fn the_selector_names_each_registered_json_messages_provider(
    #[case] provider: &str,
    #[case] entry: &str,
) {
    let selector = GatewaySelector::new();
    assert!(matches!(
        selector.select(provider, "claude-3-haiku"),
        Some(GatewayMessagesConfig::Unbuilt(actual)) if actual == entry
    ));
}

#[tokio::test]
async fn a_vertex_claude_request_reaches_vertex_credential_validation() {
    let state = state_for(&load(""));
    let dispatch = GatewayMessagesDispatch::new_with_vertex_auth(
        &state,
        no_interceptors(),
        clock(),
        GoogleAuth {
            client: state.executor.client.clone(),
            policy: HttpPolicy::default(),
        },
        Arc::new(FixedCredentialClock),
    );
    let data = object(
        r#"{"model":"vertex_ai/claude-3-5-sonnet@20240620","max_tokens":16,"messages":[{"role":"user","content":"hello"}],"api_key":"sk-upstream"}"#,
    );
    let failure = failure_of(dispatch.dispatch(data, None).await);
    assert_eq!(failure.status, Some(500_u16));
    assert_eq!(failure.error_type.as_deref(), Some("VertexAIError"));
    assert!(!failure.message.contains("anthropic_messages_vertex_ai"));
}

#[tokio::test]
async fn a_vertex_claude_transform_error_keeps_its_bad_request_status() {
    let state = state_for(&load(""));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let failure = failure_of(
        dispatch
            .dispatch(object(
                r#"{"model":"vertex_ai/claude-sonnet-4-6","max_tokens":16,"messages":[{"role":"user","content":"hello"}],"reasoning_effort":"extreme"}"#,
            ),None,)
            .await,
    );
    assert_eq!(failure.status, Some(400_u16));
    assert_eq!(failure.error_type.as_deref(), Some("BadRequestError"));
}

#[tokio::test]
async fn a_vertex_claude_deployment_uses_its_pinned_credentials_and_endpoint() {
    let (api_base, mut upstream) = vertex_messages_upstream().await;
    let config = load(&format!(
        "model_list:\n  - model_name: vertex-messages\n    litellm_params:\n      model: vertex_ai/claude-sonnet-4-6\n      api_base: {api_base}\n      vertex_project: vertex-project\n      vertex_location: us-central1\n      vertex_credentials:\n        type: authorized_user\n        client_id: client-id\n        client_secret: client-secret\n        refresh_token: refresh-token\n        token_uri: {api_base}/token\n"
    ));
    let state = state_for(&config);
    let dispatch = GatewayMessagesDispatch::new_with_vertex_auth(
        &state,
        no_interceptors(),
        clock(),
        GoogleAuth {
            client: state.executor.client.clone(),
            policy: HttpPolicy::default(),
        },
        Arc::new(FixedCredentialClock),
    );
    // This dispatcher receives the deployment model after the router resolves the group alias.
    let body = answer_of(
        dispatch
            .dispatch(object(
                r#"{"model":"vertex_ai/claude-sonnet-4-6","max_tokens":16,"messages":[{"role":"user","content":"hello"}],"litellm_call_id":"00000000-0000-0000-0000-000000000001","litellm_metadata":{"sentinel":"private"},"timeout":6000}"#,
            ),None,)
            .await
            .unwrap(),
    );
    assert_eq!(text_of(&body), Some("hello"));
    let outcome = dispatch
        .dispatch(object(
            r#"{"model":"vertex_ai/claude-sonnet-4-6","max_tokens":16,"messages":[{"role":"user","content":"hello"}],"stream":true,"litellm_call_id":"00000000-0000-0000-0000-000000000002","litellm_metadata":{"sentinel":"private"},"timeout":6000}"#,
        ),None,)
        .await
        .unwrap();
    assert_native_stream(outcome).await;
    let requests = upstream.join_next().await.unwrap().unwrap();
    assert_vertex_requests(&requests);
}

async fn assert_native_stream(outcome: MessagesOutcome) {
    let MessagesOutcome::Stream { mut source, .. } = outcome else {
        panic!("the Vertex Messages stream answered as a message");
    };
    let mut frames = Vec::new();
    while let Some(item) = source.items.next().await {
        match item.unwrap() {
            StreamItem::Bytes(bytes) => frames.extend_from_slice(&bytes),
            StreamItem::Chunk(_) | StreamItem::Text(_) => {
                panic!("the Vertex Messages stream yielded a shaped item")
            }
        }
    }
    let stream = String::from_utf8(frames).unwrap();
    assert!(stream.contains("message_start"));
}

fn assert_vertex_requests(requests: &[VertexMessagesRequest]) {
    assert_eq!(requests.len(), 4);
    assert!(requests[0].line.contains("/token"));
    let partner = &requests[1];
    assert!(partner.line.contains(
        "/v1/projects/vertex-project/locations/us-central1/publishers/anthropic/models/claude-sonnet-4-6:rawPredict"
    ));
    assert!(
        partner
            .head
            .to_ascii_lowercase()
            .contains("authorization: bearer vertex-access-token")
    );
    assert_vertex_body(&partner.body, false);
    let streamed = &requests[3];
    assert!(streamed.line.contains("streamRawPredict?alt=sse"));
    assert_vertex_body(&streamed.body, true);
}

fn assert_vertex_body(body: &str, stream: bool) {
    let mut expected = object(
        r#"{"anthropic_version":"vertex-2023-10-16","max_tokens":16,"messages":[{"role":"user","content":"hello"}]}"#,
    );
    expected.insert(
        String::from("stream"),
        serde_json::to_value(stream).unwrap(),
    );
    assert_eq!(object(body), expected);
}

#[test]
fn the_gateway_host_knows_configured_model_group_names() {
    let config = load(
        "model_list:\n  - model_name: vertex-messages\n    litellm_params:\n      model: vertex_ai/claude-sonnet-4-6\n      api_base: http://127.0.0.1:8080\n      vertex_project: vertex-project\n      vertex_location: us-central1\n      vertex_credentials: {type: authorized_user, client_id: client-id, client_secret: client-secret, refresh_token: refresh-token, token_uri: http://127.0.0.1:8080/token}\n",
    );
    let state = state_for(&config);
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let host = dispatch
        .parts
        .host
        .as_ref()
        .expect("the Vertex Messages host builds");
    assert!(host.anthropic.known_model_names.contains("vertex-messages"));
    assert_eq!(
        host.vertex_models
            .get("vertex-messages")
            .map(String::as_str),
        Some("claude-sonnet-4-6")
    );
    let pinned = &host.vertex_pinned["vertex-messages"];
    assert_eq!(pinned.api_base.as_deref(), Some("http://127.0.0.1:8080"));
    assert_eq!(pinned.credentials.len(), 1);
    assert_eq!(
        pinned.options.get("vertex_project"),
        Some(&Json::Text("vertex-project".to_owned()))
    );
}
