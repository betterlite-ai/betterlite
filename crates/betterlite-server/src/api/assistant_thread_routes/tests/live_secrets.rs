use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use axum::http::StatusCode;
use betterlite_config::loader::ConfigLoader;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};

use super::{Recorder, RecorderHooks, THREAD_BODY, TestPrepare, production, route_state, send};
use crate::routes::tests::executor_and_shared;
use crate::state::ServerState;

const AZURE_CONFIG: &str = "assistant_settings:\n  custom_llm_provider: azure\n  litellm_params:\n    api_base: https://mock.test\n    api_version: '2024-05-01-preview'\n";

fn answer(reader: &RecordingReader, value: &str) {
    reader
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(String::from("AZURE_API_KEY"), value.to_owned());
}

#[tokio::test]
async fn live_the_thread_create_sends_the_readers_key_and_follows_a_rotation() {
    let reader = Arc::new(RecordingReader::default());
    answer(&reader, "vault-key");
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(AZURE_CONFIG)
    .expect("the azure assistant configuration loads");
    let (executor, mut shared) = executor_and_shared(&config, BTreeMap::new(), None);
    let hosted = Some(vec![String::from("AZURE_API_KEY")]);
    shared.live_secrets = live_with_reader(Arc::clone(&reader), hosted, Arc::default());
    let server_state = ServerState::new(&config, Arc::new(executor), Arc::new(shared));
    let server = Arc::new(server_state);
    let recorder = Arc::new(Recorder::default());
    recorder.queue(200, THREAD_BODY);
    recorder.queue(200, THREAD_BODY);
    let state = route_state(
        production(&server, &recorder),
        Arc::new(TestPrepare::body()),
        Arc::new(RecorderHooks::default()),
        true,
    );
    let body = Some(String::from("{}"));
    let (created, _, created_body) = send(
        Arc::clone(&state),
        "POST",
        "/v1/threads",
        body.clone(),
        None,
    )
    .await;
    assert_eq!(created, StatusCode::OK, "{created_body}");
    answer(&reader, "rotated-key");
    let (rotated, _, rotated_body) = send(state, "POST", "/v1/threads", body, None).await;
    assert_eq!(rotated, StatusCode::OK, "{rotated_body}");
    let seen = recorder.seen();
    assert_eq!(seen[0].api_key.as_deref(), Some("vault-key"));
    assert_eq!(seen[1].api_key.as_deref(), Some("rotated-key"));
    assert!(seen[0].url.starts_with("https://mock.test/openai/threads"));
}
