use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::{AuthError, AuthInput, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use serde::Deserialize;
use serde::de::DeserializeOwned;

use super::error::MemberRouterError;

#[derive(Debug, Deserialize)]
struct CallerFields {
    #[serde(default)]
    user_id: Option<String>,
    #[serde(default)]
    user_role: Option<UserRole>,
    #[serde(default)]
    team_id: Option<String>,
    #[serde(default)]
    project_id: Option<String>,
}

fn decode<T>(encoded: &str) -> Result<T, MemberRouterError>
where
    T: DeserializeOwned,
{
    serde_json::from_str(encoded)
        .map_err(|source| MemberRouterError::Caller(AuthError::Json(source)))
}

// the UserAPIKeyAuth fields the member write reads, taken once from the key's serde form
#[derive(Debug, Clone)]
pub struct MemberRouterCaller {
    pub user_id: Option<String>,
    pub user_role: Option<UserRole>,
    pub team_id: Option<String>,
    pub project_id: Option<String>,
    pub fields: BTreeMap<String, JsonData>,
}

impl MemberRouterCaller {
    pub fn read(auth: &UserAPIKeyAuth) -> Result<Self, MemberRouterError> {
        let encoded = serde_json::to_string(auth)
            .map_err(|source| MemberRouterError::Caller(AuthError::Json(source)))?;
        let typed: CallerFields = decode(&encoded)?;
        Ok(Self {
            user_id: typed.user_id,
            user_role: typed.user_role,
            team_id: typed.team_id,
            project_id: typed.project_id,
            fields: decode(&encoded)?,
        })
    }

    // model_copy(update={team_id, team_models, team_model_aliases}): the key's own grants still apply
    pub fn scoped(
        &self,
        team: &LiteLLMTeamTable,
        aliases: &BTreeMap<String, String>,
    ) -> Result<UserAPIKeyAuth, MemberRouterError> {
        let mut fields = self.fields.clone();
        // a null field means its default, and the view's decimal fields refuse an explicit null
        fields.retain(|_, value| !matches!(value, JsonData::Null));
        fields.remove("api_key");
        fields.insert(
            "team_id".to_owned(),
            JsonData::String(team.fields.base.team_id.clone()),
        );
        let models = team
            .fields
            .base
            .models
            .iter()
            .cloned()
            .map(JsonData::String)
            .collect();
        fields.insert("team_models".to_owned(), JsonData::Array(models));
        let alias_map: BTreeMap<String, JsonData> = aliases
            .iter()
            .map(|(alias, target)| (alias.clone(), JsonData::String(target.clone())))
            .collect();
        fields.insert("team_model_aliases".to_owned(), JsonData::Object(alias_map));
        UserAPIKeyAuth::construct(AuthInput::Dict(fields)).map_err(MemberRouterError::Caller)
    }
}
