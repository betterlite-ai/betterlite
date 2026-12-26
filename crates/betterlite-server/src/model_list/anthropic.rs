use std::collections::BTreeMap;

use betterlite_anthropic::headers::catalog::{ModelListResponse, model_created_at};
use betterlite_auth::auth_context_sources::claude::{AliasMap, ClaudeNameSources, RouterNames};
use betterlite_auth::auth_context_sources::claude_view::is_claude_code_client;
use betterlite_auth::auth_context_sources::router_settings::{
    hierarchical_router_settings, parse_router_settings_value,
};
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::model_listing::display_names::configured_display_names;
use betterlite_server_management::model_listing::info::ModelInfoResponse;
use betterlite_server_management::model_listing::listing_view::{AnthropicView, anthropic_listing};

use super::failure::ListingFailure;
use super::live::LiveListing;
use crate::state::auth_model_lists::deployments::RouterListing;
use crate::state::shared::routed_stores;

// What the Anthropic-shaped answer reads besides the caller: the rows, their entries, the request headers and the listed team.
pub(super) struct AnthropicRequest<'request> {
    pub(super) rows: &'request [ModelInfoResponse],
    pub(super) entries: &'request [(String, String)],
    pub(super) headers: &'request BTreeMap<String, String>,
    pub(super) listed_team_id: Option<&'request str>,
}

// create_anthropic_model_list_response with the display names and, for a Claude Code client, its view ids
pub(super) async fn anthropic_body(
    listing: &LiveListing<'_>,
    request: &AnthropicRequest<'_>,
) -> Result<ModelListResponse, ListingFailure> {
    let view_settings = if is_claude_code_client(request.headers) {
        router_settings(listing).await
    } else {
        None
    };
    let view_aliases = view_settings
        .as_ref()
        .and_then(|settings| settings.get("model_group_alias"));
    let fields = &listing.fields;
    let key_team = fields.team_id.as_deref();
    let listed_team_id = request.listed_team_id;
    // caller_alias_maps counts the team aliases only for the team the key authenticated as
    let team_aliases = fields
        .team_model_aliases
        .as_ref()
        .filter(|_aliases| listed_team_id.is_none_or(|listed| Some(listed) == key_team));
    let router = listing
        .router
        .as_deref()
        .map(|built| RouterListing { router: built });
    let sections = &listing.state.config.sections;
    let routing_names = ClaudeNameSources {
        global_aliases: &sections.pre_call.model_alias_map,
        key_aliases: fields.aliases.as_ref().map(AliasMap::Json),
        team_model_aliases: team_aliases.map(AliasMap::Json),
        hierarchical_model_group_alias: view_aliases.map(AliasMap::Json),
        router: router.as_ref().map(|found| -> &dyn RouterNames { found }),
        team_id: listed_team_id.or(key_team),
    };
    let first_info = first_model_info(listing, request.entries)?;
    let display_names = configured_display_names(request.entries, &first_info);
    let created_at = model_created_at(sections.anthropic_headers.default_model_created_at_time)?;
    let view = AnthropicView {
        display_names: &display_names,
        headers: request.headers,
        routing_names: &routing_names,
        created_at: &created_at,
    };
    Ok(anthropic_listing(request.rows, &view))
}

// get_hierarchical_router_settings: the key's router_settings, else its team's through the cached team lookup
async fn router_settings(listing: &LiveListing<'_>) -> Option<JsonObject> {
    let state = listing.state;
    let key_settings = listing.fields.router_settings.as_ref();
    let central = &state.virtual_key_auth.central_ports;
    let tasks = &state.auth_key_lookup.tasks;
    let Some(ports) = central.install(state, || routed_stores(state), tasks) else {
        return parse_router_settings_value(key_settings);
    };
    let team_id = listing.fields.team_id.as_deref();
    hierarchical_router_settings(key_settings, team_id, ports.team_lookup.as_ref()).await
}

// get_configured_display_name's source: the first deployment model_info behind each lookup id
fn first_model_info(
    listing: &LiveListing<'_>,
    entries: &[(String, String)],
) -> Result<BTreeMap<String, JsonObject>, ListingFailure> {
    let mut infos = BTreeMap::new();
    let Some(queries) = listing.queries() else {
        return Ok(infos);
    };
    for (_response_id, lookup_id) in entries {
        if let Some(deployment) = queries.lookup.deployment_by_group_name(lookup_id)? {
            infos.insert(lookup_id.clone(), deployment.model_info.clone());
        }
    }
    Ok(infos)
}
