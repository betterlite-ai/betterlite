use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use crate::routes::{team_member_delete, team_member_writes};
use async_trait::async_trait;
use betterlite_auth::auth_errors::conversion::{AuthFailure, as_proxy_exception};
use betterlite_auth::auth_user_lookup::cache::UserCache;
use betterlite_auth::jwt_provisioning::error::ProvisioningError;
use betterlite_auth::jwt_provisioning::objects::{IdentityReader, OrgReader};
use betterlite_auth::jwt_provisioning::ports::{EndUserRead, ProvisioningWrites};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::jwt_settings::Settings;
use betterlite_config::types::Config;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_management::scim_access_reconciliation::membership::error::RosterWriteError;
use betterlite_server_management::scim_access_reconciliation::membership::ports::{
    MemberRequest, TeamMembershipWrite,
};
use betterlite_server_management::scim_access_reconciliation::membership::{
    RosterWrite, RosterWrites,
};
use betterlite_server_management::team_member_writes::error::MemberWriteError;
use betterlite_server_management::user_fields::membership::TeamAddCall;

use crate::state::shared::Shared;

// The reads get_objects performs and the writes B808/B10024 own, installed once the composition root owns its connections.
pub struct Services {
    pub orgs: Arc<dyn OrgReader>,
    pub identity: Arc<dyn IdentityReader>,
    pub end_users: Arc<dyn EndUserRead>,
    pub writes: Arc<dyn ProvisioningWrites>,
    pub cache: Arc<dyn UserCache>,
    pub database_connected: bool,
}

impl fmt::Debug for Services {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Services")
    }
}

// The typed litellm_jwtauth values plus the installed ports; until the composition root fills them, the stage answers not built.
pub struct Slot {
    pub settings: Settings,
    pub services: Mutex<Option<Arc<Services>>>,
}

impl Slot {
    #[must_use]
    pub fn new(config: &Config, _shared: &Shared) -> Self {
        Self {
            settings: config.sections.jwt_settings.clone(),
            services: Mutex::new(None),
        }
    }

    #[must_use]
    pub fn services(&self) -> Option<Arc<Services>> {
        self.services
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

// authorize_jwt's writes over B808's team_member_add and B10024's roster patch, plus B723's one-column role update.
pub struct ServerWrites {
    pub members: Arc<dyn TeamMembershipWrite>,
    pub store: Option<Arc<PostgresStore>>,
}

const UPDATE_ROLE_SQL: &str = r#"UPDATE "LiteLLM_UserTable" SET user_role = $2 WHERE user_id = $1"#;

#[async_trait]
impl ProvisioningWrites for ServerWrites {
    async fn update_user_role(&self, user_id: &str, role: &str) -> Result<(), ProvisioningError> {
        let store = self
            .store
            .as_ref()
            .ok_or_else(|| untyped_failure(String::from("No db connected")))?;
        let client = store
            .session()
            .await
            .map_err(|error| untyped_failure(error.to_string()))?;
        let updated = client
            .execute(UPDATE_ROLE_SQL, &[&user_id, &role])
            .await
            .map_err(|error| untyped_failure(error.to_string()))?;
        if updated == 0 {
            return Err(untyped_failure(format!("no user row for {user_id}")));
        }
        Ok(())
    }

    async fn add_team_member(
        &self,
        user_id: &str,
        team: &LiteLLMTeamTable,
        principal: &UserAPIKeyAuth,
    ) -> Result<(), ProvisioningError> {
        let write = RosterWrite::Add {
            user_id: user_id.to_owned(),
            team_id: team.fields.base.team_id.clone(),
        };
        self.members
            .write_member(&write, principal)
            .await
            .map_err(roster_write_failure)
    }

    // raise_on_error=False: every add and remove runs, and the failures that would otherwise raise are logged by B10024.
    async fn patch_team_membership(
        &self,
        user_id: &str,
        teams_to_add: &[String],
        teams_to_remove: &[String],
    ) {
        let roster = RosterWrites {
            writes: self.members.as_ref(),
        };
        if let Err(error) = roster
            .patch_team_membership(user_id, teams_to_add, teams_to_remove, false)
            .await
        {
            tracing::error!(
                ?error,
                "the JWT roster patch reported failures with suppression off"
            );
        }
    }
}

// _as_proxy_exception: a B808 exception keeps its own type and status, an HTTPException its status, anything else 401.
fn roster_write_failure(error: RosterWriteError) -> ProvisioningError {
    match error {
        RosterWriteError::Add(write) => member_write_failure(write),
        RosterWriteError::Remove(delete) => untyped_failure(delete.to_string()),
        RosterWriteError::Principal(principal) => untyped_failure(principal.to_string()),
    }
}

fn member_write_failure(error: MemberWriteError) -> ProvisioningError {
    match error {
        MemberWriteError::Proxy(exception) => ProvisioningError::Proxy(exception),
        MemberWriteError::Detail { status, message }
        | MemberWriteError::Text { status, message } => http_failure(status, message),
        other @ (MemberWriteError::Database(_)
        | MemberWriteError::Team(_)
        | MemberWriteError::Invalidation(_)
        | MemberWriteError::Caller(_)
        | MemberWriteError::Budget(_)
        | MemberWriteError::Internal(_)) => untyped_failure(other.to_string()),
    }
}

fn http_failure(status: u16, message: String) -> ProvisioningError {
    let failure = AuthFailure::Http {
        detail: message,
        param: None,
        status_code: status,
        invalid_virtual_key: false,
    };
    ProvisioningError::Proxy(Box::new(as_proxy_exception(&failure).exception().clone()))
}

fn untyped_failure(message: String) -> ProvisioningError {
    let failure = AuthFailure::Other {
        message,
        param: None,
    };
    ProvisioningError::Proxy(Box::new(as_proxy_exception(&failure).exception().clone()))
}

mod tests;

pub(crate) mod build;
mod readers;
mod teams;

pub(super) struct Members {
    pub(super) add: Arc<team_member_writes::NativeEnrollment>,
    pub(super) remove: team_member_delete::engine::Engine,
}

#[async_trait]
impl TeamMembershipWrite for Members {
    async fn write_member(
        &self,
        write: &RosterWrite,
        auth: &UserAPIKeyAuth,
    ) -> Result<(), RosterWriteError> {
        match MemberRequest::from(write) {
            MemberRequest::Add(request) => {
                let call = TeamAddCall {
                    request: &request,
                    caller: auth,
                };
                self.add.add_native(&call).await?;
            }
            MemberRequest::Remove(request) => self.remove.remove_member(&request, auth).await?,
        }
        Ok(())
    }
}
