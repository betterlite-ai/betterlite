use crate::auth::auth_identity::AuthContext;
use crate::error_body::{ModelError, denial_response};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::management_effects::wrapper::default_management_auth;
use crate::model_query::read_query;
use crate::proxy_logging::state::callbacks::callbacks;
use crate::routing::cooldown_state::listing_health::{HealthStates, RouterHealthCache};
use crate::saml_entrypoints::error::internal_error;
use crate::state::ServerState;
use crate::utility_routes::listing::ListingFilters;
use axum::extract::{Path, RawQuery, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use betterlite_auth::auth_model_lists::access_groups::AccessGroupScope;
use betterlite_auth::auth_model_lists::complete_list::{ListingFlags, ListingRequest};
use betterlite_auth::auth_model_lists::key_models::get_key_models;
use betterlite_auth::auth_model_lists::team_models::get_team_models;
use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, user_api_key_has_admin_view};
use betterlite_config::types::ModelDeployment;
use betterlite_router::model_group_lookups::access_groups::AccessGroupMap;
use betterlite_server_management::model_listing::ModelListingError;
use betterlite_server_management::model_listing::access::{KeyModelFields, model_names};
use betterlite_server_management::model_visibility::healthy::hidden_unhealthy_model_names;
use serde::Serialize;
use std::collections::BTreeSet;
use std::sync::Arc;
mod tests;
// LiteLLM's DEFAULT_MODEL_CREATED_AT_TIME
const MODEL_CREATED_AT: u64 = 1_677_610_602;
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
struct ModelGroup {
    name: String,
    first_model: Option<String>,
}
#[derive(Serialize)]
struct ModelObject<'group> {
    id: &'group str,
    object: &'static str,
    created: u64,
    owned_by: &'group str,
}
#[derive(Serialize)]
struct ModelListBody<'group> {
    data: Vec<ModelObject<'group>>,
    object: &'static str,
}
pub(crate) fn model_routes(deployments: &[ModelDeployment]) -> Router {
    let mut seen = BTreeSet::new();
    let mut groups = Vec::new();
    let mut access = AccessGroupMap::new();
    for deployment in deployments {
        for name in &deployment.model_info.access_groups {
            access
                .entry(name.clone())
                .or_default()
                .push(deployment.model_name.clone());
        }
        if seen.insert(&deployment.model_name) {
            let first_model = deployment.litellm_params.model.clone();
            groups.push(ModelGroup {
                name: deployment.model_name.clone(),
                first_model,
            });
        }
    }
    Router::new()
        .route("/models", get(list_models))
        .route("/v1/models", get(list_models))
        .with_state(Arc::new(access))
        .route(MODEL_INFO_PATH, get(retrieve_model))
        .route("/v1/models/{model_id}", get(retrieve_model))
        .with_state(Arc::<[ModelGroup]>::from(groups))
}

struct Options {
    team_id: Option<String>,
    expand: bool,
    healthy_only: bool,
    flags: ListingFlags,
}

fn options(
    query: Option<&str>,
    headers: &HeaderMap,
    infer_model_from_keys: bool,
) -> Result<Options, ModelError> {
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
    if let Some(scope) = values.get("scope").filter(|scope| *scope != "expand") {
        let detail = format!("scope must be expand, got {scope}");
        return Err(ModelError::Detail(StatusCode::BAD_REQUEST, detail));
    }
    if include_metadata {
        return Err(ModelError::Unsupported("include_metadata".to_owned()));
    }
    if headers.contains_key("anthropic-version") {
        let feature = "the Anthropic model list".to_owned();
        return Err(ModelError::Unsupported(feature));
    }
    Ok(Options {
        team_id: values.get("team_id").cloned(),
        expand: values.contains_key("scope"),
        healthy_only,
        flags: ListingFlags {
            infer_model_from_keys,
            return_wildcard_routes,
            groups: AccessGroupScope { include, only },
        },
    })
}

fn authorized_names(
    state: &ServerState,
    auth: &UserAPIKeyAuth,
    groups: &AccessGroupMap,
    query: &Options,
) -> Result<Vec<String>, ModelListingError> {
    let expanded = query.expand && user_api_key_has_admin_view(auth);
    let fields = if expanded {
        KeyModelFields::default()
    } else {
        KeyModelFields::from_key(auth)?
    };
    let proxy = state.auth_model_lists.service.proxy_model_list();
    let team = model_names(&fields.team_models);
    let key_models = get_key_models(
        &model_names(&fields.models),
        &team,
        proxy,
        groups,
        query.flags.groups,
    );
    let team_models = get_team_models(&team, proxy, groups, query.flags.groups.include);
    let request = ListingRequest {
        key_models: &key_models,
        team_models: &team_models,
        user_model: None,
        team_id: query.team_id.as_deref().or(fields.team_id.as_deref()),
        model_access_groups: groups,
        flags: ListingFlags {
            infer_model_from_keys: !expanded && query.flags.infer_model_from_keys,
            return_wildcard_routes: query.flags.return_wildcard_routes,
            groups: query.flags.groups,
        },
    };
    Ok(state.auth_model_lists.authorized_models(&request)?)
}

