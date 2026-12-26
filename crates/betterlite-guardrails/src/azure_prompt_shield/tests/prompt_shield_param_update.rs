use std::error::Error as _;
use std::time::Duration;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::ExposeSecret as _;

use super::support::{build, guardrail, litellm_params, no_secrets, priced, secrets, text};
use crate::azure_content_safety::api_version::DEFAULT_API_VERSION;
use crate::azure_content_safety::base::DEFAULT_TIMEOUT;
use crate::azure_prompt_shield::cost::CostTier;
use crate::azure_prompt_shield::error::PromptShieldError;
use crate::azure_prompt_shield::guardrail::AzurePromptShieldGuardrail;

const BASE: &str = "http://127.0.0.1:1";

async fn priced_guardrail() -> AzurePromptShieldGuardrail {
    build(
        priced(
            BASE,
            Some(text("paid")),
            Some(GuardrailValue::Decimal(0.25)),
        ),
        &no_secrets(),
    )
    .await
}

#[tokio::test]
async fn an_update_replaces_credentials_pricing_version_and_timeout() {
    let lookup = secrets(&[("AZURE_KEY", "updated-key")]);
    let mut guardrail = guardrail(BASE).await;
    guardrail
        .update_litellm_params(
            &litellm_params(
                r#"{"guardrail": "azure/prompt_shield", "mode": "pre_call",
                    "api_key": "os.environ/AZURE_KEY", "api_base": "http://new-base",
                    "api_version": "2023-01-01", "timeout": 5.0,
                    "cost_tier": "paid", "price_per_1000_text_records": 0.5,
                    "default_on": true}"#,
            ),
            &lookup,
        )
        .await
        .unwrap();
    assert_eq!(guardrail.transport.api_key.expose_secret(), "updated-key");
    assert_eq!(guardrail.transport.api_base, "http://new-base");
    assert_eq!(guardrail.transport.api_version, "2023-01-01");
    assert_eq!(guardrail.transport.timeout, Duration::from_secs(5));
    assert_eq!(guardrail.cost_tier, Some(CostTier::Paid));
    assert_eq!(
        guardrail.price_per_1000_text_records,
        Some(Decimal::try_from(0.5_f64).unwrap())
    );
    assert!(guardrail.base.settings.default_on);
}

#[rstest]
#[case::paid_without_price(
    r#"{"guardrail": "azure/prompt_shield", "mode": "pre_call", "cost_tier": "paid", "api_base": "http://changed"}"#,
    "requires a positive price"
)]
#[case::unknown_tier(
    r#"{"guardrail": "azure/prompt_shield", "mode": "pre_call", "cost_tier": "premium", "api_base": "http://changed"}"#,
    "must be 'free' or 'paid'"
)]
#[case::bad_price(
    r#"{"guardrail": "azure/prompt_shield", "mode": "pre_call", "cost_tier": "paid", "price_per_1000_text_records": "cheap", "api_base": "http://changed"}"#,
    "must be a number"
)]
#[case::bad_credential(
    r#"{"guardrail": "azure/prompt_shield", "mode": "pre_call", "api_key": "os.environ/MISSING_KEY", "api_base": "http://changed"}"#,
    "unset or blank"
)]
#[case::bad_version(
    r#"{"guardrail": "azure/prompt_shield", "mode": "pre_call", "api_version": 2, "api_base": "http://changed"}"#,
    "api_version must be a string"
)]
#[case::bad_timeout(
    r#"{"guardrail": "azure/prompt_shield", "mode": "pre_call", "timeout": -1.0, "api_base": "http://changed"}"#,
    "timeout must be a non-negative number"
)]
#[tokio::test]
async fn an_invalid_update_leaves_the_guardrail_untouched(
    #[case] update: &str,
    #[case] message: &str,
) {
    let mut guardrail = priced_guardrail().await;
    let error = guardrail
        .update_litellm_params(&litellm_params(update), &no_secrets())
        .await
        .unwrap_err();
    assert!(error.to_string().contains(message), "{error}");
    assert_eq!(guardrail.transport.api_base, BASE);
    assert_eq!(guardrail.transport.api_key.expose_secret(), "azure-key");
    assert_eq!(guardrail.transport.api_version, DEFAULT_API_VERSION);
    assert_eq!(guardrail.transport.timeout, DEFAULT_TIMEOUT);
    assert_eq!(guardrail.cost_tier, Some(CostTier::Paid));
    assert_eq!(
        guardrail.price_per_1000_text_records,
        Some(Decimal::try_from(0.25_f64).unwrap())
    );
}

