#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_core::embedding_rerank_providers::RerankConfig;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::Mutex as AsyncMutex;

use super::environment_key;

const FAMILY_NAMES: [&str; 6] = [
    "COHERE_API_KEY",
    "CO_API_KEY",
    "INFINITY_API_KEY",
    "DEEPINFRA_API_KEY",
    "VOYAGE_API_KEY",
    "VOYAGE_AI_API_KEY",
];

fn pairs(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
    entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn reader(answers: &[(&str, &str)]) -> Arc<RecordingReader> {
    let recording = RecordingReader::default();
    recording.answers.lock().unwrap().extend(pairs(answers));
    Arc::new(recording)
}

fn hosted(recording: &Arc<RecordingReader>, names: &[&str], map: &[(&str, &str)]) -> LiveSecrets {
    let hosted_keys = names.iter().map(|name| (*name).to_owned()).collect();
    live_with_reader(
        Arc::clone(recording),
        Some(hosted_keys),
        Arc::new(AsyncMutex::new(pairs(map))),
    )
}

fn reads(recording: &RecordingReader) -> Vec<String> {
    recording.reads.lock().unwrap().clone()
}

async fn answer(
    config: RerankConfig,
    passed: Option<&str>,
    secrets: &LiveSecrets,
) -> Option<String> {
    let api_key = passed.map(SecretString::from);
    environment_key(config, api_key.as_ref(), secrets)
        .await
        .expect("the names read")
        .map(|key| key.expose_secret().to_owned())
}

#[tokio::test]
async fn an_answered_cohere_api_key_stops_before_co_api_key() {
    let recording = reader(&[("COHERE_API_KEY", "long"), ("CO_API_KEY", "short")]);
    let secrets = hosted(&recording, &FAMILY_NAMES, &[]);
    let key = answer(RerankConfig::Cohere, None, &secrets).await;
    assert_eq!(key.as_deref(), Some("long"));
    assert_eq!(reads(&recording), ["COHERE_API_KEY"]);
}

#[tokio::test]
async fn an_unset_cohere_api_key_reads_co_api_key_second() {
    let recording = reader(&[("CO_API_KEY", "short")]);
    let secrets = hosted(&recording, &FAMILY_NAMES, &[]);
    let key = answer(RerankConfig::CohereV2, None, &secrets).await;
    assert_eq!(key.as_deref(), Some("short"));
    assert_eq!(reads(&recording), ["COHERE_API_KEY", "CO_API_KEY"]);
}

#[rstest]
#[case::cohere(RerankConfig::Cohere)]
#[case::cohere_v2(RerankConfig::CohereV2)]
#[case::infinity(RerankConfig::Infinity)]
#[case::jina_ai(RerankConfig::JinaAi)]
#[case::deepinfra(RerankConfig::Deepinfra)]
#[case::voyage(RerankConfig::Voyage)]
#[tokio::test]
async fn a_passed_key_reads_no_name(#[case] config: RerankConfig) {
    let recording = reader(&[("COHERE_API_KEY", "long"), ("VOYAGE_API_KEY", "voyage")]);
    let secrets = hosted(&recording, &FAMILY_NAMES, &[("DEEPINFRA_API_KEY", "map")]);
    assert_eq!(answer(config, Some("passed"), &secrets).await, None);
    assert!(reads(&recording).is_empty());
}

#[rstest]
#[case::infinity_twice(RerankConfig::Infinity, &["INFINITY_API_KEY", "INFINITY_API_KEY"])]
#[case::deepinfra(RerankConfig::Deepinfra, &["DEEPINFRA_API_KEY"])]
#[case::voyage(RerankConfig::Voyage, &["VOYAGE_API_KEY", "VOYAGE_AI_API_KEY"])]
#[case::jina_ai(RerankConfig::JinaAi, &[])]
#[tokio::test]
async fn each_family_reads_its_names_in_order(
    #[case] config: RerankConfig,
    #[case] expected: &[&str],
) {
    let recording = reader(&[]);
    let secrets = hosted(&recording, &FAMILY_NAMES, &[]);
    assert_eq!(answer(config, None, &secrets).await, None);
    assert_eq!(reads(&recording), expected);
}

#[tokio::test]
async fn a_name_outside_hosted_keys_answers_from_the_map() {
    let recording = reader(&[("VOYAGE_AI_API_KEY", "manager")]);
    let secrets = hosted(
        &recording,
        &["VOYAGE_AI_API_KEY"],
        &[("VOYAGE_API_KEY", "from-map")],
    );
    let key = answer(RerankConfig::Voyage, None, &secrets).await;
    assert_eq!(key.as_deref(), Some("from-map"));
    assert!(reads(&recording).is_empty());
}

#[tokio::test]
async fn a_changed_answer_reaches_the_next_call() {
    let recording = reader(&[("DEEPINFRA_API_KEY", "first")]);
    let secrets = hosted(&recording, &FAMILY_NAMES, &[]);
    let first = answer(RerankConfig::Deepinfra, None, &secrets).await;
    recording
        .answers
        .lock()
        .unwrap()
        .insert(String::from("DEEPINFRA_API_KEY"), String::from("rotated"));
    let second = answer(RerankConfig::Deepinfra, None, &secrets).await;
    assert_eq!(first.as_deref(), Some("first"));
    assert_eq!(second.as_deref(), Some("rotated"));
}
