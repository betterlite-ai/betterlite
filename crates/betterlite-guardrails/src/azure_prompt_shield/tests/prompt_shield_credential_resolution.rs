use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::ExposeSecret as _;
use secrecy::SecretString;

use super::support::{build, no_secrets, params, priced, secrets, text};
use crate::azure_prompt_shield::cost::CostTier;
use crate::azure_prompt_shield::error::PromptShieldError;
use crate::azure_prompt_shield::guardrail::AzurePromptShieldGuardrail;
use crate::azure_prompt_shield::secret::{ENV_PREFIX, resolved_reference, resolved_secret_value};

#[tokio::test]
async fn an_environ_reference_resolves_to_the_environment_value() {
    let lookup = secrets(&[("AZURE_PROMPT_SHIELD_KEY", "env-key")]);
    assert_eq!(ENV_PREFIX, "os.environ/");
    assert_eq!(
        resolved_reference("os.environ/AZURE_PROMPT_SHIELD_KEY", &lookup)
            .await
            .unwrap(),
        "env-key"
    );
}

#[rstest]
#[case::plain("plain-key")]
#[case::empty("")]
#[case::with_spaces("  padded value  ")]
#[tokio::test]
async fn a_value_without_the_prefix_passes_through(#[case] value: &str) {
    assert_eq!(
        resolved_reference(value, &no_secrets()).await.unwrap(),
        value
    );
}

#[rstest]
#[case::missing(&[])]
#[case::blank(&[("AZURE_KEY", "   ")])]
#[tokio::test]
async fn an_unset_or_blank_reference_fails(#[case] pairs: &[(&str, &str)]) {
    let lookup = secrets(pairs);
    let error = resolved_reference("os.environ/AZURE_KEY", &lookup)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, PromptShieldError::UnsetSecret { .. }),
        "{error}"
    );
    assert!(
        error.to_string().contains("os.environ/AZURE_KEY"),
        "{error}"
    );
    assert!(
        error
            .to_string()
            .contains("unset or blank environment variable"),
        "{error}"
    );
}

#[tokio::test]
async fn an_empty_reference_name_is_unset() {
    let error = resolved_reference("os.environ/", &no_secrets())
        .await
        .unwrap_err();
    assert!(
        matches!(&error, PromptShieldError::UnsetSecret { .. }),
        "{error}"
    );
}

#[tokio::test]
async fn a_non_text_value_is_not_resolved() {
    let price = GuardrailValue::Decimal(2.5);
    assert_eq!(
        resolved_secret_value(Some(&price), &no_secrets())
            .await
            .unwrap(),
        Some(price)
    );
    assert_eq!(
        resolved_secret_value(Some(&GuardrailValue::Null), &no_secrets())
            .await
            .unwrap(),
        Some(GuardrailValue::Null)
    );
    assert_eq!(
        resolved_secret_value(None, &no_secrets()).await.unwrap(),
        None
    );
}

#[tokio::test]
async fn startup_resolves_the_key_base_and_pricing_references() {
    let lookup = secrets(&[
        ("AZURE_KEY", "env-key"),
        ("AZURE_BASE", "http://env-base"),
        ("TIER", "paid"),
        ("PRICE", "0.75"),
    ]);
    let mut params = priced(
        "ignored",
        Some(text("os.environ/TIER")),
        Some(text("os.environ/PRICE")),
    );
    params.api_key = SecretString::from("os.environ/AZURE_KEY".to_owned());
    params.api_base = "os.environ/AZURE_BASE".to_owned();
    let guardrail = build(params, &lookup).await;
    assert_eq!(guardrail.transport.api_key.expose_secret(), "env-key");
    assert_eq!(guardrail.transport.api_base, "http://env-base");
    assert_eq!(guardrail.cost_tier, Some(CostTier::Paid));
    assert_eq!(
        guardrail.price_per_1000_text_records,
        Some(Decimal::try_from(0.75_f64).unwrap())
    );
}

#[tokio::test]
async fn a_missing_reference_at_startup_fails_fast() {
    let mut params = params("http://127.0.0.1:1");
    params.api_key = SecretString::from("os.environ/MISSING_KEY".to_owned());
    let error = AzurePromptShieldGuardrail::new(params, &no_secrets())
        .await
        .unwrap_err();
    assert!(
        matches!(&error, PromptShieldError::UnsetSecret { .. }),
        "{error}"
    );
    assert!(error.to_string().contains("MISSING_KEY"), "{error}");
}
