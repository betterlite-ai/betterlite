use std::sync::Arc;

use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, header};
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::relay::assemblyai::{assembly_base_url_from_region, assembly_region_from_url};
use secrecy::ExposeSecret as _;

use super::body::{JsonBodyError, request_json_body};
use super::deps::SaasRouteDeps;
use super::forward::{forward_route, header_value, route_params};
use crate::passthrough_route_helpers::streaming::is_streaming_body;
use crate::passthrough_route_helpers::target_url::provider_target_url;
use crate::request_host::RequestHost;
use crate::saml_entrypoints::error::internal_error;

const ASSEMBLY_PROVIDER: &str = "assemblyai";

pub async fn assembly_ai_route(
    State(deps): State<Arc<SaasRouteDeps>>,
    Path(endpoint): Path<String>,
    mut request: Request,
) -> Response {
    let request_url = full_request_url(&request);
    let region = assembly_region_from_url(Some(&request_url));
    let base = assembly_base_url_from_region(region);
    let target = match provider_target_url(base, &endpoint) {
        Ok(target) => target,
        Err(error) => {
            tracing::error!(%error, %base, "the AssemblyAI base could not be joined to the endpoint");
            return internal_error();
        }
    };
    let key = match deps
        .credentials
        .provider_key(ASSEMBLY_PROVIDER, region)
        .await
    {
        Ok(key) => key,
        Err(error) => {
            tracing::error!(%error, "the AssemblyAI pass-through credential lookup failed");
            return internal_error();
        }
    };
    let streaming = match streaming_request(&mut request).await {
        Ok(streaming) => streaming,
        Err(response) => return *response,
    };
    let mut headers = HeaderMap::new();
    if let Some(credential) = key {
        match header_value(&header::AUTHORIZATION, credential.expose_secret()) {
            Ok(value) => headers.insert(header::AUTHORIZATION, value),
            Err(response) => return *response,
        };
    }
    let params = route_params(endpoint, target, headers, None, Some(streaming));
    forward_route(&deps, request, params).await
}

// Starlette's str(request.url), whose host B3647 reads for the region
fn full_request_url(request: &Request) -> String {
    let host = RequestHost::read(request.uri(), request.headers());
    let target = request
        .uri()
        .path_and_query()
        .map_or("/", |parts| parts.as_str());
    if host.authority.is_empty() {
        return target.to_owned();
    }
    format!("{}://{}{target}", host.scheme, host.authority)
}

// assemblyai streams only a POST whose JSON body says stream true; a JSON body that is not an object cannot
async fn streaming_request(request: &mut Request) -> Result<bool, Box<Response>> {
    if request.method().as_str() != "POST" {
        return Ok(false);
    }
    match request_json_body(request).await {
        Ok(body) => Ok(is_streaming_body(&JsonValue::Object(
            body.into_iter().collect(),
        ))),
        Err(JsonBodyError::NotAnObject) => Ok(false),
        Err(JsonBodyError::Response(response)) => Err(response),
    }
}
