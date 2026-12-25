use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use axum::http::StatusCode;
use betterlite_config::types::Config;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use tokio::net::TcpListener;
use tokio::sync::Mutex as AsyncMutex;

use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

use super::super::CLIENT_SECRETS_PATH;
use super::config;
use super::flow::{Served, exchange_on};

const SECRET_ANSWER: (&str, &str) = ("200 OK", r#"{"value":"eph-one","expires_at":1234}"#);

fn azure_deployment(port: u16) -> Config {
    config(&format!(
        "model_list:
  - model_name: azure-realtime
    litellm_params:
      model: azure/gpt-realtime
      api_base: http://127.0.0.1:{port}
      api_version: 2025-04-01-preview
"
    ))
}

// an azure deployment with no key, on a server whose Vault reader holds AZURE_API_KEY as its only hosted key
async fn served(reader: &Arc<RecordingReader>) -> Served {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = azure_deployment(port);
    let executor = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let mut values = shared(
        Arc::clone(&executor.bundled_catalog),
        executor.client.clone(),
        BTreeMap::new(),
    )
    .unwrap();
    values.live_secrets = live_with_reader(
        Arc::clone(reader),
        Some(vec![String::from("AZURE_API_KEY")]),
        Arc::new(AsyncMutex::new(BTreeMap::new())),
    );
    let server = Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(values),
    ));
    Served { server, listener }
}

fn answer(reader: &RecordingReader, key: &str) {
    reader
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(String::from("AZURE_API_KEY"), key.to_owned());
}

async fn client_secret(served: &Served) -> String {
    let exchange = exchange_on(
        served,
        CLIENT_SECRETS_PATH,
        r#"{"user_id":"u1"}"#,
        r#"{"model":"azure-realtime"}"#,
        SECRET_ANSWER,
    )
    .await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.head);
    exchange.head
}

#[tokio::test]
async fn live_azure_client_secret_sends_the_vault_key() {
    let reader = Arc::new(RecordingReader::default());
    answer(&reader, "vault-azure-realtime-key");
    let served = served(&reader).await;
    let head = client_secret(&served).await;
    assert!(
        head.contains("/openai/realtime/client_secrets?api-version=2025-04-01-preview"),
        "{head}"
    );
    assert!(head.contains("api-key: vault-azure-realtime-key"), "{head}");
    assert_eq!(
        *reader.reads.lock().unwrap_or_else(PoisonError::into_inner),
        ["AZURE_API_KEY"]
    );
}

#[tokio::test]
async fn live_a_changed_vault_key_reaches_the_next_request() {
    let reader = Arc::new(RecordingReader::default());
    answer(&reader, "first-key");
    let served = served(&reader).await;
    let first = client_secret(&served).await;
    assert!(first.contains("api-key: first-key"), "{first}");
    answer(&reader, "second-key");
    let second = client_secret(&served).await;
    assert!(second.contains("api-key: second-key"), "{second}");
}
