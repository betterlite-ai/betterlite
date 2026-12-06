use std::collections::BTreeMap;

use betterlite_auth::auth_model_lists::access_groups::AccessGroupScope;
use betterlite_auth::auth_model_lists::complete_list::ListingFlags;
use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, user_api_key_has_admin_view};
use betterlite_models::metadata::levels::ReasoningEffort;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::model_group_info::group::{Capability, ClientsideAuth, ModelGroupInfo};
use indexmap::IndexMap;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive as _;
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
    pub max_input_tokens: Option<f64>,
    pub max_output_tokens: Option<f64>,
    pub input_cost_per_token: Option<f64>,
    pub output_cost_per_token: Option<f64>,
    pub input_cost_per_pixel: Option<f64>,
    pub mode: Option<String>,
    pub tpm: Option<i64>,
    pub rpm: Option<i64>,
    pub itpm: Option<i64>,
    pub otpm: Option<i64>,
    pub supports_parallel_function_calling: WireFlag,
    pub supports_vision: WireFlag,
    pub supports_web_search: WireFlag,
    pub supports_url_context: WireFlag,
    pub supports_reasoning: WireFlag,
    pub supports_function_calling: WireFlag,
    pub supports_fast_mode: WireFlag,
    pub supported_reasoning_efforts: Option<Vec<ReasoningEffort>>,
    pub supported_openai_params: Option<Vec<String>>,
    pub configurable_clientside_auth_params: Option<Vec<ClientsideAuthParam>>,
    pub is_public_model_group: WireFlag,
    pub health_status: Option<String>,
    pub health_response_time: Option<f64>,
    pub health_checked_at: Option<String>,
}

// One configurable_clientside_auth_params entry: a parameter name or an api_base object.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum ClientsideAuthParam {
    Name(String),
    Item(JsonObject),
}

impl ModelGroupInfoProxy {
    // The row for a group the router knows: every ModelGroupInfo field, plus the proxy markers.
    #[must_use]
    pub fn from_group(info: &ModelGroupInfo, is_public: bool) -> Self {
        Self {
            model_group: info.model_group.clone(),
            providers: info.providers.clone(),
            max_input_tokens: info.max_input_tokens.as_ref().and_then(Decimal::to_f64),
            max_output_tokens: info.max_output_tokens.as_ref().and_then(Decimal::to_f64),
            input_cost_per_token: info.input_cost_per_token.as_ref().and_then(Decimal::to_f64),
            output_cost_per_token: info
                .output_cost_per_token
                .as_ref()
                .and_then(Decimal::to_f64),
            input_cost_per_pixel: info.input_cost_per_pixel.as_ref().and_then(Decimal::to_f64),
            mode: info.mode.clone(),
            tpm: info.tpm,
            rpm: info.rpm,
            itpm: info.itpm,
            otpm: info.otpm,
            supports_parallel_function_calling: WireFlag(
                info.capabilities
                    .contains(&Capability::ParallelFunctionCalling),
            ),
            supports_vision: WireFlag(info.capabilities.contains(&Capability::Vision)),
            supports_web_search: WireFlag(info.capabilities.contains(&Capability::WebSearch)),
            supports_url_context: WireFlag(info.capabilities.contains(&Capability::UrlContext)),
            supports_reasoning: WireFlag(info.capabilities.contains(&Capability::Reasoning)),
            supports_function_calling: WireFlag(
                info.capabilities.contains(&Capability::FunctionCalling),
            ),
            supports_fast_mode: WireFlag(info.supports_fast_mode),
            supported_reasoning_efforts: info.supported_reasoning_efforts.clone(),
            supported_openai_params: info.supported_openai_params.clone(),
            configurable_clientside_auth_params: clientside_params(info.clientside_auth.as_deref()),
            is_public_model_group: WireFlag(is_public),
            health_status: None,
            health_response_time: None,
            health_checked_at: None,
        }
    }

    // ModelGroupInfoProxy(model_group=name, providers=[]) with every schema default the class declares.
    #[must_use]
    pub fn missing(model_group: &str, is_public: bool) -> Self {
        Self {
            model_group: model_group.to_owned(),
            providers: Vec::new(),
            max_input_tokens: None,
            max_output_tokens: None,
            input_cost_per_token: None,
            output_cost_per_token: None,
            input_cost_per_pixel: None,
            mode: Some(String::from("chat")),
            tpm: None,
            rpm: None,
            itpm: None,
            otpm: None,
            supports_parallel_function_calling: WireFlag(false),
            supports_vision: WireFlag(false),
            supports_web_search: WireFlag(false),
            supports_url_context: WireFlag(false),
            supports_reasoning: WireFlag(false),
            supports_function_calling: WireFlag(false),
            supports_fast_mode: WireFlag(false),
            supported_reasoning_efforts: None,
            supported_openai_params: Some(Vec::new()),
            configurable_clientside_auth_params: None,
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
pub async fn model_group_info(
    source: Option<&dyn GroupInfoPorts>,
    auth: &UserAPIKeyAuth,
    request: &GroupInfoRequest<'_>,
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
        let row = match ports.model_group_metadata(&name).await? {
            Some(info) => ModelGroupInfoProxy::from_group(&info, marked),
            None => ModelGroupInfoProxy::missing(&name, marked),
        };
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

fn clientside_params(entries: Option<&[ClientsideAuth]>) -> Option<Vec<ClientsideAuthParam>> {
    entries.map(|items| items.iter().map(ClientsideAuthParam::from).collect())
}
