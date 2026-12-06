use async_trait::async_trait;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::resolved_key::auth::ParentOtelSpan;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_server_base::key_fields::request::GenerateKeyRequest;
use betterlite_server_base::key_fields::response::GenerateKeyResponse;

use super::error::CaughtFailure;

// Everything a generate route reaches outside its own validation: the database checks, the team read, B772's limits, B773's creation and B2400's catch.
#[async_trait]
pub trait KeyManagementEffects: Send + Sync {
    fn has_database(&self) -> bool;

    async fn lookup_team(
        &self,
        team_id: &str,
        parent_otel_span: Option<&ParentOtelSpan>,
    ) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError>;

    async fn team_limits(
        &self,
        team: &LiteLLMTeamTableCachedObj,
        data: &GenerateKeyRequest,
    ) -> Result<(), CaughtFailure>;

    async fn project_limits(
        &self,
        project_id: &str,
        data: &GenerateKeyRequest,
    ) -> Result<(), CaughtFailure>;

    async fn generate(
        &self,
        data: &GenerateKeyRequest,
        team: Option<&LiteLLMTeamTableCachedObj>,
        changed_by: Option<&str>,
    ) -> Result<GenerateKeyResponse, CaughtFailure>;

    // B2400's handle_exception_on_proxy, injected so this crate never depends on the server's crash reports
    fn handle_exception(&self, failure: CaughtFailure) -> ProxyException;
}
