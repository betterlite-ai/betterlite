#![cfg(test)]

use betterlite_error::envelope::WireField;
use betterlite_models::decisions::Json;

use super::stream_error_envelope;

// exception_type maps a Bedrock throttling message to 429 before the proxy writes its error frame.
#[test]
fn throttling_maps_to_429() {
    let reported: Json =
        serde_json::from_str(r#"{"message":"ThrottlingException: slow down","code":400}"#)
            .expect("error object");
    let envelope = stream_error_envelope("bedrock", "bedrock/test", &reported);
    assert_eq!(envelope.error.message, "ThrottlingException: slow down");
    assert_eq!(envelope.error.code, WireField::Text(String::from("429")));
}
