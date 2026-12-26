use std::sync::Arc;

use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use secrecy::{ExposeSecret, SecretString};
use tokio::sync::Mutex as AsyncMutex;

use super::{args, environment};
use crate::qualifire::QualifireGuardrail;
use crate::qualifire::init::QualifireArgs;

const KEY_NAME: &str = "QUALIFIRE_API_KEY";

struct Built {
    guardrail: QualifireGuardrail,
    reads: Vec<String>,
}

async fn build_hosted(
    args: &QualifireArgs,
    answers: &[(&str, &str)],
    live_map: &[(&str, &str)],
    process_environment: &[(&str, &str)],
) -> Built {
    let reader = Arc::new(RecordingReader::default());
    reader.answers.lock().unwrap().extend(environment(answers));
    let secrets = live_with_reader(
        Arc::clone(&reader),
        Some(vec![KEY_NAME.to_owned()]),
        Arc::new(AsyncMutex::new(environment(live_map))),
    );
    let guardrail = QualifireGuardrail::new(
        args,
        &secrets,
        &environment(process_environment),
        reqwest::Client::default(),
    )
    .await
    .unwrap();
    let reads = reader.reads.lock().unwrap().clone();
    Built { guardrail, reads }
}

#[tokio::test]
async fn a_hosted_key_comes_from_the_reader_and_the_base_from_the_map() {
    let built = build_hosted(
        &args(),
        &[(KEY_NAME, "vault-key")],
        &[("QUALIFIRE_BASE_URL", "https://map.test")],
        &[],
    )
    .await;
    let settings = &built.guardrail.settings;
    assert_eq!(
        settings.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("vault-key")
    );
    assert_eq!(settings.api_base, "https://map.test");
    assert_eq!(built.reads, [KEY_NAME]);
}

#[tokio::test]
async fn an_unanswered_hosted_key_falls_through_to_the_environment() {
    let built = build_hosted(&args(), &[], &[], &[(KEY_NAME, "environment-key")]).await;
    assert_eq!(
        built
            .guardrail
            .settings
            .api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("environment-key")
    );
    assert_eq!(built.reads, [KEY_NAME]);
}

#[tokio::test]
async fn a_named_key_and_base_ask_the_reader_nothing() {
    let mut named = args();
    named.api_key = Some(SecretString::from("argument-key".to_owned()));
    named.api_base = Some("https://argument.test".to_owned());
    let built = build_hosted(&named, &[(KEY_NAME, "vault-key")], &[], &[]).await;
    assert_eq!(
        built
            .guardrail
            .settings
            .api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("argument-key")
    );
    assert_eq!(built.guardrail.settings.api_base, "https://argument.test");
    assert!(built.reads.is_empty(), "{:?}", built.reads);
}
