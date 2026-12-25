mod exchange;
mod tests;

use std::sync::Arc;

use axum::body::to_bytes;
use axum::extract::{Request, State};
use axum::http::uri::PathAndQuery;
use axum::http::{StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use betterlite_auth::session_token_codec::builders::{SessionTokenCodec, SessionTokenError};
use betterlite_config::loader::ConfigError;
use betterlite_config::types::Config;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::claude_gateway_oauth::{
    AccessToken, Authorization, ClaudeGatewayOauthInput, GRANTS, Metadata, Rejection,
};
use betterlite_core::api::claude_gateway_policy::{ClaudeGatewayPolicyInput, evaluate};
use betterlite_secrets::secret_codec::{StoredCipher, diagnostics::TracingDiagnostics};
use betterlite_server_base::custom_url::CustomUrls;
use betterlite_server_base::middleware::request_root_paths::get_request_root_path;
use betterlite_server_base::request_form::{FORM_CONTENT_TYPES, FormError, read_form};
use betterlite_server_base::request_host::RequestHost;
use betterlite_server_management::cli_login_flow::SOURCE;
use betterlite_server_management::cli_login_flow::cache::{DeleteError, Stores};
use betterlite_server_management::cli_login_flow::error::LoginError;
use betterlite_server_management::saml_entrypoints::error::internal_error;
use betterlite_server_management::sso_login_entry::response::detail;
use betterlite_server_management::sso_login_entry::state::SharedEntropy;
use chrono::{DateTime, Utc};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use tower::ServiceExt as _;

const PREFIX: &str = "/claude_code_gateway";
const AUTHORIZATION: &str = "/claude_code_gateway/oauth/device_authorization";
const TOKEN: &str = "/claude_code_gateway/oauth/token";

pub(crate) type UrlSource = Arc<dyn Fn() -> Result<CustomUrls, ConfigError> + Send + Sync>;

pub(crate) struct Gateway {
    enabled: bool,
    urls: UrlSource,
    public: Option<Router>,
    stores: Stores,
    codec: SessionTokenCodec<SharedEntropy, TracingDiagnostics>,
    clock: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>,
    limits: ApiLimits,
}

pub(crate) struct GatewayDependencies {
    pub(crate) urls: UrlSource,
    pub(crate) public: Option<Router>,
    pub(crate) stores: Stores,
    pub(crate) entropy: SharedEntropy,
}

impl Gateway {
    pub(crate) fn new(
        config: &Config,
        dependencies: GatewayDependencies,
        clock: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>,
    ) -> Self {
        let settings = &config.sections.session_token_codec;
        let policy = ClaudeGatewayPolicyInput::from(&config.sections.claude_gateway_policy);
        Self {
            enabled: evaluate(&policy).enabled,
            urls: dependencies.urls,
            public: dependencies.public,
            stores: dependencies.stores,
            codec: SessionTokenCodec {
                cipher: StoredCipher {
                    settings: config.general_settings.cipher.clone(),
                    nonces: dependencies.entropy,
                    diagnostics: TracingDiagnostics,
                },
                max_ui_session_budget: settings.max_ui_session_budget,
                cli_expiration_hours: settings.cli_expiration_hours,
            },
            clock,
            limits: ApiLimits::default(),
        }
    }

    fn resolve(&self, request: &Request) -> Result<ResolvedUrls, GatewayError> {
        let urls = (self.urls)().map_err(|error| {
            tracing::error!(category = error.category(), "SSO configuration is invalid");
            GatewayError::Settings(error)
        })?;
        let root = get_request_root_path(request.extensions(), "");
        let request_base = RequestHost::read(request.uri(), request.headers()).base_url(&root);
        Ok(ResolvedUrls {
            urls,
            request_base,
            root,
        })
    }
}

struct ResolvedUrls {
    urls: CustomUrls,
    request_base: String,
    root: String,
}

impl ResolvedUrls {
    fn route(&self, path: &str) -> String {
        self.urls
            .custom_route_url(&self.request_base, &self.root, path)
    }
}

#[derive(Debug, thiserror::Error)]
enum GatewayError {
    #[error(transparent)]
    Rejected(#[from] Rejection),
    #[error(transparent)]
    Form(#[from] FormError),
    #[error("SSO is unavailable")]
    Unavailable,
    #[error("Invalid CLI response")]
    Read(#[from] axum::Error),
    #[error("Invalid CLI session")]
    Session(#[from] serde_json::Error),
    #[error("Could not mint CLI token")]
    Mint(#[from] SessionTokenError),
    #[error("Could not read CLI login")]
    Load(#[source] LoginError),
    #[error("Could not resolve the SSO URL settings")]
    Settings(#[source] ConfigError),
    #[error("Could not claim CLI session")]
    Claim(#[from] LoginError),
    #[error("Could not remove CLI session")]
    Delete(#[from] DeleteError),
}

impl IntoResponse for GatewayError {
    fn into_response(self) -> Response {
        match self {
            Self::Rejected(rejection) => {
                let (status, body) = rejection.response();
                (status, Json(body)).into_response()
            }
            Self::Form(error) => detail(StatusCode::BAD_REQUEST, error.detail()),
            Self::Unavailable
            | Self::Read(_)
            | Self::Session(_)
            | Self::Mint(_)
            | Self::Load(_)
            | Self::Settings(_)
            | Self::Claim(_)
            | Self::Delete(_) => internal_error(),
        }
    }
}

pub(crate) fn mount(gateway: Arc<Gateway>) -> Router {
    // Axum otherwise sends HEAD through GET, while FastAPI's GET-only route answers 405 with Allow GET.
    let unsupported = || async {
        (
            [(header::ALLOW, "GET")],
            detail(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed"),
        )
    };
    Router::new()
        .route(
            "/claude_code_gateway/.well-known/oauth-authorization-server",
            get(discovery).head(unsupported).fallback(unsupported),
        )
        .route(AUTHORIZATION, post(authorize))
        .route(TOKEN, post(token))
        .with_state(gateway)
}

async fn discovery(
    State(gateway): State<Arc<Gateway>>,
    request: Request,
) -> Result<Json<Metadata>, GatewayError> {
    if !gateway.enabled {
        return Err(GatewayError::Rejected(Rejection::Disabled));
    }
    let urls = gateway.resolve(&request)?;
    Ok(Json(Metadata {
        issuer: urls.route(PREFIX),
        device_authorization_endpoint: urls.route(AUTHORIZATION),
        token_endpoint: urls.route(TOKEN),
        grant_types_supported: GRANTS,
    }))
}

#[derive(Deserialize)]
struct Started {
    login_id: String,
    poll_secret: SecretString,
    user_code: SecretString,
    verification_uri_complete: Option<SecretString>,
    expires_in: u32,
}

async fn authorize(
    State(gateway): State<Arc<Gateway>>,
    mut request: Request,
) -> Result<Response, GatewayError> {
    if !gateway.enabled {
        return Err(GatewayError::Rejected(Rejection::Disabled));
    }
    let base = gateway.resolve(&request)?.route("sso/key/generate");
    // Run the same CLI start service so IP throttling, hashes and browser state are shared.
    let public = gateway.public.as_ref().ok_or(GatewayError::Unavailable)?;
    let mut parts = request.uri().clone().into_parts();
    parts.path_and_query = Some(PathAndQuery::from_static("/sso/cli/start"));
    *request.uri_mut() = Uri::from_parts(parts).map_err(|_error| GatewayError::Unavailable)?;
    let Ok(reply) = public.clone().oneshot(request).await;
    if reply.status() != StatusCode::OK {
        return Ok(reply);
    }
    let bytes = to_bytes(reply.into_body(), gateway.limits.max_json_bytes).await?;
    let start: Started = serde_json::from_slice(&bytes)?;
    let id = start.login_id;
    let device_code = SecretString::from(format!("{id}.{}", start.poll_secret.expose_secret()));
    let verification_uri = format!("{base}?source={SOURCE}&key={id}");
    // LiteLLM builds both verification URLs from the one per-request base.
    let verification_uri_complete = start.verification_uri_complete.as_ref().map(|_| {
        format!(
            "{verification_uri}&user_code={}",
            start.user_code.expose_secret()
        )
    });
    Ok(Json(Authorization {
        device_code: device_code.expose_secret(),
        user_code: start.user_code.expose_secret(),
        verification_uri,
        verification_uri_complete: verification_uri_complete.as_deref(),
        expires_in: start.expires_in,
        interval: 5,
    })
    .into_response())
}

async fn token(
    State(gateway): State<Arc<Gateway>>,
    request: Request,
) -> Result<Response, GatewayError> {
    if !gateway.enabled {
        return Err(GatewayError::Rejected(Rejection::Disabled));
    }
    let form = read_form(request, FORM_CONTENT_TYPES).await?;
    let grant = ClaudeGatewayOauthInput::from(form).grant()?;
    let access = exchange::handle_grant(gateway.as_ref(), grant).await?;
    let expires_in = gateway
        .codec
        .cli_expiration_hours
        .checked_mul(3600)
        .ok_or(SessionTokenError::ExpiryRange)?;
    Ok(Json(AccessToken {
        access_token: access.expose_secret(),
        expires_in,
        token_type: "Bearer",
    })
    .into_response())
}
