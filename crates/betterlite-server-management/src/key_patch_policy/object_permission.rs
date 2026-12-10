use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::{JsonData, LiteLLMObjectPermissionTable};
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_server_base::key_fields::decode::{decode_group, to_object};
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use betterlite_server_base::key_fields::values::LiteLLMObjectPermissionBase;

use super::deps::PatchDeps;
use crate::key_management::error::CaughtFailure;
use crate::key_regenerate::error::exception;
use crate::resource_delegation::ObjectPermissionGrants;

// ast-grep-ignore: no-long-names - the LiteLLM helper this task owns
pub async fn with_validated_object_permission(
    request: &UpdateKeyRequest,
    team: Option<&LiteLLMTeamTableCachedObj>,
    existing: &LiteLLMVerificationToken,
    deps: &PatchDeps<'_>,
) -> Result<UpdateKeyRequest, CaughtFailure> {
    if request.base.object_permission().is_none() {
        return Ok(request.clone());
    }
    let is_proxy_admin = deps.caller.is_proxy_admin();
    let normalized = validate_mcp_servers(request, team, existing, deps, is_proxy_admin).await?;
    let Some(permission) = normalized else {
        return Ok(request.clone());
    };
    let mut updated = request.clone();
    updated.base.base.object_permission = Some(Some(permission));
    Ok(updated)
}

// _validate_mcp_servers_for_key_update: the MCP grant, search-tool and vector-store checks.
pub async fn validate_mcp_servers(
    data: &UpdateKeyRequest,
    team: Option<&LiteLLMTeamTableCachedObj>,
    existing: &LiteLLMVerificationToken,
    deps: &PatchDeps<'_>,
    is_proxy_admin: bool,
) -> Result<Option<LiteLLMObjectPermissionBase>, CaughtFailure> {
    let Some(requested) = data.base.object_permission() else {
        return Ok(None);
    };
    let team_object = resolve_team(team, existing, deps).await?;
    let fields = to_object(requested)?;
    let grants = stored_permission(data, existing).map(stored_grants);
    let team_fields = team_object.as_ref().map(|team| &team.team.fields);
    let mut permission_json = JsonData::Object(fields);
    deps.grants
        .mcp_servers(
            &mut permission_json,
            team_fields,
            is_proxy_admin,
            grants.as_ref(),
        )
        .await?;
    deps.grants
        .search_tools(Some(&permission_json), team_fields, is_proxy_admin)
        .await?;
    deps.grants
        .vector_stores(Some(&permission_json), team_fields, is_proxy_admin)
        .await?;
    let decoded = decode_permission(permission_json)?;
    Ok(Some(decoded))
}

async fn resolve_team(
    team: Option<&LiteLLMTeamTableCachedObj>,
    existing: &LiteLLMVerificationToken,
    deps: &PatchDeps<'_>,
) -> Result<Option<LiteLLMTeamTableCachedObj>, CaughtFailure> {
    if let Some(found) = team {
        return Ok(Some(found.clone()));
    }
    let Some(team_id) = existing.team_id.as_deref() else {
        return Ok(None);
    };
    deps.checks.fresh_team(team_id).await
}

fn stored_permission<'row>(
    data: &UpdateKeyRequest,
    existing: &'row LiteLLMVerificationToken,
) -> Option<&'row LiteLLMObjectPermissionTable> {
    let request_team = data
        .base
        .base
        .team_id
        .as_ref()
        .and_then(Option::as_ref)
        .map(String::as_str);
    if request_team.is_some() && request_team != existing.team_id.as_deref() {
        return None;
    }
    existing.object_permission.as_ref()
}

fn decode_permission(
    permission_json: JsonData,
) -> Result<LiteLLMObjectPermissionBase, CaughtFailure> {
    let JsonData::Object(normalized) = permission_json else {
        return Err(exception(String::from(
            "the object permission is not a JSON object",
        )));
    };
    let decoded = decode_group::<LiteLLMObjectPermissionBase>(&normalized)?;
    Ok(decoded)
}

// existing_key_row.object_permission as the grant keys the grandfather check reads.
fn stored_grants(stored: &LiteLLMObjectPermissionTable) -> ObjectPermissionGrants {
    ObjectPermissionGrants {
        mcp_servers: stored.mcp_servers.0.clone().unwrap_or_default(),
        mcp_access_groups: stored.mcp_access_groups.0.clone().unwrap_or_default(),
        mcp_tool_permissions: tool_permissions(stored.mcp_tool_permissions.as_ref()),
        mcp_toolsets: stored.mcp_toolsets.clone().unwrap_or_default(),
        search_tools: stored.search_tools.0.clone().unwrap_or_default(),
    }
}

fn tool_permissions(tools: Option<&BTreeMap<String, Vec<String>>>) -> JsonData {
    let Some(tools) = tools else {
        return JsonData::Null;
    };
    let mut fields = BTreeMap::new();
    for (server, granted) in tools {
        let listed: Vec<JsonData> = granted.iter().cloned().map(JsonData::String).collect();
        fields.insert(server.clone(), JsonData::Array(listed));
    }
    JsonData::Object(fields)
}
