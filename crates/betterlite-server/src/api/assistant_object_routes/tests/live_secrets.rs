use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use axum::http::StatusCode;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};

use super::{
    Caller, Exchange, PAGE_BODY, Recorder, RecordingHooks, dispatcher_objects, load_config,
    object_state, respond, routes,
};
use crate::routes::tests::executor_and_shared;
use crate::state::ServerState;

const AZURE_CONFIG: &str = "model_list:\n  - {model_name: object-model, litellm_params: {model: openai/object-upstream}}\nassistant_settings:\n  custom_llm_provider: azure\n  litellm_params: {api_base: 'http://mock.test', api_version: '2024-05-01-preview', max_retries: 0}\n";

fn answer(reader: &RecordingReader, value: &str) {
    reader
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(String::from("AZURE_API_KEY"), value.to_owned());
}

#[tokio::test]
async fn live_the_assistant_list_sends_the_readers_key_and_follows_a_rotation() {
    let reader = Arc::new(RecordingReader::default());
    answer(&reader, "vault-key");
    let config = load_config(AZURE_CONFIG);
    let (executor, mut shared) = executor_and_shared(&config, BTreeMap::new(), None);
    let hosted = Some(vec![String::from("AZURE_API_KEY")]);
    shared.live_secrets = live_with_reader(Arc::clone(&reader), hosted, Arc::default());
    let server_state = ServerState::new(&config, Arc::new(executor), Arc::new(shared));
    let server = Arc::new(server_state);
    let recorder = Arc::new(Recorder::default());
    let objects = dispatcher_objects(&server, &recorder);
    let application = routes(object_state(objects, Arc::new(RecordingHooks::default())));
    recorder.queue(200, PAGE_BODY);
    let first = respond(
        &application,
        Exchange::get("/v1/assistants"),
        &Caller::direct(&server),
    )
    .await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    answer(&reader, "rotated-key");
    recorder.queue(200, PAGE_BODY);
    let second = respond(
        &application,
        Exchange::get("/v1/assistants"),
        &Caller::direct(&server),
    )
    .await;
    assert_eq!(second.status, StatusCode::OK, "{}", second.body);
    let seen = recorder.seen();
    assert_eq!(seen[0].api_key.as_deref(), Some("vault-key"));
    assert_eq!(seen[1].api_key.as_deref(), Some("rotated-key"));
    assert!(
        seen[0]
            .url
            .starts_with("http://mock.test/openai/assistants")
    );
}
