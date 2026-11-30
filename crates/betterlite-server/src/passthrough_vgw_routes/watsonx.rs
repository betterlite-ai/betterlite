use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_core::api::request_body::RequestBodyError;
use betterlite_core::api::responses_input_content::is_truthy;
use betterlite_http::proxy::ProxiedClient;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_openai::passthrough::transformation::BasePassthroughConfig as _;
use betterlite_openai::passthrough::transformation::types::{
    PassthroughTarget, PassthroughUrlRequest,
};
use betterlite_openai::watsonx_auth::WatsonxAuth;
use betterlite_openai::watsonx_auth::types::{DEFAULT_API_VERSION, WatsonxParams};
use betterlite_openai::watsonx_passthrough::WatsonxPassthroughConfig;
use indexmap::IndexMap;

use super::VgwRouteDeps;
use super::body::{form_body_object, request_data, request_form_body};
use super::request::{RouteFailure, auth_key, body_read_failure, content_type, exception_response};
use crate::mcp::oauth_routes::wire::query_parameters;
use crate::passthrough_route_factory::{EndpointCall, PassThroughRouteParams};
use crate::passthrough_route_helpers::body::BodyReadError;

pub(super) async fn watsonx_proxy_route<P>(
    State(deps): State<VgwRouteDeps<P>>,
    path: Option<Path<String>>,
    mut request: Request,
) -> Response
where
    P: Send + Sync + 'static,
{
    let endpoint = path.map_or_else(String::new, |Path(value)| value);
    let key = match auth_key(&request) {
        Ok(key) => key,
        Err(failure) => return failure.into_response(),
    };
    let (target, custom_headers) = match provider_setup(deps.watsonx.as_ref(), &endpoint).await {
        Ok(setup) => setup,
        Err(failure) => return failure.into_response(),
    };
    let streaming = match stream_flag(&mut request).await {
        Ok(streaming) => streaming,
        Err(error) => return body_read_failure(error),
    };
    let query = watsonx_query(request.uri().query());
    let params = route_params(endpoint, target, custom_headers, streaming, query);
    match deps
        .routes
        .call_route(
            params,
            EndpointCall {
                request: &mut request,
                response: Response::new(Body::empty()),
                auth: &key,
                subpath: None,
            },
        )
        .await
    {
        Ok(response) => response,
        Err(exception) => exception_response(&exception),
    }
}

// get_complete_url then validate_environment: the URL never carries the version, and no key is passed in
async fn provider_setup(
    watsonx: &WatsonxAuth<ProxiedClient>,
    endpoint: &str,
) -> Result<(String, HeaderMap), RouteFailure> {
    let litellm_params = JsonMap::new();
    let url_request = PassthroughUrlRequest {
        api_base: None,
        api_key: None,
        target: PassthroughTarget {
            model: "",
            custom_llm_provider: "watsonx",
            endpoint,
        },
        request_query_params: None,
        litellm_params: &litellm_params,
    };
    let config = WatsonxPassthroughConfig {
        environment: &watsonx.environment,
    };
    let target = match config.get_complete_url(&url_request) {
        Ok((url, _base)) => url.to_string(),
        Err(error) => {
            return Err(RouteFailure::Detail {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: error.to_string(),
            });
        }
    };
    let mut optional_params = WatsonxParams::new();
    match watsonx
        .validate_environment(HeaderMap::new(), &mut optional_params, None)
        .await
    {
        Ok(custom_headers) => Ok((target, custom_headers)),
        Err(error) => Err(RouteFailure::Detail {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: error.to_string(),
        }),
    }
}

// only a POST is read; a multipart body is a form, everything else is the cached JSON map, and a non-object is not streaming
async fn stream_flag(request: &mut Request) -> Result<bool, BodyReadError> {
    if request.method().as_str() != "POST" {
        return Ok(false);
    }
    let content = content_type(request);
    if content.contains("multipart/form-data") {
        let fields = request_form_body(request).await?;
        return Ok(is_truthy(form_body_object(&fields).get("stream")));
    }
    let data = match request_data(request).await {
        Ok(data) => data,
        Err(BodyReadError::Json(RequestBodyError::NotAnObject)) => return Ok(false),
        Err(error) => return Err(error),
    };
    Ok(is_truthy(data.get("stream")))
}

fn watsonx_query(query: Option<&str>) -> IndexMap<String, String> {
    let mut params = query_parameters(query);
    if !params.contains_key("version") {
        params.insert("version".to_owned(), DEFAULT_API_VERSION.to_owned());
    }
    params
}

fn route_params(
    endpoint: String,
    target: String,
    custom_headers: HeaderMap,
    streaming: bool,
    query_params: IndexMap<String, String>,
) -> PassThroughRouteParams {
    PassThroughRouteParams {
        endpoint,
        target,
        custom_headers,
        forward_headers: None,
        merge_query_params: None,
        include_subpath: None,
        cost_per_request: None,
        custom_llm_provider: Some("watsonx".to_owned()),
        is_streaming_request: Some(streaming),
        query_params: Some(query_params),
        default_query_params: None,
        guardrails: None,
        config_file_path: None,
        timeout: None,
    }
}
