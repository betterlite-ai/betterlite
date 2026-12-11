use super::state::{BuildError, LoginState};
use super::{admin, redis};
use crate::state::auth_key_lookup::Slot;
use axum::body::to_bytes;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{header, request::Parts};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_context_sources::sso::{SsoRuntime, is_provider_configured};
use betterlite_auth::session_token_codec::builders::SessionTokenCodec;
use betterlite_auth::trusted_network::request::NetworkRequest;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{OsNonces, StoredCipher};
use betterlite_server_base::middleware::request_root_paths::get_request_root_path;
use betterlite_server_base::request_host::RequestHost;
use betterlite_server_management::login_routes::DecodeError;
use betterlite_server_management::login_routes::error::RouteError;
use betterlite_server_management::login_routes::flow::{
    Flow, RequestContext, Route, check_enabled,
};
use betterlite_server_management::login_throttle::redis::{LoginRedis, RedisLogin};
use betterlite_server_management::login_throttle::throttle::LoginThrottle;
use betterlite_server_management::password_login::admin::AdminUpdate;
use betterlite_server_management::password_login::error::rejection;
use betterlite_server_management::password_login::maintenance::Maintenance;
use betterlite_server_management::password_login::ports::LoginRows;
use betterlite_server_management::password_login::postgres::PostgresLoginRows;
use betterlite_server_management::password_login::{PasswordAuthenticator, PasswordLogin};
use betterlite_server_management::sso_pkce::OsEntropy;
use betterlite_server_management::user_update::service::UpdateSettings;
use betterlite_server_management::user_update::store::PostgresUserUpdates;
use chrono::Utc;
use std::net::SocketAddr;
use std::sync::Arc;

pub(super) async fn handle(
    State(mounted): State<Arc<Result<LoginState, BuildError>>>,
    request: Request,
) -> Response {
    let state = match mounted.as_ref() {
        Ok(state) => state,
        Err(_) => {
            return RouteError::Proxy(Box::new(rejection(500, "None", "Login could not start.")))
                .into_response();
        }
    };
    let (parts, body) = request.into_parts();
    let route = match parts.uri.path() {
        "/login" => Route::Form,
        "/v2/login" => Route::V2,
        "/v3/login" => Route::V3,
        _ => Route::Exchange,
    };
    if let Err(error) = check_enabled(route, &state.server.config.sections.login_return) {
        return error.into_response();
    }
    let bytes = match to_bytes(body, 1_048_576).await {
        Ok(bytes) => bytes,
        Err(_) => return RouteError::Decode(DecodeError::Limit).into_response(),
    };
    let input = if route == Route::Form {
        let content_type = parts
            .headers
            .get(header::CONTENT_TYPE)
            .map_or(b"".as_slice(), |value| value.as_bytes());
        [b"\0", content_type, b"\0", bytes.as_ref()].concat()
    } else {
        [b"\x01".as_slice(), bytes.as_ref()].concat()
    };
    dispatch(state, &parts, route, &input).await
}

async fn dispatch(state: &LoginState, parts: &Parts, route: Route, bytes: &[u8]) -> Response {
    let roots = &state.server.config.sections.request_root_paths;
    let root = get_request_root_path(&parts.extensions, &roots.server_root_path);
    let host = RequestHost::read(&parts.uri, &parts.headers);
    let base = host.base_url(&root);
    let peer = parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|connection| connection.0.ip().to_string());
    let network = NetworkRequest {
        peer: peer.as_deref(),
        x_forwarded_for: parts
            .headers
            .get("x-forwarded-for")
            .and_then(|value| value.to_str().ok()),
        x_forwarded_proto: parts
            .headers
            .get("x-forwarded-proto")
            .and_then(|value| value.to_str().ok()),
        host: Some(host.authority),
        scheme: host.scheme,
    };
    let destination = parts
        .headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(cookie::Cookie::split_parse)
        .filter_map(Result::ok)
        .filter(|cookie| cookie.name() == "litellm_cp_return_to")
        .last();
    let context = RequestContext {
        route,
        base: &base,
        root: &root,
        return_to: destination
            .as_ref()
            .map(|cookie| cookie.value_trimmed().as_bytes()),
        network,
    };
    respond(state, context, bytes).await
}

async fn respond(state: &LoginState, context: RequestContext<'_>, bytes: &[u8]) -> Response {
    let _installed = Slot::install(&state.server).await;
    let effects = match admin::effects(state) {
        Ok(effects) => effects,
        Err(error) => return RouteError::Login(error).into_response(),
    };
    let rows = state
        .store
        .as_deref()
        .map(|store| PostgresLoginRows { store });
    let reader = rows.as_ref().map(|row| -> &dyn LoginRows { row });
    let settings = &state.server.config.sections;
    let codec = SessionTokenCodec {
        cipher: StoredCipher {
            settings: state.server.config.general_settings.cipher.clone(),
            nonces: OsNonces,
            diagnostics: TracingDiagnostics,
        },
        max_ui_session_budget: settings.session_token_codec.max_ui_session_budget,
        cli_expiration_hours: settings.session_token_codec.cli_expiration_hours,
    };
    let auth = service(state, &codec, &effects, reader);
    run_flow(state, context, bytes, &auth).await
}

async fn run_flow(
    state: &LoginState,
    context: RequestContext<'_>,
    bytes: &[u8],
    auth: &dyn PasswordAuthenticator,
) -> Response {
    let settings = &state.server.config.sections;
    let remote = match state
        .redis
        .get_or_try_init(|| redis::build(&state.server))
        .await
    {
        Ok(remote) => remote,
        Err(_) => {
            return RouteError::Proxy(Box::new(rejection(500, "None", "Login cache unavailable.")))
                .into_response();
        }
    };
    let mut runtime = state.throttle.clone();
    runtime.redis = remote
        .as_ref()
        .map(|cache| -> Arc<dyn LoginRedis> { Arc::new(RedisLogin::new(Arc::clone(cache))) });
    let throttle =
        LoginThrottle::from_request(&context.network, &settings.login_throttle, &runtime);
    let local = Slot::composed(&state.server.auth_key_lookup).map_or_else(
        || Arc::clone(&state.cache),
        |composed| Arc::clone(&composed.cache),
    );
    let flow = Flow::<RedisCache, _, _> {
        settings: &settings.login_return,
        trusted: &state.server.trusted_network.settings,
        urls: &state.urls,
        redis: remote.as_deref(),
        local: local.as_ref(),
        entropy: &OsEntropy,
    };
    flow.handle(context, bytes, auth, &throttle).await
}

fn service<'state>(
    state: &'state LoginState,
    codec: &'state SessionTokenCodec,
    effects: &'state PostgresUserUpdates,
    reader: Option<&'state dyn LoginRows>,
) -> PasswordLogin<'state> {
    let settings = &state.server.config.sections;
    let update = UpdateSettings {
        config: &settings.user_update,
        budget_reset: &settings.budget_reset,
        now: Utc::now(),
        database: &state.zones,
    };
    let maintenance = Maintenance {
        hashing: state.hashing.as_ref(),
        breach: state.breach.as_ref(),
        rehash_rows: reader,
        clock: &Utc::now,
    };
    PasswordLogin {
        sections: settings,
        master_key: state.server.config.general_settings.master_key.as_ref(),
        sso_ready: is_provider_configured(
            &state.server.auth_context_sources.sso,
            SsoRuntime {
                saml_available: cfg!(feature = "saml"),
            },
        ),
        rows: reader,
        admin: AdminUpdate {
            settings: update,
            effects,
        },
        maintenance,
        keys: state,
        experimental: codec,
        timezone: &state.zones,
    }
}
