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
    fixture(&format!(
        r#"{{"detail":"Access group '{access_group_id}' not found"}}"#
    ))
}

#[tokio::test]
async fn delete_exception_precedence() {
    let infra =
        AccessGroupWriteError::Store(AccessGroupStoreError::Database(DbError::NoDbConnected));
    let (infra_status, infra_body) = response_parts(delete_response(&infra, "g1")).await;
    assert_eq!(infra_status, 503);
    assert_eq!(
        field(&infra_body, "detail"),
        &Json::Text(CommonProxyErrors::DbNotConnectedError.as_str().to_owned())
    );

    let missing = AccessGroupWriteError::Store(AccessGroupStoreError::RecordNotFound);
    let (missing_status, missing_body) = response_parts(delete_response(&missing, "g1")).await;
    assert_eq!(missing_status, 404);
    assert_eq!(missing_body, not_found("g1"));

    let prisma = AccessGroupWriteError::internal("P2025: the record to delete does not exist");
    let (prisma_status, prisma_body) = response_parts(delete_response(&prisma, "g1")).await;
    assert_eq!(prisma_status, 404);
    assert_eq!(prisma_body, not_found("g1"));

    let text = AccessGroupWriteError::internal("Record not found in the database");
    let (text_status, text_body) = response_parts(delete_response(&text, "g1")).await;
    assert_eq!(text_status, 404);
    assert_eq!(text_body, not_found("g1"));

    // Both halves of the record-not-found shape are required: a lone "record" is an ordinary 500
    let record_only = AccessGroupWriteError::internal("the record disappeared");
    let (record_status, record_body) = response_parts(delete_response(&record_only, "g1")).await;
    assert_eq!(record_status, 500);
    assert_eq!(record_body, delete_failure());

    let cache = AccessGroupWriteError::from(InvalidationError::Timestamp(Decimal::from(1_i32)));
    let (cache_status, cache_body) = response_parts(delete_response(&cache, "g1")).await;
    assert_eq!(cache_status, 500);
    assert_eq!(cache_body, delete_failure());

    let generic = AccessGroupWriteError::internal("something else broke");
    let (generic_status, generic_body) = response_parts(delete_response(&generic, "g1")).await;
    assert_eq!(generic_status, 500);
    assert_eq!(generic_body, delete_failure());

    // The classification reads the error type, not its text: a plain message naming the database is not a 503
    let text_only =
        AccessGroupWriteError::internal(CommonProxyErrors::DbNotConnectedError.as_str());
    let (text_only_status, text_only_body) =
        response_parts(delete_response(&text_only, "g1")).await;
    assert_eq!(text_only_status, 500);
    assert_eq!(text_only_body, delete_failure());
}

#[tokio::test]
async fn create_exception_responses() {
    let duplicate = AccessGroupWriteError::DuplicateName {
        access_group_name: "math".to_owned(),
    };
    let (duplicate_status, duplicate_body) = response_parts(create_response(duplicate)).await;
    assert_eq!(duplicate_status, 409);
    assert_eq!(
        duplicate_body,
        fixture(r#"{"detail":"Access group 'math' already exists"}"#)
    );

    let missing = AccessGroupWriteError::NotFound {
        access_group_id: "g1".to_owned(),
    };
    let (missing_status, missing_body) = response_parts(create_response(missing)).await;
    assert_eq!(missing_status, 404);
    assert_eq!(missing_body, not_found("g1"));

    let unknown = AccessGroupWriteError::UnknownTeams {
        team_ids: "aaa, zzz".to_owned(),
    };
    let (unknown_status, unknown_body) = response_parts(create_response(unknown)).await;
    assert_eq!(unknown_status, 400);
    assert_eq!(
        unknown_body,
        fixture(r#"{"detail":"Unknown team ids: aaa, zzz"}"#)
    );

    let store =
        AccessGroupWriteError::Store(AccessGroupStoreError::Database(DbError::NoDbConnected));
    let (store_status, store_body) = response_parts(create_response(store)).await;
    assert_eq!(store_status, 500);
    assert_eq!(store_body, internal_envelope());

    let cache = AccessGroupWriteError::from(InvalidationError::Timestamp(Decimal::from(1_i32)));
    let (cache_status, cache_body) = response_parts(create_response(cache)).await;
    assert_eq!(cache_status, 500);
    assert_eq!(cache_body, internal_envelope());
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
