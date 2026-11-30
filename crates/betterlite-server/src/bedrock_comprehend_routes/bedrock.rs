use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use betterlite_auth::passthrough::caller_headers::caller_filter::FilterSettings;
use betterlite_auth::passthrough::caller_headers::upstream::bedrock_runtime_headers;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_bedrock::signing::json_post::{JsonPost, sign_aws_json_post};
use betterlite_bedrock::signing::request::AwsSignedRequest;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_context::aws_partition::get_aws_partition;
use betterlite_core::api::request_body::JsonObject;
use betterlite_models::model_registration::JsonObject as EndpointHeaders;
use indexmap::IndexMap;
use secrecy::SecretString;

use crate::bedrock_llm_route::{
    BedrockRouteDeps, BedrockRouteInput, agent_runtime_disabled, bedrock_llm_proxy_route,
    is_agent_runtime_route,
};
use crate::passthrough_route_factory::PassThroughRouteParams;
use crate::passthrough_route_helpers::request_facts::create_request_copy;
use crate::passthrough_route_helpers::target_url::{TargetUrlError, provider_target_url};
use crate::sso_login_entry::response::detail;

use super::BedrockComprehendDeps;
use super::body::{bedrock_failure, request_json_body};
use super::failure::{RouteFailure, failure_response};
use super::headers::{header_map, secret_headers};
use super::ports::{CallerFilterSettings, caller_failure, request_auth};
use super::relay::{relay_to_routes, set_state};

const AGENT_RUNTIME_DISABLED: &str =
    "bedrock-agent-runtime pass-through is disabled on this proxy.";
const AGENT_SERVICE: &str = "bedrock";
const JSON_CONTENT_TYPE: &str = "application/json";

// the /bedrock route over axum: the caller's key, then the route the decorator body runs
pub(super) async fn bedrock_handler<Failure>(
    State(deps): State<Arc<BedrockComprehendDeps<Failure>>>,
    Path(endpoint): Path<String>,
    request: Request,
) -> Result<Response, Failure>
where
    Failure: IntoResponse + Send + 'static,
{
    let auth = match request_auth(&request) {
        Ok(auth) => auth,
        Err(error) => return Ok(caller_failure(&error)),
    };
    let response = Response::new(Body::empty());
    bedrock_proxy_route(&endpoint, request, response, &auth, &deps).await
}

// bedrock_proxy_route: the model path first, then the agent-runtime gate, the target, the body and the relay
pub(super) async fn bedrock_proxy_route<Failure>(
    endpoint: &str,
    mut request: Request,
    response: Response,
    auth: &UserAPIKeyAuth,
    deps: &BedrockComprehendDeps<Failure>,
) -> Result<Response, Failure>
where
    Failure: Send + 'static,
{
    // LiteLLM calls create_request_copy and ignores its result; the copy is not consulted on this route
    drop(create_request_copy(&request));
    let region = agent_region(deps.environment.as_ref());
    if !is_agent_runtime_route(endpoint) {
        return dispatch_llm(endpoint, request, response, auth, deps).await;
    }
    if agent_runtime_disabled(&deps.general_settings) {
        return Ok(detail(StatusCode::FORBIDDEN, AGENT_RUNTIME_DISABLED));
    }
    let target = match agent_target(endpoint, region.as_deref()) {
        Ok(target) => target,
        Err(error) => return Ok(failure_response(&RouteFailure::Target(error))),
    };
    let body = match request_json_body(&mut request).await {
        Ok(body) => body,
        Err(error) => return Ok(bedrock_failure(&error)),
    };
    relay_agent(
        AgentCall {
            endpoint,
            target,
            region,
            body,
            request,
            response,
            auth,
        },
        deps,
    )
    .await
}

// step 2: only AWS_REGION_NAME feeds this route, and an empty value counts as unset
fn agent_region(environment: &dyn EnvironmentLookup) -> Option<String> {
    environment
        .lookup("AWS_REGION_NAME")
        .filter(|value| !value.is_empty())
}

// step 3: B3620's whole model path, with the router and the count-tokens backend it reads
async fn dispatch_llm<Failure>(
    endpoint: &str,
    request: Request,
    response: Response,
    auth: &UserAPIKeyAuth,
    deps: &BedrockComprehendDeps<Failure>,
) -> Result<Response, Failure>
where
    Failure: Send + 'static,
{
    let router = deps.router.as_deref();
    let route_deps = BedrockRouteDeps {
        processor: deps.processor.as_ref(),
        router: deps.router.clone(),
        tokens: deps.tokens.as_ref(),
    };
    let input = BedrockRouteInput {
        endpoint,
        request,
        response,
        auth,
    };
    bedrock_llm_proxy_route(input, router, &route_deps).await
}

