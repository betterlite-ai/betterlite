use axum::body::Body;
use axum::extract::Request;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, HeaderValue};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use secrecy::{ExposeSecret as _, SecretString};

use super::helpers::{
    DEFAULT_COHERE_BASE, DEFAULT_MISTRAL_BASE, DEFAULT_OPENROUTER_BASE, DEFAULT_TYPESAFE_BASE,
    RouteResult, authorization_header, bearer_value, environment_base, is_url_streaming,
    openrouter_api_root, provider_target,
};
use super::ports::RequestStreaming;
use super::router::CommonRoutesDeps;
use crate::passthrough_openai_routes::helpers::{MISSING_AUTHENTICATION, internal_error};
use crate::passthrough_openai_routes::ports::{RouteCall, RouteParams};

pub(super) enum BaseJoin {
    Plain,
    OpenRouterRoot,
}

pub(super) enum BaseRead {
    Environment,
    SecretLookup,
}

pub(super) enum StreamingRule {
    TargetText,
    RequestBody,
    Never,
}

pub(super) struct BearerRouteSpec {
    pub(super) credential_provider: &'static str,
    pub(super) base_variable: &'static str,
    pub(super) default_base: &'static str,
    pub(super) base_read: BaseRead,
    pub(super) custom_llm_provider: Option<&'static str>,
    pub(super) base_join: BaseJoin,
    pub(super) streaming: StreamingRule,
    pub(super) content_type: Option<&'static str>,
}

pub(super) const COHERE: BearerRouteSpec = BearerRouteSpec {
    credential_provider: "cohere",
    base_variable: "COHERE_API_BASE",
    default_base: DEFAULT_COHERE_BASE,
    base_read: BaseRead::Environment,
    custom_llm_provider: None,
    base_join: BaseJoin::Plain,
    streaming: StreamingRule::TargetText,
    content_type: None,
};

pub(super) const MISTRAL: BearerRouteSpec = BearerRouteSpec {
    credential_provider: "mistral",
    base_variable: "MISTRAL_API_BASE",
    default_base: DEFAULT_MISTRAL_BASE,
    base_read: BaseRead::Environment,
    custom_llm_provider: None,
    base_join: BaseJoin::Plain,
    streaming: StreamingRule::RequestBody,
    content_type: None,
};

pub(super) const TYPESAFE: BearerRouteSpec = BearerRouteSpec {
    credential_provider: "typesafe",
    base_variable: "TYPESAFE_API_BASE",
    default_base: DEFAULT_TYPESAFE_BASE,
    base_read: BaseRead::SecretLookup,
    custom_llm_provider: Some("typesafe"),
    base_join: BaseJoin::Plain,
    streaming: StreamingRule::Never,
    content_type: Some("application/json"),
};

pub(super) const OPENROUTER: BearerRouteSpec = BearerRouteSpec {
    credential_provider: "openrouter",
    base_variable: "OPENROUTER_API_BASE",
    default_base: DEFAULT_OPENROUTER_BASE,
    base_read: BaseRead::SecretLookup,
    custom_llm_provider: Some("openrouter"),
    base_join: BaseJoin::OpenRouterRoot,
    streaming: StreamingRule::Never,
    content_type: Some("application/json"),
};

// the four bearer routes differ only in their base, credential, streaming rule and provider
pub(super) async fn bearer_route(
    deps: &CommonRoutesDeps,
    endpoint: String,
    mut request: Request,
    spec: &BearerRouteSpec,
) -> Response {
    let Some(key) = request.extensions().get::<UserAPIKeyAuth>().cloned() else {
        return internal_error(MISSING_AUTHENTICATION);
    };
    let base = match route_base(deps, spec).await {
        Ok(base) => base,
        Err(response) => return *response,
    };
    let target = match bearer_target(deps, spec, &base, &endpoint) {
        Ok(target) => target,
        Err(response) => return *response,
    };
    let api_key = match deps
        .credentials
        .get_credentials(spec.credential_provider, None)
        .await
    {
        Ok(secret) => secret,
        Err(error) => return internal_error(&error.to_string()),
    };
    let streaming =
        match route_streaming(spec, &target, &mut request, deps.streaming.as_ref()).await {
            Ok(streaming) => streaming,
            Err(response) => return *response,
        };
    let headers = match bearer_headers(api_key.as_ref(), spec.content_type) {
        Ok(headers) => headers,
        Err(response) => return *response,
    };
    deps.handler
        .call_route(
            RouteParams {
                endpoint,
                target,
                custom_headers: headers,
                is_streaming_request: streaming,
                custom_llm_provider: spec.custom_llm_provider.map(str::to_owned),
            },
            RouteCall {
                request: &mut request,
                response: Response::new(Body::empty()),
                key: &key,
            },
        )
        .await
}

// the base variable through os.getenv on the live map or through get_secret_str
async fn route_base(deps: &CommonRoutesDeps, spec: &BearerRouteSpec) -> RouteResult<String> {
    match spec.base_read {
        BaseRead::Environment => {
            let environment = deps.credentials.secrets.environment.lock().await.clone();
            Ok(environment_base(
                &environment,
                spec.base_variable,
                spec.default_base,
            ))
        }
        BaseRead::SecretLookup => match deps
            .credentials
            .secrets
            .secret_str(spec.base_variable)
            .await
        {
            Ok(base) => Ok(base.map_or_else(
                || spec.default_base.to_owned(),
                |secret| secret.expose_secret().to_owned(),
            )),
            Err(error) => Err(Box::new(internal_error(&error.to_string()))),
        },
    }
}

// the base joined per the route, then the target URL
fn bearer_target(
    deps: &CommonRoutesDeps,
    spec: &BearerRouteSpec,
    base: &str,
    endpoint: &str,
) -> RouteResult<String> {
    match spec.base_join {
        BaseJoin::Plain => provider_target(deps, base, endpoint),
        BaseJoin::OpenRouterRoot => {
            let joined_base = openrouter_api_root(base);
            provider_target(deps, &joined_base, endpoint)
        }
    }
}

// the spec's rule: the target text, the request body, or never
async fn route_streaming(
    spec: &BearerRouteSpec,
    target: &str,
    request: &mut Request,
    streaming: &dyn RequestStreaming,
) -> RouteResult<bool> {
    match spec.streaming {
        StreamingRule::TargetText => Ok(is_url_streaming(target)),
        StreamingRule::RequestBody => streaming.is_streaming(request).await.map_err(Box::new),
        StreamingRule::Never => Ok(false),
    }
}

// the provider's bearer header, and the fixed content type on the routes that set one
fn bearer_headers(
    api_key: Option<&SecretString>,
    content_type: Option<&'static str>,
) -> RouteResult<HeaderMap> {
    let mut headers = authorization_header(&bearer_value(api_key))?;
    if let Some(fixed_type) = content_type {
        headers.insert(CONTENT_TYPE, HeaderValue::from_static(fixed_type));
    }
    Ok(headers)
}
