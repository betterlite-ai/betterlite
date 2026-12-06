use std::collections::BTreeSet;

use async_trait::async_trait;
use betterlite_auth::auth_model_lists::access_groups::AccessGroupScope;
use betterlite_auth::auth_model_lists::complete_list::{
    ListingFlags, ListingRequest, get_complete_model_list,
};
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::auth_model_lists::key_models::get_key_models;
use betterlite_auth::auth_model_lists::model_info::expand_wildcard_deployments;
use betterlite_auth::auth_model_lists::parameters::ModelParameters;
use betterlite_auth::auth_model_lists::team_models::get_team_models;
use betterlite_auth::auth_model_lists::wildcard::{
    DeploymentLookup, ExpansionContext, WildcardError,
};
use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, user_api_key_has_admin_view};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use indexmap::IndexMap;

use crate::model_info_v1::error::ModelInfoError;
use crate::model_info_v1::providers::CatalogProviders;
use crate::model_info_v1::public_name::{
    filter_v1_model_info_deployments, translate_model_name_for_response,
};
use crate::model_listing::access::{KeyModelFields, model_names};

// llm_model_list and llm_router are module globals that are None until the config or database fills them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Loaded {
    pub model_list: bool,
    pub router: bool,
}

// The FastAPI query parameters after the handler's non-bool normalization.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Query {
    pub include_team_models: bool,
    pub team_id: Option<String>,
    pub healthy_only: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    pub infer_model_from_keys: bool,
}

// The collaborators outside the pipeline's own selection order; each is its owner's behavior, injected so tests and the helper can stand in.
#[async_trait]
pub trait Effects: Send + Sync {
    async fn enrich(&self, model: JsonObject) -> Result<JsonObject, ModelInfoError>;
    async fn scope(
        &self,
        models: Vec<JsonObject>,
        caller: &UserAPIKeyAuth,
        visible_only: bool,
    ) -> Result<Vec<JsonObject>, ModelInfoError>;
    async fn without_foreign_byok(
        &self,
        models: Vec<JsonObject>,
        caller: &UserAPIKeyAuth,
    ) -> Result<Vec<JsonObject>, ModelInfoError>;
    async fn filter_by_team(
        &self,
        models: Vec<JsonObject>,
        team_id: &str,
        caller: &UserAPIKeyAuth,
    ) -> Result<Vec<JsonObject>, ModelInfoError>;
    async fn hidden_unhealthy(
        &self,
        healthy_only: bool,
    ) -> Result<BTreeSet<String>, ModelInfoError>;
    async fn hidden_by_callbacks(
        &self,
        caller: &UserAPIKeyAuth,
        names: &[String],
    ) -> Result<BTreeSet<String>, ModelInfoError>;
    async fn row_hidden_by_callbacks(
        &self,
        caller: &UserAPIKeyAuth,
        row: &JsonObject,
    ) -> Result<bool, ModelInfoError>;
    async fn redact(&self, deployment: JsonObject) -> Result<JsonObject, ModelInfoError>;
    fn database_connected(&self) -> bool;
}

fn model_name(row: &JsonObject) -> Option<&str> {
    match row.get("model_name") {
        Some(Json::Text(name)) => Some(name.as_str()),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    }
}

fn model_info(row: &JsonObject) -> Option<&JsonObject> {
    match row.get("model_info") {
        Some(Json::Object(info)) => Some(info),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Text(_)) => {
            None
        }
    }
}

fn info_text<'info>(info: &'info JsonObject, field: &str) -> Option<&'info str> {
    match info.get(field) {
        Some(Json::Text(value)) if !value.is_empty() => Some(value.as_str()),
        None
        | Some(
            Json::Null
            | Json::Bool(_)
            | Json::Number(_)
            | Json::List(_)
            | Json::Object(_)
            | Json::Text(_),
        ) => None,
    }
}

// Router.get_model_names: alias rows count and a team-scoped row yields nothing without a team id.
#[must_use]
pub fn proxy_model_names(rows: &[JsonObject]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for row in rows {
        if model_info(row)
            .and_then(|info| info_text(info, "team_id"))
            .is_some()
        {
            continue;
        }
        if let Some(name) = model_name(row)
            && !names.iter().any(|known| known == name)
        {
            names.push(name.to_owned());
        }
    }
    names
}

// Router.get_model_access_groups: each model_info.access_groups entry names the models it grants.
#[must_use]
pub fn model_access_groups(rows: &[JsonObject]) -> IndexMap<String, Vec<String>> {
    let mut groups: IndexMap<String, Vec<String>> = IndexMap::new();
    for row in rows {
        let Some(info) = model_info(row) else {
            continue;
        };
        let Some(Json::List(entries)) = info.get("access_groups") else {
            continue;
        };
        let Some(name) = model_name(row) else {
            continue;
        };
        for entry in entries {
            if let Json::Text(group) = entry {
                groups
                    .entry(group.clone())
                    .or_insert_with(Vec::new)
                    .push(name.to_owned());
            }
        }
    }
    groups
}

