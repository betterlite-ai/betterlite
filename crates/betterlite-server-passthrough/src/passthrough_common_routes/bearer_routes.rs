use axum::extract::Request;
use axum::http::HeaderValue;
use axum::http::header::CONTENT_TYPE;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;

use super::helpers::{
    DEFAULT_COHERE_BASE, DEFAULT_MISTRAL_BASE, DEFAULT_OPENROUTER_BASE, DEFAULT_TYPESAFE_BASE,
    authorization_header, bearer_value, environment_base, is_url_streaming, openrouter_api_root,
    provider_target,
};
use super::router::{CommonRoutesDeps, call_route, route_params};
use crate::passthrough_openai_routes::helpers::{MISSING_AUTHENTICATION, internal_error};

pub(super) enum BaseJoin {
    Plain,
    OpenRouterRoot,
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
    pub(super) custom_llm_provider: Option<&'static str>,
    pub(super) base_join: BaseJoin,
    pub(super) streaming: StreamingRule,
    pub(super) content_type: Option<&'static str>,
}

pub(super) const COHERE: BearerRouteSpec = BearerRouteSpec {
    credential_provider: "cohere",
    base_variable: "COHERE_API_BASE",
    default_base: DEFAULT_COHERE_BASE,
    custom_llm_provider: None,
    base_join: BaseJoin::Plain,
    streaming: StreamingRule::TargetText,
    content_type: None,
};

pub(super) const MISTRAL: BearerRouteSpec = BearerRouteSpec {
    credential_provider: "mistral",
    base_variable: "MISTRAL_API_BASE",
    default_base: DEFAULT_MISTRAL_BASE,
    custom_llm_provider: None,
    base_join: BaseJoin::Plain,
    streaming: StreamingRule::RequestBody,
    content_type: None,
};

pub(super) const TYPESAFE: BearerRouteSpec = BearerRouteSpec {
    credential_provider: "typesafe",
    base_variable: "TYPESAFE_API_BASE",
    default_base: DEFAULT_TYPESAFE_BASE,
    custom_llm_provider: Some("typesafe"),
    base_join: BaseJoin::Plain,
    streaming: StreamingRule::Never,
    content_type: Some("application/json"),
};

pub(super) const OPENROUTER: BearerRouteSpec = BearerRouteSpec {
    credential_provider: "openrouter",
    base_variable: "OPENROUTER_API_BASE",
    default_base: DEFAULT_OPENROUTER_BASE,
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
    let base = environment_base(
        deps.credentials.environment.as_ref(),
        spec.base_variable,
        spec.default_base,
    );
    let base = match spec.base_join {
        BaseJoin::Plain => base,
        BaseJoin::OpenRouterRoot => openrouter_api_root(&base),
    };
    let target = match provider_target(deps, &base, &endpoint) {
        Ok(target) => target,
        Err(response) => return response,
    };
    let api_key = deps
        .credentials
        .get_credentials(spec.credential_provider, None);
    let streaming = match spec.streaming {
        StreamingRule::TargetText => is_url_streaming(&target),
        StreamingRule::RequestBody => match deps.streaming.is_streaming(&mut request).await {
            Ok(streaming) => streaming,
            Err(response) => return response,
        },
        StreamingRule::Never => false,
    };
    let mut headers = match authorization_header(&bearer_value(api_key.as_ref())) {
        Ok(headers) => headers,
        Err(response) => return response,
    };
    if let Some(content_type) = spec.content_type {
        headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    }
    let params = route_params(
        endpoint,
        target,
        headers,
        streaming,
        spec.custom_llm_provider.map(str::to_owned),
    );
    call_route(deps.handler.as_ref(), params, request, &key).await
}
