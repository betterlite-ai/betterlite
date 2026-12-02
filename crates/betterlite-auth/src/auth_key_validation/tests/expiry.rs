use rstest::rstest;
use secrecy::SecretString;

use crate::auth_errors::conversion::AuthFailure;
use crate::auth_key_validation::{ValidationOutcome, validate_resolved_virtual_key};

use super::support::{DepsOptions, Harness, key, validation_request};

const LONG_KEY: &str = "sk-abcdefghijklmnop1234";

fn expired_error(result: Result<ValidationOutcome, Box<AuthFailure>>) -> AuthFailure {
    match result {
        Ok(_) => panic!("the expired key must be rejected"),
        Err(error) => *error,
    }
}

#[rstest]
#[case::aware("2026-06-01T10:00:00+02:00", Some("2026-06-01 10:00:00+02:00"))]
#[case::naive("2026-06-01T10:00:00", Some("2026-06-01 10:00:00+00:00"))]
#[case::equal_now("2026-06-01T12:00:00+00:00", None)]
#[case::equal_now_with_micros("2026-06-01T12:00:00.500000+00:00", None)]
#[case::future_date_only("2030-01-01", None)]
#[case::expired_date_only("2026-06-01", Some("2026-06-01 00:00:00+00:00"))]
#[case::minute_precision("2026-06-01T10:00+02:00", Some("2026-06-01 10:00:00+02:00"))]
#[case::space_separator("2026-06-01 10:00:00", Some("2026-06-01 10:00:00+00:00"))]
#[case::negative_offset("2026-06-01T06:00:00-03:00", Some("2026-06-01 06:00:00-03:00"))]
#[case::fraction_truncated(
    "2026-06-01T10:00:00.123456789Z",
    Some("2026-06-01 10:00:00.123456+00:00")
)]
#[tokio::test]
async fn expiry_datetime_iso_naive_utc_and_equal_now(
    #[case] expiry: &str,
    #[case] printed: Option<&str>,
) {
    let harness = Harness::new();
    let token = key(&format!(r#"{{"token":"sk-expiry","expires":"{expiry}"}}"#));
    let mut request = validation_request(Some(token));
    request.presented_key = Some(SecretString::from(LONG_KEY.to_owned()));
    let result = Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        request,
    ))
    .await;
    match printed {
        Some(expected) => {
            let AuthFailure::Proxy { exception, .. } = expired_error(result) else {
                panic!("an expired key is a ProxyException");
            };
            assert!(
                exception.message.contains(expected),
                "the message prints the datetime: {}",
                exception.message
            );
            assert!(
                exception
                    .message
                    .contains("current time 2026-06-01 12:00:00+00:00")
            );
        }
        None => {
            result.unwrap();
        }
    }
}

#[tokio::test]
async fn expired_key_message_and_masked_param() {
    Box::pin(expired_long_key()).await;
    Box::pin(expired_short_key()).await;
    Box::pin(expired_missing_key()).await;
}

async fn expired_long_key() {
    let harness = Harness::new();
    let token = key(r#"{"token":"sk-expired","expires":"2026-05-01T00:00:00+00:00"}"#);
    let mut request = validation_request(Some(token));
    request.presented_key = Some(SecretString::from(LONG_KEY.to_owned()));
    let AuthFailure::Proxy {
        exception,
        invalid_virtual_key,
    } = expired_error(
        Box::pin(validate_resolved_virtual_key(
            &harness.deps(DepsOptions::default()),
            request,
        ))
        .await,
    )
    else {
        panic!("an expired key is a ProxyException");
    };
    assert!(!invalid_virtual_key);
    assert_eq!(exception.error_type, "expired_key");
    assert_eq!(exception.code, "401");
    assert_eq!(
        exception.message,
        "Authentication Error - Expired Key. Key Expiry time 2026-05-01 00:00:00+00:00 and current time 2026-06-01 12:00:00+00:00"
    );
    assert_eq!(exception.param.as_deref(), Some("sk-...1234"));
}

async fn expired_short_key() {
    let harness = Harness::new();
    let token = key(r#"{"token":"sk-expired","expires":"2026-05-01T00:00:00+00:00"}"#);
    let mut request = validation_request(Some(token));
    request.presented_key = Some(SecretString::from("sk-short".to_owned()));
    let AuthFailure::Proxy { exception, .. } = expired_error(
        Box::pin(validate_resolved_virtual_key(
            &harness.deps(DepsOptions::default()),
            request,
        ))
        .await,
    ) else {
        panic!("an expired key is a ProxyException");
    };
    assert_eq!(exception.param.as_deref(), Some("sk-..."));
}

async fn expired_missing_key() {
    let harness = Harness::new();
    let token = key(r#"{"token":"sk-expired","expires":"2026-05-01T00:00:00+00:00"}"#);
    let AuthFailure::Proxy { exception, .. } = expired_error(
        Box::pin(validate_resolved_virtual_key(
            &harness.deps(DepsOptions::default()),
            validation_request(Some(token)),
        ))
        .await,
    ) else {
        panic!("an expired key is a ProxyException");
    };
    assert_eq!(exception.param.as_deref(), Some("sk-..."));
}

#[rstest]
#[case::text("not-a-date")]
#[case::impossible_month("2026-13-01T00:00:00")]
#[case::unix_timestamp("1780315200")]
#[tokio::test]
async fn malformed_expiry_maps_through_auth_errors(#[case] expiry: &str) {
    let harness = Harness::new();
    let token = key(&format!(
        r#"{{"token":"sk-malformed","expires":"{expiry}"}}"#
    ));
    let error = Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(token)),
    ))
    .await
    .map_err(|failure| *failure)
    .unwrap_err();
    let AuthFailure::Other { message, param } = error else {
        panic!("the parse failure is a plain exception");
    };
    assert_eq!(param, None);
    assert_eq!(message, format!("Invalid isoformat string: '{expiry}'"));
}
