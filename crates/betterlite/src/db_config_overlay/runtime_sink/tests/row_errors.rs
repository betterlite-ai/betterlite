use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use betterlite_db::database_faults::native::is_native_transport_error;
use betterlite_db::postgres_store::diagnostics::PoolFailure;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::table_ops::TableOpsError;
use betterlite_db::table_ops::rows::RowError;
use deadpool_postgres::{PoolError, TimeoutType};
use rstest::rstest;

use super::super::rows::{into_db_error, preserved_table_error};
use super::{Case, NoFailures, SEEDED_NAME, row_reader};
use crate::db_config_overlay::runtime_sink::is_row_transport_failure;
use crate::db_config_overlay::state::ConfigRowReader as _;

#[tokio::test]
async fn an_exhausted_pool_timeout_is_a_database_transport_failure() {
    let case = Case::with_pool(1, Some(Duration::from_millis(20))).await;
    let held = case.store.session().await.unwrap();
    let reader = row_reader(
        Arc::clone(&case.store),
        Duration::from_millis(10),
        Arc::new(NoFailures),
    );
    let error = reader.config_param(SEEDED_NAME).await.unwrap_err();
    assert!(is_native_transport_error(&error));
    assert!(is_row_transport_failure(&error));
    assert!(matches!(
        error,
        DbError::Pool {
            source: PoolFailure {
                driver: PoolError::Timeout(TimeoutType::Wait),
            },
        }
    ));
    drop(reader);
    drop(held);
    case.close().await;
}

fn assert_preserved_timeout(
    error: &DbError<RowError>,
    operation: &'static str,
    deadline: Duration,
) {
    assert!(matches!(
        error,
        DbError::InvalidRecord {
            source: RowError::Json(_)
        }
    ));
    assert!(matches!(
        preserved_table_error(error),
        Some(TableOpsError::Timeout {
            operation: preserved_operation,
            deadline: preserved_deadline,
        }) if *preserved_operation == operation && *preserved_deadline == deadline
    ));
}

#[test]
fn a_table_acquisition_timeout_keeps_its_typed_cause_and_transport_classification() {
    let deadline = Duration::from_secs(10);
    let error = into_db_error(TableOpsError::<Infallible>::Timeout {
        operation: "acquire",
        deadline,
    });
    assert!(is_row_transport_failure(&error));
    assert!(!is_native_transport_error(&error));
    assert_preserved_timeout(&error, "acquire", deadline);
}

#[rstest]
#[case::begin("begin", Duration::from_secs(15))]
#[case::deadline("deadline", Duration::from_secs(20))]
#[case::query("query", Duration::from_secs(30))]
#[case::commit("commit", Duration::from_secs(45))]
fn query_and_transaction_timeouts_keep_their_operation_and_deadline(
    #[case] operation: &'static str,
    #[case] deadline: Duration,
) {
    let error = into_db_error(TableOpsError::<Infallible>::Timeout {
        operation,
        deadline,
    });
    assert!(!is_row_transport_failure(&error));
    assert!(!is_native_transport_error(&error));
    assert_preserved_timeout(&error, operation, deadline);
}

#[test]
fn table_encoding_errors_keep_their_typed_cause() {
    let parse_error = serde_json::from_str::<i64>("not-a-number").unwrap_err();
    let message = parse_error.to_string();
    let error = into_db_error(TableOpsError::<Infallible>::Encode {
        column: "param_value",
        source: parse_error,
    });
    assert!(!is_row_transport_failure(&error));
    assert!(!is_native_transport_error(&error));
    assert!(matches!(
        error,
        DbError::InvalidRecord {
            source: RowError::Json(_)
        }
    ));
    assert!(matches!(
        preserved_table_error(&error),
        Some(TableOpsError::Encode { column, source })
            if *column == "param_value" && source.to_string() == message
    ));
}

#[test]
fn structural_table_errors_keep_their_typed_cause() {
    let missing_attribute = into_db_error(TableOpsError::<Infallible>::MissingAttribute {
        name: "litellm_config".to_owned(),
    });
    assert!(!is_row_transport_failure(&missing_attribute));
    assert!(matches!(
        missing_attribute,
        DbError::InvalidRecord {
            source: RowError::Json(_)
        }
    ));
    assert!(matches!(
        preserved_table_error(&missing_attribute),
        Some(TableOpsError::MissingAttribute { name }) if name.as_str() == "litellm_config"
    ));
    let missing_field = into_db_error(TableOpsError::<Infallible>::MissingField {
        field: "param_name",
    });
    assert!(!is_row_transport_failure(&missing_field));
    assert!(matches!(
        preserved_table_error(&missing_field),
        Some(TableOpsError::MissingField { field }) if *field == "param_name"
    ));
    let wrong_type = into_db_error(TableOpsError::<Infallible>::WrongType {
        column: "param_value",
    });
    assert!(!is_row_transport_failure(&wrong_type));
    assert!(matches!(
        preserved_table_error(&wrong_type),
        Some(TableOpsError::WrongType { column }) if *column == "param_value"
    ));
}
