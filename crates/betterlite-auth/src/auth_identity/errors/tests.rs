#![cfg(test)]

use std::error::Error as _;

use rstest::rstest;

use super::AuthError;
use crate::auth_key_lookup::error::KeyLookupError;
use crate::identity_store::error::IdentityStoreError;

#[test]
fn no_database_has_no_http_mapping() {
    let error = AuthError::NoDatabaseConnection;
    assert_eq!(error.kind(), "no_database_connection");
    assert!(error.http_mapping().is_none());
}

#[test]
fn cache_only_miss_is_distinct() {
    let error = AuthError::KeyNotInCache {
        hashed_token: "deadbeef".to_owned(),
    };
    assert_eq!(error.kind(), "key_not_in_cache");
    assert_ne!(
        error.kind(),
        AuthError::KeyNotFound {
            hashed_token: "deadbeef".to_owned()
        }
        .kind()
    );
    assert!(error.http_mapping().is_none());
}

#[test]
fn missing_key_401_token_not_found() {
    let error = AuthError::KeyNotFound {
        hashed_token: "deadbeef".to_owned(),
    };
    let mapping = error.http_mapping().unwrap();
    assert_eq!(mapping.status, 401);
    assert_eq!(mapping.error_type, "token_not_found_in_db");
    assert_eq!(mapping.param, "key");
}

#[test]
fn missing_key_empty_headers_and_string_code() {
    let error = AuthError::KeyNotFound {
        hashed_token: "deadbeef".to_owned(),
    };
    let mapping = error.http_mapping().unwrap();
    assert_eq!(mapping.code, "401");
    assert!(mapping.headers.is_empty());
}

#[test]
fn missing_source_key_is_distinct() {
    let error = AuthError::PrincipalMissingSourceKey;
    assert_eq!(error.kind(), "principal_missing_source_key");
    assert!(error.http_mapping().is_none());
}

#[test]
fn absent_user_not_database_failure() {
    let error = AuthError::UserNotFound {
        user_id: "u1".to_owned(),
    };
    assert_eq!(error.kind(), "user_not_found");
    assert_ne!(error.kind(), AuthError::NoDatabaseConnection.kind());
    assert!(error.http_mapping().is_none());
}

#[rstest]
#[case::no_database(
    IdentityStoreError::KeyLookup(KeyLookupError::NoDatabase),
    "no_database_connection"
)]
#[case::cache_only(
    IdentityStoreError::KeyLookup(KeyLookupError::NotInCache { key: "deadbeef".to_owned() }),
    "key_not_in_cache"
)]
#[case::missing_key(
    IdentityStoreError::KeyLookup(KeyLookupError::MissingKey { key: "deadbeef".to_owned() }),
    "key_not_found"
)]
#[case::missing_source_key(
    IdentityStoreError::PrincipalMissingSourceKey,
    "principal_missing_source_key"
)]
#[case::row_shape(
    IdentityStoreError::KeyLookup(KeyLookupError::NotAnObject),
    "resolution_failed"
)]
#[case::missing_ports(
    IdentityStoreError::MissingPorts { ports: "reader".to_owned() },
    "resolution_failed"
)]
fn store_errors_keep_their_resolver_names(
    #[case] error: IdentityStoreError,
    #[case] expected: &str,
) {
    assert_eq!(AuthError::from(error).kind(), expected);
}

#[test]
fn a_converted_lookup_miss_keeps_the_hash_it_looked_for() {
    let missing = AuthError::from(IdentityStoreError::KeyLookup(KeyLookupError::MissingKey {
        key: "deadbeef".to_owned(),
    }));
    let uncached = AuthError::from(IdentityStoreError::KeyLookup(KeyLookupError::NotInCache {
        key: "cafe".to_owned(),
    }));
    assert!(
        matches!(&missing, AuthError::KeyNotFound { hashed_token } if hashed_token == "deadbeef")
    );
    assert!(
        matches!(&uncached, AuthError::KeyNotInCache { hashed_token } if hashed_token == "cafe")
    );
    assert_eq!(missing.http_mapping().unwrap().status, 401);
}

#[test]
fn a_resolution_failure_keeps_the_store_error_as_its_source() {
    let converted = AuthError::from(IdentityStoreError::MissingPorts {
        ports: "reader".to_owned(),
    });
    assert!(converted.http_mapping().is_none());
    assert_eq!(
        converted.source().unwrap().to_string(),
        "the identity store is missing required ports: reader"
    );
}
