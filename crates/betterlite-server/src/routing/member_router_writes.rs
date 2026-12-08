use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_management::member_router_writes::dependencies::MemberRouterServices;
use betterlite_server_management::member_router_writes::error::MemberRouterError;
use betterlite_server_management::member_router_writes::{
    MemberAutoRouterWrite, MemberRouterWriteRequest, authorize_member_router_write,
};
use betterlite_server_management::model_write_fields::member::{MemberRouterWrite, MemberWrite};

#[cfg(test)]
mod tests;

// B834 wires the key, the SQL port, the shared admission, the catalog and the cipher the policy needs
pub struct MemberRouterPolicy<'service> {
    pub caller: UserAPIKeyAuth,
    pub services: MemberRouterServices<'service>,
}

#[async_trait]
impl MemberRouterWrite for MemberRouterPolicy<'_> {
    type Patch = JsonObject;
    type Stored = JsonObject;
    type Grant = MemberAutoRouterWrite;
    type Refusal = MemberRouterError;

    async fn authorize(
        &self,
        _caller: &TeamCaller,
        team: &LiteLLMTeamTable,
        write: MemberWrite<'_, Self::Patch, Self::Stored>,
    ) -> Result<Self::Grant, Self::Refusal> {
        let request = match write {
            MemberWrite::Create { deployment } => MemberRouterWriteRequest::Create(deployment),
            MemberWrite::Update { patch, existing } => {
                MemberRouterWriteRequest::Update { patch, existing }
            }
        };
        authorize_member_router_write(&self.caller, team, &request, &self.services).await
    }
}
