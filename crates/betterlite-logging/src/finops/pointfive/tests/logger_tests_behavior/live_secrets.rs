use std::sync::Arc;

use betterlite_config::sections::pointfive_params::PointFiveInitParams;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use secrecy::{ExposeSecret as _, SecretString};

use crate::finops::pointfive::logger::client::UploadClientSource as _;
use crate::finops::pointfive::logger::core::PointFiveCore;
use crate::finops::pointfive::types::DEFAULT_API_URL;

use super::support::{FakeHttp, MutableEnvironment, default_params, service};

const KEY_VARIABLE: &str = "POINTFIVE_API_KEY";
const URL_VARIABLE: &str = "POINTFIVE_API_URL";
const WRITTEN_URL: &str = "https://written.example/ingest";

fn reader(answers: &[(&str, &str)]) -> Arc<RecordingReader> {
    let recording = RecordingReader::default();
    recording.answers.lock().expect("the answers lock").extend(
        answers
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned())),
    );
    Arc::new(recording)
}

fn reads(recording: &RecordingReader) -> Vec<String> {
    recording.reads.lock().expect("the reads lock").clone()
}

fn managed(recording: &Arc<RecordingReader>, hosted: Option<&[&str]>) -> LiveSecrets {
    let hosted_keys = hosted.map(|names| names.iter().map(|name| (*name).to_owned()).collect());
    live_with_reader(Arc::clone(recording), hosted_keys, Arc::default())
}

fn with_key(key: &str) -> PointFiveInitParams {
    let mut params = default_params();
    params.api_key = Some(SecretString::from(key));
    params
}

async fn resolved_key(secrets: LiveSecrets, params: &PointFiveInitParams) -> String {
    let http = FakeHttp::default();
    service(&http, secrets)
        .upload_client(params)
        .await
        .expect("the key resolves")
        .api_key
        .expose_secret()
        .to_owned()
}

#[tokio::test]
async fn live_manager_key_reaches_the_upload() {
    let recording = reader(&[(KEY_VARIABLE, "pf-vault-key")]);
    let http = FakeHttp::uploading(1);
    let source = Arc::new(service(&http, managed(&recording, Some(&[KEY_VARIABLE]))));
    let core = PointFiveCore::new(default_params(), None, source, false);
    let client = core.upload_client().await.expect("the vault key resolves");
    client.upload(b"batch").await.expect("the batch uploads");
    assert_eq!(http.bearers(), vec!["Bearer pf-vault-key".to_owned()]);
    assert_eq!(reads(&recording), vec![KEY_VARIABLE.to_owned()]);
}

#[tokio::test]
async fn live_changed_answer_reaches_the_next_flush() {
    let recording = reader(&[(KEY_VARIABLE, "pf-first-key")]);
    let http = FakeHttp::uploading(2);
    let source = Arc::new(service(&http, managed(&recording, Some(&[KEY_VARIABLE]))));
    let core = PointFiveCore::new(default_params(), None, source, false);
    let first = core.upload_client().await.expect("the first key resolves");
    first
        .upload(b"first")
        .await
        .expect("the first batch uploads");
    recording
        .answers
        .lock()
        .expect("the answers lock")
        .insert(KEY_VARIABLE.to_owned(), "pf-second-key".to_owned());
    let second = core.upload_client().await.expect("the second key resolves");
    second
        .upload(b"second")
        .await
        .expect("the second batch uploads");
    assert_eq!(
        http.bearers(),
        vec![
            "Bearer pf-first-key".to_owned(),
            "Bearer pf-second-key".to_owned()
        ]
    );
}

#[tokio::test]
async fn live_url_written_after_build_is_the_next_url() {
    let environment = MutableEnvironment::with(&[(KEY_VARIABLE, "pf-map-key")]);
    let http = FakeHttp::uploading(1);
    let source = Arc::new(service(&http, environment.live()));
    let core = PointFiveCore::new(default_params(), None, source, false);
    let before = core.upload_client().await.expect("the map key resolves");
    assert_eq!(before.api_url, DEFAULT_API_URL);
    environment.set(URL_VARIABLE, WRITTEN_URL).await;
    let after = core.upload_client().await.expect("the map key resolves");
    assert_eq!(after.api_url, WRITTEN_URL);
    after.upload(b"batch").await.expect("the batch uploads");
    assert!(
        http.requests()
            .first()
            .is_some_and(|seen| seen.url.starts_with(WRITTEN_URL))
    );
}

#[tokio::test]
async fn live_configured_reference_reads_the_manager() {
    let recording = reader(&[("PF_KEY", "pf-reference-key")]);
    let key = resolved_key(
        managed(&recording, Some(&["PF_KEY"])),
        &with_key("os.environ/PF_KEY"),
    )
    .await;
    assert_eq!(key, "pf-reference-key");
    assert!(reads(&recording).contains(&"PF_KEY".to_owned()));
}

#[tokio::test]
async fn live_literal_key_never_reaches_the_reader() {
    let recording = reader(&[]);
    let key = resolved_key(managed(&recording, None), &with_key("pf-literal-key")).await;
    assert_eq!(key, "pf-literal-key");
    assert!(!reads(&recording).contains(&"pf-literal-key".to_owned()));
}

#[tokio::test]
async fn live_unset_reference_falls_back_to_the_variable() {
    let environment = MutableEnvironment::with(&[(KEY_VARIABLE, "pf-fallback-key")]);
    let key = resolved_key(environment.live(), &with_key("os.environ/PF_KEY")).await;
    assert_eq!(key, "pf-fallback-key");
}
