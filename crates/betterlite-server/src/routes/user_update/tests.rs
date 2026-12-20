#![cfg(test)]

use betterlite_config::sections::audit_events::Settings;

use super::audit_callback_rejection;

fn settings(callbacks: &[&str], store_audit_logs: Option<bool>) -> Settings {
    Settings {
        store_audit_logs,
        store_audit_logs_env: None,
        audit_log_callbacks: callbacks.iter().map(|name| String::from(*name)).collect(),
        s3_audit_callback_params: None,
    }
}

// A configured callback this route cannot deliver is refused with a 500 that names the setting.
#[test]
fn configured_audit_callbacks_are_rejected_explicitly() {
    let error = audit_callback_rejection(&settings(&["s3_v2", "custom"], None))
        .expect("configured callbacks are rejected");
    let exception = error.route_exception();
    assert_eq!(exception.error_type, "auth_error");
    assert_eq!(exception.code, "500");
    assert_eq!(
        exception.message,
        "{'error': 'litellm_settings.audit_log_callbacks is configured (s3_v2, custom) but this route cannot deliver audit callbacks'}"
    );
}

// No configured callback, or audit logging turned off, leaves the request untouched.
#[test]
fn no_callbacks_or_disabled_audit_logging_keeps_the_route_available() {
    assert!(audit_callback_rejection(&settings(&[], None)).is_none());
    assert!(audit_callback_rejection(&settings(&["s3_v2"], Some(false))).is_none());
}
