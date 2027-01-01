use std::collections::BTreeMap;
use std::str::from_utf8;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{serve, serve_each};
use betterlite_models::controls::json_value::JsonValue;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tower::ServiceExt as _;

use super::{JSON_TYPE, RESPONSE, install};
use crate::api::responses_routes::handler::{placed, projected};
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::routes::tests::router;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::tests::shared_for;
use crate::state::ServerState;

const KEY: &str = "OPENAI_API_KEY";
const BASE_URL: &str = "OPENAI_BASE_URL";
const API_BASE: &str = "OPENAI_API_BASE";
const PRISM: &str = "PRISM_API_KEY";
const BODY: &str = r#"{"model":"resp-model","input":"hello"}"#;

// the Responses application over one routed row, with the recording reader as the Vault manager in Shared.secrets
struct Served {
    app: Router,
    state: Arc<ServerState>,
    reader: Arc<RecordingReader>,
}

fn served(params: &str, startup: &[(&str, &str)], hosted: &[&str]) -> Served {
    let source = format!(
        "general_settings: {{master_key: sk-test-master}}\nmodel_list:\n  - model_name: resp-model\n    litellm_params: {{{params}}}\nrouter_settings: {{num_retries: 0}}\n"
    );
    let lookup = BTreeMap::<String, String>::new();
    let config = ConfigLoader { lookup }.load(&source).unwrap();
    let environment: BTreeMap<String, String> = startup
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let executor = chat_executor(&config, &environment, StdRng::seed_from_u64(1)).unwrap();
    let model_cost = Arc::clone(&executor.model_cost);
    let client = executor.client.clone();
    let shared = shared_for(&config, model_cost, client, environment, None).unwrap();
    let state = Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared),
    ));
    install(&state);
    let reader = Arc::new(RecordingReader::default());
    let keys = hosted.iter().map(|name| (*name).to_owned()).collect();
    let live = live_with_reader(Arc::clone(&reader), Some(keys), Arc::default());
    *state.shared.secrets.manager.write().unwrap() = live.lookup.manager.read().unwrap().clone();
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    Served { app, state, reader }
}

fn answer(reader: &RecordingReader, name: &str, value: &str) {
    reader
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(name.to_owned(), value.to_owned());
}

fn authorization(head: &str) -> Option<&str> {
    head.lines()
        .filter_map(|line| line.split_once(": "))
        .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        .map(|(_, value)| value)
}

async fn create(routed: &Served, body: &str) {
    let request = Request::post("/v1/responses")
        .header("authorization", "Bearer sk-test-master")
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let response = routed.app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{}", from_utf8(&bytes).unwrap());
}

#[rstest]
#[case::manager_only("openai/gpt-4o", KEY, &[])]
#[case::over_the_startup_map("openai/gpt-4o", KEY, &[(KEY, "startup-key")])]
#[case::hosted_vllm("hosted_vllm/test-responses", "HOSTED_VLLM_API_KEY", &[])]
#[case::json_provider("prism/gpt-4o", PRISM, &[])]
#[tokio::test]
async fn live_keys_manager_key_reaches_each_request(
    #[case] model: &str,
    #[case] name: &str,
    #[case] startup: &[(&str, &str)],
) {
    let upstream = serve_each(vec![reply("200 OK", &JSON_TYPE, RESPONSE); 2]).unwrap();
    let params = format!("model: {model}, api_base: 'http://{}/v1'", upstream.address);
    let routed = served(&params, startup, &[name]);
    answer(&routed.reader, name, "manager-key");
    create(&routed, BODY).await;
    answer(&routed.reader, name, "rotated-key");
    create(&routed, BODY).await;
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].line, "POST /v1/responses HTTP/1.1");
    assert_eq!(authorization(&sent[0].head), Some("Bearer manager-key"));
    assert_eq!(authorization(&sent[1].head), Some("Bearer rotated-key"));
    drain_tasks(&routed.state).await;
}

#[tokio::test]
async fn live_keys_row_key_reads_no_default_key() {
    let upstream = serve(reply("200 OK", &JSON_TYPE, RESPONSE), Duration::ZERO).unwrap();
    let params = format!(
        "model: openai/gpt-4o, api_base: 'http://{}/v1', api_key: row-key",
        upstream.address
    );
    let routed = served(&params, &[], &[KEY]);
    answer(&routed.reader, KEY, "manager-key");
    create(&routed, BODY).await;
    let sent = upstream.finish().unwrap();
    assert_eq!(authorization(&sent.head), Some("Bearer row-key"));
    {
        let reads = routed.reader.reads.lock().unwrap();
        assert!(!reads.iter().any(|read| read == KEY), "{reads:?}");
    }
    drain_tasks(&routed.state).await;
}

