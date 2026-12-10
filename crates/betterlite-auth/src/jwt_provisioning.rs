pub mod error;
pub mod fixtures;
pub mod objects;
pub mod ports;
pub mod sync;
pub mod team_mapping;
pub mod user_info;

mod tests;

use betterlite_config::sections::jwt_settings::Settings;
use betterlite_db::team_rows::team::LiteLLMTeamTable;

use crate::auth_user_lookup::cache::UserCache;
use crate::jwt_claims::claims::JwtClaims;
use crate::jwt_claims::identity::IdentityClaims as _;
use crate::jwt_claims::orgs::OrgClaims as _;

use self::error::ProvisioningError;
use self::objects::{ObjectReads, ObjectRequest, Objects, get_objects};
use self::ports::ProvisioningWrites;
use self::sync::{SyncContext, sync_user_role_and_teams};
use self::team_mapping::map_user_to_teams;
use self::user_info::get_user_info;

// What the JWT identity stage hands over once the team is known: the selected team id, its row and the upsert override.
#[derive(Clone, Debug, Default)]
pub struct ProvisioningRequest {
    pub team_id: Option<String>,
    pub team: Option<LiteLLMTeamTable>,
    pub user_id_upsert: Option<bool>,
}

// The production reads and writes the server installs: B879, B2318, B739, B808 and B10024 behind one stage.
pub struct ProvisioningDeps<'deps> {
    pub settings: &'deps Settings,
    pub reads: ObjectReads<'deps>,
    pub writes: &'deps dyn ProvisioningWrites,
    pub cache: &'deps dyn UserCache,
    pub database_connected: bool,
}

// authorize_jwt's provisioning half: get_objects, then sync_user_role_and_teams, then map_user_to_teams.
pub async fn provision(
    claims: &JwtClaims<'_>,
    request: &ProvisioningRequest,
    deps: ProvisioningDeps<'_>,
) -> Result<Objects, ProvisioningError> {
    let info = get_user_info(claims)?;
    let object_request = ObjectRequest {
        user_id: info.user_id,
        user_email: info.user_email,
        org_id: claims.org_id(None)?,
        org_alias: claims.org_alias(None)?,
        end_user_id: claims.end_user_id(None)?,
        team_id: request.team_id.clone(),
        valid_user_email: info.valid_user_email,
        user_id_upsert: request.user_id_upsert,
    };
    let mut objects = get_objects(&object_request, &deps.reads, claims.settings).await?;
    let context = SyncContext {
        settings: deps.settings,
        database_connected: deps.database_connected,
        writes: deps.writes,
        cache: deps.cache,
    };
    sync_user_role_and_teams(claims, &context, &mut objects.user).await?;
    map_user_to_teams(objects.user.as_ref(), request.team.as_ref(), deps.writes).await?;
    Ok(objects)
}
