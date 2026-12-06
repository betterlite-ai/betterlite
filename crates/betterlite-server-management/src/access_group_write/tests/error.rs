#![cfg(test)]

use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_models::decisions::Json;
use rust_decimal::Decimal;

use super::support::{field, fixture, response_parts};
use crate::access_group_read::protocols::error::AccessGroupStoreError;
use crate::access_group_write::error::{
    AccessGroupWriteError, create_response, delete_response, is_unique_conflict,
    map_unique_conflict,
};

fn internal_envelope() -> Json {
    fixture(r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#)
}

fn delete_failure() -> Json {
    fixture(r#"{"detail":"Failed to delete access group. Please try again."}"#)
}

fn not_found(access_group_id: &str) -> Json {
    Json::Object(
        [(
            "detail".to_owned(),
            Json::Text(format!("Access group '{access_group_id}' not found")),
        )]
        .into_iter()
        .collect(),
    )
}

#[tokio::test]
async fn delete_exception_precedence() {
    let infra =
        AccessGroupWriteError::Store(AccessGroupStoreError::Database(DbError::NoDbConnected));
    let (status, body) = response_parts(delete_response(infra, "g1")).await;
    assert_eq!(status, 503);
    assert_eq!(
        field(&body, "detail"),
        &Json::Text(CommonProxyErrors::DbNotConnectedError.as_str().to_owned())
    );

    let missing = AccessGroupWriteError::Store(AccessGroupStoreError::RecordNotFound);
    let (status, body) = response_parts(delete_response(missing, "g1")).await;
    assert_eq!(status, 404);
    assert_eq!(body, not_found("g1"));

    let prisma = AccessGroupWriteError::internal("P2025: the record to delete does not exist");
    let (status, body) = response_parts(delete_response(prisma, "g1")).await;
    assert_eq!(status, 404);
    assert_eq!(body, not_found("g1"));

    let text = AccessGroupWriteError::internal("Record not found in the database");
    let (status, body) = response_parts(delete_response(text, "g1")).await;
    assert_eq!(status, 404);
    assert_eq!(body, not_found("g1"));

    // Both halves of the record-not-found shape are required: a lone "record" is an ordinary 500
    let record_only = AccessGroupWriteError::internal("the record disappeared");
    let (status, body) = response_parts(delete_response(record_only, "g1")).await;
    assert_eq!(status, 500);
    assert_eq!(body, delete_failure());

    let cache = AccessGroupWriteError::from(InvalidationError::Timestamp(Decimal::from(1)));
    let (status, body) = response_parts(delete_response(cache, "g1")).await;
    assert_eq!(status, 500);
    assert_eq!(body, delete_failure());

    let generic = AccessGroupWriteError::internal("something else broke");
    let (status, body) = response_parts(delete_response(generic, "g1")).await;
    assert_eq!(status, 500);
    assert_eq!(body, delete_failure());

    // The classification reads the error type, not its text: a plain message naming the database is not a 503
    let text_only =
        AccessGroupWriteError::internal(CommonProxyErrors::DbNotConnectedError.as_str());
    let (status, body) = response_parts(delete_response(text_only, "g1")).await;
    assert_eq!(status, 500);
    assert_eq!(body, delete_failure());
}

#[tokio::test]
async fn create_exception_responses() {
    let duplicate = AccessGroupWriteError::DuplicateName {
        access_group_name: "math".to_owned(),
    };
    let (status, body) = response_parts(create_response(duplicate)).await;
    assert_eq!(status, 409);
    assert_eq!(
        body,
        fixture(r#"{"detail":"Access group 'math' already exists"}"#)
    );

    let missing = AccessGroupWriteError::NotFound {
        access_group_id: "g1".to_owned(),
    };
    let (status, body) = response_parts(create_response(missing)).await;
    assert_eq!(status, 404);
    assert_eq!(body, not_found("g1"));

    let unknown = AccessGroupWriteError::UnknownTeams {
        team_ids: "aaa, zzz".to_owned(),
    };
    let (status, body) = response_parts(create_response(unknown)).await;
    assert_eq!(status, 400);
    assert_eq!(body, fixture(r#"{"detail":"Unknown team ids: aaa, zzz"}"#));

    let store =
        AccessGroupWriteError::Store(AccessGroupStoreError::Database(DbError::NoDbConnected));
    let (status, body) = response_parts(create_response(store)).await;
    assert_eq!(status, 500);
    assert_eq!(body, internal_envelope());

    let cache = AccessGroupWriteError::from(InvalidationError::Timestamp(Decimal::from(1)));
    let (status, body) = response_parts(create_response(cache)).await;
    assert_eq!(status, 500);
    assert_eq!(body, internal_envelope());
}

#[test]
fn unique_conflict_detection_reads_the_text_in_either_case() {
    assert!(is_unique_conflict(&AccessGroupWriteError::internal(
        "Unique constraint failed on the fields: (`access_group_name`)"
    )));
    assert!(is_unique_conflict(&AccessGroupWriteError::internal(
        "the driver raised P2002"
    )));
    assert!(!is_unique_conflict(&AccessGroupWriteError::internal(
        "duplicate key value violates a constraint"
    )));
    let mapped = map_unique_conflict(
        AccessGroupWriteError::internal("Unique constraint failed"),
        "math",
    );
    assert!(matches!(
        mapped,
        AccessGroupWriteError::DuplicateName { access_group_name } if access_group_name == "math"
    ));
    let untouched = map_unique_conflict(AccessGroupWriteError::internal("other"), "math");
    assert!(matches!(untouched, AccessGroupWriteError::Internal { .. }));
}
