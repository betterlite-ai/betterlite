#![cfg(test)]

use betterlite_config::sections::settings::JsonValue;
use betterlite_server_base::audit_events::callbacks::AuditCallbackRegistry as _;

use super::Unconfigured;

#[test]
fn unconfigured_callbacks_are_not_claimed() {
    assert!(Unconfigured.resolve("unknown").is_none());
    assert!(
        Unconfigured
            .build_dedicated_s3_logger(&JsonValue::Null)
            .is_err()
    );
}