// _get_v1_model_info_allowed_model_names: no key and no team grant leaves the listing unrestricted.
fn allowed_model_names(
    caller: &UserAPIKeyAuth,
    proxy_model_list: &[String],
    model_access_groups: &IndexMap<String, Vec<String>>,
    infer_model_from_keys: bool,
    context: &ExpansionContext<'_>,
) -> Result<Option<BTreeSet<String>>, ModelInfoError> {
    let fields = KeyModelFields::from_key(caller)
        .map_err(|error| ModelInfoError::internal(&error.to_string()))?;
    let key_models = get_key_models(
        &model_names(&fields.models),
        &model_names(&fields.team_models),
        proxy_model_list,
        model_access_groups,
        AccessGroupScope::default(),
    );
    let team_models = get_team_models(
        &model_names(&fields.team_models),
        proxy_model_list,
        model_access_groups,
        false,
    );
    if key_models.is_empty() && team_models.is_empty() {
        return Ok(None);
    }
    complete_model_names(
        &key_models,
        &team_models,
        proxy_model_list,
        model_access_groups,
        infer_model_from_keys,
        context,
    )
    .map(Some)
}

fn complete_model_names(
    key_models: &[String],
    team_models: &[String],
    proxy_model_list: &[String],
    model_access_groups: &IndexMap<String, Vec<String>>,
    infer_model_from_keys: bool,
    context: &ExpansionContext<'_>,
) -> Result<BTreeSet<String>, ModelInfoError> {
    let request = ListingRequest {
        key_models,
        team_models,
        user_model: None,
        team_id: None,
        model_access_groups,
        flags: ListingFlags {
            infer_model_from_keys,
            return_wildcard_routes: false,
            groups: AccessGroupScope::default(),
        },
    };
    get_complete_model_list(proxy_model_list, &request, context)
        .map(|listed| listed.into_iter().collect())
        .map_err(|error| ModelInfoError::internal(&error.to_string()))
}

// Router.get_model_list as a wildcard's expansion asks it: the rows serving that name, parsed into their params.
struct RowLookup<'rows> {
    rows: &'rows [JsonObject],
}

fn row_serves(row: &JsonObject, model: &str, team_id: Option<&str>) -> bool {
    let info = model_info(row);
    let owner = info.and_then(|fields| info_text(fields, "team_id"));
    if let (Some(caller_team), Some(owner)) = (team_id, owner) {
        return owner == caller_team
            && info.and_then(|fields| info_text(fields, "team_public_model_name")) == Some(model);
    }
    if owner.is_some() {
        return false;
    }
    model_name(row) == Some(model)
}

impl DeploymentLookup for RowLookup<'_> {
    fn model_rows(
        &self,
        model: &str,
        team_id: Option<&str>,
    ) -> Result<Vec<ModelParameters>, WildcardError> {
        let mut rows = Vec::new();
        for row in self.rows {
            if !row_serves(row, model, team_id) {
                continue;
            }
            let Some(Json::Object(params)) = row.get("litellm_params") else {
                continue;
            };
            rows.push(ModelParameters::parse(params)?);
        }
        Ok(rows)
    }
}

fn require_loaded(loaded: Loaded) -> Result<(), ModelInfoError> {
    if !loaded.model_list {
        return Err(ModelInfoError::model_list_missing());
    }
    if !loaded.router {
        return Err(ModelInfoError::router_missing());
    }
    Ok(())
}

fn trimmed_team_id(query: &Query) -> Option<String> {
    query
        .team_id
        .as_deref()
        .map(str::trim)
        .filter(|team| !team.is_empty())
        .map(str::to_owned)
}

fn require_database(query: &Query, effects: &dyn Effects) -> Result<(), ModelInfoError> {
    if (query.include_team_models || trimmed_team_id(query).is_some())
        && !effects.database_connected()
    {
        return Err(ModelInfoError::database_not_connected());
    }
    Ok(())
}

fn response(data: Json) -> JsonObject {
    let mut body = JsonObject::new();
    body.insert("data".to_owned(), data);
    body
}

fn list_body(models: Vec<JsonObject>) -> JsonObject {
    response(Json::List(models.into_iter().map(Json::Object).collect()))
}

fn undiscoverable(row: &JsonObject) -> bool {
    model_info(row).is_some_and(|info| matches!(info.get("discoverable"), Some(Json::Bool(false))))
}

fn listed_model_names(rows: &[JsonObject]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for row in rows {
        if let Some(name) = model_name(row)
            && !names.iter().any(|known| known == name)
        {
            names.push(name.to_owned());
        }
    }
    names
}

