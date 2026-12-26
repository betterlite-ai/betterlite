use super::{SlotBackend, SlotError, SlotTransaction};
use crate::model_reload::model_info::model_info_as_mapping;
use async_trait::async_trait;
use betterlite_auth::jwt_role_claims::fnmatch::RolePattern;
use betterlite_db::budget_permission_rows::Timestamp;
use betterlite_db::resource_rows::model::ProxyModelTable;
use betterlite_db::team_rows::aliases::ModelAliases;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

#[async_trait]
pub trait MemberPolicy: Send + Sync {
    async fn authorize_team(&self, team: &LiteLLMTeamTable) -> Result<(), SlotError>;
    async fn authorize_dependencies(
        &self,
        transaction: &dyn SlotTransaction,
        team: &LiteLLMTeamTable,
    ) -> Result<(), SlotError>;
}

pub struct Catalog {
    pub models: Vec<(String, JsonObject)>,
    pub router_aliases: Vec<String>,
    pub global_aliases: Vec<String>,
}

pub struct MemberWrite<'member> {
    pub backend: &'member dyn SlotBackend,
    pub policy: &'member dyn MemberPolicy,
    pub catalog: Option<&'member Catalog>,
    pub team_id: &'member str,
    pub actor_id: Option<&'member str>,
    pub model_id: Option<&'member str>,
    pub updated_at: Option<&'member Timestamp>,
    pub public_name: &'member str,
}

pub(super) fn check_identity(
    row: Option<&ProxyModelTable>,
    member: &MemberWrite<'_>,
) -> Result<(), SlotError> {
    let current = row.ok_or(SlotError::Ownership)?;
    let info = model_info(current)?;
    if current.fields.created_by.as_deref() != member.actor_id
        || info.get("team_id") != Some(&Json::Text(member.team_id.to_owned()))
    {
        return Err(SlotError::Ownership);
    }
    if current.fields.updated_at.as_ref() != member.updated_at {
        return Err(SlotError::Stale);
    }
    Ok(())
}

pub(super) fn check_names(
    rows: &[ProxyModelTable],
    catalog: &Catalog,
    team: &LiteLLMTeamTable,
    member: &MemberWrite<'_>,
) -> Result<(), SlotError> {
    let team_names = team_aliases(team)?;
    if catalog
        .router_aliases
        .iter()
        .chain(&catalog.global_aliases)
        .chain(&team_names)
        .any(|name| name == member.public_name)
    {
        return Err(SlotError::NameConflict);
    }
    let stored = rows
        .iter()
        .map(|row| Ok((row.fields.model_name.clone(), model_info(row)?)))
        .collect::<Result<Vec<_>, SlotError>>()?;
    if stored
        .iter()
        .chain(&catalog.models)
        .any(|(name, info)| matches_name(name, info, member))
    {
        return Err(SlotError::NameConflict);
    }
    Ok(())
}

fn matches_name(name: &str, info: &JsonObject, member: &MemberWrite<'_>) -> bool {
    let owner = info.get("team_id");
    if owner.is_some_and(|value| {
        value != &Json::Null && value != &Json::Text(member.team_id.to_owned())
    }) {
        return false;
    }
    let pattern = if owner == Some(&Json::Text(member.team_id.to_owned())) {
        match info.get("team_public_model_name") {
            Some(Json::Text(public)) => public.as_str(),
            Some(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
            )
            | None => name,
        }
    } else {
        name
    };
    RolePattern::new(pattern).matches(member.public_name)
}

fn model_info(row: &ProxyModelTable) -> Result<JsonObject, SlotError> {
    let text = serde_json::to_string(&row.fields.model_info)?;
    let value = serde_json::from_str(&text)?;
    Ok(model_info_as_mapping(&value).unwrap_or_default())
}

fn team_aliases(team: &LiteLLMTeamTable) -> Result<Vec<String>, SlotError> {
    let alias = team
        .fields
        .litellm_model_table
        .as_ref()
        .and_then(|table| table.model_aliases.as_ref());
    Ok(match alias {
        Some(ModelAliases::Map(mapping)) => mapping.keys().cloned().collect::<Vec<_>>(),
        Some(ModelAliases::Text(text)) => serde_json::from_str::<JsonObject>(text)?
            .into_keys()
            .collect(),
        None => Vec::new(),
    })
}
