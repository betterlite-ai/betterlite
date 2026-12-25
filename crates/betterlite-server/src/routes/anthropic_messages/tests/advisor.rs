use betterlite_config::tls::Verification;
use betterlite_core::api::messages_advisor::credentials::AdvisorUrlValidation as _;
use betterlite_core::api::messages_advisor::settings::AdvisorSettings;
use betterlite_http::user_url::validate::{SystemResolver, UrlValidator};

use crate::routes::tests::{empty_config, state_for};
use crate::state::user_url_policy::live_policy;

// the advisor's api_base check asks its validator for the flag, which reads a row stored after the route was built
#[test]
fn db_override_user_url_validation_advisor() {
    let state = state_for(&empty_config());
    let urls = live_policy(&state.shared, &state.config);
    let validator = UrlValidator::live(SystemResolver, urls, &Verification::Enabled);
    let configured = AdvisorSettings::from_config(&state.config).user_url_validation;
    assert!(validator.enabled(configured));
    state
        .shared
        .config_sync
        .runtime_overrides
        .set_user_url_validation(false);
    assert!(!validator.enabled(configured));
}