// The allowed names and the wildcard-expanded rows, both read from one expansion context.
fn visible_models(
    all_models: &[JsonObject],
    caller: &UserAPIKeyAuth,
    settings: Settings,
) -> Result<(Option<BTreeSet<String>>, Vec<JsonObject>), ModelInfoError> {
    let providers = CatalogProviders::bundled();
    let credentials = CredentialSnapshot::new(Vec::new());
    let lookup = RowLookup { rows: all_models };
    let context = ExpansionContext {
        providers: &providers,
        credentials: &credentials,
        deployments: Some(&lookup),
    };
    let proxy_model_list = proxy_model_names(all_models);
    let access_groups = model_access_groups(all_models);
    let allowed = allowed_model_names(
        caller,
        &proxy_model_list,
        &access_groups,
        settings.infer_model_from_keys,
        &context,
    )?;
    Ok((allowed, expand_wildcard_deployments(all_models, &context)))
}

async fn translated_models(
    models: Vec<JsonObject>,
    effects: &dyn Effects,
) -> Result<Vec<JsonObject>, ModelInfoError> {
    let mut translated = Vec::with_capacity(models.len());
    for model in models {
        let enriched = effects.enrich(model).await?;
        translated.push(translate_model_name_for_response(&enriched));
    }
    Ok(translated)
}

async fn servable_rows(
    translated: Vec<JsonObject>,
    caller: &UserAPIKeyAuth,
    query: &Query,
    effects: &dyn Effects,
) -> Result<Vec<JsonObject>, ModelInfoError> {
    let hidden_names = effects.hidden_unhealthy(query.healthy_only).await?;
    let admin = user_api_key_has_admin_view(caller);
    let servable: Vec<JsonObject> = translated
        .into_iter()
        .filter(|row| !model_name(row).is_some_and(|name| hidden_names.contains(name)))
        .filter(|row| admin || !undiscoverable(row))
        .collect();
    let listed_names = listed_model_names(&servable);
    let callback_hidden = effects.hidden_by_callbacks(caller, &listed_names).await?;
    Ok(servable
        .into_iter()
        .filter(|row| !model_name(row).is_some_and(|name| callback_hidden.contains(name)))
        .collect())
}

// model_info_v1's listing branch, in LiteLLM's order.
pub async fn list(
    loaded: Loaded,
    rows: Vec<JsonObject>,
    aliases: Vec<JsonObject>,
    caller: &UserAPIKeyAuth,
    query: &Query,
    settings: Settings,
    effects: &dyn Effects,
) -> Result<JsonObject, ModelInfoError> {
    require_loaded(loaded)?;
    require_database(query, effects)?;
    let mut all_models = rows;
    all_models.extend(aliases);
    let (allowed, expanded) = visible_models(&all_models, caller, settings)?;
    let mut models = filter_v1_model_info_deployments(expanded, allowed.as_ref());
    models = effects.without_foreign_byok(models, caller).await?;
    if effects.database_connected() {
        models = effects
            .scope(models, caller, query.include_team_models)
            .await?;
    }
    let mut translated = translated_models(models, effects).await?;
    if let Some(team_id) = trimmed_team_id(query)
        && effects.database_connected()
    {
        translated = effects.filter_by_team(translated, &team_id, caller).await?;
    }
    Ok(list_body(
        servable_rows(translated, caller, query, effects).await?,
    ))
}

// model_info_v1's litellm_model_id branch: one router row, still subject to the listing callbacks and the database options.
pub async fn by_id(
    loaded: Loaded,
    row: Option<JsonObject>,
    model_id: &str,
    caller: &UserAPIKeyAuth,
    query: &Query,
    effects: &dyn Effects,
) -> Result<JsonObject, ModelInfoError> {
    require_loaded(loaded)?;
    require_database(query, effects)?;
    let Some(row) = row else {
        return Err(ModelInfoError::model_not_found(model_id));
    };
    if effects.row_hidden_by_callbacks(caller, &row).await? {
        return Err(ModelInfoError::model_not_found(model_id));
    }
    let enriched = effects.enrich(row).await?;
    let mut models = vec![translate_model_name_for_response(&enriched)];
    if effects.database_connected() {
        models = effects
            .scope(models, caller, query.include_team_models)
            .await?;
        if let Some(team_id) = trimmed_team_id(query) {
            models = effects.filter_by_team(models, &team_id, caller).await?;
        }
    }
    Ok(list_body(models))
}

// model_info_v1's user_model branch, which answers before the router and database checks run.
pub async fn user_model(
    model: &str,
    metadata: JsonObject,
    new_id: fn() -> String,
    effects: &dyn Effects,
) -> Result<JsonObject, ModelInfoError> {
    let mut params = JsonObject::new();
    params.insert("model".to_owned(), Json::Text(model.to_owned()));
    let deployment =
        DeploymentSpec::new("*".to_owned(), params, metadata, JsonObject::new(), new_id)
            .map_err(|error| ModelInfoError::internal(&error.to_string()))?;
    let redacted = effects.redact(deployment.to_json()).await?;
    Ok(response(Json::Object(redacted)))
}
