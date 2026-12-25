use betterlite_auth::sso_types::records::{
    MicrosoftGraphDirectoryObject, MicrosoftGraphGroupResponse, MicrosoftServicePrincipalTeam,
};
use betterlite_db::budget_permission_rows::JsonData;
use serde::Deserialize;
use serde::de::DeserializeOwned;

use super::error::GraphSyncError;

// _ServicePrincipalAssignment: every field is read with dict.get, so an absent key is None
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct ServicePrincipalAssignment {
    #[serde(rename = "principalType", default)]
    pub principal_type: Option<String>,
    #[serde(rename = "principalId", default)]
    pub principal_id: Option<String>,
    #[serde(rename = "principalDisplayName", default)]
    pub principal_display_name: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct ServicePrincipalPage {
    #[serde(default)]
    value: Vec<ServicePrincipalAssignment>,
    #[serde(rename = "@odata.nextLink", default)]
    odata_next_link: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServicePrincipalGroupPage {
    pub odata_next_link: Option<String>,
    // the assignments' principalId values, None included: a None still makes the assignment list nonempty
    pub group_ids: Vec<Option<String>>,
    pub teams: Vec<MicrosoftServicePrincipalTeam>,
}

// LiteLLM reads every field off a dict, so a page body that is not a JSON object fails the traversal
fn object_page<T>(bytes: &[u8]) -> Result<T, GraphSyncError>
where
    T: DeserializeOwned,
{
    let value: JsonData = serde_json::from_slice(bytes).map_err(GraphSyncError::Decode)?;
    let JsonData::Object(_) = value else {
        return Err(GraphSyncError::PageNotAnObject);
    };
    serde_json::from_slice(bytes).map_err(GraphSyncError::Decode)
}

// _ServicePrincipalPage's Group filter: an absent principalId stays None in group_ids and its team is skipped later
pub fn decode_service_principal_page(
    bytes: &[u8],
) -> Result<ServicePrincipalGroupPage, GraphSyncError> {
    let page: ServicePrincipalPage = object_page(bytes)?;
    let mut group_ids = Vec::new();
    let mut teams = Vec::new();
    for assignment in page.value {
        if assignment.principal_type.as_deref() != Some("Group") {
            continue;
        }
        group_ids.push(assignment.principal_id.clone());
        teams.push(MicrosoftServicePrincipalTeam {
            principal_display_name: assignment.principal_display_name,
            principal_id: assignment.principal_id,
        });
    }
    Ok(ServicePrincipalGroupPage {
        odata_next_link: page.odata_next_link,
        group_ids,
        teams,
    })
}

// MicrosoftGraphAPIUserGroupResponse as _cast_graph_api_response_dict builds it from the raw @odata keys
#[derive(Debug, Deserialize)]
struct RawDirectoryPage {
    #[serde(rename = "@odata.context", default)]
    odata_context: Option<String>,
    #[serde(rename = "@odata.nextLink", default)]
    odata_next_link: Option<String>,
    #[serde(default)]
    value: Vec<RawDirectoryObject>,
}

#[derive(Debug, Deserialize)]
struct RawDirectoryObject {
    #[serde(rename = "@odata.type", default)]
    odata_type: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(rename = "deletedDateTime", default)]
    deleted_date_time: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(rename = "displayName", default)]
    display_name: Option<String>,
    #[serde(rename = "roleTemplateId", default)]
    role_template_id: Option<String>,
}

impl RawDirectoryObject {
    fn cast(self) -> MicrosoftGraphDirectoryObject {
        MicrosoftGraphDirectoryObject {
            odata_type: self.odata_type,
            id: self.id,
            deleted_date_time: self.deleted_date_time,
            description: self.description,
            display_name: self.display_name,
            role_template_id: self.role_template_id,
        }
    }
}

// _cast_graph_api_response_dict: the body is parsed whatever the status was, and the value list is always built
pub fn decode_microsoft_graph_page(
    bytes: &[u8],
) -> Result<MicrosoftGraphGroupResponse, GraphSyncError> {
    let page: RawDirectoryPage = object_page(bytes)?;
    let value = page
        .value
        .into_iter()
        .map(RawDirectoryObject::cast)
        .collect();
    Ok(MicrosoftGraphGroupResponse {
        odata_context: page.odata_context,
        odata_next_link: page.odata_next_link,
        value: Some(value),
    })
}

// _get_group_ids_from_graph_api_response: every nonnull id is kept, duplicates included
#[must_use]
pub fn directory_group_ids(response: &MicrosoftGraphGroupResponse) -> Vec<String> {
    response
        .value
        .iter()
        .flatten()
        .filter_map(|object| object.id.clone())
        .collect()
}
