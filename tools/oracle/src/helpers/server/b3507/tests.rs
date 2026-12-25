#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::Request;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_oracle::case::decode_case;
use betterlite_oracle_runner::case::UpstreamAnswer;
use betterlite_oracle_runner::mock::{MockProvider, ProviderRequest};
use betterlite_oracle_runner::routing_mock_scripts::MockScript;
use betterlite_server::api::interaction_routes::routes;
use betterlite_server::app::inference::pre_call::pre_call_step;
use betterlite_server::app::spend::budget::interaction_release;
use betterlite_server::server::chat_setup::chat_executor;
use betterlite_server::server::shared_state::shared_from_process;
use betterlite_server::state::ServerState;
use betterlite_server_management::python_hooks::PythonHooks;
use rand::{SeedableRng as _, rngs::StdRng};
use rstest::rstest;
use serde::Deserialize;
use tokio::process::Command;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

#[derive(Deserialize)]
struct Seed {
    name: String,
    config: String,
    env: BTreeMap<String, String>,
    request: ProviderRequest,
    upstream: Vec<UpstreamAnswer>,
}

#[rstest]
#[case::create("create")]
#[case::get("get")]
#[case::cancel("cancel")]
#[case::delete("delete")]
#[tokio::test]
async fn replays_the_http_case_corpus(#[case] operation: &str) {
    let seeds =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/http_case/interaction-routes");
    assert_eq!(fs::read_dir(&seeds).unwrap().count(), 4);
    let path = seeds.join(format!("interaction-{operation}.yaml"));
    let text = fs::read_to_string(&path).unwrap();
    decode_case(&path, text.as_bytes()).unwrap();
    let seed: Seed = serde_saphyr::from_str(&text).unwrap();
    let scratch = tempfile::tempdir().unwrap();
    // B10527 mounts the router later, so only take the LiteLLM captures from the CLI.
    let output = Command::new(env!("CARGO_BIN_EXE_betterlite-oracle"))
        .current_dir(scratch.path())
        .arg("--self-check")
        .arg(path)
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let root = scratch.path().join("target/oracle").join(&seed.name);
    let capture = fs::read_dir(root).unwrap().next().unwrap().unwrap().path();
    Box::pin(replay(seed, &capture)).await;
}

async fn replay(mut seed: Seed, capture: &Path) {
    let mock =
        MockProvider::start(MockScript::try_from(seed.upstream.as_slice()).unwrap()).unwrap();
    seed.env
        .insert("GEMINI_API_BASE".to_owned(), mock.base_url.clone());
    let config = ConfigLoader { lookup: seed.env }
        .load(&seed.config)
        .unwrap();
    let executor = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let shared = shared_from_process(&config, &executor, Arc::new(PythonHooks::new(None))).unwrap();
    let release = interaction_release(&shared);
    let state = Arc::new(ServerState::new(&config, Arc::new(executor), shared));
    let app = routes(&state, pre_call_step(&state), TaskTracker::new(), release).unwrap();
    let request = seed.request;
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let mut call = Request::builder()
        .method(request.method.as_str())
        .uri(request.path)
        .extension(key);
    for (name, value) in request.headers {
        call = call.header(name, value);
    }
    let body = Body::from(serde_json::to_vec(&request.body).unwrap());
    let response = app.oneshot(call.body(body).unwrap()).await.unwrap();
    check_client(response, capture).await;
    let calls = mock.finish().unwrap();
    assert_eq!(calls.len(), 1);
    check_provider(&calls[0].request, capture);
}

async fn check_client(response: Response, capture: &Path) {
    let client = fs::read(capture.join("client-litellm.json")).unwrap();
    let expected: JsonValue = serde_json::from_slice(&client).unwrap();
    assert_eq!(response.status().as_u16(), 200);
    assert_eq!(expected["status"], response.status().as_u16());
    let headers = response.headers();
    assert_eq!(
        expected["headers"]["content-type"],
        headers["content-type"].to_str().unwrap()
    );
    assert!(expected["headers"]["x-litellm-call-id"].is_string());
    assert!(headers.contains_key("x-litellm-call-id"));
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let actual: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(expected["body"], actual);
}

fn check_provider(sent: &ProviderRequest, capture: &Path) {
    let bytes = fs::read(capture.join("provider-litellm.json")).unwrap();
    let [expected]: [ProviderRequest; 1] = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(sent.method, expected.method);
    assert_eq!(sent.path, expected.path);
    assert_eq!(sent.body, expected.body);
    let key = "x-goog-api-key";
    assert_eq!(sent.headers[key], expected.headers[key]);
}
