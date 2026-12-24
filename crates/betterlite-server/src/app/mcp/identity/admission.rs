mod tests;

use std::error::Error;
use std::sync::{Arc, Weak};

use betterlite_auth::admitted_user::{ReadFault, UserReads};
use betterlite_auth::auth_key_lookup::permission::KeyPermissionLookup;
use betterlite_auth::auth_prefetch::permission::lookup::PermissionError;
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_auth::auth_user_lookup::lookup::UserLookupRequest;
use betterlite_db::budget_permission_rows::LiteLLMObjectPermissionTable;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_server_mcp::mcp::live_admission::live_store::outage_message;

use crate::state::ServerState;
use crate::state::auth_key_lookup::Slot as KeySlot;

// B10126's reads for reload_admitted_user: get_user_object and get_object_permission, fresh or cached as asked
pub struct ServerUserReads {
    // weak, since the MCP state lives inside the server state it reads
    pub state: Weak<ServerState>,
    // prisma_client is None: the reload answers its 500 before any read
    pub database: bool,
}

impl ServerUserReads {
    // the permission source the key lookup composes, so both reads share one object permission cache
    async fn permissions(&self) -> Option<Arc<dyn KeyPermissionLookup>> {
        let state = self.state.upgrade()?;
        KeySlot::install(&state).await?;
        let composed = KeySlot::composed(&state.auth_key_lookup)?;
        composed.lookups.permissions.clone()
    }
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
            .map_err(|error| read_fault(&error))
    }

    async fn object_permission(
        &self,
        object_permission_id: &str,
        fresh: bool,
    ) -> Result<Option<LiteLLMObjectPermissionTable>, ReadFault> {
        let Some(permissions) = self.permissions().await else {
            return Err(ReadFault::Other(PermissionError::NoDatabase.to_string()));
        };
        permissions
            .permission(object_permission_id, fresh)
            .await
            .map_err(|error| read_fault(&error))
    }
}

// reload_admitted_user's except Exception arm: an outage anywhere on the chain is a 503, anything else a 401
fn read_fault(error: &(dyn Error + 'static)) -> ReadFault {
    outage_message(error).map_or_else(
        || ReadFault::Other(error.to_string()),
        |message| ReadFault::DatabaseUnavailable { message },
    )
}
