use std::error::Error as _;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use rstest::rstest;
use rust_decimal::Decimal;

use super::support::{build, no_secrets, priced, secrets, text};
use crate::azure_prompt_shield::cost::{CostTier, resolve_cost_tier, resolve_price};
use crate::azure_prompt_shield::error::PromptShieldError;
use crate::azure_prompt_shield::guardrail::AzurePromptShieldGuardrail;

#[rstest]
#[case::free("free", Some(CostTier::Free))]
#[case::paid("paid", Some(CostTier::Paid))]
#[case::mixed_case("PaId", Some(CostTier::Paid))]
#[case::padded("  paid ", Some(CostTier::Paid))]
#[case::blank("", None)]
#[case::spaces("   ", None)]
#[tokio::test]
async fn a_configured_tier_normalizes_to_free_paid_or_none(
    #[case] configured: &str,
    #[case] expected: Option<CostTier>,
) {
    let raw = text(configured);
    assert_eq!(
        resolve_cost_tier(Some(&raw), &no_secrets()).await.unwrap(),
        expected
    );
}

#[tokio::test]
async fn an_unset_or_null_tier_is_no_tier() {
    assert_eq!(resolve_cost_tier(None, &no_secrets()).await.unwrap(), None);
    let null = GuardrailValue::Null;
    assert_eq!(
        resolve_cost_tier(Some(&null), &no_secrets()).await.unwrap(),
        None
    );
}

#[rstest]
#[case::unknown_word(text("premium"), "\"premium\"")]
#[case::boolean(GuardrailValue::Boolean(true), "True")]
#[case::number(GuardrailValue::SignedInteger(2), "2")]
#[tokio::test]
async fn a_value_that_is_not_a_tier_is_rejected(
    #[case] configured: GuardrailValue,
    #[case] rendered: &str,
) {
    let error = resolve_cost_tier(Some(&configured), &no_secrets())
        .await
        .unwrap_err();
    assert!(
        matches!(&error, PromptShieldError::InvalidCostTier { .. }),
        "{error}"
    );
    assert!(
        error.to_string().contains("must be 'free' or 'paid'"),
        "{error}"
    );
    assert!(error.to_string().contains(rendered), "{error}");
}

#[tokio::test]
async fn a_tier_read_from_the_environment_is_normalized_too() {
    let lookup = secrets(&[("PROMPT_SHIELD_TIER", " Paid ")]);
    let reference = text("os.environ/PROMPT_SHIELD_TIER");
    assert_eq!(
        resolve_cost_tier(Some(&reference), &lookup).await.unwrap(),
        Some(CostTier::Paid)
    );
}

#[rstest]
#[case::missing(None)]
#[case::null(Some(GuardrailValue::Null))]
#[case::zero(Some(GuardrailValue::UnsignedInteger(0)))]
#[case::zero_text(Some(text("0")))]
#[tokio::test]
async fn a_paid_tier_requires_a_positive_price(#[case] price: Option<GuardrailValue>) {
    let error = resolve_price(price.as_ref(), Some(CostTier::Paid), &no_secrets())
        .await
        .unwrap_err();
    assert!(
        matches!(&error, PromptShieldError::PaidTierWithoutPrice),
        "{error}"
    );
    assert!(
        error
            .to_string()
            .contains("requires a positive price_per_1000_text_records"),
        "{error}"
    );
}

#[tokio::test]
async fn a_paid_tier_accepts_a_positive_price() {
    let price = text("0.5");
    assert_eq!(
        resolve_price(Some(&price), Some(CostTier::Paid), &no_secrets())
            .await
            .unwrap(),
        Some(Decimal::try_from(0.5_f64).unwrap())
    );
}

#[rstest]
#[case::float(GuardrailValue::Decimal(0.0))]
#[case::unsigned_integer(GuardrailValue::UnsignedInteger(0))]
#[case::signed_integer(GuardrailValue::SignedInteger(0))]
#[case::text(text("0"))]
#[tokio::test]
async fn a_zero_price_without_a_tier_is_allowed(#[case] price: GuardrailValue) {
    assert_eq!(
        resolve_price(Some(&price), None, &no_secrets())
            .await
            .unwrap(),
        Some(Decimal::ZERO)
    );
}

#[tokio::test]
async fn a_free_tier_keeps_the_configured_price() {
    let price = GuardrailValue::Decimal(5.0);
    assert_eq!(
        resolve_price(Some(&price), Some(CostTier::Free), &no_secrets())
            .await
            .unwrap(),
        Some(Decimal::new(5, 0))
    );
}

#[tokio::test]
async fn no_tier_with_no_price_tracks_usage_only() {
    assert_eq!(
        resolve_price(None, None, &no_secrets()).await.unwrap(),
        None
    );
}

