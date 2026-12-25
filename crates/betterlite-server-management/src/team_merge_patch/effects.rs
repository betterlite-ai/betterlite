use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_db::budget_permission_rows::JsonData;

use super::error::TeamMergePatchError;
use crate::team_request_contracts::update::UpdateTeamRequest;
use crate::team_update::execute::TeamUpdateResponse;

// The caller patch_team forwards to update_team: the authenticated principal and the audit header.
#[derive(Clone, Copy)]
pub struct TeamMergePatchCaller<'call> {
    pub principal: &'call Principal,
    pub litellm_changed_by: Option<&'call str>,
}

// Every effect patch_team performs: the connection check, the metadata row read, B8231's merge and the B806 call.
#[async_trait]
pub trait TeamMergePatchEffects: Send + Sync {
    fn database_connected(&self) -> bool;

    // the stored metadata of the named row, with the team's absence folded in: None means no row
    async fn find_team_metadata(
        &self,
        team_id: &str,
    ) -> Result<Option<JsonData>, TeamMergePatchError>;

    // apply_json_merge_patch, held by the route because B8231's crate sits above management
    fn merge_metadata(
        &self,
        stored: &JsonData,
        patch: &JsonData,
    ) -> Result<JsonData, TeamMergePatchError>;

    async fn execute(
        &self,
        request: &UpdateTeamRequest,
        caller: &TeamMergePatchCaller<'_>,
    ) -> Result<TeamUpdateResponse, TeamMergePatchError>;
}
