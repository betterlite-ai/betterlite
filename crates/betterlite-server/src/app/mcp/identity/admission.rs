pub mod keys;
mod tests;

use std::error::Error;
use std::sync::Weak;

use betterlite_auth::admitted_user::{ReadFault, UserReads};
use betterlite_auth::auth_prefetch::permission::lookup::PermissionError;
use betterlite_auth::auth_read::table::AuthReadError;
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_auth::auth_user_lookup::lookup::UserLookupRequest;
use betterlite_auth::auth_user_lookup::store::UserStoreError;
use betterlite_db::budget_permission_rows::LiteLLMObjectPermissionTable;
use betterlite_db::database_availability::message::TRANSIENT_MESSAGE;
use betterlite_db::database_failures::deadline::DbLookupError;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_server_mcp::mcp::live_admission::live_store::outage_message;

use super::subjects::installed_keys;
use crate::state::ServerState;

// B10126's reads for reload_admitted_user: get_user_object and get_object_permission, fresh or cached as asked
#[derive(Clone)]
pub struct ServerUserReads {
    // weak, since the MCP state lives inside the server state it reads
    pub state: Weak<ServerState>,
    // prisma_client is None: the reload answers its 500 before any read
    pub database: bool,
}

impl UserReads for ServerUserReads {
    fn has_database(&self) -> bool {
        self.database
    }

    async fn user_by_id(
        &self,
        user_id: &str,
        fresh: bool,
    ) -> Result<Option<LiteLLMUserTable>, ReadFault> {
        let installed = self.state.upgrade().and_then(|state| {
            let tasks = &state.auth_key_lookup.tasks;
            state.auth_key_validation.user_lookup(&state, Some(tasks))
        });
        // get_user_object without a prisma client raises a plain exception, which fails closed
        let Some(users) = installed else {
            return Err(ReadFault::Other(UserLookupError::NoDatabase.to_string()));
        };
        let request = UserLookupRequest {
            user_id: Some(user_id),
            sso_user_id: None,
            user_email: None,
            user_id_upsert: false,
            check_db_only: Some(fresh),
        };
        users
            .get_user_object(request)
            .await
            .map_err(|error| read_fault(read_outage(ReadFailure::User(&error)), &error))
    }

    // the permission source the key lookup composes, so the key and user paths share one permission cache
    async fn object_permission(
        &self,
        object_permission_id: &str,
        fresh: bool,
    ) -> Result<Option<LiteLLMObjectPermissionTable>, ReadFault> {
        let installed = installed_keys(&self.state).await;
        let Some(permissions) =
            installed.and_then(|(_server, composed)| composed.lookups.permissions.clone())
        else {
            return Err(ReadFault::Other(PermissionError::NoDatabase.to_string()));
        };
        permissions
            .permission(object_permission_id, fresh)
            .await
            .map_err(|error| read_fault(read_outage(ReadFailure::Permission(&error)), &error))
    }
}

// the two reads reload_admitted_user makes, get_user_object and get_object_permission
#[derive(Clone, Copy)]
enum ReadFailure<'read> {
    User(&'read UserLookupError),
    Permission(&'read PermissionError),
}

// the outage in a read's failure, which reload_admitted_user's except arms answer with a 503
fn read_outage(failure: ReadFailure<'_>) -> Option<String> {
    match failure {
        // user_read_failure already found the outage on the cause chain, so only its text is left to pick
        ReadFailure::User(UserLookupError::Unavailable(cause)) => {
            Some(outage_text(&**cause).unwrap_or_else(|| TRANSIENT_MESSAGE.to_owned()))
        }
        ReadFailure::User(UserLookupError::PreLookup(cause)) => outage_text(&**cause),
        ReadFailure::User(UserLookupError::UserMissing(missing)) => outage_text(&*missing.cause),
        ReadFailure::User(UserLookupError::NotFound(_) | UserLookupError::NoDatabase) => None,
        ReadFailure::Permission(PermissionError::Lookup(lookup)) => lookup_outage(lookup),
        ReadFailure::Permission(
            error @ (PermissionError::NoDatabase
            | PermissionError::Cache(_)
            | PermissionError::MissingInDatabaseOnly
            | PermissionError::Repository(_)
            | PermissionError::Validation(_)),
        ) => outage_message(error),
    }
}

// the user store's read and the lookup are transparent wrappers whose source() skips the database fault
fn outage_text(cause: &(dyn Error + 'static)) -> Option<String> {
    let lookup = match cause.downcast_ref::<UserStoreError>() {
        Some(UserStoreError::Read(AuthReadError::Lookup(lookup))) => Some(lookup),
        Some(
            UserStoreError::Session(_)
            | UserStoreError::Read(AuthReadError::Repository(_))
            | UserStoreError::Write(_)
            | UserStoreError::Backfill(_)
            | UserStoreError::Other(_),
        )
        | None => cause.downcast_ref::<DbLookupError>(),
    };
    lookup.map_or_else(|| outage_message(cause), lookup_outage)
}

fn lookup_outage(lookup: &DbLookupError) -> Option<String> {
    match lookup {
        // DBLookupDeadlineExceeded subclasses asyncio.TimeoutError, an outage whatever it wraps
        DbLookupError::Deadline(_) | DbLookupError::Elapsed(_) => {
            Some(TRANSIENT_MESSAGE.to_owned())
        }
        DbLookupError::Database(fault) => outage_message(fault),
        DbLookupError::Task(task) => outage_message(task),
    }
}

// reload_admitted_user's except Exception arm: an outage is a 503, anything else a 401
fn read_fault(outage: Option<String>, error: &dyn Error) -> ReadFault {
    outage.map_or_else(
        || ReadFault::Other(error.to_string()),
        |message| ReadFault::DatabaseUnavailable { message },
    )
}
