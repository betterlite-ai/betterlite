use async_trait::async_trait;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_server_base::team_access::caller::TeamCaller;

use super::error::CheckRefusal;
use crate::model_team_assignment::types::{StoredDeployment, UpdateDeployment};
use crate::model_write_fields::fields::ModelPatch;
use crate::model_write_fields::member::{MemberRouterWrite, MemberWrite};

// B1213's strategy and rate-limit checks, reached through the route so management keeps no dependency on the server crate.
pub trait ModelWriteChecks: Send + Sync {
    fn check(&self, params: &JsonObject) -> Result<(), CheckRefusal>;
}

#[derive(Debug, thiserror::Error)]
#[error("member auto-router writes are not registered yet")]
pub struct MemberRouterDisabled;

// Until B378 registers its policy, every member write is refused before it can reach the row.
pub struct NoMemberRouter;

#[async_trait]
impl MemberRouterWrite for NoMemberRouter {
    type Patch = ModelPatch;
    type Stored = DeploymentSpec;
    type Grant = ();
    type Refusal = MemberRouterDisabled;

    // the route passes None, so an unregistered policy refuses through ModelWriteError before this runs
    #[cfg_attr(test, mutants::skip)]
    async fn authorize(
        &self,
        _caller: &TeamCaller,
        _team: &LiteLLMTeamTable,
        _write: MemberWrite<'_, Self::Patch, Self::Stored>,
    ) -> Result<Self::Grant, Self::Refusal> {
        Err(MemberRouterDisabled)
    }
}

// The PATCH route's slot: B378 registers no update policy yet, so a member write is refused before the row is touched.
pub struct NoPatchRouter;

#[async_trait]
impl MemberRouterWrite for NoPatchRouter {
    type Patch = UpdateDeployment;
    type Stored = StoredDeployment;
    type Grant = ();
    type Refusal = MemberRouterDisabled;

    #[cfg_attr(test, mutants::skip)]
    async fn authorize(
        &self,
        _caller: &TeamCaller,
        _team: &LiteLLMTeamTable,
        _write: MemberWrite<'_, Self::Patch, Self::Stored>,
    ) -> Result<Self::Grant, Self::Refusal> {
        Err(MemberRouterDisabled)
    }
}
