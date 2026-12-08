use betterlite_auth::auth_team_lookup::lookup::{TeamRequest, TeamSource};
use betterlite_auth::auth_team_lookup::team::get_team_object;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::team_rows::team::TeamFields;
use betterlite_server_base::key_fields::decode::decode_group;
use betterlite_server_base::key_fields::regenerate::RegenerateKeyRequest;
use betterlite_server_base::key_fields::values::LiteLLMObjectPermissionBase;
use betterlite_server_base::team_access::permissions::enforce_group_assignment;

use crate::key_create_caller::CreateCaller;
use crate::key_management::error::CaughtFailure;

use super::access::object_permission;
use super::error::{team_access_failure, team_failure};
use super::ports::{DatabaseDeps, ResourceGrants};

// The access_group_ids or object_permission branch: the EXISTING team, group delegation, then MCP, search tools and vector stores.
pub(super) async fn validate_resources<G: ResourceGrants + ?Sized>(
    caller: &CreateCaller,
    deps: &DatabaseDeps<'_, G>,
    row: &LiteLLMVerificationToken,
    data: &mut RegenerateKeyRequest,
) -> Result<(), CaughtFailure> {
    if !wants_check(data) {
        return Ok(());
    }
    let team = match row.team_id.as_deref() {
        Some(team_id) => {
            let request = TeamRequest {
                team_id,
                source: TeamSource::Writer,
                team_id_upsert: false,
            };
            Some(
                get_team_object(deps.teams, request)
                    .await
                    .map_err(|error| team_failure(&error))?,
            )
        }
        None => None,
    };
    let team_fields: Option<&TeamFields> = team.as_ref().map(|found| &found.team.fields);
    let groups = data
        .base
        .key_fields
        .access_group_ids
        .as_ref()
        .and_then(Option::as_ref);
    enforce_group_assignment(
        &caller.team_caller(),
        team_fields.map(|fields| &fields.base),
        groups.map(Vec::as_slice),
    )
    .map_err(|error| team_access_failure(&error))?;
    let is_proxy_admin = caller.is_proxy_admin();
    let mut permission = object_permission(data)?;
    deps.grants
        .mcp_servers(permission.as_mut(), team_fields, is_proxy_admin)
        .await?;
    match permission {
        Some(JsonData::Object(fields)) => {
            let normalized = JsonData::Object(fields.clone());
            let parsed: LiteLLMObjectPermissionBase =
                decode_group(&fields).map_err(CaughtFailure::from)?;
            data.base.base.object_permission = Some(Some(parsed));
            deps.grants
                .search_tools(Some(&normalized), team_fields, is_proxy_admin)
                .await?;
            deps.grants
                .vector_stores(Some(&normalized), team_fields, is_proxy_admin)
                .await
        }
        Some(other) => {
            // _object_permission_to_dict always answers an object, so another shape is not a permission
            deps.grants
                .search_tools(Some(&other), team_fields, is_proxy_admin)
                .await?;
            deps.grants
                .vector_stores(Some(&other), team_fields, is_proxy_admin)
                .await
        }
        None => {
            deps.grants
                .search_tools(None, team_fields, is_proxy_admin)
                .await?;
            deps.grants
                .vector_stores(None, team_fields, is_proxy_admin)
                .await
        }
    }
}

// data.access_group_ids or data.object_permission is not None: an empty group list alone skips the branch
fn wants_check(data: &RegenerateKeyRequest) -> bool {
    let groups = data
        .base
        .key_fields
        .access_group_ids
        .as_ref()
        .and_then(Option::as_ref)
        .is_some_and(|ids| !ids.is_empty());
    groups
        || data
            .base
            .base
            .object_permission
            .as_ref()
            .is_some_and(Option::is_some)
}
