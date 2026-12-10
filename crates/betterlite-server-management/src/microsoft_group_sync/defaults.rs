use std::collections::BTreeMap;

use betterlite_auth::sso_types::records::DefaultTeamSsoParams;
use betterlite_db::budget_permission_rows::JsonData;

use crate::team_request_contracts::create::NewTeamRequest;

use super::error::GraphSyncError;

// litellm.default_team_params is the YAML mapping, or a DefaultTeamSSOParams a programmatic caller installed
#[derive(Clone, Copy)]
pub enum TeamDefaults<'defaults> {
    Dictionary(&'defaults BTreeMap<String, JsonData>),
    Typed(&'defaults DefaultTeamSsoParams),
}

impl TeamDefaults<'_> {
    pub fn document(
        self,
        team_id: &str,
        team_name: Option<&str>,
    ) -> Result<BTreeMap<String, JsonData>, GraphSyncError> {
        match self {
            Self::Dictionary(params) => Ok(with_team_identity(params.clone(), team_id, team_name)),
            Self::Typed(params) => typed_document(team_id, team_name, params),
        }
    }
}

// SSOAuthenticationHandler.create_litellm_team_from_sso_group's NewTeamRequest(team_id=, team_alias=)
pub fn base_team_request(
    team_id: &str,
    team_name: Option<&str>,
) -> Result<NewTeamRequest, GraphSyncError> {
    let document = with_team_identity(BTreeMap::new(), team_id, team_name);
    NewTeamRequest::from_value(&JsonData::Object(document)).map_err(GraphSyncError::from)
}

// _cast_and_deepcopy_litellm_default_team_params: the merged document the request is validated from
pub fn cast_default_team_params(
    team_id: &str,
    team_name: Option<&str>,
    defaults: TeamDefaults<'_>,
) -> Result<NewTeamRequest, GraphSyncError> {
    let document = defaults.document(team_id, team_name)?;
    NewTeamRequest::from_value(&JsonData::Object(document)).map_err(GraphSyncError::from)
}

// the dictionary branch's deepcopy with the SSO team's id and name written over it
fn with_team_identity(
    mut document: BTreeMap<String, JsonData>,
    team_id: &str,
    team_name: Option<&str>,
) -> BTreeMap<String, JsonData> {
    document.insert("team_id".to_owned(), JsonData::String(team_id.to_owned()));
    document.insert(
        "team_alias".to_owned(),
        team_name.map_or(JsonData::Null, |text| JsonData::String(text.to_owned())),
    );
    document
}

// the typed branch: the request's model_dump() followed by every declared default, nulls and empty lists included
fn typed_document(
    team_id: &str,
    team_name: Option<&str>,
    params: &DefaultTeamSsoParams,
) -> Result<BTreeMap<String, JsonData>, GraphSyncError> {
    let request = base_team_request(team_id, team_name)?;
    let dumped = serde_json::to_string(&request).map_err(GraphSyncError::Encode)?;
    let mut document =
        into_object(serde_json::from_str::<JsonData>(&dumped).map_err(GraphSyncError::Encode)?)?;
    let overlay = serde_json::to_string(params).map_err(GraphSyncError::Encode)?;
    let fields =
        into_object(serde_json::from_str::<JsonData>(&overlay).map_err(GraphSyncError::Encode)?)?;
    document.extend(fields);
    Ok(document)
}

fn into_object(value: JsonData) -> Result<BTreeMap<String, JsonData>, GraphSyncError> {
    match value {
        JsonData::Object(fields) => Ok(fields),
        JsonData::Null
        | JsonData::Bool(_)
        | JsonData::Number(_)
        | JsonData::String(_)
        | JsonData::Array(_) => Err(GraphSyncError::NotAnObject),
    }
}
