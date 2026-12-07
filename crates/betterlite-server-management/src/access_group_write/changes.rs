use std::collections::BTreeSet;

use crate::access_group_read::protocols::records::{AccessGroupChanges, FieldWrite};
use crate::access_group_read::types::AccessGroupUpdateRequest;

use super::error::AccessGroupWriteError;

// pydantic's exclude_unset decides which columns move; a list sent as null writes an empty list
pub(super) fn changes_for(
    request: &AccessGroupUpdateRequest,
    actor: Option<String>,
) -> Result<AccessGroupChanges, AccessGroupWriteError> {
    Ok(AccessGroupChanges {
        access_group_name: changed_name(request)?,
        description: changed_description(request),
        access_model_names: changed_list(
            &request.fields_set,
            "access_model_names",
            request.access_model_names.as_ref(),
        ),
        access_mcp_server_ids: changed_list(
            &request.fields_set,
            "access_mcp_server_ids",
            request.access_mcp_server_ids.as_ref(),
        ),
        access_agent_ids: changed_list(
            &request.fields_set,
            "access_agent_ids",
            request.access_agent_ids.as_ref(),
        ),
        assigned_team_ids: changed_list(
            &request.fields_set,
            "assigned_team_ids",
            request.assigned_team_ids.as_ref(),
        ),
        assigned_key_ids: changed_list(
            &request.fields_set,
            "assigned_key_ids",
            request.assigned_key_ids.as_ref(),
        ),
        updated_by: actor,
    })
}

fn changed_name(
    request: &AccessGroupUpdateRequest,
) -> Result<Option<String>, AccessGroupWriteError> {
    if !request.fields_set.contains("access_group_name") {
        return Ok(None);
    }
    let Some(name) = &request.access_group_name else {
        return Err(AccessGroupWriteError::internal(
            "access_group_name cannot be null",
        ));
    };
    Ok(Some(name.clone()))
}

fn changed_description(request: &AccessGroupUpdateRequest) -> FieldWrite<String> {
    if !request.fields_set.contains("description") {
        return FieldWrite::Unchanged;
    }
    request
        .description
        .clone()
        .map_or(FieldWrite::Null, FieldWrite::Set)
}

fn changed_list(
    fields_set: &BTreeSet<String>,
    field: &str,
    value: Option<&Vec<String>>,
) -> Option<Vec<String>> {
    if !fields_set.contains(field) {
        return None;
    }
    Some(value.cloned().unwrap_or_default())
}
