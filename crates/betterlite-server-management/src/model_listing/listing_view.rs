use std::collections::{BTreeMap, BTreeSet};

use betterlite_anthropic::headers::catalog::{
    ModelListResponse, ModelRecord, anthropic_model_list_response,
};
use betterlite_auth::auth_context_sources::claude::RoutingNames;
use betterlite_auth::auth_context_sources::claude_view::claude_code_view_ids;
use betterlite_auth::auth_model_lists::complete_list::{
    ListingFlags, ListingRequest, get_complete_model_list,
};
use betterlite_auth::auth_model_lists::lists::dedup_first;
use betterlite_models::decisions::Json;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use num_traits::ToPrimitive;

use crate::model_listing::ModelListingError;
use crate::model_listing::access::{KeyModelFields, ListingSources, RouterCatalog};
use crate::model_listing::caller_aliases::{CallerAliases, alias_target, caller_alias_maps};
use crate::model_listing::info::{
    ModelInfoRequest, ModelInfoResponse, ModelInfoSources, create_model_info_response,
    validate_model_access,
};
use crate::model_listing::team_names::{internal_to_public, listing_entries, resolve_public_name};

// What each row reads besides its names: the metadata flag, the fallback category it names and the provider it is owned by.
#[derive(Clone, Copy, Debug)]
pub struct RowOptions<'query> {
    pub include_metadata: bool,
    pub fallback_type: Option<&'query str>,
    pub provider: &'query str,
}

// TeamModelNameTranslator's inputs: the router's deployment rows and use_team_public_model_name.
#[derive(Clone, Copy, Debug)]
pub struct TeamNames<'names> {
    pub deployments: &'names [DeploymentSpec],
    pub enabled: bool,
}

// What the Anthropic-shaped listing reads besides the rows: the display names, the caller's headers and its routing names.
pub struct AnthropicView<'view> {
    pub display_names: &'view BTreeMap<String, String>,
    pub headers: &'view BTreeMap<String, String>,
    pub routing_names: &'view dyn RoutingNames,
    pub created_at: &'view str,
}

// model_info's two names: the routing name the requested id resolves to, and the id the answer carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetrieveTarget {
    pub resolved: String,
    pub response_id: String,
}

// model_list's scope=expand branch: every router name, with the access groups when asked, and no key or team models.
pub fn admin_models(
    sources: &ListingSources<'_>,
    flags: ListingFlags,
) -> Result<Vec<String>, ModelListingError> {
    let catalog = RouterCatalog::read(sources.router);
    let mut proxy_model_list = catalog.model_names.clone();
    if flags.groups.include {
        proxy_model_list.extend(catalog.access_groups.keys().cloned());
        proxy_model_list = dedup_first(proxy_model_list);
    }
    let request = ListingRequest {
        key_models: &[],
        team_models: &[],
        user_model: None,
        team_id: None,
        model_access_groups: &catalog.access_groups,
        flags: ListingFlags {
            infer_model_from_keys: false,
            ..flags
        },
    };
    let context = sources.expansion_context();
    Ok(get_complete_model_list(
        &proxy_model_list,
        &request,
        &context,
    )?)
}

// caller_alias_maps over the key's own and team alias maps, for the team the request names.
#[must_use]
pub fn key_aliases(
    fields: &KeyModelFields,
    listed_team_id: Option<&str>,
    global_aliases: &BTreeMap<String, String>,
) -> CallerAliases {
    caller_alias_maps(
        fields.aliases.as_ref().unwrap_or(&Json::Null),
        fields.team_model_aliases.as_ref().unwrap_or(&Json::Null),
        fields.team_id.as_deref(),
        listed_team_id,
        global_aliases,
    )
}

// one create_model_info_response row per entry, listed under the entry's response id
pub fn listing_rows(
    entries: &[(String, String)],
    options: RowOptions<'_>,
    sources: &ModelInfoSources<'_>,
) -> Result<Vec<ModelInfoResponse>, ModelListingError> {
    let mut rows = Vec::with_capacity(entries.len());
    for (response_id, lookup_id) in entries {
        let request = ModelInfoRequest {
            model_id: lookup_id,
            provider: options.provider,
            include_metadata: options.include_metadata,
            fallback_type: options.fallback_type,
        };
        let mut row = create_model_info_response(&request, sources)?;
        row.id.clone_from(response_id);
        rows.push(row);
    }
    Ok(rows)
}

// create_anthropic_model_list_response over the rows, with the Claude Code view ids a Claude Code client asks for
#[must_use]
pub fn anthropic_listing(
    rows: &[ModelInfoResponse],
    view: &AnthropicView<'_>,
) -> ModelListResponse {
    let view_rows: Vec<(String, Option<f64>)> = rows
        .iter()
        .map(|row| {
            let tokens = row.max_input_tokens.as_ref().and_then(ToPrimitive::to_f64);
            (row.id.clone(), tokens)
        })
        .collect();
    let listed_ids = claude_code_view_ids(&view_rows, view.headers, view.routing_names);
    let records: Vec<ModelRecord> = rows
        .iter()
        .map(|row| ModelRecord {
            id: row.id.clone(),
            max_input_tokens: row.max_input_tokens,
            max_output_tokens: row.max_output_tokens,
        })
        .collect();
    anthropic_model_list_response(&records, view.display_names, &listed_ids, view.created_at)
}

// model_info's alias guard and public name resolution; undiscoverable names only narrow the guard.
pub fn retrieve_target(
    model_id: &str,
    available: &[String],
    undiscoverable: &BTreeSet<String>,
    aliases: &CallerAliases,
    teams: TeamNames<'_>,
) -> Result<RetrieveTarget, ModelListingError> {
    let discoverable: Vec<String> = available
        .iter()
        .filter(|name| !undiscoverable.contains(*name))
        .cloned()
        .collect();
    let listed: BTreeSet<String> = listing_entries(&discoverable, teams.deployments, teams.enabled)
        .into_iter()
        .map(|(response_id, _lookup_id)| response_id)
        .collect();
    let via_alias = alias_target(model_id, aliases, &listed);
    let requested = via_alias.as_deref().unwrap_or(model_id);
    let resolved = resolve_public_name(requested, available, teams.deployments, teams.enabled);
    validate_model_access(&resolved, available)?;
    let response_id = if via_alias.is_some() {
        model_id.to_owned()
    } else {
        internal_to_public(teams.deployments, teams.enabled)
            .remove(&resolved)
            .unwrap_or_else(|| model_id.to_owned())
    };
    Ok(RetrieveTarget {
        resolved,
        response_id,
    })
}