#[tokio::test]
async fn live_keys_manager_base_sets_the_destination() {
    let upstream = serve(reply("200 OK", &JSON_TYPE, RESPONSE), Duration::ZERO).unwrap();
    let base = format!("http://{}/managed", upstream.address);
    let routed = served("model: openai/gpt-4o", &[], &[KEY, BASE_URL, API_BASE]);
    answer(&routed.reader, KEY, "manager-key");
    answer(&routed.reader, BASE_URL, &base);
    create(&routed, BODY).await;
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.line, "POST /managed/responses HTTP/1.1");
    assert_eq!(authorization(&sent.head), Some("Bearer manager-key"));
    // the shared OpenAI chain reads the base first, see docs/deviations/B10510.yaml
    assert_eq!(*routed.reader.reads.lock().unwrap(), [BASE_URL, KEY]);
    drain_tasks(&routed.state).await;
}

#[tokio::test]
async fn live_keys_missing_json_provider_key_sends_no_authorization() {
    let upstream = serve(reply("200 OK", &JSON_TYPE, RESPONSE), Duration::ZERO).unwrap();
    let params = format!(
        "model: prism/gpt-4o, api_base: 'http://{}/v1'",
        upstream.address
    );
    let startup = [(PRISM, "startup-key")];
    let routed = served(&params, &startup, &[PRISM]);
    create(&routed, BODY).await;
    let sent = upstream.finish().unwrap();
    assert_eq!(authorization(&sent.head), None, "{}", sent.head);
    {
        let reads = routed.reader.reads.lock().unwrap();
        assert!(reads.iter().any(|read| read == PRISM), "{reads:?}");
    }
    drain_tasks(&routed.state).await;
}

#[rstest]
#[case::plain(BODY)]
#[case::over_the_client_header(
    r#"{"model":"resp-model","input":"hello","extra_headers":{"authorization":"Bearer client-key"}}"#
)]
#[tokio::test]
async fn live_keys_manager_base_userinfo_sends_basic_authorization(#[case] body: &str) {
    let upstream = serve(reply("200 OK", &JSON_TYPE, RESPONSE), Duration::ZERO).unwrap();
    let base = format!("http://user:pass@{}/v1", upstream.address);
    let routed = served("model: openai/gpt-4o", &[], &[KEY, BASE_URL]);
    answer(&routed.reader, KEY, "manager-key");
    answer(&routed.reader, BASE_URL, &base);
    create(&routed, body).await;
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/responses HTTP/1.1");
    assert_eq!(authorization(&sent.head), Some("Basic dXNlcjpwYXNz"));
    assert!(!sent.head.contains("manager-key"), "{}", sent.head);
    assert!(!sent.head.contains("client-key"), "{}", sent.head);
    drain_tasks(&routed.state).await;
}

#[tokio::test]
async fn live_keys_placed_call_carries_no_managed_credential() {
    let params = "model: openai/gpt-4o, api_base: 'http://user:pass@127.0.0.1:1/v1'";
    let routed = served(params, &[], &[]);
    let deployment = routed.state.executor.deployments.first().unwrap();
    let basic = deployment
        .authorization
        .as_ref()
        .map(SecretString::expose_secret);
    assert_eq!(basic, Some("Basic dXNlcjpwYXNz"));
    let fields = BTreeMap::from([
        (
            String::from("model"),
            JsonValue::Text(String::from("resp-model")),
        ),
        (
            String::from("input"),
            JsonValue::Text(String::from("hello")),
        ),
    ]);
    let mut call = placed(projected(&fields).unwrap(), deployment);
    assert!(call.extra_headers.is_none(), "{call:?}");
    let client = (
        String::from("authorization"),
        String::from("Bearer client-key"),
    );
    call.extra_headers = Some(BTreeMap::from([client]));
    let printed = format!("{call:?}");
    assert!(printed.contains("authorization"), "{printed}");
    assert!(!printed.contains("client-key"), "{printed}");
    assert!(!printed.contains("dXNlcjpwYXNz"), "{printed}");
    drain_tasks(&routed.state).await;
}
