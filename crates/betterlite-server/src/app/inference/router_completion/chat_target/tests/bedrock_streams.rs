use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use betterlite_bedrock::aws_settings::sources::Credentials;
use betterlite_bedrock::signing::json_post::{JsonPost, sign_aws_json_post};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::serve_each;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatRequest;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::router_completion::RouterCompletion;
use chrono::NaiveDateTime;
use secrecy::SecretString;
use tracing::Level;

use super::provenance::named_request;
use super::selection::assert_bedrock_stream;
use super::target;
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::completion_target::Client;
use crate::app::inference::router_completion::tests::{install_router, state_from};
use crate::app::inference::router_completion::{
    assemble_with_targets, proxy_seam, router_completion,
};
use crate::health_readiness::tests::support::capture_logs;
use crate::routes::chat::streaming::ChatCalls;
use crate::state::ServerState;

const EVENTS: &str =
    "data: {\"choices\":[{\"delta\":{\"content\":\"bedrock-stream\"}}]}\n\ndata: [DONE]\n\n";
const HANDOFF: &str = "stream handed to its provider";
const AWS_KEYS: [&str; 3] = [
    "aws_access_key_id",
    "aws_secret_access_key",
    "aws_session_token",
];
// group, access key ID, secret access key, session token
const ROWS: [(&str, &str, &str, &str); 2] = [
    ("first", "first-access", "first-secret", "first-token"),
    ("second", "second-access", "second-secret", "second-token"),
];

// Both groups share model_info.id, the provider model and the region, so only their keys tell them apart.
fn shared_id_rows(address: SocketAddr) -> String {
    let rows: Vec<String> = ROWS
        .iter()
        .map(|(group, access, secret, token)| {
            format!(
                "  - model_name: {group}
    model_info: {{id: shared}}
    litellm_params: {{model: bedrock/chat_completions/test, api_base: 'http://{address}', aws_region_name: us-east-1, aws_access_key_id: {access}, aws_secret_access_key: {secret}, aws_session_token: {token}}}\n"
            )
        })
        .collect();
    format!(
        "model_list:\n{}router_settings: {{num_retries: 0}}\n",
        rows.concat()
    )
}

// The second group's request, with the caller's own static AWS keys as kwargs.
fn caller_request(keys: (&str, &str, &str)) -> RequestMap {
    let mut request = named_request("second");
    request.extend(
        [
            ("aws_access_key_id", keys.0),
            ("aws_secret_access_key", keys.1),
            ("aws_session_token", keys.2),
        ]
        .map(|(name, value)| (name.to_owned(), Json::Text(value.to_owned()))),
    );
    request
}

fn header<'head>(head: &'head str, name: &str) -> &'head str {
    head.lines()
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name).then_some(value.trim())
        })
        .unwrap()
}

// The headers the captured Authorization names, less the ones the signer computes itself.
fn signed_headers(sent: &Request) -> Vec<(String, String)> {
    let (_, named) = header(&sent.head, "authorization")
        .split_once("SignedHeaders=")
        .unwrap();
    let (names, _) = named.split_once(',').unwrap();
    names
        .split(';')
        .filter(|name| !matches!(*name, "host" | "x-amz-date" | "x-amz-security-token"))
        .map(|name| (name.to_owned(), header(&sent.head, name).to_owned()))
        .collect()
}

// The signature over the captured bytes at the captured time, with only these keys.
fn expected_authorization(sent: &Request, url: &str, keys: (&str, &str, &str)) -> String {
    let (access, secret, token) = keys;
    let stamp = NaiveDateTime::parse_from_str(header(&sent.head, "x-amz-date"), "%Y%m%dT%H%M%SZ");
    let credentials = Credentials {
        access_key_id: SecretString::from(access),
        secret_access_key: SecretString::from(secret),
        session_token: Some(SecretString::from(token)),
    };
    let headers = signed_headers(sent);
    let signed = sign_aws_json_post(JsonPost {
        service_name: "bedrock",
        region: Some("us-east-1"),
        url,
        body: &sent.body,
        headers: &headers,
        credentials: &credentials,
        now: SystemTime::from(stamp.unwrap().and_utc()),
    })
    .unwrap();
    let (_, value) = signed
        .headers
        .into_iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        .unwrap();
    value
}

