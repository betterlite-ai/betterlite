use std::collections::BTreeSet;

use axum::http::StatusCode;
use betterlite_auth::auth_model_lists::access_groups::AccessGroupScope;
use betterlite_auth::auth_model_lists::complete_list::{
    ListingFlags, ListingRequest, get_complete_model_list,
};
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::auth_model_lists::key_models::get_key_models;
use betterlite_auth::auth_model_lists::model_info::expand_wildcard_deployments;
use betterlite_auth::auth_model_lists::team_models::get_team_models;
use betterlite_auth::auth_model_lists::wildcard::ExpansionContext;
use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, user_api_key_has_admin_view};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use indexmap::IndexMap;

use super::rows::{RowLookup, model_access_groups, proxy_model_names, row_fields};
use super::{Effects, Query, Request};
use crate::model_info_v1::error::ModelInfoError;
use crate::model_info_v1::providers::CatalogProviders;
use crate::model_info_v1::public_name::translate_for_response;
use crate::model_listing::access::{KeyModelFields, model_names};

// _get_v1_model_info_allowed_model_names: no key and no team grant leaves the listing unrestricted.
fn allowed_model_names(
    caller: &UserAPIKeyAuth,
    proxy_model_list: &[String],
    access_groups: &IndexMap<String, Vec<String>>,
    infer_model_from_keys: bool,
    context: &ExpansionContext<'_>,
) -> Result<Option<BTreeSet<String>>, ModelInfoError> {
    let fields = KeyModelFields::from_key(caller).map_err(|error| {
        ModelInfoError::message(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
    })?;
    let key_models = get_key_models(
        &model_names(&fields.models),
        &model_names(&fields.team_models),
        proxy_model_list,
        access_groups,
        AccessGroupScope::default(),
    );
    let team_models = get_team_models(
        &model_names(&fields.team_models),
        proxy_model_list,
        access_groups,
        false,
    );
    if key_models.is_empty() && team_models.is_empty() {
        return Ok(None);
    }
    complete_model_names(
        Grants {
            key: &key_models,
            team: &team_models,
        },
        proxy_model_list,
        access_groups,
        infer_model_from_keys,
        context,
    )
    .map(Some)
}

// The key and team grants a caller carries, kept together so the expansion stays inside the argument budget.
#[derive(Clone, Copy)]
struct Grants<'grants> {
    key: &'grants [String],
    team: &'grants [String],
}

fn complete_model_names(
    grants: Grants<'_>,
    proxy_model_list: &[String],
    access_groups: &IndexMap<String, Vec<String>>,
    infer_model_from_keys: bool,
    context: &ExpansionContext<'_>,
) -> Result<BTreeSet<String>, ModelInfoError> {
    let request = ListingRequest {
        key_models: grants.key,
        team_models: grants.team,
        user_model: None,
        team_id: None,
        model_access_groups: access_groups,
        flags: ListingFlags {
            infer_model_from_keys,
            return_wildcard_routes: false,
            groups: AccessGroupScope::default(),
        },
    };
    get_complete_model_list(proxy_model_list, &request, context)
        .map(|listed| listed.into_iter().collect())
        .map_err(|error| {
            ModelInfoError::message(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
        })
}

// The allowed names and the wildcard-expanded rows, both read from one expansion context.
pub(super) fn visible_models(
    all_models: &[JsonObject],
    request: &Request<'_>,
) -> Result<(Option<BTreeSet<String>>, Vec<JsonObject>), ModelInfoError> {
    let providers = CatalogProviders::over(request.provider_models);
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
        request.caller,
        &proxy_model_list,
        &access_groups,
        request.settings.infer_model_from_keys,
        &context,
    )?;
    Ok((allowed, expand_wildcard_deployments(all_models, &context)))
}

pub(super) async fn translated_models(
    models: Vec<JsonObject>,
    effects: &dyn Effects,
) -> Result<Vec<JsonObject>, ModelInfoError> {
    let mut translated = Vec::with_capacity(models.len());
    for model in models {
        let enriched = effects.enrich(model).await?;
        translated.push(translate_for_response(&enriched));
    }
    Ok(translated)
}

pub(super) async fn servable_rows(
    translated: Vec<JsonObject>,
    caller: &UserAPIKeyAuth,
    query: &Query,
    effects: &dyn Effects,
) -> Result<Vec<JsonObject>, ModelInfoError> {
    let hidden_names = effects.hidden_unhealthy(query.healthy_only).await?;
    let admin = user_api_key_has_admin_view(caller);
    let servable: Vec<JsonObject> = translated
        .into_iter()
        .filter(|row| {
            !row_fields(row)
                .name
                .is_some_and(|name| hidden_names.contains(name))
        })
        .filter(|row| {
            admin
                || !row_fields(row)
                    .info
                    .is_some_and(|info| matches!(info.get("discoverable"), Some(Json::Bool(false))))
        })
        .collect();
    let listed_names: Vec<String> = servable
        .iter()
        .filter_map(|row| row_fields(row).name)
        .map(str::to_owned)
        .collect::<BTreeSet<String>>()
        .into_iter()
        .collect();
    let callback_hidden = effects.hidden_by_callbacks(caller, &listed_names).await?;
    Ok(servable
        .into_iter()
        .filter(|row| {
            !row_fields(row)
                .name
                .is_some_and(|name| callback_hidden.contains(name))
        })
        .collect())
}
