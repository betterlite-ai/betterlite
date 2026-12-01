use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_bedrock::signing::json_post::{JsonPost, sign_aws_json_post};
use betterlite_bedrock::signing::request::AwsSignedRequest;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_context::aws_partition::get_aws_partition;
use betterlite_core::api::request_body::JsonObject;
use betterlite_core::relay::comprehend_medical::supported_operations;

use crate::passthrough_route_factory::PassThroughRouteParams;
use crate::sso_login_entry::response::detail;

use super::BedrockComprehendDeps;
use super::body::request_json_body;
use super::failure::{RouteFailure, failure_response};
use super::headers::{header_map, secret_headers};
use super::ports::{caller_failure, request_auth};
use super::relay::{relay_to_routes, set_state};

pub(super) const COMPREHEND_TARGET_PREFIX: &str = "ComprehendMedical_20181030";

const COMPREHEND_SERVICE: &str = "comprehendmedical";
const CONTENT_TYPE_JSON11: &str = "application/x-amz-json-1.1";
const TARGET_HEADER: &str = "X-Amz-Target";
const MISSING_REGION: &str = "AWS region not found. Set AWS_REGION_NAME in the proxy environment.";
const STREAM_MEMBER: &str = "'stream' is not a Comprehend Medical request member";
const SDK_TARGET: &str =
    "Expected an X-Amz-Target header of the form ComprehendMedical_20181030.<Operation>";

// Both Comprehend paths: the caller's key, then the path operation or the SDK header route
pub(super) async fn comprehend_handler<Failure>(
    State(deps): State<Arc<BedrockComprehendDeps<Failure>>>,
    operation_path: Option<Path<String>>,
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
    if let Some(Path(operation)) = operation_path {
        return comprehend_medical_route(&operation, request, response, &auth, &deps).await;
    }
    comprehend_sdk_route(request, response, &auth, &deps).await
}

