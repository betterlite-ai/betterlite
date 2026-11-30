use axum::extract::Request;
use axum::http::HeaderMap;
use axum::http::header::{HeaderName, HeaderValue};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_vertex::endpoint_target::passthrough::construct_target_url;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use tracing::debug;

use super::super::base::{VertexBaseKind, base_target_url};
use super::super::deps::{VertexRelayCall, VertexRouteDeps};
use super::super::error::VertexRouteError;
use super::prepare::RequestRoute;
use super::relay_result;
use crate::passthrough_route_helpers::streaming::request_is_streaming;
use crate::vertex_passthrough_auth::auth::VertexAuthPrep;
use crate::vertex_passthrough_auth::headers::vertex_upstream_headers;

pub(crate) struct UpstreamCall<'call> {
    pub(crate) route: RequestRoute,
    pub(crate) prep: VertexAuthPrep,
    pub(crate) request: &'call mut Request,
    pub(crate) response: Response,
}

// steps 8 to 12: the base host, the target URL, streaming, the upstream headers and the relay
pub(crate) async fn send_upstream(
    deps: &VertexRouteDeps,
    kind: VertexBaseKind,
    call: UpstreamCall<'_>,
    auth: &UserAPIKeyAuth,
) -> Result<Response, VertexRouteError> {
    let UpstreamCall {
        route,
        prep,
        request,
        response,
    } = call;
    let base = base_target_url(kind, prep.location.as_deref())?;
    debug!(request_route = %route.encoded_endpoint, "request_route");
    let target = target_url(
        &base,
        &route.encoded_endpoint,
        prep.project.as_deref(),
        prep.location.as_deref(),
    )?;
    debug!(%target, "updated url");
    let (upstream_target, is_streaming) = streaming_target(target, request).await?;
    let custom_headers = upstream_headers(&route.endpoint, &prep.headers)?;
    let relay_call = VertexRelayCall {
        endpoint: &route.endpoint,
        target: &upstream_target,
        custom_headers,
        is_streaming,
        request,
        response,
        auth,
    };
    let result = deps.relay.relay(relay_call).await;
    relay_result(
        result,
        prep.headers_passed_through,
        prep.project.as_deref(),
        prep.location.as_deref(),
    )
}

// construct_target_url(base, "/" + encoded_endpoint, project, location)
fn target_url(
    base: &str,
    encoded_endpoint: &str,
    project: Option<&str>,
    location: Option<&str>,
) -> Result<String, VertexRouteError> {
    let route = if encoded_endpoint.starts_with('/') {
        encoded_endpoint.to_owned()
    } else {
        format!("/{encoded_endpoint}")
    };
    construct_target_url(base, &route, project, location).map_err(VertexRouteError::Target)
}

// :rawPredict and :streamRawPredict read the body; every other route reads the target text
async fn streaming_target(
    target: String,
    request: &mut Request,
) -> Result<(String, bool), VertexRouteError> {
    let body_decides = target.contains(":rawPredict") || target.contains(":streamRawPredict");
    let streaming = if body_decides {
        request_is_streaming(request)
            .await
            .map_err(VertexRouteError::Body)?
    } else {
        target.contains("stream")
    };
    if streaming {
        return Ok((format!("{target}?alt=sse"), true));
    }
    Ok((target, false))
}

fn upstream_headers(
    endpoint: &str,
    headers: &IndexMap<String, SecretString>,
) -> Result<HeaderMap, VertexRouteError> {
    let upstream = vertex_upstream_headers(endpoint, headers);
    let mut map = HeaderMap::with_capacity(upstream.len());
    for (name, value) in &upstream {
        let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|source| {
            VertexRouteError::HeaderName {
                name: name.clone(),
                source,
            }
        })?;
        let header_value =
            HeaderValue::from_bytes(value.expose_secret().as_bytes()).map_err(|source| {
                VertexRouteError::HeaderValue {
                    name: name.clone(),
                    source,
                }
            })?;
        map.append(header_name, header_value);
    }
    Ok(map)
}
