use std::error::Error;

use betterlite_auth::auth_read::table::AuthReadError;
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_auth::auth_user_lookup::ports::PortError;
use betterlite_auth::auth_user_lookup::rows::UserRowError;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::database_availability::chain::{Chain, Failure, Origin};
use betterlite_db::database_availability::classification::STALE_PLAN_MARKER;
use betterlite_db::database_availability::projection::{
    ServiceUnavailable, service_unavailable_error,
};
use betterlite_db::database_failures::deadline::DbLookupError;
use betterlite_db::database_faults::native::is_native_transport_error;
use betterlite_db::database_faults::{
    DbError as DatabaseFault, ErrorType, is_database_transport_error, is_permanent_database_fault,
};
use betterlite_db::postgres_store::errors::DbError as NativeDbError;
use tokio_postgres::error::DbError as ServerDbError;

use super::error::UserSearchError;
use crate::ui_settings_state::cache::UiSettingsReadError;

const MAX_CHAIN_LINKS: usize = 32;

// B1217's classification of the exceptions ui_view_users' except clause inspects, or None for a plain 500.
#[must_use]
pub fn service_unavailable(error: &UserSearchError) -> Option<ServiceUnavailable> {
    match error {
        UserSearchError::Search(native) => native_service_unavailable(native),
        UserSearchError::Settings(UiSettingsReadError::Table(TableError::Database(native))) => {
            native_service_unavailable(native)
        }
        // _user_read_failure only re-raises the cause as Unavailable when it is an outage.
        UserSearchError::User(UserLookupError::Unavailable(cause)) => {
            Some(user_service_unavailable(cause.as_ref()))
        }
        UserSearchError::DatabaseNotConnected
        | UserSearchError::SettingsFlag
        | UserSearchError::Settings(UiSettingsReadError::Table(_))
        | UserSearchError::Settings(UiSettingsReadError::Stored(_))
        | UserSearchError::Scope(_)
        | UserSearchError::User(_)
        | UserSearchError::Team(_) => None,
    }
}

// type(e).__name__ for the warning line; the answer body never carries it.
#[must_use]
pub fn class_name(error: &UserSearchError) -> &'static str {
    match error {
        UserSearchError::Search(_)
        | UserSearchError::Settings(UiSettingsReadError::Table(TableError::Database(_)))
        | UserSearchError::User(UserLookupError::Unavailable(_)) => "DBAPIError",
        UserSearchError::DatabaseNotConnected
        | UserSearchError::Settings(_)
        | UserSearchError::SettingsFlag
        | UserSearchError::Scope(_)
        | UserSearchError::User(_)
        | UserSearchError::Team(_) => "Exception",
    }
}

// A pool or a native transport fault is the outage B1217 answers 503 for; a stale plan is the third word.
fn native_service_unavailable(native: &NativeDbError) -> Option<ServiceUnavailable> {
    let failure = native_failure(native)?;
    let chain = Chain {
        failures: vec![failure],
    };
    chain.find_outage()?;
    Some(service_unavailable_error(&chain))
}

fn native_failure(native: &NativeDbError) -> Option<Failure> {
    let fault = match native {
        NativeDbError::Pool { source } => fault_of(ErrorType::Connect, source.to_string()),
        NativeDbError::Backend { source } | NativeDbError::SqlState { source, .. } => {
            let outage = backend_marks_outage(
                is_native_transport_error(native),
                source.driver.as_db_error().map(ServerDbError::message),
            );
            if outage {
                fault_of(ErrorType::Read, native.to_string())
            } else {
                return None;
            }
        }
        NativeDbError::NoDbConnected
        | NativeDbError::InvalidRecord { .. }
        | NativeDbError::CreateNull
        | NativeDbError::UniqueViolation { .. } => return None,
    };
    Some(Failure {
        origin: Origin::Database(fault),
        message: native.to_string(),
        cause: None,
        context: None,
    })
}

// A pool or a native transport fault is the outage; otherwise LiteLLM reads its words out of the server message, the stale prepared plan included.
pub(crate) fn backend_marks_outage(transport: bool, message: Option<&str>) -> bool {
    let Some(message) = message else {
        return transport;
    };
    let message = message.to_ascii_lowercase();
    transport
        || message.contains(STALE_PLAN_MARKER)
        || is_database_transport_error(&fault_of(ErrorType::Prisma, message))
}

// is_database_service_unavailable_error_in_chain picked the outage before the caller raised Unavailable.
fn user_service_unavailable(cause: &(dyn Error + 'static)) -> ServiceUnavailable {
    let chain = match permanent_fault(cause) {
        Some(fault) => Chain::from_error(&fault),
        None => Chain {
            failures: vec![Failure {
                origin: Origin::Other,
                message: cause.to_string(),
                cause: None,
                context: None,
            }],
        },
    };
    service_unavailable_error(&chain)
}

// A permanent fault outranks a transient one wherever it sits in the chain.
fn permanent_fault(error: &(dyn Error + 'static)) -> Option<DatabaseFault> {
    let mut link: Option<&(dyn Error + 'static)> = Some(error);
    for _ in 0..MAX_CHAIN_LINKS {
        let Some(current) = link else {
            return None;
        };
        if let Some(fault) = current.downcast_ref::<DatabaseFault>() {
            if is_permanent_database_fault(fault) {
                return Some(fault.clone());
            }
        } else if let Some(lookup) = current.downcast_ref::<DbLookupError>() {
            if let Some(fault) = lookup_permanent(lookup) {
                return Some(fault);
            }
        } else if let Some(read) = current.downcast_ref::<AuthReadError<UserRowError>>() {
            if let AuthReadError::Lookup(lookup) = read
                && let Some(fault) = lookup_permanent(lookup)
            {
                return Some(fault);
            }
        } else if let Some(port) = current.downcast_ref::<PortError>() {
            if let Some(fault) = port.database_fault.as_deref()
                && is_permanent_database_fault(fault)
            {
                return Some(fault.clone());
            }
        }
        link = current.source();
    }
    None
}

fn lookup_permanent(lookup: &DbLookupError) -> Option<DatabaseFault> {
    match lookup {
        DbLookupError::Database(fault) => is_permanent_database_fault(fault).then(|| fault.clone()),
        DbLookupError::Deadline(exceeded) => exceeded.cause.as_deref().and_then(lookup_permanent),
        DbLookupError::Elapsed(_) | DbLookupError::Task(_) => None,
    }
}

const fn fault_of(error_type: ErrorType, message: String) -> DatabaseFault {
    DatabaseFault {
        error_type,
        message,
        code: None,
        meta_code: None,
        traceback_modules: Vec::new(),
        cause: None,
    }
}
