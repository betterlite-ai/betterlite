use axum::extract::Request;
use betterlite_auth::passthrough::caller_headers::credential_value::get_litellm_virtual_key;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::vector_store_access::store::ManagedVectorStore;
use betterlite_http::user_url::httpx_url::HttpxUrl;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_vertex::endpoint_target::passthrough::{
    get_vertex_location_from_url, get_vertex_model_id_from_url, get_vertex_project_id_from_url,
};
use percent_encoding::percent_decode_str;
use tracing::{debug, warn};

use super::super::deps::VertexRouteDeps;
use super::super::error::VertexRouteError;
use crate::passthrough_route_factory::state::{PassThroughState, set_passthrough_state};
use crate::vertex_passthrough_auth::override_params::{RouterCredentials, override_vertex_params};
use crate::vertex_passthrough_auth::router_model::{
    ResolvedVertexModel, VertexModelRequest, resolve_vertex_router_model,
};

// the endpoint texts the later steps share, rebound by the router model resolution
pub(crate) struct RequestRoute {
    pub(crate) encoded_endpoint: String,
    pub(crate) endpoint: String,
    pub(crate) project: Option<String>,
    pub(crate) location: Option<String>,
}

// steps 1 to 5: the path, the key check, the store grant, the vector store overrides and the router model
pub(crate) async fn prepare_route(
    deps: &VertexRouteDeps,
    endpoint: &str,
    request: &mut Request,
    store: Option<&ManagedVectorStore>,
) -> Result<(RequestRoute, Option<RouterCredentials>, UserAPIKeyAuth), VertexRouteError> {
    let path = encoded_endpoint(endpoint)?;
    debug!(endpoint, "requested endpoint");
    let user_api_key = authenticate(deps, request).await?;
    assert_store_access(deps, store, &user_api_key).await?;
    let router = store.map(router_params);
    let (project, location) = override_vertex_params(
        router.as_ref(),
        get_vertex_project_id_from_url(endpoint).map(str::to_owned),
        get_vertex_location_from_url(endpoint).map(str::to_owned),
    );
    let mut route = RequestRoute {
        encoded_endpoint: path,
        endpoint: endpoint.to_owned(),
        project,
        location,
    };
    apply_router_model(deps, request, &mut route);
    Ok((route, router, user_api_key))
}

// httpx.URL(endpoint).path: the query and fragment dropped, the path decoded, and an empty one read as "/"
pub(crate) fn encoded_endpoint(endpoint: &str) -> Result<String, VertexRouteError> {
    let url = HttpxUrl::parse(endpoint).map_err(VertexRouteError::Endpoint)?;
    if url.path.is_empty() {
        return Ok("/".to_owned());
    }
    Ok(percent_decode_str(&url.path)
        .decode_utf8_lossy()
        .into_owned())
}

async fn authenticate(
    deps: &VertexRouteDeps,
    request: &mut Request,
) -> Result<UserAPIKeyAuth, VertexRouteError> {
    let api_key = get_litellm_virtual_key(request.headers());
    deps.key_auth
        .authenticate(&api_key, request)
        .await
        .map_err(|error| VertexRouteError::Auth(Box::new(error)))
}

async fn assert_store_access(
    deps: &VertexRouteDeps,
    store: Option<&ManagedVectorStore>,
    auth: &UserAPIKeyAuth,
) -> Result<(), VertexRouteError> {
    let Some(found) = store else {
        return Ok(());
    };
    deps.store_access
        .assert_access(found, auth)
        .await
        .map_err(VertexRouteError::Store)
}

// the one LiteLLM_ManagedVectorStore field the param override and the auth preparation read
fn router_params(store: &ManagedVectorStore) -> RouterCredentials {
    let params = store
        .0
        .litellm_params
        .as_ref()
        .and_then(|value| serde_json::from_value::<JsonObject>(value.clone()).ok());
    RouterCredentials {
        litellm_params: params,
    }
}

// _resolve_vertex_model_from_router, applied to the route the later steps read
fn apply_router_model(deps: &VertexRouteDeps, request: &mut Request, route: &mut RequestRoute) {
    let Some(model_id) = get_vertex_model_id_from_url(&route.endpoint).map(str::to_owned) else {
        return;
    };
    let Some(lookup) = deps.deployment_lookup.as_deref() else {
        return;
    };
    let snapshot = deps.resolution.model_cost.load();
    let resolved = resolve_vertex_router_model(
        VertexModelRequest {
            model_id: &model_id,
            encoded_endpoint: route.encoded_endpoint.clone(),
            endpoint: route.endpoint.clone(),
            project: route.project.clone(),
            location: route.location.clone(),
        },
        Some(lookup),
        &deps.resolution.context(&snapshot),
    );
    store_model_info(request, resolved.deployment_model_info.as_ref());
    let ResolvedVertexModel {
        encoded_endpoint,
        endpoint,
        project,
        location,
        ..
    } = resolved;
    route.encoded_endpoint = encoded_endpoint;
    route.endpoint = endpoint;
    route.project = project;
    route.location = location;
}

// if deployment_model_info: an empty map is falsy, so nothing is stored for it
fn store_model_info(request: &mut Request, info: Option<&JsonObject>) {
    let Some(stored) = info.filter(|candidate| !candidate.is_empty()) else {
        return;
    };
    match serde_json::to_value(stored).and_then(serde_json::from_value::<JsonMap>) {
        Ok(model_info) => set_passthrough_state(
            request.extensions_mut(),
            PassThroughState {
                custom_body: None,
                raw_body: None,
                deployment_model_info: Some(model_info),
            },
        ),
        Err(error) => warn!(%error, "the deployment model info could not be stored"),
    }
}