// steps 5 and 6: the agent-runtime host, then B3618's join that drops a query or fragment in the endpoint
pub(super) fn agent_target(
    endpoint: &str,
    region: Option<&str>,
) -> Result<AgentTarget, TargetUrlError> {
    let url = provider_target_url(&agent_runtime_base(region), endpoint)?;
    // step 9: a substring test over the whole URL, the scheme and host included
    let streaming = url.contains("stream");
    Ok(AgentTarget { url, streaming })
}

// step 5: a missing region renders as the literal text None in the host, as LiteLLM's f-string does
#[must_use]
pub(super) fn agent_runtime_base(region: Option<&str>) -> String {
    let suffix = get_aws_partition(region).dns_suffix;
    let name = region.unwrap_or("None");
    format!("https://bedrock-agent-runtime.{name}.{suffix}")
}

#[derive(Clone)]
pub(super) struct AgentTarget {
    pub(super) url: String,
    pub(super) streaming: bool,
}

struct AgentCall<'call> {
    endpoint: &'call str,
    target: AgentTarget,
    region: Option<String>,
    body: JsonObject,
    request: Request,
    response: Response,
    auth: &'call UserAPIKeyAuth,
}

// steps 7 to 11: serialize once, sign those bytes, filter the caller's headers, then hand over the state
async fn relay_agent<Failure>(
    call: AgentCall<'_>,
    deps: &BedrockComprehendDeps<Failure>,
) -> Result<Response, Failure>
where
    Failure: Send + 'static,
{
    let AgentCall {
        endpoint,
        target,
        region,
        body,
        mut request,
        response,
        auth,
    } = call;
    let serialized = match serde_json::to_string(&body) {
        Ok(text) => text,
        Err(error) => return Ok(failure_response(&RouteFailure::Serialize(error))),
    };
    let signed = match sign_agent(region.as_deref(), &target.url, &serialized, deps).await {
        Ok(signed) => signed,
        Err(error) => return Ok(failure_response(&error)),
    };
    let headers = match agent_headers(request.headers(), auth, &signed, &deps.filters) {
        Ok(headers) => headers,
        Err(error) => return Ok(failure_response(&error)),
    };
    let params = agent_params(endpoint, &signed.url, headers, target.streaming);
    set_state(&mut request, body, signed.body);
    Ok(relay_to_routes(deps.routes.as_ref(), params, &mut request, response, auth).await)
}

// step 8: B594's credentials with no argument, service bedrock, the region from step 2 and one content type
async fn sign_agent<Failure>(
    region: Option<&str>,
    url: &str,
    body: &str,
    deps: &BedrockComprehendDeps<Failure>,
) -> Result<AwsSignedRequest, RouteFailure> {
    let credentials = deps.credentials.credentials(None).await?;
    let headers = [(
        String::from("Content-Type"),
        String::from(JSON_CONTENT_TYPE),
    )];
    let region_name = region.map(str::to_owned);
    let target_url = url.to_owned();
    let body_text = body.to_owned();
    let now = deps.clock.now();
    let signed = deps
        .signing
        .run(move || {
            sign_aws_json_post(JsonPost {
                service_name: AGENT_SERVICE,
                region: region_name.as_deref(),
                url: &target_url,
                body: &body_text,
                headers: &headers,
                credentials: &credentials,
                now,
            })
        })
        .await??;
    Ok(signed)
}

// step 10: B3603's filter over the caller's headers, with the signed headers winning
fn agent_headers(
    headers: &HeaderMap,
    auth: &UserAPIKeyAuth,
    signed: &AwsSignedRequest,
    filters: &CallerFilterSettings,
) -> Result<HeaderMap, RouteFailure> {
    let endpoint_headers: Vec<&EndpointHeaders> = filters.endpoint_headers.iter().collect();
    let settings = FilterSettings {
        master_key: filters.master_key.as_ref(),
        auth_mode: filters.auth_mode,
        custom_auth_configured: filters.custom_auth_configured,
        litellm_key_header_name: filters.litellm_key_header_name.as_deref(),
        endpoint_headers: &endpoint_headers,
    };
    let signed_headers: IndexMap<String, SecretString> = secret_headers(&signed.headers);
    let forwarded = bedrock_runtime_headers(headers, auth, &signed_headers, &settings);
    Ok(header_map(&forwarded)?)
}

// step 11: the original endpoint string, the signed URL and the streaming flag, nothing else
fn agent_params(
    endpoint: &str,
    target: &str,
    headers: HeaderMap,
    streaming: bool,
) -> PassThroughRouteParams {
    PassThroughRouteParams {
        endpoint: endpoint.to_owned(),
        target: target.to_owned(),
        custom_headers: headers,
        forward_headers: None,
        merge_query_params: None,
        include_subpath: None,
        cost_per_request: None,
        custom_llm_provider: None,
        is_streaming_request: Some(streaming),
        query_params: None,
        default_query_params: None,
        guardrails: None,
        config_file_path: None,
        timeout: None,
    }
}
