use std::collections::BTreeMap;

use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use rstest::rstest;
use secrecy::ExposeSecret as _;

use super::{args, base};
use crate::guardrail_initializers::lakera_v2::LakeraV2Args;
use crate::lakera::tests::live_base::{BASE_NAME, MAP_BASE, READER_BASE, lakera_secrets};
use crate::lakera_v2::guardrail::{DEFAULT_API_BASE, LakeraV2Guardrail, construction};

async fn v2(args: LakeraV2Args, secrets: &LiveSecrets) -> LakeraV2Guardrail {
    let env = BTreeMap::from([("LAKERA_API_KEY".to_owned(), "env-key".to_owned())]);
    construction::new(args, base(true), reqwest::Client::default(), secrets, &env)
        .await
        .unwrap()
}

// get_secret_str drops a boolean, so a "true" base takes the default where the legacy class refuses it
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
#[case::boolean_base_takes_the_default(&[], &[(BASE_NAME, "true")], DEFAULT_API_BASE, &[])]
#[tokio::test]
async fn live_base_resolves_through_get_secret_str(
    #[case] hosted: &[&str],
    #[case] map: &[(&str, &str)],
    #[case] expected: &str,
    #[case] expected_reads: &[&str],
) {
    let (reader, secrets) = lakera_secrets(hosted, map);
    let guardrail = v2(args(), &secrets).await;
    assert_eq!(guardrail.api_base, expected);
    assert_eq!(*reader.reads.lock().unwrap(), expected_reads);
}

#[tokio::test]
async fn live_base_asks_for_nothing_when_the_base_is_configured() {
    let (reader, secrets) = lakera_secrets(&[BASE_NAME], &[(BASE_NAME, MAP_BASE)]);
    let mut configured = args();
    configured.api_base = Some("https://configured.example".to_owned());
    let guardrail = v2(configured, &secrets).await;
    assert_eq!(guardrail.api_base, "https://configured.example");
    assert!(reader.reads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn live_base_reads_the_key_from_the_environment_and_never_the_reader() {
    let (reader, secrets) = lakera_secrets(&[BASE_NAME, "LAKERA_API_KEY"], &[]);
    let guardrail = v2(args(), &secrets).await;
    assert_eq!(guardrail.api_key.expose_secret(), "env-key");
    assert_eq!(guardrail.api_base, READER_BASE);
    assert_eq!(*reader.reads.lock().unwrap(), [BASE_NAME]);
}
