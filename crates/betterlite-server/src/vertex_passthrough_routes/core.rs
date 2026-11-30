use std::sync::Arc;

use axum::extract::Request;
use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_auth::passthrough::caller_headers::caller_filter::FilterSettings;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::vector_store_access::store::ManagedVectorStore;
use betterlite_models::model_registration::JsonObject;

use self::prepare::{RequestRoute, prepare_route};
use self::upstream::{UpstreamCall, send_upstream};
use super::base::VertexBaseKind;
use super::deps::{RelayError, VertexRouteDeps};
use super::error::VertexRouteError;
use crate::vertex_passthrough_auth::auth::{
    VertexAuthDeps, VertexAuthInput, VertexAuthPrep, prepare_vertex_auth_headers,
};
use crate::vertex_passthrough_auth::override_params::RouterCredentials;

pub(crate) mod prepare;
pub(crate) mod upstream;

pub(crate) struct VertexCoreCall<'call> {
    pub kind: VertexBaseKind,
    pub endpoint: &'call str,
    pub request: &'call mut Request,
    pub response: Response,
    pub router_credentials: Option<ManagedVectorStore>,
}

pub(crate) async fn vertex_proxy_core(
    deps: &VertexRouteDeps,
    call: VertexCoreCall<'_>,
) -> Result<Response, VertexRouteError> {
    let VertexCoreCall {
        kind,
        endpoint,
        request,
        response,
        router_credentials,
    } = call;
    let (route, router, user_api_key) =
        prepare_route(deps, endpoint, request, router_credentials.as_ref()).await?;
    let prep = authorize(
        deps,
        request.headers(),
        &route,
        router.as_ref(),
        &user_api_key,
    )
    .await?;
    send_upstream(
        deps,
        kind,
        UpstreamCall {
            route,
            prep,
            request,
            response,
        },
        &user_api_key,
    )
    .await
}

// steps 6 and 7: the credentials lookup on the final project and location, then the upstream headers
async fn authorize(
    deps: &VertexRouteDeps,
    headers: &HeaderMap,
    route: &RequestRoute,
    router: Option<&RouterCredentials>,
    user_api_key: &UserAPIKeyAuth,
) -> Result<VertexAuthPrep, VertexRouteError> {
    let credentials = deps
        .credentials
        .credentials(route.project.as_deref(), route.location.as_deref())
        .await;
    prepare_auth(
        deps,
        VertexAuthInput {
            request: headers,
            vertex_credentials: credentials,
            router_credentials: router,
            project: route.project.clone(),
            location: route.location.clone(),
            user_api_key,
        },
    )
    .await
}

async fn prepare_auth(
    deps: &VertexRouteDeps,
    input: VertexAuthInput<'_>,
) -> Result<VertexAuthPrep, VertexRouteError> {
    let endpoint_headers: Vec<&JsonObject> = deps.auth.endpoint_headers.iter().collect();
    let filters = FilterSettings {
        master_key: deps.auth.master_key.as_ref(),
        auth_mode: deps.auth.auth_mode,
        custom_auth_configured: deps.auth.custom_auth_configured,
        litellm_key_header_name: deps.auth.litellm_key_header_name.as_deref(),
        endpoint_headers: &endpoint_headers,
    };
    let auth_deps = VertexAuthDeps {
        clock: Arc::clone(&deps.auth.clock),
        executor: Arc::clone(&deps.auth.executor),
        tasks: deps.auth.tasks.clone(),
        filters,
    };
    prepare_vertex_auth_headers(input, &auth_deps)
        .await
        .map_err(VertexRouteError::AuthHeaders)
}

// the ProxyException rewrite: only the passed-through-headers case changes the message
pub(crate) fn relay_result(
    result: Result<Response, RelayError>,
    headers_passed_through: bool,
    project: Option<&str>,
    location: Option<&str>,
) -> Result<Response, VertexRouteError> {
    match result {
        Ok(response) => Ok(response),
        Err(RelayError::Proxy(mut exception)) => {
            if headers_passed_through {
                exception.message = passed_through_message(project, location, &exception.message);
            }
            Err(VertexRouteError::Relay(Box::new(RelayError::Proxy(
                exception,
            ))))
        }
        Err(error @ RelayError::Other(_)) => Err(VertexRouteError::Relay(Box::new(error))),
    }
}

// Python's f-string prints None for a missing value and the text as it stands otherwise
fn passed_through_message(project: Option<&str>, location: Option<&str>, message: &str) -> String {
    format!(
        "No credentials found on proxy for project_name={} + location={}, check `/model/info` for \
         allowed project + region combinations with `use_in_pass_through: true`. Headers were \
         passed through directly but request failed with error: {message}",
        project.unwrap_or("None"),
        location.unwrap_or("None"),
    )
}
