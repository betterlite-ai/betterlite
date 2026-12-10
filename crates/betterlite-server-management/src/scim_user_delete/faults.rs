use betterlite_db::database_faults::native::{
    NativeFault, classify_sqlstate, is_native_transport_error, native_sqlstate,
};
use betterlite_db::database_faults::{DbError as DatabaseFault, ErrorType};
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_repository::repository::TeamQueryError;

use super::error::{ScimLegacyMembersError, ScimUserDeleteError, ScimUserRowError};
use crate::scim_access_reconciliation::cleanup::error::{ScimCleanupError, ScimReferenceError};
use crate::scim_access_reconciliation::key_blocks::error::{ScimKeyBlockError, ScimKeyRowError};
use crate::scim_projections::error::ProjectionError;
use crate::team_member_delete::error::MemberDeleteError;

// the prisma-shaped fault B2400 carries, so a read-only transaction still reaches its writer recovery
pub(super) fn database_fault(error: &ScimUserDeleteError) -> Option<DatabaseFault> {
    match error {
        ScimUserDeleteError::NoDatabase
        | ScimUserDeleteError::UserNotFound { .. }
        | ScimUserDeleteError::Principal { .. } => None,
        ScimUserDeleteError::UserRead { source, .. } => projection_fault(source),
        ScimUserDeleteError::TeamRead { source, .. } => team_fault(source),
        ScimUserDeleteError::LegacyMembers { source, .. } => Some(legacy_members_fault(source)),
        ScimUserDeleteError::MemberDelete { source, .. } => member_delete_fault(source),
        ScimUserDeleteError::KeyBlock { source, .. } => key_block_fault(source),
        ScimUserDeleteError::Cleanup { source, .. } => cleanup_fault(source),
        ScimUserDeleteError::UserDelete { source, .. } => Some(user_row_fault(source)),
    }
}

fn projection_fault(error: &ProjectionError) -> Option<DatabaseFault> {
    match error {
        ProjectionError::Database { source } => Some(fault(source)),
        ProjectionError::UserQuery { source } => Some(fault(source)),
        ProjectionError::TeamQuery { source: team } => team_fault(team),
        ProjectionError::NoDatabase
        | ProjectionError::UserNotFound { .. }
        | ProjectionError::GroupNotFound { .. }
        | ProjectionError::ScimMetadataShape
        | ProjectionError::ScimMetadata { .. }
        | ProjectionError::Encode { .. }
        | ProjectionError::Email { .. }
        | ProjectionError::GroupDisplayName => None,
    }
}

fn team_fault(error: &TeamQueryError) -> Option<DatabaseFault> {
    match error {
        TeamQueryError::Database { source } => Some(fault(source)),
        TeamQueryError::Record { .. } => None,
    }
}

fn legacy_members_fault(error: &ScimLegacyMembersError) -> DatabaseFault {
    match error {
        ScimLegacyMembersError::Session(driver) => fault(driver),
        ScimLegacyMembersError::Statement(driver) => driver_fault(driver),
    }
}

fn member_delete_fault(error: &MemberDeleteError) -> Option<DatabaseFault> {
    match error {
        MemberDeleteError::Team(team) => team_fault(team),
        MemberDeleteError::Database(database) => Some(fault(database)),
        MemberDeleteError::Rejection(_)
        | MemberDeleteError::Caller(_)
        | MemberDeleteError::Access(_)
        | MemberDeleteError::UserRecord(_)
        | MemberDeleteError::KeyRecord(_)
        | MemberDeleteError::Jwt(_)
        | MemberDeleteError::Archive(_)
        | MemberDeleteError::Audit(_)
        | MemberDeleteError::Membership(_)
        | MemberDeleteError::Encode(_)
        | MemberDeleteError::Invalidation(_)
        | MemberDeleteError::MissingRow
        | MemberDeleteError::Timeout { .. } => None,
    }
}

fn key_block_fault(error: &ScimKeyBlockError) -> Option<DatabaseFault> {
    match error {
        ScimKeyBlockError::Read(row) | ScimKeyBlockError::Write(row) => key_row_fault(row),
        ScimKeyBlockError::MissingToken => None,
    }
}

fn key_row_fault(error: &ScimKeyRowError) -> Option<DatabaseFault> {
    match error {
        ScimKeyRowError::Session(session) => Some(fault(session)),
        ScimKeyRowError::Statement(statement) => Some(driver_fault(statement)),
        ScimKeyRowError::Decode(_) | ScimKeyRowError::Encode(_) => None,
    }
}

fn cleanup_fault(error: &ScimCleanupError) -> Option<DatabaseFault> {
    match error {
        ScimCleanupError::Invitations(reference)
        | ScimCleanupError::OrganizationMemberships(reference)
        | ScimCleanupError::TeamMemberships(reference) => reference_fault(reference),
    }
}

fn reference_fault(error: &ScimReferenceError) -> Option<DatabaseFault> {
    match error {
        ScimReferenceError::Session(session) => Some(fault(session)),
        ScimReferenceError::Statement(statement) => Some(driver_fault(statement)),
    }
}

fn user_row_fault(error: &ScimUserRowError) -> DatabaseFault {
    match error {
        ScimUserRowError::Session(session) => fault(session),
        ScimUserRowError::Delete(delete) => fault(delete),
    }
}

// the server's session_fault: a missing pool, a transport failure, or the prisma lineage everything else carries
fn fault<E>(error: &DbError<E>) -> DatabaseFault {
    let state = native_sqlstate(error);
    let read_only = state
        .as_ref()
        .is_some_and(|code| classify_sqlstate(code) == NativeFault::ReadOnlyTransaction);
    let error_type = if matches!(error, DbError::NoDbConnected) {
        ErrorType::NoDbConnection
    } else if is_native_transport_error(error) {
        ErrorType::Connect
    } else {
        ErrorType::Prisma
    };
    DatabaseFault {
        error_type,
        message: fault_message(error.to_string(), read_only),
        code: state.map(|code| code.code().to_owned()),
        meta_code: None,
        traceback_modules: Vec::new(),
        cause: None,
    }
}

// a statement error has no prisma code, so its driver state and text are all the reader gets
fn driver_fault(error: &tokio_postgres::Error) -> DatabaseFault {
    let state = error.code();
    let read_only =
        state.is_some_and(|code| classify_sqlstate(code) == NativeFault::ReadOnlyTransaction);
    DatabaseFault {
        error_type: driver_error_type(error),
        message: fault_message(error.to_string(), read_only),
        code: state.map(|code| code.code().to_owned()),
        meta_code: None,
        traceback_modules: Vec::new(),
        cause: None,
    }
}

fn driver_error_type(error: &tokio_postgres::Error) -> ErrorType {
    if error.is_closed()
        || error
            .code()
            .is_some_and(|code| classify_sqlstate(code) == NativeFault::ConnectionUnavailable)
    {
        ErrorType::Connect
    } else {
        ErrorType::Prisma
    }
}

// the SQLSTATE text a native fault formats does not carry the quoted code B2400 looks for, so the class is spelled out
fn fault_message(message: String, read_only: bool) -> String {
    if read_only {
        return format!("{message} (read-only transaction)");
    }
    message
}