#[tokio::test]
async fn a_boolean_price_is_not_a_number() {
    let price = GuardrailValue::Boolean(true);
    let error = resolve_price(Some(&price), None, &no_secrets())
        .await
        .unwrap_err();
    assert!(
        matches!(&error, PromptShieldError::PriceNotANumber { .. }),
        "{error}"
    );
}

#[tokio::test]
async fn a_word_price_is_not_a_number() {
    let price = text("cheap");
    let error = resolve_price(Some(&price), None, &no_secrets())
        .await
        .unwrap_err();
    assert!(
        matches!(&error, PromptShieldError::PriceNotANumber { .. }),
        "{error}"
    );
    assert!(error.to_string().contains("\"cheap\""), "{error}");
    assert!(error.source().is_some(), "{error}");
}

#[rstest]
#[case::float_without_a_tier(GuardrailValue::Decimal(-1.0), None)]
#[case::integer_without_a_tier(GuardrailValue::SignedInteger(-1), None)]
#[case::integer_with_a_free_tier(GuardrailValue::SignedInteger(-1), Some(CostTier::Free))]
#[case::integer_with_a_paid_tier(GuardrailValue::SignedInteger(-1), Some(CostTier::Paid))]
#[case::not_a_number(GuardrailValue::Decimal(f64::NAN), None)]
#[case::infinite(GuardrailValue::Decimal(f64::INFINITY), None)]
#[case::negative_infinite(GuardrailValue::Decimal(f64::NEG_INFINITY), None)]
#[tokio::test]
async fn a_negative_or_non_finite_price_is_rejected(
    #[case] price: GuardrailValue,
    #[case] tier: Option<CostTier>,
) {
    let error = resolve_price(Some(&price), tier, &no_secrets())
        .await
        .unwrap_err();
    assert!(
        matches!(&error, PromptShieldError::InvalidPrice { .. }),
        "{error}"
    );
    assert!(
        error
            .to_string()
            .contains("must be a finite, non-negative number"),
        "{error}"
    );
}

#[tokio::test]
async fn a_negative_text_price_is_rejected() {
    let price = text("-1.5");
    let error = resolve_price(Some(&price), None, &no_secrets())
        .await
        .unwrap_err();
    assert!(
        matches!(&error, PromptShieldError::InvalidPrice { .. }),
        "{error}"
    );
    assert!(error.to_string().contains("\"-1.5\""), "{error}");
}

#[tokio::test]
async fn a_blank_price_is_no_price() {
    let price = text("   ");
    assert_eq!(
        resolve_price(Some(&price), None, &no_secrets())
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn a_padded_text_price_is_trimmed() {
    let price = text("  0.5  ");
    assert_eq!(
        resolve_price(Some(&price), None, &no_secrets())
            .await
            .unwrap(),
        Some(Decimal::try_from(0.5_f64).unwrap())
    );
}

#[tokio::test]
async fn a_text_price_stays_a_decimal_instead_of_a_float() {
    let price = text("0.1234567890123456789012345678");
    assert_eq!(
        resolve_price(Some(&price), None, &no_secrets())
            .await
            .unwrap(),
        Some("0.1234567890123456789012345678".parse::<Decimal>().unwrap())
    );
}

#[tokio::test]
async fn a_price_outside_the_decimal_range_keeps_the_conversion_error() {
    let price = GuardrailValue::Decimal(1e300);
    let error = resolve_price(Some(&price), None, &no_secrets())
        .await
        .unwrap_err();
    assert!(
        matches!(&error, PromptShieldError::InvalidPrice { .. }),
        "{error}"
    );
    assert!(error.source().is_some(), "{error}");
}

#[tokio::test]
async fn a_paid_deployment_without_a_price_fails_to_start() {
    let params = priced(
        "http://127.0.0.1:1",
        Some(text("paid")),
        Some(GuardrailValue::Null),
    );
    let error = AzurePromptShieldGuardrail::new(params, &no_secrets())
        .await
        .unwrap_err();
    assert!(
        matches!(&error, PromptShieldError::PaidTierWithoutPrice),
        "{error}"
    );
}

#[tokio::test]
async fn the_guardrail_stores_the_resolved_tier_and_price() {
    let params = priced(
        "http://127.0.0.1:1",
        Some(text("paid")),
        Some(GuardrailValue::Decimal(0.25)),
    );
    let guardrail = build(params, &no_secrets()).await;
    assert_eq!(guardrail.cost_tier, Some(CostTier::Paid));
    assert_eq!(
        guardrail.price_per_1000_text_records,
        Some(Decimal::try_from(0.25_f64).unwrap())
    );
}
