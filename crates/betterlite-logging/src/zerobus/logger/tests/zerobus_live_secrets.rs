use std::sync::Arc;

use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use secrecy::{ExposeSecret as _, SecretString};

use crate::zerobus::logger::ZerobusLogger;
use crate::zerobus::logger::connection::connection_for;

use super::support::{
    CLIENT_ID, CLIENT_SECRET, ENDPOINT, TABLE, WORKSPACE, connection_secrets, deps, expected_ids,
    live_map, params, push, queued_ids, set,
};

const OTHER_FOUR: [(&str, &str); 4] = [
    ("ZEROBUS_SERVER_ENDPOINT", ENDPOINT),
    ("ZEROBUS_WORKSPACE_URL", WORKSPACE),
    ("ZEROBUS_CLIENT_ID", CLIENT_ID),
    ("ZEROBUS_TABLE_NAME", TABLE),
];

fn reader(answers: &[(&str, &str)]) -> Arc<RecordingReader> {
    let recording = RecordingReader::default();
    recording.answers.lock().unwrap().extend(
        answers
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned())),
    );
    Arc::new(recording)
}

fn reads(recording: &RecordingReader) -> Vec<String> {
    recording.reads.lock().unwrap().clone()
}

fn managed(recording: &Arc<RecordingReader>, hosted: &[&str], map: &[(&str, &str)]) -> LiveSecrets {
    let hosted_keys = hosted.iter().map(|name| (*name).to_owned()).collect();
    live_with_reader(Arc::clone(recording), Some(hosted_keys), live_map(map))
}

fn logger_over(secrets: &LiveSecrets) -> ZerobusLogger {
    let mut configured = deps(params(10, 3600, false), None);
    configured.secrets = secrets.clone();
    ZerobusLogger::new(configured).expect("the init read resolves the connection")
}

#[tokio::test]
async fn manager_value_reaches_the_connection() {
    let recording = reader(&[("ZEROBUS_CLIENT_SECRET", "vault-secret")]);
    let mut map = OTHER_FOUR.to_vec();
    map.push(("ZEROBUS_CLIENT_SECRET", "map-secret"));
    let secrets = managed(&recording, &["ZEROBUS_CLIENT_SECRET"], &map);
    let connection = connection_for(&params(10, 3600, false), &secrets)
        .await
        .unwrap();
    assert_eq!(connection.client_secret.expose_secret(), "vault-secret");
    assert_eq!(connection.table_name, TABLE);
    assert_eq!(reads(&recording), vec!["ZEROBUS_CLIENT_SECRET".to_owned()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn changed_manager_answer_reaches_the_next_flush() {
    let recording = reader(&[("ZEROBUS_CLIENT_SECRET", "vault-secret")]);
    let secrets = managed(&recording, &["ZEROBUS_CLIENT_SECRET"], &OTHER_FOUR);
    let logger = logger_over(&secrets);
    let first = logger.inner.client().await.unwrap();
    recording.answers.lock().unwrap().insert(
        "ZEROBUS_CLIENT_SECRET".to_owned(),
        "rotated-secret".to_owned(),
    );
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
    let secrets = connection_secrets();
    let logger = logger_over(&secrets);
    set(&secrets, "ZEROBUS_TABLE_NAME", "main.litellm.rotated").await;
    let client = logger.inner.client().await.unwrap();
    assert_eq!(client.connection().table_name, "main.litellm.rotated");
}

#[tokio::test]
async fn reference_reads_through_the_reader() {
    let recording = reader(&[("ZB_SECRET", "reader-secret")]);
    let secrets = managed(&recording, &["ZB_SECRET"], &OTHER_FOUR);
    let mut configured = params(10, 3600, false);
    configured.client_secret = Some(SecretString::from("os.environ/ZB_SECRET"));
    let connection = connection_for(&configured, &secrets).await.unwrap();
    assert_eq!(connection.client_secret.expose_secret(), "reader-secret");
    assert_eq!(reads(&recording), vec!["ZB_SECRET".to_owned()]);
}

#[tokio::test]
async fn literal_value_skips_the_reader() {
    let recording = reader(&[
        ("sp-client-secret", "manager-answer"),
        ("ZEROBUS_CLIENT_SECRET", "manager-answer"),
    ]);
    let secrets = managed(
        &recording,
        &["ZEROBUS_CLIENT_SECRET", "sp-client-secret"],
        &[],
    );
    let mut configured = params(10, 3600, false);
    configured.server_endpoint = Some(ENDPOINT.to_owned());
    configured.workspace_url = Some(WORKSPACE.to_owned());
    configured.client_id = Some(CLIENT_ID.to_owned());
    configured.client_secret = Some(SecretString::from(CLIENT_SECRET));
    configured.table_name = Some(TABLE.to_owned());
    let connection = connection_for(&configured, &secrets).await.unwrap();
    assert_eq!(connection.client_secret.expose_secret(), CLIENT_SECRET);
    assert!(reads(&recording).is_empty());
}

// the init read keeps LiteLLM's check, so the settings go missing after the logger exists, as a cleared UI value does
#[tokio::test(flavor = "multi_thread")]
async fn missing_setting_keeps_the_rows() {
    let secrets = connection_secrets();
    let logger = logger_over(&secrets);
    secrets.environment.lock().await.clear();
    assert_eq!(push(&logger, "a"), 1);
    logger.inner.flush_queue(false).await;
    assert_eq!(queued_ids(&logger), expected_ids(&["a"]));
}
