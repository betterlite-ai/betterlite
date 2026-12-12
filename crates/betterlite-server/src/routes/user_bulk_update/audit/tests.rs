#![cfg(test)]

use super::check_callbacks;
use betterlite_config::sections::audit_events::Settings;

#[test]
fn configured_callbacks_are_named() {
    let mut settings = Settings::default();
    settings
        .audit_log_callbacks
        .push(String::from("configured-hook"));
    settings.store_audit_logs = Some(true);
    let error = check_callbacks(&settings).unwrap_err();
    assert_eq!(error.status(), 500);
    assert!(error.to_string().contains("configured-hook"));
    settings.store_audit_logs = Some(false);
    check_callbacks(&settings).unwrap();
    settings.audit_log_callbacks.clear();
    settings.store_audit_logs = Some(true);
    check_callbacks(&settings).unwrap();
}
