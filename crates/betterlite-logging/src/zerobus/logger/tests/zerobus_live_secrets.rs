use std::sync::Arc;

use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use secrecy::{ExposeSecret as _, SecretString};

use crate::zerobus::logger::ZerobusLogger;
use crate::zerobus::logger::connection::{CLIENT_SECRET, connection_for};

use super::support::{
    ENDPOINT, SETTINGS, WORKSPACE, connection_secrets, deps, expected_ids, live_map, params, push,
    queued_ids, set,
};

// the four settings a manager test keeps in the live map, next to the client secret it asks the manager for
const OUTSIDE_THE_MANAGER: [(&str, &str); 4] = [
    ("ZEROBUS_SERVER_ENDPOINT", ENDPOINT),
    ("ZEROBUS_WORKSPACE_URL", WORKSPACE),
    ("ZEROBUS_TABLE_NAME", "main.litellm.traces"),
    ("ZEROBUS_CLIENT_ID", "sp-client-id"),
];

fn reader(pairs: &[(&str, &str)]) -> Arc<RecordingReader> {
    let recording = RecordingReader::default();
    recording.answers.lock().unwrap().extend(
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned())),
    );
    Arc::new(recording)
}

fn reads(recording: &RecordingReader) -> Vec<String> {
    recording.reads.lock().unwrap().clone()
}

fn managed(
    recording: &Arc<RecordingReader>,
    hosted_keys: &[&str],
    map: &[(&str, &str)],
) -> LiveSecrets {
    let keys = hosted_keys.iter().map(|key| (*key).to_owned()).collect();
    live_with_reader(Arc::clone(recording), Some(keys), live_map(map))
}

fn built(secrets: &LiveSecrets) -> ZerobusLogger {
    let mut configured = deps(params(10, 3600, false), None);
    configured.secrets = secrets.clone();
    ZerobusLogger::new(configured).expect("the init read resolves")
}

#[tokio::test]
async fn manager_value_reaches_the_connection() {
    let recording = reader(&[(CLIENT_SECRET, "vault-secret")]);
    let mut map = OUTSIDE_THE_MANAGER.to_vec();
    map.push((CLIENT_SECRET, "map-secret"));
    let secrets = managed(&recording, &[CLIENT_SECRET], &map);
    let connection = connection_for(&params(100, 10, false), &secrets)
        .await
        .unwrap();
    assert_eq!(connection.client_secret.expose_secret(), "vault-secret");
    assert_eq!(connection.client_id, "sp-client-id");
    assert_eq!(reads(&recording), vec![CLIENT_SECRET.to_owned()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn changed_manager_answer_reaches_the_next_flush() {
    let recording = reader(&[(CLIENT_SECRET, "vault-secret")]);
    let secrets = managed(&recording, &[CLIENT_SECRET], &OUTSIDE_THE_MANAGER);
    let logger = built(&secrets);
    let first = logger.inner.client().await.unwrap();
    recording
        .answers
        .lock()
        .unwrap()
        .insert(CLIENT_SECRET.to_owned(), "rotated-secret".to_owned());
    let second = logger.inner.client().await.unwrap();
    assert_eq!(
        first.connection().client_secret.expose_secret(),
        "vault-secret"
    );
    assert_eq!(
        second.connection().client_secret.expose_secret(),
        "rotated-secret"
    );
    assert!(!Arc::ptr_eq(&first, &second));
}

#[tokio::test(flavor = "multi_thread")]
async fn map_write_reaches_the_next_flush() {
    let secrets = connection_secrets(&SETTINGS);
    let logger = built(&secrets);
    set(&secrets, "ZEROBUS_TABLE_NAME", "main.litellm.written").await;
    let client = logger.inner.client().await.unwrap();
    assert_eq!(client.connection().table_name, "main.litellm.written");
}

#[tokio::test]
async fn reference_reads_through_the_reader() {
    let recording = reader(&[("ZB_SECRET", "vault-reference")]);
    let mut map = OUTSIDE_THE_MANAGER.to_vec();
    map.push(("ZB_SECRET", "map-reference"));
    let secrets = managed(&recording, &["ZB_SECRET"], &map);
    let mut configured = params(100, 10, false);
    configured.client_secret = Some(SecretString::from("os.environ/ZB_SECRET"));
    let connection = connection_for(&configured, &secrets).await.unwrap();
    assert_eq!(connection.client_secret.expose_secret(), "vault-reference");
    assert_eq!(reads(&recording), vec!["ZB_SECRET".to_owned()]);
}

#[tokio::test]
async fn literal_value_skips_the_reader() {
    let recording = reader(&[
        (CLIENT_SECRET, "vault-secret"),
        ("sp-client-secret", "named-after-the-literal"),
    ]);
    let secrets = managed(&recording, &[CLIENT_SECRET, "sp-client-secret"], &[]);
    let mut configured = params(100, 10, false);
    configured.server_endpoint = Some(ENDPOINT.to_owned());
    configured.workspace_url = Some(WORKSPACE.to_owned());
    configured.client_id = Some("sp-client-id".to_owned());
    configured.client_secret = Some(SecretString::from("sp-client-secret"));
    configured.table_name = Some("main.litellm.traces".to_owned());
    let connection = connection_for(&configured, &secrets).await.unwrap();
    assert_eq!(connection.client_secret.expose_secret(), "sp-client-secret");
    assert!(reads(&recording).is_empty());
}

// the logger reads its connection when it starts, so the settings leave the live map only after it is built
#[tokio::test(flavor = "multi_thread")]
async fn missing_setting_keeps_the_rows() {
    let secrets = connection_secrets(&SETTINGS);
    let logger = built(&secrets);
    secrets.environment.lock().await.clear();
    assert_eq!(push(&logger, "kept"), 1);
    logger.inner.flush_queue(false).await;
    assert_eq!(queued_ids(&logger), expected_ids(&["kept"]));
}