fn assert_signed_by(sent: &Request, address: SocketAddr, keys: (&str, &str, &str)) {
    assert_eq!(sent.line, "POST /openai/v1/chat/completions HTTP/1.1");
    let url = format!("http://{address}/openai/v1/chat/completions");
    let expected = expected_authorization(sent, &url, keys);
    assert_eq!(header(&sent.head, "authorization"), expected);
    assert_eq!(header(&sent.head, "x-amz-security-token"), keys.2);
}

// What one attempt left on its logging state, after checking the logging step ran and saw no key by name.
async fn logged_attempt(router: &RouterCompletion, group: &str) -> String {
    let handle = logging(0.0);
    assert_bedrock_stream(router, named_request(group), Some(&handle)).await;
    let attempt = handle.state.lock().unwrap();
    let Some(Json::Object(info)) = attempt.litellm_params.get("model_info") else {
        panic!("the attempt was not recorded on the logging state");
    };
    assert_eq!(info.get("id"), Some(&Json::Text("shared".to_owned())));
    for name in AWS_KEYS {
        assert!(!attempt.optional_params.contains_key(name), "{name}");
        assert!(!attempt.litellm_params.contains_key(name), "{name}");
    }
    let parts = (&attempt.litellm_params, &attempt.optional_params);
    let details = (&attempt.model_call_details, &attempt.messages);
    serde_json::to_string(&(parts, details)).unwrap()
}

// Every captured text but the two AWS authentication headers.
fn exposed_texts(logged: Vec<String>, logs: String, sent: &[Request]) -> Vec<String> {
    let mut texts = logged;
    texts.push(logs);
    for request in sent {
        texts.push(request.body.clone());
        let unsigned = request.head.lines().filter(|line| {
            let name = line.split_once(':').map_or("", |(key, _)| key);
            !name.eq_ignore_ascii_case("authorization")
                && !name.eq_ignore_ascii_case("x-amz-security-token")
        });
        texts.push(unsigned.collect::<Vec<_>>().join("\n"));
    }
    texts
}

fn assert_row_private(texts: &[String], sent: &[Request], row: (&str, &str, &str, &str)) {
    let (_, access, secret, token) = row;
    for text in texts {
        assert!(!text.contains(access), "{access} leaked");
        assert!(!text.contains(secret), "{secret} leaked");
        assert!(!text.contains(token), "{token} leaked");
    }
    assert!(sent.iter().all(|request| !request.head.contains(secret)));
    let credential = format!("Credential={access}/");
    assert!(
        sent.iter()
            .any(|request| header(&request.head, "authorization").contains(&credential))
    );
    assert!(
        sent.iter()
            .any(|request| header(&request.head, "x-amz-security-token") == token)
    );
}

// The handoff lines logged so far; each names the parameters handed over, and none is an AWS key.
fn handoff_count(logs: &str) -> usize {
    let lines: Vec<&str> = logs.lines().filter(|line| line.contains(HANDOFF)).collect();
    for line in &lines {
        let (_, params) = line.split_once("params=").unwrap();
        assert!(!params.contains("aws_"), "{line}");
    }
    lines.len()
}

// The router whose chat calls keep each merged request a stream hands its provider.
fn recording_router(
    state: &Arc<ServerState>,
    handed: &Arc<Mutex<Vec<ChatRequest>>>,
) -> RouterCompletion {
    let mut calls = ChatCalls::new(&state.config, Arc::clone(&state.executor), state).unwrap();
    calls.handoff = Some(Arc::clone(handed));
    let mut chat = target(state);
    chat.picker.client = Arc::new(Client::over_calls(state, Arc::new(calls)));
    let leg: Arc<dyn CallTarget> = Arc::new(chat);
    let seam = proxy_seam(state).unwrap();
    assemble_with_targets(state, &seam, Arc::clone(&leg), leg)
        .unwrap()
        .assembled
        .completion
}

