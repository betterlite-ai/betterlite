#![cfg(test)]

use betterlite_db::database_failures::deadline::DbLookupError;
use betterlite_db::database_faults::{DbError, ErrorType};

use super::{PermissionError, ReadFault, TRANSIENT_MESSAGE, permission_fault};

#[test]
fn permission_reads_distinguish_outages_from_refusals() {
    let lookup = |error_type| {
        PermissionError::Lookup(DbLookupError::Database(DbError {
            error_type,
            message: String::new(),
            code: None,
            meta_code: None,
            traceback_modules: Vec::new(),
            cause: None,
        }))
    };
    assert_eq!(
        permission_fault(&lookup(ErrorType::Connect)),
        ReadFault::DatabaseUnavailable {
            message: TRANSIENT_MESSAGE.to_owned(),
        }
    );
    assert_eq!(
        permission_fault(&lookup(ErrorType::RecordNotFound)),
        ReadFault::Refused
    );
}
