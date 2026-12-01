use std::time::Duration;

use axum::http::header;
use axum::http::{HeaderName, HeaderValue, Method};
use tower_http::cors::{
    AllowCredentials, AllowHeaders, AllowMethods, AllowOrigin, CorsLayer, ExposeHeaders, Vary,
};

pub const LITELLM_UI_ALLOW_HEADERS: [&str; 7] = [
    "x-litellm-semantic-filter",
    "x-litellm-semantic-filter-tools",
    "x-litellm-adaptive-router-model",
    "x-litellm-applied-guardrails",
    "x-litellm-guardrail-scan-id",
    "x-litellm-guardrail-scan-metadata",
    "x-litellm-cache-key",
];

const WILDCARD: &str = "*";
// Starlette expands allow_methods=["*"] to ALL_METHODS before building the middleware
const STARLETTE_METHODS: [Method; 8] = [
    Method::DELETE,
    Method::GET,
    Method::HEAD,
    Method::OPTIONS,
    Method::PATCH,
    Method::POST,
    Method::PUT,
    Method::QUERY,
];
const PREFLIGHT_MAX_AGE_SECONDS: u64 = 600;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorsConfig {
    pub origins: Vec<String>,
    pub allow_credentials: bool,
}

// litellm.proxy.proxy_server._get_cors_config
#[must_use]
pub fn cors_config(origins_env: Option<&str>, credentials_env: Option<&str>) -> CorsConfig {
    let origins = match origins_env {
        Some(raw) if !raw.trim().is_empty() => raw
            .split(',')
            .map(str::trim)
            .filter(|origin| !origin.is_empty())
            .map(str::to_owned)
            .collect(),
        _ => vec![WILDCARD.to_owned()],
    };
    let allow_credentials = match credentials_env {
        Some(raw) => raw.trim().to_lowercase() == "true",
        None => !origins.iter().any(|origin| origin == WILDCARD),
    };
    CorsConfig {
        origins,
        allow_credentials,
    }
}

// litellm.proxy.proxy_server CORSMiddleware(allow_origins=.., allow_credentials=.., allow_methods=["*"], allow_headers=["*"], expose_headers=LITELLM_UI_ALLOW_HEADERS)
#[must_use]
pub fn cors_layer(config: &CorsConfig) -> CorsLayer {
    let wildcard = config.origins.iter().any(|origin| origin == WILDCARD);
    let allow_origin = if wildcard {
        // tower-http refuses a wildcard origin together with credentials; the wildcard admits every
        // origin, so mirroring the request origin is the explicit-origin form Starlette answers with
        if config.allow_credentials {
            AllowOrigin::mirror_request()
        } else {
            AllowOrigin::any()
        }
    } else {
        let allowed = config
            .origins
            .iter()
            .filter_map(|origin| HeaderValue::from_str(origin).ok())
            .collect::<Vec<HeaderValue>>();
        AllowOrigin::list(allowed)
    };
    let allow_credentials = if config.allow_credentials {
        AllowCredentials::predicate(|_origin, _parts| true)
    } else {
        AllowCredentials::from(false)
    };
    CorsLayer::new()
        .allow_origin(allow_origin)
        .allow_credentials(allow_credentials)
        .allow_methods(AllowMethods::list(STARLETTE_METHODS))
        .allow_headers(AllowHeaders::mirror_request())
        .expose_headers(ExposeHeaders::list(
            LITELLM_UI_ALLOW_HEADERS.map(HeaderName::from_static),
        ))
        .vary(Vary::list([header::ORIGIN]))
        .max_age(Duration::from_secs(PREFLIGHT_MAX_AGE_SECONDS))
}
