#![cfg(test)]

use super::{petals_failure, response_headers};
use crate::operation::OperationError;
use crate::petals::error::PetalsError;
use http::{HeaderMap, HeaderValue};
use std::collections::BTreeMap;

#[test]
fn error_headers_preserve_provider_metadata() {
    let mut headers = HeaderMap::new();
    headers.insert("retry-after", HeaderValue::from_static("7"));
    headers.insert("x-request-id", HeaderValue::from_static("request-1"));
    let expected = BTreeMap::from([
        (String::from("retry-after"), String::from("7")),
        (String::from("x-request-id"), String::from("request-1")),
    ]);
    assert_eq!(response_headers(&headers), expected);
    let error = petals_failure(PetalsError {
        status_code: 429,
        message: String::from("slow down"),
        headers: expected,
    });
    let OperationError::Provider { response } = error else {
        panic!("the provider error must retain its HTTP response");
    };
    assert_eq!(response.status, 429_u16);
    assert_eq!(response.body, b"slow down");
    assert_eq!(response.headers, headers);
}
