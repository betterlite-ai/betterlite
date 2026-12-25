use crate::auth::auth_headers::lowercased_headers;
use crate::auth::auth_identity::AuthContext;
use crate::error_body::ModelError;
use crate::management_effects::wrapper::default_management_auth;
use crate::model_query::read_query;
use axum::extract::{Path, RawQuery, Request};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use betterlite_auth::auth_model_lists::access_groups::AccessGroupScope;
use betterlite_auth::auth_model_lists::complete_list::ListingFlags;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_server_management::model_listing::caller_aliases::alias_listing_entries;
use betterlite_server_management::model_listing::info::ModelInfoResponse;
use betterlite_server_management::model_listing::listing_view::{
    RowOptions, key_aliases, retrieve_target,
};
use betterlite_server_management::model_listing::team_names::{
    internal_to_public, listing_entries,
};
use serde::Serialize;
use std::sync::Arc;

use self::anthropic::{AnthropicRequest, anthropic_body};
use self::failure::{ListingFailure, callback_outcome};
use self::live::LiveListing;
use crate::state::ServerState;

mod anthropic;
mod failure;
mod live;
mod ports;
mod tests;

// the Google GenAI routes share this template for their unversioned prefix, since axum merges only identical paths
pub(crate) const MODEL_INFO_PATH: &str = "/models/{model_id}";
// in the order of LiteLLM's model_list signature, the order its validation errors follow
const LIST_FLAGS: [&str; 5] = [
    "return_wildcard_routes",
    "include_model_access_groups",
    "only_model_access_groups",
    "include_metadata",
    "healthy_only",
];
// model_list owns every row as openai, whatever the deployment's provider
const LISTED_PROVIDER: &str = "openai";

#[derive(Serialize)]
struct ModelListBody {
    data: Vec<ModelInfoResponse>,
    object: &'static str,
}

pub(crate) fn model_routes() -> Router {
    Router::new()
        .route("/models", get(list_models))
        .route("/v1/models", get(list_models))
        .route(MODEL_INFO_PATH, get(retrieve_model))
        .route("/v1/models/{model_id}", get(retrieve_model))
}

// model_list's query: the team it lists, its flags and what each row carries
struct ListQuery {
    team_id: Option<String>,
    expand: bool,
    healthy_only: bool,
    flags: ListingFlags,
    rows: RowQuery,
}

// include_metadata and the fallback category its block lists
struct RowQuery {
    include_metadata: bool,
    fallback_type: Option<String>,
}

fn list_query(query: Option<&str>, infer_model_from_keys: bool) -> Result<ListQuery, ModelError> {
    let (
        values,
        [
            return_wildcard_routes,
            include,
            only,
            include_metadata,
            healthy_only,
        ],
    ) = read_query(query, LIST_FLAGS)?;
    let scope = values.get("scope");
    if let Some(received) = scope.filter(|value| *value != "expand") {
        let detail = format!(
            "Invalid scope parameter. Only 'expand' is currently supported. Received: {received}"
        );
        return Err(ModelError::Detail(StatusCode::BAD_REQUEST, detail));
    }
    Ok(ListQuery {
        team_id: values.get("team_id").cloned(),
        expand: scope.is_some(),
        healthy_only,
        flags: ListingFlags {
            infer_model_from_keys,
            return_wildcard_routes,
            groups: AccessGroupScope { include, only },
        },
        rows: RowQuery {
            include_metadata,
            fallback_type: values.get("fallback_type").cloned(),
        },
    })
}

// the request's user_api_key_dict; a configured public route skips the auth stage and has no source key
fn caller(parts: &Parts) -> Result<UserAPIKeyAuth, ListingFailure> {
    let source = parts.extensions.get::<UserAPIKeyAuth>().or_else(|| {
        parts
            .extensions
            .get::<AuthContext>()?
            .principal
            .source_key
            .0
            .as_ref()
    });
    default_management_auth(source).map_err(|error| {
        tracing::error!(%error, "could not read the model listing caller");
        ListingFailure::Internal
    })
}

async fn list_models(
    Extension(state): Extension<Arc<ServerState>>,
    RawQuery(raw_query): RawQuery,
    request: Request,
) -> Result<Response, ListingFailure> {
    let (parts, _body) = request.into_parts();
    let infer = state.config.sections.model_info_v1.infer_model_from_keys;
    let query = list_query(raw_query.as_deref(), infer)?;
    let auth = caller(&parts)?;
    let listing = LiveListing::new(&state, &auth)?;
    let entries = list_entries(&listing, &query).await?;
    let options = RowOptions {
        include_metadata: query.rows.include_metadata,
        fallback_type: query.rows.fallback_type.as_deref(),
        provider: LISTED_PROVIDER,
    };
    let rows = listing.rows(&entries, options)?;
    let headers = lowercased_headers(&parts.headers);
    if !headers.contains_key("anthropic-version") {
        let body = ModelListBody {
            data: rows,
            object: "list",
        };
        return Ok(Json(body).into_response());
    }
    let anthropic = AnthropicRequest {
        rows: &rows,
        entries: &entries,
        headers: &headers,
        listed_team_id: query.team_id.as_deref(),
    };
    Ok(Json(anthropic_body(&listing, &anthropic).await?).into_response())
}

