mod caller;
pub(crate) mod live;
mod tests;

use std::collections::BTreeSet;
use std::sync::Arc;

use axum::extract::{Path, RawQuery, Request};
use axum::http::{StatusCode, request::Parts};
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use betterlite_auth::auth_model_lists::access_groups::AccessGroupScope;
use betterlite_auth::auth_model_lists::complete_list::ListingFlags;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::types::ModelDeployment;
use betterlite_server_management::model_listing::access::ListingRouter;
use betterlite_server_management::model_listing::available::AvailableModelsRequest;
use betterlite_server_management::model_listing::listing_view::{
    Candidates, View, ViewError, rows,
};
use betterlite_server_management::model_visibility::healthy::hidden_unhealthy_model_names;

use self::caller::Caller;
use self::live::{Live, Sources};
use crate::error_body::{ModelError, denial_response};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::post_call_hooks::listing::hidden_by_listing_callbacks;
use crate::model_query::read_query;
use crate::proxy_logging::state::callbacks::callbacks;
use crate::saml_entrypoints::error::internal_error;
use crate::state::ServerState;

// The Google GenAI routes share the unversioned template because axum merges only identical paths.
pub(crate) const MODEL_INFO_PATH: &str = "/models/{model_id}";
const LIST_FLAGS: [&str; 5] = [
    "return_wildcard_routes",
    "include_model_access_groups",
    "only_model_access_groups",
    "include_metadata",
    "healthy_only",
];

pub(crate) fn model_routes(_deployments: &[ModelDeployment]) -> Router {
    Router::new()
        .route("/models", get(list_models))
        .route("/v1/models", get(list_models))
        .route(MODEL_INFO_PATH, get(retrieve_model))
        .route("/v1/models/{model_id}", get(retrieve_model))
}

struct Options {
    model_id: Option<String>,
    team_id: Option<String>,
    expand: bool,
    flags: ListingFlags,
    include_metadata: bool,
    fallback_type: Option<String>,
    healthy_only: Option<bool>,
}

pub(crate) struct Grants<'request> {
    pub(crate) state: &'request Arc<ServerState>,
    pub(crate) auth: &'request UserAPIKeyAuth,
    pub(crate) router: Option<&'request dyn ListingRouter>,
    pub(crate) expanded: bool,
    pub(crate) request: AvailableModelsRequest<'request>,
}

async fn list_models(
    Extension(state): Extension<Arc<ServerState>>,
    RawQuery(raw): RawQuery,
    request: Request,
) -> Result<Response, ModelError> {
    let (
        mut values,
        [
            return_wildcard_routes,
            include,
            only,
            include_metadata,
            healthy_only,
        ],
    ) = read_query(raw.as_deref(), LIST_FLAGS)?;
    if let Some(scope) = values.get("scope").filter(|scope| *scope != "expand") {
        let detail = format!("scope must be expand, got {scope}");
        return Err(ModelError::Detail(StatusCode::BAD_REQUEST, detail));
    }
    let query = Options {
        model_id: None,
        team_id: values.remove("team_id"),
        expand: values.contains_key("scope"),
        flags: ListingFlags {
            infer_model_from_keys: state.config.sections.model_info_v1.infer_model_from_keys,
            return_wildcard_routes,
            groups: AccessGroupScope { include, only },
        },
        include_metadata,
        fallback_type: values.remove("fallback_type"),
        healthy_only: values.contains_key("healthy_only").then_some(healthy_only),
    };
    answer(&state, &query, request.into_parts().0).await
}

async fn retrieve_model(
    Extension(state): Extension<Arc<ServerState>>,
    Path(model_id): Path<String>,
    RawQuery(raw): RawQuery,
    request: Request,
) -> Result<Response, ModelError> {
    let (mut values, [healthy_only]) = read_query(raw.as_deref(), ["healthy_only"])?;
    let query = Options {
        model_id: Some(model_id),
        team_id: values.remove("team_id"),
        expand: false,
        flags: ListingFlags {
            infer_model_from_keys: state.config.sections.model_info_v1.infer_model_from_keys,
            return_wildcard_routes: false,
            groups: AccessGroupScope::default(),
        },
        include_metadata: false,
        fallback_type: None,
        healthy_only: values.contains_key("healthy_only").then_some(healthy_only),
    };
    answer(&state, &query, request.into_parts().0).await
}