// comprehend_medical_route: the operation, the region, the body read, the shape and the stream key, in that order
pub(super) async fn comprehend_medical_route<Failure>(
    operation: &str,
    mut request: Request,
    response: Response,
    auth: &UserAPIKeyAuth,
    deps: &BedrockComprehendDeps<Failure>,
) -> Result<Response, Failure>
where
    Failure: Send + 'static,
{
    if !supported_operations().any(|name| name == operation) {
        return Ok(detail(
            StatusCode::BAD_REQUEST,
            &unsupported_detail(operation),
        ));
    }
    let Some(region) = aws_passthrough_region(deps.environment.as_ref()) else {
        return Ok(detail(StatusCode::BAD_REQUEST, MISSING_REGION));
    };
    let body = match request_json_body(&mut request).await {
        Ok(body) => body,
        Err(error) => {
            return Ok(detail(StatusCode::BAD_REQUEST, &error.comprehend_detail()));
        }
    };
    // only the key's presence counts, so a false or null stream member is rejected just the same
    if body.contains_key("stream") {
        return Ok(detail(StatusCode::BAD_REQUEST, STREAM_MEMBER));
    }
    relay_comprehend(
        ComprehendCall {
            operation,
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

// _resolve_aws_passthrough_region: the first non-empty of three names, in LiteLLM's order
#[must_use]
pub(super) fn aws_passthrough_region(environment: &dyn EnvironmentLookup) -> Option<String> {
    ["AWS_REGION_NAME", "AWS_REGION", "AWS_DEFAULT_REGION"]
        .into_iter()
        .filter_map(|name| environment.lookup(name))
        .find(|value| !value.is_empty())
}

// step 6: service comprehendmedical, the target header, the region and the JSON 1.1 content type
async fn relay_comprehend<Failure>(
    call: ComprehendCall<'_>,
    deps: &BedrockComprehendDeps<Failure>,
) -> Result<Response, Failure>
where
    Failure: Send + 'static,
{
    let ComprehendCall {
        operation,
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
    let signed = match sign_comprehend(operation, &region, &serialized, deps).await {
        Ok(signed) => signed,
        Err(error) => return Ok(failure_response(&error)),
    };
    // step 7: no caller header survives; only the signed set goes upstream, x-amz-target included
    let headers = match header_map(&secret_headers(&signed.headers)) {
        Ok(headers) => headers,
        Err(error) => return Ok(failure_response(&RouteFailure::Headers(error))),
    };
    let params = comprehend_params(operation, &signed.url, headers);
    set_state(&mut request, body, signed.body);
    Ok(relay_to_routes(deps.routes.as_ref(), params, &mut request, response, auth).await)
}

struct ComprehendCall<'call> {
    operation: &'call str,
    region: String,
    body: JsonObject,
    request: Request,
    response: Response,
    auth: &'call UserAPIKeyAuth,
}

async fn sign_comprehend<Failure>(
    operation: &str,
    region: &str,
    body: &str,
    deps: &BedrockComprehendDeps<Failure>,
) -> Result<AwsSignedRequest, RouteFailure> {
    let credentials = deps.credentials.credentials(Some(region)).await?;
    let headers = [
        (
            String::from("Content-Type"),
            String::from(CONTENT_TYPE_JSON11),
        ),
        (
            String::from(TARGET_HEADER),
            format!("{COMPREHEND_TARGET_PREFIX}.{operation}"),
        ),
    ];
    let target_url = comprehend_target(region);
    let region_name = region.to_owned();
    let body_text = body.to_owned();
    let now = deps.clock.now();
    let signed = deps
        .signing
        .run(move || {
            sign_aws_json_post(JsonPost {
                service_name: COMPREHEND_SERVICE,
                region: Some(&region_name),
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

fn comprehend_target(region: &str) -> String {
    let suffix = get_aws_partition(Some(region)).dns_suffix;
    format!("https://comprehendmedical.{region}.{suffix}/")
}

// step 7: the operation, the signed URL, the signed headers and the provider name; not streaming
fn comprehend_params(operation: &str, target: &str, headers: HeaderMap) -> PassThroughRouteParams {
    PassThroughRouteParams {
        endpoint: operation.to_owned(),
        target: target.to_owned(),
        custom_headers: headers,
        forward_headers: None,
        merge_query_params: None,
        include_subpath: None,
        cost_per_request: None,
        custom_llm_provider: Some(String::from(COMPREHEND_SERVICE)),
        is_streaming_request: Some(false),
        query_params: None,
        default_query_params: None,
        guardrails: None,
        config_file_path: None,
        timeout: None,
    }
}

// comprehend_medical_sdk_proxy_route: the target header, then the operation route with what follows its first dot
pub(super) async fn comprehend_sdk_route<Failure>(
    request: Request,
    response: Response,
    auth: &UserAPIKeyAuth,
    deps: &BedrockComprehendDeps<Failure>,
) -> Result<Response, Failure>
where
    Failure: Send + 'static,
{
    let target = sdk_target(request.headers());
    let Some(operation) = sdk_operation(&target) else {
        return Ok(detail(StatusCode::BAD_REQUEST, SDK_TARGET));
    };
    comprehend_medical_route(operation, request, response, auth, deps).await
}

fn sdk_target(headers: &HeaderMap) -> String {
    headers
        .get("x-amz-target")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
        .unwrap_or_default()
}

fn sdk_operation(target: &str) -> Option<&str> {
    let (prefix, operation) = target.split_once('.')?;
    (prefix == COMPREHEND_TARGET_PREFIX && !operation.is_empty()).then_some(operation)
}

fn unsupported_detail(operation: &str) -> String {
    let mut names: Vec<&str> = supported_operations().collect();
    names.sort_unstable();
    format!(
        "Unsupported Comprehend Medical operation: {operation}. Supported operations: {}",
        names.join(", ")
    )
}