async fn list_models(
    State(groups): State<Arc<AccessGroupMap>>,
    Extension(state): Extension<Arc<ServerState>>,
    RawQuery(raw_query): RawQuery,
    request: Request,
) -> Result<Response, ModelError> {
    let (parts, _body) = request.into_parts();
    let infer = state.config.sections.model_info_v1.infer_model_from_keys;
    let query = options(raw_query.as_deref(), &parts.headers, infer)?;
    let source = parts.extensions.get::<UserAPIKeyAuth>().or_else(|| {
        parts
            .extensions
            .get::<AuthContext>()?
            .principal
            .source_key
            .0
            .as_ref()
    });
    // Configured public routes skip the auth stage and have no source key.
    let auth = match default_management_auth(source) {
        Ok(key) => key,
        Err(error) => {
            tracing::error!(%error, "could not read the model listing caller");
            return Ok(internal_error());
        }
    };
    let mut names = authorized_names(&state, &auth, &groups, &query)
        .map_err(|error| ModelError::Detail(error.status(), error.to_string()))?;
    let hidden = hidden_names(&state, query.healthy_only).await;
    names.retain(|name| !hidden.contains(name));
    let entries: Vec<_> = names.into_iter().map(|name| (name.clone(), name)).collect();
    let logging = &state.shared.proxy_logging;
    let active = callbacks(logging).await;
    let filters = ListingFilters::new(
        logging.core.capability_cache.capabilities(&active),
        &state.config.sections.deployment_catalog.model_group_alias,
    );
    match filters.kept_listing_entries(&auth, &entries).await {
        Ok(kept) => Ok(list_response(&kept)),
        Err(ProxyHookError::Proxy(exception)) => Ok(denial_response(&exception)),
        Err(error) => {
            tracing::error!(%error, "model listing callback failed");
            Ok(internal_error())
        }
    }
}

// get_hidden_unhealthy_model_names over the installed router, the llm_router LiteLLM passes
async fn hidden_names(state: &ServerState, healthy_only: bool) -> BTreeSet<String> {
    let installed = state.shared.router.get();
    let health = HealthStates::new(state);
    let reader = health
        .as_ref()
        .zip(installed.as_deref())
        .map(|(states, router)| RouterHealthCache { states, router });
    let settings = state.config.sections.model_visibility;
    let Ok(names) =
        hidden_unhealthy_model_names(Some(healthy_only), settings, reader.as_ref()).await;
    names
}

fn list_response(entries: &[(String, String)]) -> Response {
    // LiteLLM lists every model as owned by openai, whatever its provider
    let data = entries
        .iter()
        .map(|(id, _)| ModelObject {
            id,
            object: "model",
            created: MODEL_CREATED_AT,
            owned_by: "openai",
        })
        .collect();
    Json(ModelListBody {
        data,
        object: "list",
    })
    .into_response()
}

async fn retrieve_model(
    State(groups): State<Arc<[ModelGroup]>>,
    Extension(state): Extension<Arc<ServerState>>,
    Path(model_id): Path<String>,
    RawQuery(raw_query): RawQuery,
) -> Result<Response, ModelError> {
    let (_, [healthy_only]) = read_query(raw_query.as_deref(), ["healthy_only"])?;
    // validate_model_access: a hidden model is gone from the caller's list before the router lookup
    if hidden_names(&state, healthy_only).await.contains(&model_id) {
        let detail = format!("The model `{model_id}` does not exist or is not accessible");
        return Err(ModelError::Detail(StatusCode::NOT_FOUND, detail));
    }
    let Some(group) = groups.iter().find(|group| group.name == model_id) else {
        let detail = format!("model {model_id} is not configured");
        return Err(ModelError::Detail(StatusCode::NOT_FOUND, detail));
    };
    let model = group.first_model.as_deref().unwrap_or_default();
    let Some((provider, _)) = model.split_once('/') else {
        let feature = format!("the model {model} without a provider prefix");
        return Err(ModelError::Unsupported(feature));
    };
    let body = ModelObject {
        id: &group.name,
        object: "model",
        created: MODEL_CREATED_AT,
        owned_by: provider,
    };
    Ok(Json(body).into_response())
}
