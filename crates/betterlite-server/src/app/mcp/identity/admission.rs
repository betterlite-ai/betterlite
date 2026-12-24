mod tests;

use std::error::Error;
use std::sync::Weak;

use betterlite_auth::admitted_user::{ReadFault, UserReads};
use betterlite_auth::auth_key_lookup::permission::KeyPermissionLookup as _;
use betterlite_auth::auth_prefetch::permission::lookup::PermissionError;
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_auth::auth_user_lookup::lookup::UserLookupRequest;
use betterlite_db::budget_permission_rows::LiteLLMObjectPermissionTable;
use betterlite_db::database_failures::deadline::DbLookupError;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_server_mcp::mcp::live_admission::live_store::outage_message;

use super::subjects::installed_keys;
use crate::state::ServerState;

// B10126's reads for reload_admitted_user: get_user_object and get_object_permission, fresh or cached as asked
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
            .map_err(|error| user_fault(&error))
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
            .map_err(|error| permission_fault(&error))
    }
}

// get_user_object re-raises a failed read around its cause, so the chain walk starts at that cause
fn user_fault(error: &UserLookupError) -> ReadFault {
    let cause: &(dyn Error + 'static) = match error {
        UserLookupError::Unavailable(cause) | UserLookupError::PreLookup(cause) => cause.as_ref(),
        UserLookupError::UserMissing(failure) => failure.cause.as_ref(),
        UserLookupError::NotFound(_) | UserLookupError::NoDatabase => error,
    };
    chain_fault(lookup_payload(cause), error)
}

// the lookup variant wraps the database failure, so the walk starts under it
fn permission_fault(error: &PermissionError) -> ReadFault {
    let cause: &(dyn Error + 'static) = match error {
        PermissionError::Lookup(lookup) => lookup,
        PermissionError::NoDatabase
        | PermissionError::Cache(_)
        | PermissionError::MissingInDatabaseOnly
        | PermissionError::Repository(_)
        | PermissionError::Validation(_) => error,
    };
    chain_fault(lookup_payload(cause), error)
}

// DbLookupError forwards source() past its payload, so the walk starts at the payload
fn lookup_payload(error: &(dyn Error + 'static)) -> &(dyn Error + 'static) {
    match error.downcast_ref::<DbLookupError>() {
        Some(DbLookupError::Database(fault)) => fault,
        Some(DbLookupError::Deadline(exceeded)) => exceeded,
        Some(DbLookupError::Elapsed(elapsed)) => elapsed,
        Some(DbLookupError::Task(task)) => task,
        None => error,
    }
}

// reload_admitted_user's except Exception arm: an outage on the chain is a 503, anything else a 401
fn chain_fault(cause: &(dyn Error + 'static), error: &dyn Error) -> ReadFault {
    outage_message(cause).map_or_else(
        || ReadFault::Other(error.to_string()),
        |message| ReadFault::DatabaseUnavailable { message },
    )
}