// Each merged request handed over in full, after checking no AWS key rode in its passthrough.
fn handed_texts(handed: &Mutex<Vec<ChatRequest>>) -> Vec<String> {
    let requests = handed.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    let mut texts = Vec::new();
    for request in &requests {
        for name in AWS_KEYS {
            assert!(!request.passthrough.contains_key(name), "{name}");
        }
        texts.push(serde_json::to_string(request).unwrap());
    }
    texts
}

#[tokio::test]
async fn signs_with_selected_row() {
    let answers = vec![reply("200 OK", &[("content-type", "text/event-stream")], EVENTS); 2];
    let upstream = serve_each(answers).unwrap();
    let address = upstream.address;
    let state = state_from(&shared_id_rows(address), &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let [first_row, second_row] = ROWS;
    assert_bedrock_stream(&router, named_request(first_row.0), None).await;
    assert_bedrock_stream(&router, named_request(second_row.0), None).await;
    let sent = upstream.finish().unwrap();
    let [first, second] = sent.as_slice() else {
        panic!("each group sent one attempt");
    };
    assert_signed_by(first, address, (first_row.1, first_row.2, first_row.3));
    assert_signed_by(second, address, (second_row.1, second_row.2, second_row.3));
}

// router.py merges the caller's kwargs over the row's litellm_params, so the caller's keys sign the attempt
#[tokio::test]
async fn caller_keys_override_the_selected_row() {
    let answer = reply("200 OK", &[("content-type", "text/event-stream")], EVENTS);
    let upstream = serve_each(vec![answer]).unwrap();
    let address = upstream.address;
    let state = state_from(&shared_id_rows(address), &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let keys = ("caller-access", "caller-secret", "caller-token");
    assert_bedrock_stream(&router, caller_request(keys), None).await;
    let sent = upstream.finish().unwrap();
    let [only] = sent.as_slice() else {
        panic!("one attempt reached the provider");
    };
    assert_signed_by(only, address, keys);
}

// converse_handler.py resolves the stream's credentials from the same merged kwargs, through the Converse signer
#[tokio::test]
async fn converse_stream_signs_with_caller_keys() {
    let answer = reply(
        "400 Bad Request",
        &[("content-type", "application/json")],
        "{\"message\":\"rejected\"}",
    );
    let upstream = serve_each(vec![answer]).unwrap();
    let address = upstream.address;
    let rows = shared_id_rows(address).replace("chat_completions/test", "converse/test");
    let state = state_from(&rows, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let keys = ("caller-access", "caller-secret", "caller-token");
    let mut request = caller_request(keys);
    request.insert("stream".to_owned(), Json::Bool(true));
    // the 400 ends the stream; only the signed request matters here
    let _rejected = router.acompletion(request, None, None).await;
    let sent = upstream.finish().unwrap();
    let [only] = sent.as_slice() else {
        panic!("one attempt reached the provider");
    };
    assert_eq!(only.line, "POST /model/test/converse-stream HTTP/1.1");
    let url = format!("http://{address}/model/test/converse-stream");
    let expected = expected_authorization(only, &url, keys);
    assert_eq!(header(&only.head, "authorization"), expected);
    assert_eq!(header(&only.head, "x-amz-security-token"), keys.2);
}

#[tokio::test]
async fn keeps_credentials_private() {
    let answers = vec![reply("200 OK", &[("content-type", "text/event-stream")], EVENTS); 2];
    let upstream = serve_each(answers).unwrap();
    let state = state_from(&shared_id_rows(upstream.address), &BTreeMap::new());
    assert!(install_router(&state, false));
    let handed = Arc::new(Mutex::new(Vec::new()));
    let router = recording_router(&state, &handed);
    let (logs, _guard) = capture_logs(Level::DEBUG);
    let [first_row, second_row] = ROWS;
    let first = logged_attempt(&router, first_row.0).await;
    assert_eq!(handoff_count(&logs.contents()), 1);
    let second = logged_attempt(&router, second_row.0).await;
    let captured = logs.contents();
    assert_eq!(handoff_count(&captured), 2);
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.len(), 2);
    let mut texts = exposed_texts(vec![first, second], captured, &sent);
    texts.extend(handed_texts(&handed));
    assert_row_private(&texts, &sent, first_row);
    assert_row_private(&texts, &sent, second_row);
}