// model_list's entries: the branch's names without the hidden and undiscoverable ones, under their public names, kept by the callbacks and, for a caller, with its aliases
async fn list_entries(
    listing: &LiveListing<'_>,
    query: &ListQuery,
) -> Result<Vec<(String, String)>, ListingFailure> {
    let expand = query.expand && listing.admin_view().await;
    let listed_team = query.team_id.as_deref();
    let hidden = listing.hidden_names(query.healthy_only).await?;
    let mut names = listing.models(expand, listed_team, query.flags).await?;
    let team_id = listed_team.or(listing.fields.team_id.as_deref());
    let undiscoverable = listing.undiscoverable(&names, team_id)?;
    names.retain(|name| !hidden.contains(name) && !undiscoverable.contains(name));
    let teams = listing.team_names();
    let public = listing_entries(&names, teams.deployments, teams.enabled);
    // _entries_kept_by_listing_callbacks over this moment's callbacks
    let filters = listing.filters().await;
    let kept = callback_outcome(filters.kept_listing_entries(listing.auth, &public).await)?;
    // the admin branch lists no caller alias
    if expand {
        return Ok(kept);
    }
    let global_aliases = &listing.state.config.sections.pre_call.model_alias_map;
    let aliases = key_aliases(&listing.fields, listed_team, global_aliases);
    Ok(alias_listing_entries(&kept, &aliases))
}

async fn retrieve_model(
    Extension(state): Extension<Arc<ServerState>>,
    Path(model_id): Path<String>,
    RawQuery(raw_query): RawQuery,
    request: Request,
) -> Result<Response, ListingFailure> {
    let (values, [healthy_only]) = read_query(raw_query.as_deref(), ["healthy_only"])?;
    let (parts, _body) = request.into_parts();
    let auth = caller(&parts)?;
    let listing = LiveListing::new(&state, &auth)?;
    let listed_team = values.get("team_id").map(String::as_str);
    let available = retrievable_models(&listing, listed_team, healthy_only).await?;
    let team_id = listed_team.or(listing.fields.team_id.as_deref());
    let undiscoverable = listing.undiscoverable(&available, team_id)?;
    let global_aliases = &state.config.sections.pre_call.model_alias_map;
    let aliases = key_aliases(&listing.fields, listed_team, global_aliases);
    let teams = listing.team_names();
    let target = retrieve_target(&model_id, &available, &undiscoverable, &aliases, teams)?;
    let provider = listing.deployment_provider(&model_id, &target.resolved)?;
    // model_info never attaches the metadata block, whatever the query holds
    let options = RowOptions {
        include_metadata: false,
        fallback_type: None,
        provider: &provider,
    };
    let mut rows = listing.rows(&[(target.response_id, target.resolved)], options)?;
    let Some(row) = rows.pop() else {
        return Err(ListingFailure::Internal);
    };
    Ok(Json(row).into_response())
}

// model_info's models: the caller's list without the hidden names and the names the listing callbacks hide under their public ids
async fn retrievable_models(
    listing: &LiveListing<'_>,
    listed_team: Option<&str>,
    healthy_only: bool,
) -> Result<Vec<String>, ListingFailure> {
    // model_info asks for no wildcard routes and no access groups
    let flags = ListingFlags {
        infer_model_from_keys: listing
            .state
            .config
            .sections
            .model_info_v1
            .infer_model_from_keys,
        return_wildcard_routes: false,
        groups: AccessGroupScope {
            include: false,
            only: false,
        },
    };
    let mut available = listing.models(false, listed_team, flags).await?;
    let hidden = listing.hidden_names(healthy_only).await?;
    available.retain(|name| !hidden.contains(name));
    let teams = listing.team_names();
    let public_ids: Vec<String> = listing_entries(&available, teams.deployments, teams.enabled)
        .into_iter()
        .map(|(response_id, _lookup_id)| response_id)
        .collect();
    // _names_hidden_by_listing_callbacks over this moment's callbacks
    let filters = listing.filters().await;
    let callback_hidden = callback_outcome(
        filters
            .hidden_listing_names(listing.auth, &public_ids)
            .await,
    )?;
    let public = internal_to_public(teams.deployments, teams.enabled);
    available.retain(|name| !callback_hidden.contains(public.get(name).unwrap_or(name)));
    Ok(available)
}
