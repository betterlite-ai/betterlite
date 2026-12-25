#![cfg(test)]

use betterlite_config::sections::settings::JsonValue;
use rstest::rstest;

use crate::api::anthropic_messages_routes::errors::FailureKind;
use crate::api::anthropic_messages_routes::errors::convert::failure_text;

#[rstest]
#[case::disconnect(499, "Client disconnected the request", true)]
#[case::different_detail(499, "Client disconnected", false)]
#[case::lower_status(498, "Client disconnected the request", false)]
#[case::server_error(500, "Client disconnected the request", false)]
fn http_log_projection_keeps_status_and_detail(
    #[case] status: u16,
    #[case] detail: &str,
    #[case] disconnected: bool,
) {
    let failure = FailureKind::Http {
        status,
        detail: JsonValue::String(detail.to_owned()),
    };
    assert_eq!(
        failure_text(&failure),
        (format!("{status}: \"{detail}\""), disconnected)
    );
}

#[test]
fn structured_disconnect_detail_is_not_a_disconnect() {
    let detail =
        serde_json::from_str::<JsonValue>(r#"{"error":"Client disconnected the request"}"#)
            .unwrap();
    let failure = FailureKind::Http {
        status: 499,
        detail,
    };
    assert_eq!(
        failure_text(&failure),
        (
            r#"499: {"error":"Client disconnected the request"}"#.to_owned(),
            false
        )
    );
}