#[tokio::test]
async fn an_invalid_timeout_keeps_the_conversion_error_as_its_source() {
    let mut guardrail = priced_guardrail().await;
    let error = guardrail
        .update_litellm_params(
            &litellm_params(
                r#"{"guardrail": "azure/prompt_shield", "mode": "pre_call", "timeout": -1.0}"#,
            ),
            &no_secrets(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&error, PromptShieldError::InvalidTimeout { .. }),
        "{error}"
    );
    assert!(error.source().is_some(), "{error}");
}

#[tokio::test]
async fn an_update_without_credentials_keeps_the_running_ones() {
    let mut guardrail = guardrail(BASE).await;
    guardrail
        .update_litellm_params(
            &litellm_params(
                r#"{"guardrail": "azure/prompt_shield", "mode": "pre_call", "cost_tier": "free"}"#,
            ),
            &no_secrets(),
        )
        .await
        .unwrap();
    assert_eq!(guardrail.transport.api_key.expose_secret(), "azure-key");
    assert_eq!(guardrail.transport.api_base, BASE);
    assert_eq!(guardrail.cost_tier, Some(CostTier::Free));
}

#[tokio::test]
async fn a_plain_credential_in_an_update_replaces_the_running_key() {
    let mut guardrail = guardrail(BASE).await;
    guardrail
        .update_litellm_params(
            &litellm_params(
                r#"{"guardrail": "azure/prompt_shield", "mode": "pre_call", "api_key": "plain-new-key"}"#,
            ),
            &no_secrets(),
        ).await
        .unwrap();
    assert_eq!(guardrail.transport.api_key.expose_secret(), "plain-new-key");
}

#[tokio::test]
async fn an_empty_api_version_in_an_update_counts_as_unset() {
    let mut guardrail = guardrail(BASE).await;
    guardrail
        .update_litellm_params(
            &litellm_params(
                r#"{"guardrail": "azure/prompt_shield", "mode": "pre_call", "api_version": ""}"#,
            ),
            &no_secrets(),
        )
        .await
        .unwrap();
    assert_eq!(guardrail.transport.api_version, DEFAULT_API_VERSION);
}

#[tokio::test]
async fn a_null_api_version_in_an_update_resets_to_the_default() {
    let mut guardrail = guardrail(BASE).await;
    guardrail.transport.api_version = "2023-01-01".to_owned();
    guardrail
        .update_litellm_params(
            &litellm_params(
                r#"{"guardrail": "azure/prompt_shield", "mode": "pre_call", "api_version": null}"#,
            ),
            &no_secrets(),
        )
        .await
        .unwrap();
    assert_eq!(guardrail.transport.api_version, DEFAULT_API_VERSION);
}

#[tokio::test]
async fn an_update_without_a_timeout_restores_the_default() {
    let mut guardrail = guardrail(BASE).await;
    guardrail.transport.timeout = Duration::from_secs(5);
    guardrail
        .update_litellm_params(
            &litellm_params(r#"{"guardrail": "azure/prompt_shield", "mode": "pre_call"}"#),
            &no_secrets(),
        )
        .await
        .unwrap();
    assert_eq!(guardrail.transport.timeout, DEFAULT_TIMEOUT);
}

#[tokio::test]
async fn an_os_environ_credential_never_overwrites_the_running_key() {
    let mut guardrail = guardrail(BASE).await;
    let error = guardrail
        .update_litellm_params(
            &litellm_params(
                r#"{"guardrail": "azure/prompt_shield", "mode": "pre_call", "api_key": "os.environ/UNSET_KEY"}"#,
            ),
            &no_secrets(),
        ).await
        .unwrap_err();
    assert!(
        matches!(&error, PromptShieldError::UnsetSecret { .. }),
        "{error}"
    );
    assert_eq!(guardrail.transport.api_key.expose_secret(), "azure-key");
}
