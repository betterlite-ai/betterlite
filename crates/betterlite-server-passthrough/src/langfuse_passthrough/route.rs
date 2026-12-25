use std::sync::Arc;

use axum::Router;
use axum::extract::Path;
use axum::extract::Request;
use axum::extract::State;
use axum::http::header::AUTHORIZATION;
use axum::response::IntoResponse as _;
use axum::response::Response;
use axum::routing::get;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use indexmap::IndexMap;
use secrecy::ExposeSecret;
use url::form_urlencoded;

use super::LangfuseDeps;
use super::LangfuseRelayCall;
use super::basic_auth;
use super::credentials;
use super::credentials::LangfuseCredentials;
use super::error::LangfuseError;
use super::target;
use super::target::TargetPolicy;

pub const ROUTE: &str = "/langfuse/{*endpoint}";

// the api_route registration: the five methods Langfuse SDKs call, and HEAD through get as Starlette adds it
pub fn langfuse_router(deps: LangfuseDeps) -> Router {
    Router::new()
        .route(
            ROUTE,
            get(langfuse_proxy_route)
                .post(langfuse_proxy_route)
                .put(langfuse_proxy_route)
                .delete(langfuse_proxy_route)
                .patch(langfuse_proxy_route),
        )
        .with_state(Arc::new(deps))
}

pub async fn langfuse_proxy_route(
    State(deps): State<Arc<LangfuseDeps>>,
    Path(endpoint): Path<String>,
    mut request: Request,
) -> Response {
    match handle(&deps, &endpoint, &mut request).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

async fn handle(
    deps: &LangfuseDeps,
    endpoint: &str,
    request: &mut Request,
) -> Result<Response, LangfuseError> {
    let auth = authenticate(deps, request).await?;
    let settings = request_settings(deps, &auth)?;
    let built = target_with_headers(deps, endpoint, &settings).await?;
    let query = query_params(request.uri().query());
    deps.relay
        .relay(LangfuseRelayCall {
            endpoint,
            target: &built.url,
            custom_headers: built.headers,
            query_params: query,
            request,
            response: Response::default(),
            auth: &auth,
        })
        .await
        .map_err(LangfuseError::Relay)
}

async fn authenticate(
    deps: &LangfuseDeps,
    request: &mut Request,
) -> Result<UserAPIKeyAuth, LangfuseError> {
    let gateway_key = basic_auth::gateway_key(request.headers().get(AUTHORIZATION))
        .map_err(|error| LangfuseError::BasicAuth(Box::new(error)))?;
    let bearer = format!("Bearer {gateway_key}");
    deps.key_auth
        .authenticate(&bearer, request)
        .await
        .map_err(|exception| LangfuseError::Auth(Box::new(exception)))
}

struct RequestSettings {
    base: String,
    dynamic_host_supplied: bool,
    keys: LangfuseCredentials,
}

// the dynamic host and keys the callback vars carry, the base host, and the chosen credentials
fn request_settings(
    deps: &LangfuseDeps,
    auth: &UserAPIKeyAuth,
) -> Result<RequestSettings, LangfuseError> {
    let callback_vars = deps
        .logging_settings
        .callback_vars(auth)
        .map_err(|error| LangfuseError::LoggingSettings(Box::new(error)))?;
    let dynamic = credentials::dynamic_settings(callback_vars.as_ref());
    let base = credentials::base_url(dynamic.host.as_deref(), deps.environment.as_ref());
    let dynamic_host_supplied = dynamic.host.is_some();
    let keys = credentials::get_credentials(dynamic_host_supplied, &dynamic, deps.secrets.as_ref())
        .map_err(|error| LangfuseError::Credentials(Box::new(error)))?;
    Ok(RequestSettings {
        base,
        dynamic_host_supplied,
        keys,
    })
}

async fn target_with_headers(
    deps: &LangfuseDeps,
    endpoint: &str,
    settings: &RequestSettings,
) -> Result<target::Target, LangfuseError> {
    let mut built = target::build_target(
        endpoint,
        &settings.base,
        TargetPolicy {
            dynamic_host_supplied: settings.dynamic_host_supplied,
            user_url_validation: deps.user_url_validation,
        },
        deps.url_guard.as_ref(),
    )
    .await
    .map_err(|error| LangfuseError::Target(Box::new(error)))?;
    let authorization = target::authorization_header(
        settings.keys.public_key.as_deref(),
        settings
            .keys
            .secret_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
    )
    .map_err(|error| LangfuseError::Target(Box::new(error)))?;
    built.headers.insert(AUTHORIZATION, authorization);
    Ok(built)
}

// dict(request.query_params): the last value of a repeated name wins at the name's first position
fn query_params(raw_query: Option<&str>) -> IndexMap<String, String> {
    let Some(query) = raw_query else {
        return IndexMap::new();
    };
    form_urlencoded::parse(query.as_bytes())
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect()
}

mod tests;
