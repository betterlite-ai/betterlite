use std::collections::{BTreeMap, BTreeSet};

use betterlite_auth::auth_model_lists::access_groups::AccessGroupScope;
use betterlite_auth::auth_model_lists::complete_list::ListingFlags;
use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, user_api_key_has_admin_view};
use betterlite_models::metadata::levels::ReasoningEffort;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::model_group_info::group::{Capability, ClientsideAuth, ModelGroupInfo};
use indexmap::IndexMap;
use rust_decimal::Decimal;
use serde::Serialize;

use super::error::DependencyError;
use super::ports::{CatalogRequest, GroupInfoPorts};
use crate::model_listing::access::KeyModelFields;
use crate::model_listing::available::AvailableModelsRequest;
use crate::ui_discovery::WireFlag;

#[derive(Clone, Copy, Debug)]
pub struct GroupInfoRequest<'request> {
    pub model_group: Option<&'request str>,
    pub user_model: Option<&'request str>,
    pub infer_model_from_keys: bool,
}

// ModelGroupInfoProxy: one /model_group/info row, ModelGroupInfo plus the public and health markers.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ModelGroupInfoProxy {
    pub model_group: String,
    pub providers: Vec<String>,
    #[serde(with = "rust_decimal::serde::float_option")]
    pub max_input_tokens: Option<Decimal>,
    #[serde(with = "rust_decimal::serde::float_option")]
    pub max_output_tokens: Option<Decimal>,
    #[serde(with = "rust_decimal::serde::float_option")]
    pub input_cost_per_token: Option<Decimal>,
    #[serde(with = "rust_decimal::serde::float_option")]
    pub output_cost_per_token: Option<Decimal>,
    #[serde(with = "rust_decimal::serde::float_option")]
    pub input_cost_per_pixel: Option<Decimal>,
    pub mode: Option<String>,
    pub tpm: Option<i64>,
    pub rpm: Option<i64>,
    pub itpm: Option<i64>,
    pub otpm: Option<i64>,
    #[serde(rename = "supports_parallel_function_calling")]
    pub supports_parallel_calls: WireFlag,
    pub supports_vision: WireFlag,
    pub supports_web_search: WireFlag,
    pub supports_url_context: WireFlag,
    pub supports_reasoning: WireFlag,
    pub supports_function_calling: WireFlag,
    pub supports_fast_mode: WireFlag,
    pub supported_reasoning_efforts: Option<Vec<ReasoningEffort>>,
    pub supported_openai_params: Option<Vec<String>>,
    #[serde(rename = "configurable_clientside_auth_params")]
    pub clientside_auth_params: Option<Vec<ClientsideAuthParam>>,
    pub is_public_model_group: WireFlag,
    pub health_status: Option<String>,
    pub health_response_time: Option<f64>,
    pub health_checked_at: Option<String>,
}

// One configurable_clientside_auth_params entry: a parameter name or an api_base object.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum ClientsideAuthParam {
    Name(String),
    Item(JsonObject),
}

impl ModelGroupInfoProxy {
    // The /model_group/info row: the router's metadata for a name it knows, the class defaults for one it does not.
    #[must_use]
    pub fn row(info: Option<&ModelGroupInfo>, name: &str, is_public: bool) -> Self {
        let caps = info.map_or_else(BTreeSet::new, |found| found.capabilities.clone());
        Self {
            model_group: info.map_or_else(|| name.to_owned(), |found| found.model_group.clone()),
            providers: info.map_or_else(Vec::new, |found| found.providers.clone()),
            max_input_tokens: info.and_then(|found| found.max_input_tokens),
            max_output_tokens: info.and_then(|found| found.max_output_tokens),
            input_cost_per_token: info.and_then(|found| found.input_cost_per_token),
            output_cost_per_token: info.and_then(|found| found.output_cost_per_token),
            input_cost_per_pixel: info.and_then(|found| found.input_cost_per_pixel),
            mode: info.map_or_else(|| Some(String::from("chat")), |found| found.mode.clone()),
            tpm: info.and_then(|found| found.tpm),
            rpm: info.and_then(|found| found.rpm),
            itpm: info.and_then(|found| found.itpm),
            otpm: info.and_then(|found| found.otpm),
            supports_parallel_calls: WireFlag(caps.contains(&Capability::ParallelFunctionCalling)),
            supports_vision: WireFlag(caps.contains(&Capability::Vision)),
            supports_web_search: WireFlag(caps.contains(&Capability::WebSearch)),
            supports_url_context: WireFlag(caps.contains(&Capability::UrlContext)),
            supports_reasoning: WireFlag(caps.contains(&Capability::Reasoning)),
            supports_function_calling: WireFlag(caps.contains(&Capability::FunctionCalling)),
            supports_fast_mode: WireFlag(info.is_some_and(|found| found.supports_fast_mode)),
            supported_reasoning_efforts: info
                .and_then(|found| found.supported_reasoning_efforts.clone()),
            supported_openai_params: info.map_or_else(
                || Some(Vec::new()),
                |found| found.supported_openai_params.clone(),
            ),
            clientside_auth_params: info
                .and_then(|found| found.clientside_auth.as_deref())
                .map(|items| items.iter().map(ClientsideAuthParam::from).collect()),
            is_public_model_group: WireFlag(is_public),
            health_status: None,
            health_response_time: None,
            health_checked_at: None,
        }
    }
}

impl From<&ClientsideAuth> for ClientsideAuthParam {
    fn from(entry: &ClientsideAuth) -> Self {
        match entry {
            ClientsideAuth::Name(name) => Self::Name(name.clone()),
            ClientsideAuth::Item(fields) => Self::Item(fields.clone()),
        }
    }
}

// model_group_info: the caller's listed groups, filtered by discovery, the exact name and the listing callbacks.
// The agent rows are LiteLLM's append_agents_to_model_group output: added after the exact-name filter and
// before the callback filtering, so a filter that matched no model still returns them.
pub async fn model_group_info(
    source: Option<&dyn GroupInfoPorts>,
    auth: &UserAPIKeyAuth,
    request: &GroupInfoRequest<'_>,
    agent_rows: &[ModelGroupInfoProxy],
) -> Result<Vec<ModelGroupInfoProxy>, DependencyError> {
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
    let mut rows = build_rows(ports, listed, request).await?;
    rows.extend(agent_rows.iter().cloned());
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
) -> Result<Vec<ModelGroupInfoProxy>, DependencyError> {
    let public = ports.public_model_groups();
    let mut rows = Vec::new();
    for name in unique_names(names) {
        if request
            .model_group
            .is_some_and(|wanted| wanted != name.as_str())
        {
            continue;
        }
        let marked = public
            .as_ref()
            .is_some_and(|groups| groups.iter().any(|group| group == &name));
        let metadata = ports.model_group_metadata(&name).await?;
        let row = ModelGroupInfoProxy::row(metadata.as_ref(), &name, marked);
        rows.push(row);
    }
    Ok(rows)
}

// _names_hidden_by_listing_callbacks over the public names, then the filter by those names over the original rows.
async fn filter_listing_callbacks(
    ports: &dyn GroupInfoPorts,
    auth: &UserAPIKeyAuth,
    rows: Vec<ModelGroupInfoProxy>,
    translator: &BTreeMap<String, String>,
) -> Result<Vec<ModelGroupInfoProxy>, DependencyError> {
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
fn row_public_name(row: &ModelGroupInfoProxy, translator: &BTreeMap<String, String>) -> String {
    translator
        .get(&row.model_group)
        .cloned()
        .unwrap_or_else(|| row.model_group.clone())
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
