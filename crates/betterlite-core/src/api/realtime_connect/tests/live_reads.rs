use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use betterlite_config::api::realtime_connect::RealtimeConnectionSettings;
use betterlite_models::decisions::Json;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use indexmap::IndexMap;
use secrecy::ExposeSecret;
use tokio::sync::Mutex as AsyncMutex;

use super::super::{Branch, RealtimeConnection};
use super::support::{Recorder, TestConfig, call, params, run_with_secrets, secret, settings};

const AZURE_MODEL: &str = "azure/my-deployment";

fn reader(answers: &[(&str, &str)]) -> Arc<RecordingReader> {
    let reader = Arc::new(RecordingReader::default());
    reader
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .extend(
            answers
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned())),
        );
    reader
}

fn reads(reader: &RecordingReader) -> Vec<String> {
    reader
        .reads
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

// one websocket connect whose provider names come from the reader, over an empty environment
async fn connect(
    reader: &Arc<RecordingReader>,
    settings: &RealtimeConnectionSettings,
    model: &str,
) -> RealtimeConnection<TestConfig> {
    let secrets = live_with_reader(
        Arc::clone(reader),
        None,
        Arc::new(AsyncMutex::new(BTreeMap::new())),
    );
    let litellm_params: IndexMap<String, Json> = IndexMap::new();
    let connect_params = params();
    let request = call(model, &connect_params, None, &litellm_params, false);
    let dispatch = Recorder::default();
    let (_, result) = run_with_secrets(&dispatch, settings, &request, &secrets).await;
    result.expect("the websocket connection")
}

fn exposed(connection: &RealtimeConnection<TestConfig>) -> Option<&str> {
    connection
        .args
        .api_key
        .as_ref()
        .map(ExposeSecret::expose_secret)
}

#[tokio::test]
async fn live_azure_websocket_reads_the_base_then_the_key_and_no_version() {
    let recording = reader(&[
        ("AZURE_API_BASE", "https://vault-azure.example"),
        ("AZURE_API_KEY", "vault-azure-key"),
        ("AZURE_API_VERSION", "2099-01-01"),
    ]);
    let connection = connect(&recording, &settings(), AZURE_MODEL).await;
    assert_eq!(reads(&recording), ["AZURE_API_BASE", "AZURE_API_KEY"]);
    assert_eq!(
        connection.args.api_base.as_deref(),
        Some("https://vault-azure.example")
    );
    assert_eq!(exposed(&connection), Some("vault-azure-key"));
    let Branch::Azure { api_version, .. } = &connection.branch else {
        panic!("an azure model must take the azure branch");
    };
    assert_eq!(api_version, "2024-10-01-preview");
}

#[tokio::test]
async fn live_litellm_settings_openai_key_leaves_the_azure_key_unread() {
    let recording = reader(&[("AZURE_API_KEY", "vault-azure-key")]);
    let mut globals = settings();
    globals.openai_key = Some(secret("sk-openai-global"));
    let connection = connect(&recording, &globals, AZURE_MODEL).await;
    assert_eq!(reads(&recording), ["AZURE_API_BASE"]);
    assert_eq!(exposed(&connection), Some("sk-openai-global"));
}

#[tokio::test]
async fn live_openai_websocket_reads_its_key_through_the_reader() {
    let recording = reader(&[("OPENAI_API_KEY", "sk-vault")]);
    let connection = connect(&recording, &settings(), "openai/gpt-realtime").await;
    assert_eq!(reads(&recording), ["OPENAI_API_KEY"]);
    assert!(matches!(connection.branch, Branch::OpenAi));
    assert_eq!(exposed(&connection), Some("sk-vault"));
}
