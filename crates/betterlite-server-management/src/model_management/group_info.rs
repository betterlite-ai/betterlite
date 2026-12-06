use std::collections::BTreeMap;

use betterlite_auth::auth_model_lists::access_groups::AccessGroupScope;
use betterlite_auth::auth_model_lists::complete_list::ListingFlags;
use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, user_api_key_has_admin_view};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::model_group_info::group::ModelGroupInfo;
use indexmap::IndexMap;

use super::error::DependencyError;
use super::ports::{CatalogRequest, GroupInfoPorts};
use crate::model_listing::access::KeyModelFields;
use crate::model_listing::available::AvailableModelsRequest;

#[derive(Clone, Copy, Debug)]
pub struct GroupInfoRequest<'request> {
    pub model_group: Option<&'request str>,
    pub user_model: Option<&'request str>,
    pub infer_model_from_keys: bool,
}

// model_group_info: the caller's listed groups, filtered by discovery, the exact name and the listing callbacks.
pub async fn model_group_info(
    source: Option<&dyn GroupInfoPorts>,
    auth: &UserAPIKeyAuth,
    request: &GroupInfoRequest<'_>,
) -> Result<Vec<JsonObject>, DependencyError> {
    let Some(ports) = source else {
        return Ok(Vec::new());
    };
    let names = listing_names(ports, auth, request).await?;
    let team_id = KeyModelFields::from_key(auth)?.team_id;
    let undiscoverable = ports
        .undiscoverable(&names, auth, team_id.as_deref())
        .await?;
    let listed: Vec<String> = names
        .into_iter()
        .filter(|name| !undiscoverable.contains(name))
        .collect();
    let rows = build_rows(ports, listed, request).await?;
    let translator = ports.internal_to_public();
    filter_listing_callbacks(ports, auth, rows, &translator).await
}

// The router's names for the admin view through get_complete_model_list, everyone else through the key's own listing.
async fn listing_names(
    ports: &dyn GroupInfoPorts,
    auth: &UserAPIKeyAuth,
    request: &GroupInfoRequest<'_>,
) -> Result<Vec<String>, DependencyError> {
    let flags = ListingFlags {
        infer_model_from_keys: request.infer_model_from_keys,
        return_wildcard_routes: false,
        groups: AccessGroupScope {
            include: false,
            only: false,
        },
    };
    if user_api_key_has_admin_view(auth) {
        let names = ports.router_model_names()?;
        let groups = IndexMap::new();
        let catalog = CatalogRequest {
            proxy_model_list: &names,
            key_models: &[],
            team_models: &[],
            model_access_groups: &groups,
            user_model: request.user_model,
            flags,
        };
        return ports.complete_catalog(&catalog).await;
    }
    let available = AvailableModelsRequest {
        user_model: request.user_model,
        team_id: None,
        flags,
    };
    ports.available_models(auth, &available).await
}

// _get_model_group_info: first occurrence order, the exact optional name, a row of defaults when the router has no metadata.
async fn build_rows(
    ports: &dyn GroupInfoPorts,
    names: Vec<String>,
    request: &GroupInfoRequest<'_>,
) -> Result<Vec<JsonObject>, DependencyError> {
    let public = ports.public_model_groups();
    let mut rows = Vec::new();
    for name in unique_names(names) {
        if request
            .model_group
            .is_some_and(|wanted| wanted != name.as_str())
        {
            continue;
        }
        let metadata = ports.model_group_metadata(&name).await?;
        let marked = public
            .as_ref()
            .is_some_and(|groups| groups.iter().any(|group| group == &name));
        let Some(info) = metadata else {
            rows.push(default_row(&name, marked));
            continue;
        };
        rows.push(proxy_row(&info, marked));
    }
    Ok(rows)
}

// The proxy extras ModelGroupInfoProxy adds over the router's aggregate.
fn proxy_row(info: &ModelGroupInfo, is_public: bool) -> JsonObject {
    let mut row = info.to_json();
    insert_proxy_fields(&mut row, is_public);
    row
}

// ModelGroupInfoProxy(model_group=model, providers=[]) with every schema default the class declares.
fn default_row(model_group: &str, is_public: bool) -> JsonObject {
    let mut row = JsonObject::new();
    row.insert("model_group".to_owned(), Json::Text(model_group.to_owned()));
    row.insert("providers".to_owned(), Json::List(Vec::new()));
    for field in [
        "max_input_tokens",
        "max_output_tokens",
        "input_cost_per_token",
        "output_cost_per_token",
        "input_cost_per_pixel",
        "tpm",
        "rpm",
        "itpm",
        "otpm",
        "supported_reasoning_efforts",
        "configurable_clientside_auth_params",
    ] {
        row.insert(field.to_owned(), Json::Null);
    }
    row.insert("mode".to_owned(), Json::Text(String::from("chat")));
    for field in [
        "supports_parallel_function_calling",
        "supports_vision",
        "supports_web_search",
        "supports_url_context",
        "supports_reasoning",
        "supports_function_calling",
        "supports_fast_mode",
    ] {
        row.insert(field.to_owned(), Json::Bool(false));
    }
    row.insert("supported_openai_params".to_owned(), Json::List(Vec::new()));
    insert_proxy_fields(&mut row, is_public);
    row
}

fn insert_proxy_fields(row: &mut JsonObject, is_public: bool) {
    row.insert("is_public_model_group".to_owned(), Json::Bool(is_public));
    row.insert("health_status".to_owned(), Json::Null);
    row.insert("health_response_time".to_owned(), Json::Null);
    row.insert("health_checked_at".to_owned(), Json::Null);
}

// _names_hidden_by_listing_callbacks over the public names, then the filter by those names over the original rows.
async fn filter_listing_callbacks(
    ports: &dyn GroupInfoPorts,
    auth: &UserAPIKeyAuth,
    rows: Vec<JsonObject>,
    translator: &BTreeMap<String, String>,
) -> Result<Vec<JsonObject>, DependencyError> {
    let public_names: Vec<String> = rows
        .iter()
        .map(|row| row_public_name(row, translator))
        .collect();
    let hidden = ports
        .hidden_names(auth, &unique_names(public_names.clone()))
        .await?;
    Ok(rows
        .into_iter()
        .zip(public_names)
        .filter(|(_row, public)| !hidden.contains(public))
        .map(|(row, _public)| row)
        .collect())
}

// internal_to_public.get(group.model_group, group.model_group)
fn row_public_name(row: &JsonObject, translator: &BTreeMap<String, String>) -> String {
    let Some(Json::Text(internal)) = row.get("model_group") else {
        return String::new();
    };
    translator
        .get(internal)
        .cloned()
        .unwrap_or_else(|| internal.clone())
}

fn unique_names(names: Vec<String>) -> Vec<String> {
    let mut unique: Vec<String> = Vec::new();
    for name in names {
        if !unique.contains(&name) {
            unique.push(name);
        }
    }
    unique
}
