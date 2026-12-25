use std::sync::Arc;

use betterlite_guardrails::repello_lifecycle::config::{RepelloAIParams, RepelloAISettings};
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::Mutex as AsyncMutex;

use crate::support::{entries_map, params};

const ARGUS_KEY: &str = "ARGUS_API_KEY";
const REPELLO_KEY: &str = "REPELLOAI_API_KEY";
const REPELLO_BASE: &str = "REPELLOAI_API_BASE";

struct Resolved {
    settings: RepelloAISettings,
    reads: Vec<String>,
}

async fn resolve_hosted(
    configured: &RepelloAIParams,
    hosted: &[&str],
    answers: &[(&str, &str)],
    live_map: &[(&str, &str)],
) -> Resolved {
    let reader = Arc::new(RecordingReader::default());
    reader.answers.lock().unwrap().extend(entries_map(answers));
    let secrets = live_with_reader(
        Arc::clone(&reader),
        Some(hosted.iter().map(|name| (*name).to_owned()).collect()),
        Arc::new(AsyncMutex::new(entries_map(live_map))),
    );
    let settings = RepelloAISettings::resolve(configured, &secrets)
        .await
        .unwrap();
    let reads = reader.reads.lock().unwrap().clone();
    Resolved { settings, reads }
}

#[tokio::test]
async fn the_argus_key_comes_from_the_reader() {
    let resolved =
        resolve_hosted(&params(), &[ARGUS_KEY], &[(ARGUS_KEY, "vault-argus")], &[]).await;
    assert_eq!(resolved.settings.api_key.expose_secret(), "vault-argus");
    assert_eq!(resolved.reads, [ARGUS_KEY]);
}

#[tokio::test]
async fn an_unanswered_argus_key_reads_the_repello_key_from_the_map() {
    let resolved = resolve_hosted(
        &params(),
        &[ARGUS_KEY],
        &[],
        &[(REPELLO_KEY, "map-repello")],
    )
    .await;
    assert_eq!(resolved.settings.api_key.expose_secret(), "map-repello");
    assert_eq!(resolved.reads, [ARGUS_KEY]);
}

#[tokio::test]
async fn a_hosted_api_base_comes_from_the_reader() {
    let resolved = resolve_hosted(
        &params(),
        &[REPELLO_BASE],
        &[(REPELLO_BASE, "http://vault.test")],
        &[(ARGUS_KEY, "map-argus")],
    )
    .await;
    assert_eq!(resolved.settings.api_base, "http://vault.test");
    assert_eq!(resolved.settings.api_key.expose_secret(), "map-argus");
    assert_eq!(resolved.reads, [REPELLO_BASE]);
}

#[tokio::test]
async fn a_params_api_key_asks_for_neither_key_name() {
    let mut configured = params();
    configured.api_key = Some(SecretString::from("param-key".to_owned()));
    let resolved = resolve_hosted(
        &configured,
        &[ARGUS_KEY, REPELLO_KEY, REPELLO_BASE],
        &[(ARGUS_KEY, "vault-argus"), (REPELLO_KEY, "vault-repello")],
        &[],
    )
    .await;
    assert_eq!(resolved.settings.api_key.expose_secret(), "param-key");
    assert_eq!(resolved.reads, [REPELLO_BASE]);
}