async fn answer(
    state: &Arc<ServerState>,
    query: &Options,
    parts: Parts,
) -> Result<Response, ModelError> {
    let caller = Caller::read(state, &parts, query).await.map_err(failure)?;
    let live = Live::current(state);
    let visibility = state.config.sections.model_visibility;
    let sources = Sources {
        state,
        live: live.as_ref(),
    };
    let view = View {
        auth: &caller.auth,
        team_id: caller.team_id.as_deref(),
        aliases: &caller.aliases,
        deployments: live
            .as_ref()
            .map_or(&[], |installed| installed.snapshot.models.as_slice()),
        public_names: visibility.use_team_public_model_name,
    };
    let mut candidates = prepare(state, query, &caller, &sources, &view)
        .await
        .map_err(failure)?;
    let hidden = match callback_hidden(state, &caller.auth, &candidates.response_ids()).await {
        Ok(hidden) => hidden,
        Err(ProxyHookError::Proxy(exception)) => return Ok(denial_response(&exception)),
        Err(error) => {
            tracing::error!(%error, "model listing callback failed");
            return Ok(internal_error());
        }
    };
    candidates.apply_callbacks(
        hidden,
        live.as_ref().map(|installed| &installed.router.aliases),
    );
    if let Some(id) = &query.model_id {
        return retrieve(id, &sources, &view, &candidates);
    }
    listing(query, &sources, &caller, candidates).map_err(failure)
}

async fn prepare(
    state: &Arc<ServerState>,
    query: &Options,
    caller: &Caller,
    sources: &Sources<'_>,
    view: &View<'_>,
) -> Result<Candidates, ViewError> {
    let grants = Grants {
        state,
        auth: &caller.auth,
        router: sources.live.map(|live| -> &dyn ListingRouter { live }),
        expanded: caller.expanded,
        request: AvailableModelsRequest {
            user_model: state.shared.cli.user_model.as_deref(),
            team_id: query.team_id.as_deref(),
            flags: query.flags,
        },
    };
    let names = grants.names().await?;
    let Ok(unhealthy) = hidden_unhealthy_model_names(
        query.healthy_only,
        state.config.sections.model_visibility,
        sources.live.map(|_| sources),
    )
    .await;
    let lookup = sources.lookup();
    Ok(view.candidates(names, lookup.as_ref(), unhealthy, query.model_id.is_some())?)
}

async fn callback_hidden(
    state: &ServerState,
    auth: &UserAPIKeyAuth,
    ids: &[String],
) -> Result<BTreeSet<String>, ProxyHookError> {
    let logging = &state.shared.proxy_logging;
    let active = callbacks(logging).await;
    let capabilities = logging.core.capability_cache.capabilities(&active);
    hidden_by_listing_callbacks(auth, ids, &capabilities).await
}

fn listing(
    query: &Options,
    sources: &Sources<'_>,
    caller: &Caller,
    candidates: Candidates,
) -> Result<Response, ViewError> {
    let aliases = (!caller.expanded).then_some(&caller.aliases);
    let entries = candidates.listing(aliases);
    let info = sources.info();
    let body = rows::list(
        &entries,
        &info,
        query.include_metadata,
        query.fallback_type.as_deref(),
    )?;
    let global = &sources.state.config.sections.pre_call.model_alias_map;
    let Some(client) = caller.client(sources.live, global) else {
        return Ok(Json(body).into_response());
    };
    let lookup = sources.lookup();
    let anthropic = body.anthropic(&entries, &client, &info, lookup.as_ref())?;
    Ok(Json(anthropic).into_response())
}

fn retrieve(
    id: &str,
    sources: &Sources<'_>,
    view: &View<'_>,
    candidates: &Candidates,
) -> Result<Response, ModelError> {
    let lookup = sources.lookup();
    let resolved = view
        .resolve(id, candidates, lookup.as_ref())
        .map_err(failure)?;
    let Some((live, catalog)) = sources.live.zip(lookup) else {
        return Err(ModelError::Detail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Router not initialized".to_owned(),
        ));
    };
    let resolution = live.router.lookup.resolution();
    let row = rows::retrieve(resolved, &catalog, &resolution, &sources.info()).map_err(failure)?;
    let Some(body) = row else {
        let detail = format!("Model '{id}' not found in router configuration");
        return Err(ModelError::Detail(StatusCode::NOT_FOUND, detail));
    };
    Ok(Json(body).into_response())
}

fn failure(error: ViewError) -> ModelError {
    match error {
        ViewError::Listing(issue) => ModelError::Detail(issue.status(), issue.to_string()),
        ViewError::Provider(issue) => {
            ModelError::Detail(StatusCode::BAD_REQUEST, issue.to_string())
        }
        ViewError::Timestamp(_) | ViewError::Lookup(_) | ViewError::Auth(_) => {
            tracing::error!(%error, "could not read model listing");
            ModelError::Detail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Model listing failed".to_owned(),
            )
        }
    }
}
