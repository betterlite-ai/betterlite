#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_error::error::details::RateLimitDetails;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_error::rate_limit::RateLimitCategory;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::cooldown_policy::event::{CooldownEvent, CooldownObserver as _};
use betterlite_router::fallback_observations::observer::{FallbackEvent, FallbackObserver as _};
use rstest::rstest;
use rust_decimal::Decimal;

use super::super::tests::support::{DEPLOYMENT_STATE, fixture, series_label, totals};

const COOLED_DOWN: &str = "litellm_deployment_cooled_down";
const SUCCESSFUL_FALLBACKS: &str = "litellm_deployment_successful_fallbacks";
const FAILED_FALLBACKS: &str = "litellm_deployment_failed_fallbacks";

fn provider_rate_limit() -> ErrorClass {
    ErrorClass::RateLimit(Box::new(RateLimitDetails {
        context: ErrorContext {
            message: "slow down".to_owned(),
            model: Some("gpt-4".to_owned()),
            provider: Some("openai".to_owned()),
            max_retries: None,
            num_retries: None,
            body_type: None,
            body_param: None,
            body_code: None,
        },
        category: RateLimitCategory::VendorRateLimit,
        dimension: None,
        headers: BTreeMap::new(),
    }))
}

fn fallback_request() -> JsonObject {
    JsonObject::from([
        ("model".to_owned(), Json::Text("gpt-fallback".to_owned())),
        (
            "tags".to_owned(),
            Json::List(vec![Json::Text("prod".to_owned()), Json::Bool(true)]),
        ),
    ])
}

#[tokio::test]
async fn a_cooldown_sets_the_complete_outage_state_and_counts_once() {
    let fixture = fixture();
    let event = CooldownEvent {
        model_name: "gpt-4",
        model_id: "deployment-1",
        api_base: "",
        provider: "openai",
        exception_status: "429",
    };
    fixture.hooks.deployment_cooled_down(&event).unwrap();
    assert_eq!(
        totals(&fixture.registry, DEPLOYMENT_STATE),
        vec![Decimal::TWO]
    );
    assert_eq!(totals(&fixture.registry, COOLED_DOWN), vec![Decimal::ONE]);
    let label = |name: &str| series_label(&fixture.registry, COOLED_DOWN, name);
    assert_eq!(label("litellm_model_name"), "gpt-4");
    assert_eq!(label("model_id"), "deployment-1");
    assert_eq!(label("api_provider"), "openai");
    assert_eq!(label("exception_status"), "429");
    assert_eq!(
        series_label(&fixture.registry, DEPLOYMENT_STATE, "model_id"),
        "deployment-1"
    );
}

#[rstest]
#[case::success(true, SUCCESSFUL_FALLBACKS, FAILED_FALLBACKS)]
#[case::failure(false, FAILED_FALLBACKS, SUCCESSFUL_FALLBACKS)]
#[tokio::test]
async fn a_fallback_outcome_reaches_its_own_counter(
    #[case] succeeded: bool,
    #[case] counted: &str,
    #[case] untouched: &str,
) {
    let fixture = fixture();
    let request = fallback_request();
    let exception = provider_rate_limit();
    let event = FallbackEvent {
        original_model_group: "gpt-4",
        request: &request,
        exception: &exception,
    };
    let recorded = if succeeded {
        fixture.hooks.log_success_fallback_event(event).await
    } else {
        fixture.hooks.log_failure_fallback_event(event).await
    };
    recorded.unwrap();
    assert_eq!(totals(&fixture.registry, counted), vec![Decimal::ONE]);
    assert!(totals(&fixture.registry, untouched).is_empty());
    let label = |name: &str| series_label(&fixture.registry, counted, name);
    assert_eq!(label("requested_model"), "gpt-4");
    assert_eq!(label("fallback_model"), "gpt-fallback");
    assert_eq!(label("exception_status"), "429");
    assert_eq!(label("exception_class"), "Openai.RateLimitError");
}
