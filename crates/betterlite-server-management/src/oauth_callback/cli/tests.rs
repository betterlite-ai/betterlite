#![cfg(test)]

use super::defaults;
use betterlite_auth::sso_types::identity::ParsedOpenIdResult;
use betterlite_config::sso_user_sync::Settings;
use rust_decimal::Decimal;
use serde_json::Number;

#[test]
fn cli_identity_defaults() {
    let identity = ParsedOpenIdResult {
        user_id: Some("u".to_owned()),
        user_email: Some("u@example.org".to_owned()),
        user_role: Some("internal_user".to_owned()),
    };
    let settings = Settings {
        default_internal_user_params: None,
        max_internal_user_budget: Some(Number::from(5_u32)),
        internal_user_budget_duration: Some("10d".to_owned()),
        proxy_admin_id: None,
    };
    let values = defaults(&settings, &identity).unwrap().unwrap();
    assert_eq!(values.user_id, "u");
    assert_eq!(values.user_email, identity.user_email);
    assert_eq!(values.user_role, identity.user_role);
    assert!(values.models.is_empty());
    assert_eq!(values.max_budget, Some(Decimal::from(5_u32)));
    assert_eq!(
        values.budget_duration,
        settings.internal_user_budget_duration
    );
    assert_eq!(
        defaults(&settings, &ParsedOpenIdResult::default()).unwrap(),
        None
    );
}
