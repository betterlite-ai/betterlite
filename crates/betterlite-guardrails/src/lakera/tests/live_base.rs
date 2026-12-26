use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rstest::rstest;
use secrecy::ExposeSecret as _;
use tokio::sync::Mutex as AsyncMutex;

use crate::lakera::error::LakeraBaseError;
use crate::lakera::{DEFAULT_API_BASE, LegacyLakeraModeration, LegacyLakeraModerationParams};

pub(crate) const BASE_NAME: &str = "LAKERA_API_BASE";
pub(crate) const READER_BASE: &str = "https://reader.example";
pub(crate) const MAP_BASE: &str = "https://map.example";

// the reader holds a base and a key, and answers only the names hosted_keys lists
pub(crate) fn lakera_secrets(
    hosted: &[&str],
    map: &[(&str, &str)],
) -> (Arc<RecordingReader>, LiveSecrets) {
    let reader = Arc::new(RecordingReader::default());
    reader.answers.lock().unwrap().extend([
        (BASE_NAME.to_owned(), READER_BASE.to_owned()),
        ("LAKERA_API_KEY".to_owned(), "reader-key".to_owned()),
    ]);
    let hosted_keys = hosted.iter().map(|name| (*name).to_owned()).collect();
    let environment = map
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let secrets = live_with_reader(
        Arc::clone(&reader),
        Some(hosted_keys),
        Arc::new(AsyncMutex::new(environment)),
    );
    (reader, secrets)
}

async fn legacy(
    params: LegacyLakeraModerationParams,
    secrets: &LiveSecrets,
) -> Result<LegacyLakeraModeration, LakeraBaseError> {
    let env = BTreeMap::from([("LAKERA_API_KEY".to_owned(), "env-key".to_owned())]);
    LegacyLakeraModeration::with_secrets(params, secrets, &env, reqwest::Client::default()).await
}

#[rstest]
#[case::hosted_base_comes_from_the_reader(
    &[BASE_NAME],
    &[(BASE_NAME, MAP_BASE)],
    READER_BASE,
    &[BASE_NAME]
)]
#[case::unhosted_base_comes_from_the_map(&[], &[(BASE_NAME, MAP_BASE)], MAP_BASE, &[])]
#[case::unheld_base_takes_the_default(&[], &[], DEFAULT_API_BASE, &[])]
#[case::empty_base_takes_the_default(&[], &[(BASE_NAME, "")], DEFAULT_API_BASE, &[])]
#[tokio::test]
async fn live_base_resolves_through_get_secret(
    #[case] hosted: &[&str],
    #[case] map: &[(&str, &str)],
    #[case] expected: &str,
    #[case] expected_reads: &[&str],
) {
    let (reader, secrets) = lakera_secrets(hosted, map);
    let lakera = legacy(LegacyLakeraModerationParams::default(), &secrets)
        .await
        .unwrap();
    assert_eq!(lakera.api_base, expected);
    assert_eq!(*reader.reads.lock().unwrap(), expected_reads);
}

#[tokio::test]
async fn live_base_asks_for_nothing_when_the_base_is_configured() {
    let (reader, secrets) = lakera_secrets(&[BASE_NAME], &[]);
    let params = LegacyLakeraModerationParams {
        moderation_check: None,
        category_thresholds: None,
        api_base: Some("https://configured.example".to_owned()),
        api_key: None,
    };
    let lakera = legacy(params, &secrets).await.unwrap();
    assert_eq!(lakera.api_base, "https://configured.example");
    assert!(reader.reads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn live_base_reads_the_key_from_the_environment_and_never_the_reader() {
    let (reader, secrets) = lakera_secrets(&[BASE_NAME, "LAKERA_API_KEY"], &[]);
    let lakera = legacy(LegacyLakeraModerationParams::default(), &secrets)
        .await
        .unwrap();
    assert_eq!(lakera.api_key.expose_secret(), "env-key");
    assert_eq!(*reader.reads.lock().unwrap(), [BASE_NAME]);
}

#[tokio::test]
async fn live_base_refuses_a_boolean_base() {
    let (_reader, secrets) = lakera_secrets(&[], &[(BASE_NAME, "true")]);
    let Err(error) = legacy(LegacyLakeraModerationParams::default(), &secrets).await else {
        panic!("a boolean base is not a text");
    };
    assert!(matches!(error, LakeraBaseError::NotText), "{error}");
}
