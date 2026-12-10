use std::sync::Mutex;

use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;

use super::support::ScriptedDuplicates;
use crate::user_fields::duplicates::{
    DuplicateConflict, DuplicateError, DuplicateField, DuplicateLookupError,
    PostgresDuplicateLookup, check_duplicate_user_field,
};

#[tokio::test]
async fn duplicate_empty_skips_db() {
    check_duplicate_user_field(None, DuplicateField::Email, None)
        .await
        .unwrap();
    check_duplicate_user_field(None, DuplicateField::Id, Some(""))
        .await
        .unwrap();

    let lookup = ScriptedDuplicates {
        stored: Some("stored@example.com".to_owned()),
        failure: false,
        queries: Mutex::new(Vec::new()),
    };
    check_duplicate_user_field(Some(&lookup), DuplicateField::Email, Some(""))
        .await
        .unwrap();
    assert!(lookup.queries.lock().unwrap().is_empty());
}

#[tokio::test]
async fn duplicate_whitespace_queries_empty() {
    let lookup = ScriptedDuplicates {
        stored: None,
        failure: false,
        queries: Mutex::new(Vec::new()),
    };
    check_duplicate_user_field(Some(&lookup), DuplicateField::Email, Some("   "))
        .await
        .unwrap();
    let queries = lookup.queries.lock().unwrap();
    assert_eq!(queries.len(), 1);
    assert_eq!(queries[0].0, DuplicateField::Email);
    assert_eq!(queries[0].1, "");
}

#[tokio::test]
async fn duplicate_existing_value_message() {
    let email = ScriptedDuplicates {
        stored: Some("Stored@Example.com".to_owned()),
        failure: false,
        queries: Mutex::new(Vec::new()),
    };
    let failure =
        check_duplicate_user_field(Some(&email), DuplicateField::Email, Some("new@example.com"))
            .await
            .unwrap_err();
    match &failure {
        DuplicateError::Conflict(conflict) => {
            assert_eq!(conflict.label, "email");
            assert_eq!(conflict.existing, "Stored@Example.com");
        }
        other @ (DuplicateError::DatabaseNotConnected | DuplicateError::Lookup(_)) => {
            panic!("expected a conflict, found {other:?}")
        }
    }
    assert_eq!(DuplicateConflict::STATUS, 409);
    assert_eq!(
        failure.to_string(),
        "User with email Stored@Example.com already exists"
    );

    let id = ScriptedDuplicates {
        stored: Some("user-1".to_owned()),
        failure: false,
        queries: Mutex::new(Vec::new()),
    };
    let id_failure = check_duplicate_user_field(Some(&id), DuplicateField::Id, Some("user-1"))
        .await
        .unwrap_err();
    assert_eq!(id_failure.to_string(), "User with id user-1 already exists");
}

#[tokio::test]
async fn duplicate_db_absent() {
    let failure = check_duplicate_user_field(None, DuplicateField::Email, Some("a@example.com"))
        .await
        .unwrap_err();
    assert!(matches!(failure, DuplicateError::DatabaseNotConnected));
    assert_eq!(failure.to_string(), "Database not connected");

    let store = PostgresStore { pool: None };
    let adapter = PostgresDuplicateLookup { store: &store };
    let session_failure =
        check_duplicate_user_field(Some(&adapter), DuplicateField::Id, Some("user-1"))
            .await
            .unwrap_err();
    match session_failure {
        DuplicateError::Lookup(DuplicateLookupError::Session(DbError::NoDbConnected)) => {}
        other @ (DuplicateError::DatabaseNotConnected
        | DuplicateError::Conflict(_)
        | DuplicateError::Lookup(_)) => panic!("expected a missing session, found {other:?}"),
    }

    let failing = ScriptedDuplicates {
        stored: None,
        failure: true,
        queries: Mutex::new(Vec::new()),
    };
    let lookup_failure =
        check_duplicate_user_field(Some(&failing), DuplicateField::Email, Some("a@b.c"))
            .await
            .unwrap_err();
    assert!(matches!(
        lookup_failure,
        DuplicateError::Lookup(DuplicateLookupError::Session(DbError::NoDbConnected))
    ));
}
