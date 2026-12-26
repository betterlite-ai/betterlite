#![cfg(test)]

use super::{BTreeMap, FalAIError, OperationError, rejected};

#[test]
fn valid_error_headers_survive() {
    let error = FalAIError::Upstream {
        status: 429,
        message: "slow down".to_owned(),
        headers: BTreeMap::from([
            ("bad name".to_owned(), "invalid".to_owned()),
            ("x-bad-value".to_owned(), "one\ntwo".to_owned()),
            ("retry-after".to_owned(), "5".to_owned()),
        ]),
    };
    let OperationError::Provider { response } = rejected(&error) else {
        panic!("expected upstream error")
    };
    assert_eq!(response.status, 429);
    assert_eq!(response.headers.len(), 1);
    assert_eq!(response.headers.get("retry-after").unwrap(), "5");
}
