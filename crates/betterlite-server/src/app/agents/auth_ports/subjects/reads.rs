use std::future::{Future, ready};
use std::sync::Arc;

use betterlite_auth::admitted_user::{ReadFault, TeamLimits, UserReads};
use betterlite_auth::auth_key_lookup::error::KeyLookupError;
use betterlite_auth::auth_key_lookup::permission::{KeyPermissionLookup as _, PermissionSource};
use betterlite_auth::auth_prefetch::permission::lookup::PermissionError;
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_auth::auth_user_lookup::lookup::{UserLookup, UserLookupRequest};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::LiteLLMObjectPermissionTable;
use betterlite_db::database_availability::message::TRANSIENT_MESSAGE;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_mcp::access::TeamRpmLimits;
use betterlite_server_mcp::mcp::live_admission::KeyReadFailure;
use betterlite_server_mcp::mcp::live_admission::live_store::map_key_failure;

pub(crate) struct SubjectReads {
    pub(crate) lookup: Arc<UserLookup>,
    pub(crate) teams: Arc<TeamLookup>,
    permissions: Option<PermissionSource>,
}

impl SubjectReads {
    pub(crate) fn new(lookup: Arc<UserLookup>, teams: Arc<TeamLookup>) -> Self {
        let permissions = teams.database.as_ref().map(|database| PermissionSource {
            cache: Arc::clone(&teams.permission_cache),
            normal: Arc::clone(&database.permission_reader),
            writer: Arc::clone(&database.permission_writer),
        });
        Self {
            lookup,
            teams,
            permissions,
        }
    }
}

impl UserReads for SubjectReads {
    fn has_database(&self) -> bool {
        self.lookup.store.is_some()
    }

    async fn user_by_id(
        &self,
        user_id: &str,
        fresh: bool,
    ) -> Result<Option<LiteLLMUserTable>, ReadFault> {
        let request = UserLookupRequest {
            user_id: Some(user_id),
            sso_user_id: None,
            user_email: None,
            user_id_upsert: false,
            check_db_only: Some(fresh),
        };
        self.lookup
            .get_user_object(request)
            .await
            .map_err(|error| match error {
                UserLookupError::Unavailable(_) => ReadFault::DatabaseUnavailable {
                    message: TRANSIENT_MESSAGE.to_owned(),
                },
                UserLookupError::NoDatabase
                | UserLookupError::NotFound(_)
                | UserLookupError::UserMissing(_)
                | UserLookupError::PreLookup(_) => ReadFault::Refused,
            })
    }

    async fn object_permission(
        &self,
        object_permission_id: &str,
        fresh: bool,
    ) -> Result<Option<LiteLLMObjectPermissionTable>, ReadFault> {
        self.permissions
            .as_ref()
            .ok_or(ReadFault::Refused)?
            .permission(object_permission_id, fresh)
            .await
            .map_err(permission_fault)
    }
}

fn permission_fault(error: PermissionError) -> ReadFault {
    match map_key_failure(KeyLookupError::Permission(error)) {
        KeyReadFailure::DatabaseUnavailable { message } => {
            ReadFault::DatabaseUnavailable { message }
        }
        KeyReadFailure::Other(_) | KeyReadFailure::Refused => ReadFault::Refused,
    }
}

// These transient sources only select a granting team. No MCP request runs with their rate limits.
pub(crate) struct AgentOnly;

impl TeamLimits for AgentOnly {
    fn team_rpm_limits(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Option<TeamRpmLimits>> + Send {
        ready(None)
    }
}
