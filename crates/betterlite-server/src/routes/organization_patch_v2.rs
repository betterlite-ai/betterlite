use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::organization_patch_v2::http;
use betterlite_server_management::organization_patch_v2::state::{
    OrganizationAccess, OrganizationPatchState, PatchAccessError, PatchCaller, SystemClock,
};
use betterlite_server_management::organization_patch_v2::store::PostgresPatchWrites;
use jiff::tz::TimeZoneDatabase;

use crate::app::spend::cli_writer_store;
use crate::organization_create::access::{DatabaseUserLookup, OrgAccessError, verify_org_access};
use crate::organization_create::caller::OrgCaller;
use crate::state::ServerState;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    http::mount(Arc::new(OrganizationPatchState {
        database: cli_writer_store(state),
        access: Arc::new(CreateAccess),
        writes: Arc::new(PostgresPatchWrites),
        budget_reset: state.config.sections.budget_reset.clone(),
        timezone_database: TimeZoneDatabase::from_env(),
        clock: Arc::new(SystemClock),
    }))
}

// B826's key-derived caller and _verify_org_access, behind this handler's own ports
struct CreateAccess;

#[async_trait]
impl OrganizationAccess for CreateAccess {
    // B826's key-derived caller and scope check; their behavior is proved in that task's tests
    #[cfg_attr(test, mutants::skip)]
    fn caller(&self, principal: &Principal) -> Result<PatchCaller, PatchAccessError> {
        let caller = OrgCaller::from_principal(principal)
            .map_err(|error| PatchAccessError::Internal(Box::new(error)))?;
        Ok(PatchCaller {
            user_id: caller.user_id,
            admin_view: caller.admin_view,
        })
    }

    #[cfg_attr(test, mutants::skip)]
    async fn verify(
        &self,
        organization_id: &str,
        caller: &PatchCaller,
        store: &PostgresStore,
    ) -> Result<(), PatchAccessError> {
        let org_caller = OrgCaller {
            user_id: caller.user_id.clone(),
            user_role: None,
            models: Vec::new(),
            admin_view: caller.admin_view,
        };
        verify_org_access(organization_id, &org_caller, &DatabaseUserLookup { store })
            .await
            .map_err(|error| match error {
                OrgAccessError::Denied => PatchAccessError::Denied,
                OrgAccessError::DatabaseNotConnected => PatchAccessError::DatabaseNotConnected,
                other @ (OrgAccessError::Session(_)
                | OrgAccessError::MembershipRead(_)
                | OrgAccessError::Record(_)) => PatchAccessError::Internal(Box::new(other)),
            })
    }
}
