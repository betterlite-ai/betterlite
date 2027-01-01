use std::sync::{Arc, PoisonError};

use betterlite_config::sections::pointfive_params::PointFiveInitParams;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use http::Method;
use secrecy::SecretString;

use crate::finops::pointfive::logger::PointFiveLogger;
use crate::finops::pointfive::logger::flush::flush_queue;
use crate::finops::pointfive::types::DEFAULT_API_URL;

use super::support::{FakeHttp, MutableEnvironment, default_params, deps_from, payload, service};

fn reader(pairs: &[(&str, &str)]) -> Arc<RecordingReader> {
    let recording = Arc::new(RecordingReader::default());
    for (name, value) in pairs {
        answer(&recording, name, value);
    }
    recording
}

fn answer(reader: &RecordingReader, name: &str, value: &str) {
    reader
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(name.to_owned(), value.to_owned());
}

fn reads(reader: &RecordingReader) -> Vec<String> {
    reader
        .reads
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

fn managed(reader: &Arc<RecordingReader>, hosted_keys: Option<&[&str]>) -> LiveSecrets {
    let hosted = hosted_keys.map(|names| names.iter().map(|name| (*name).to_owned()).collect());
    live_with_reader(Arc::clone(reader), hosted, Arc::default())
}

fn logger_over(
    http: &FakeHttp,
    secrets: LiveSecrets,
    params: PointFiveInitParams,
) -> Arc<PointFiveLogger> {
    let source = Arc::new(service(http, secrets));
    PointFiveLogger::new(params, deps_from(source, None, false))
}

async fn flush_one(logger: &PointFiveLogger, id: &str) {
    logger.core.queue.push(payload(id));
    flush_queue(&logger.core, false).await;
}

fn params_with_key(key: &str) -> PointFiveInitParams {
    let mut params = default_params();
    params.api_key = Some(SecretString::from(key));
    params
}

fn posted_urls(http: &FakeHttp) -> Vec<String> {
    http.requests()
        .into_iter()
        .filter(|seen| seen.method == Method::POST)
        .map(|seen| seen.url)
        .collect()
}

#[tokio::test]
async fn live_a_manager_held_key_signs_the_upload() {
    let reader = reader(&[("POINTFIVE_API_KEY", "pf-vault-key")]);
    let http = FakeHttp::uploading(1);
    let logger = logger_over(
        &http,
        managed(&reader, Some(&["POINTFIVE_API_KEY"])),
        default_params(),
    );
    flush_one(&logger, "evt-1").await;
    assert_eq!(http.uploads().len(), 1);
    assert_eq!(http.authorizations(), vec!["Bearer pf-vault-key"]);
    assert!(reads(&reader).contains(&"POINTFIVE_API_KEY".to_owned()));
}

#[tokio::test]
async fn live_a_changed_answer_reaches_the_next_flush() {
    let reader = reader(&[("POINTFIVE_API_KEY", "pf-vault-key")]);
    let http = FakeHttp::uploading(2);
    let logger = logger_over(
        &http,
        managed(&reader, Some(&["POINTFIVE_API_KEY"])),
        default_params(),
    );
    flush_one(&logger, "evt-1").await;
    answer(&reader, "POINTFIVE_API_KEY", "pf-rotated-key");
    flush_one(&logger, "evt-2").await;
    assert_eq!(http.uploads().len(), 2);
    assert_eq!(
        http.authorizations(),
        vec!["Bearer pf-vault-key", "Bearer pf-rotated-key"]
    );
}

#[tokio::test]
async fn live_a_url_written_after_the_build_is_the_next_flush_url() {
    let environment = MutableEnvironment::with(&[("POINTFIVE_API_KEY", "pf-env-key")]);
    let http = FakeHttp::uploading(2);
    let logger = logger_over(&http, environment.secrets(), default_params());
    flush_one(&logger, "evt-1").await;
    environment.set("POINTFIVE_API_URL", "https://written.example/ingest");
    flush_one(&logger, "evt-2").await;
    let posted = posted_urls(&http);
    assert_eq!(posted.len(), 2);
    assert!(posted[0].starts_with(DEFAULT_API_URL), "{posted:?}");
    assert!(
        posted[1].starts_with("https://written.example/ingest"),
        "{posted:?}"
    );
    assert_eq!(
        http.authorizations(),
        vec!["Bearer pf-env-key", "Bearer pf-env-key"]
    );
}

#[tokio::test]
async fn live_an_environment_reference_reads_through_the_manager() {
    let reader = reader(&[("PF_KEY", "pf-reader-key")]);
    let http = FakeHttp::uploading(1);
    let logger = logger_over(
        &http,
        managed(&reader, Some(&["PF_KEY"])),
        params_with_key("os.environ/PF_KEY"),
    );
    flush_one(&logger, "evt-1").await;
    assert_eq!(http.authorizations(), vec!["Bearer pf-reader-key"]);
    assert_eq!(reads(&reader), vec!["PF_KEY"]);
}

#[tokio::test]
async fn live_a_literal_key_never_reaches_the_reader() {
    let reader = reader(&[]);
    let http = FakeHttp::uploading(1);
    let logger = logger_over(
        &http,
        managed(&reader, None),
        params_with_key("pf-literal-key"),
    );
    flush_one(&logger, "evt-1").await;
    assert_eq!(http.authorizations(), vec!["Bearer pf-literal-key"]);
    let names = reads(&reader);
    assert!(!names.contains(&"pf-literal-key".to_owned()), "{names:?}");
    assert!(
        !names.contains(&"POINTFIVE_API_KEY".to_owned()),
        "{names:?}"
    );
}

#[tokio::test]
async fn live_an_unset_reference_falls_back_to_the_pointfive_key() {
    let reader = reader(&[("POINTFIVE_API_KEY", "pf-fallback-key")]);
    let http = FakeHttp::uploading(1);
    let logger = logger_over(
        &http,
        managed(&reader, Some(&["PF_KEY", "POINTFIVE_API_KEY"])),
        params_with_key("os.environ/PF_KEY"),
    );
    flush_one(&logger, "evt-1").await;
    assert_eq!(http.authorizations(), vec!["Bearer pf-fallback-key"]);
    assert_eq!(reads(&reader), vec!["PF_KEY", "POINTFIVE_API_KEY"]);
}
