use super::state::{BuildError, LoginState};
use super::{admin, redis};
use crate::state::auth_key_lookup::Slot;
use axum::body::to_bytes;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, header, request::Parts};
use axum::response::{IntoResponse, Response};
use betterlite_auth::auth_context_sources::sso::{SsoRuntime, is_provider_configured};
use betterlite_auth::session_token_codec::builders::SessionTokenCodec;
use betterlite_auth::trusted_network::request::NetworkRequest;
use betterlite_config::sections::Sections;
use betterlite_config::sections::session_token_codec::parse_max_ui_session_budget;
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
use betterlite_server_management::password_login::PasswordLogin;
use betterlite_server_management::password_login::admin::AdminUpdate;
use betterlite_server_management::password_login::error::rejection;
use betterlite_server_management::password_login::maintenance::Maintenance;
use betterlite_server_management::password_login::ports::LoginRows;
use betterlite_server_management::password_login::postgres::PostgresLoginRows;
use betterlite_server_management::sso_pkce::OsEntropy;
use betterlite_server_management::user_update::service::UpdateSettings;
use betterlite_server_management::user_update::store::PostgresUserUpdates;
use chrono::Utc;
use cookie::Cookie;
use std::net::SocketAddr;
use std::sync::Arc;

pub(super) async fn handle(
    State(mounted): State<Arc<Result<LoginState, BuildError>>>,
    request: Request,
) -> Response {
    let Ok(state) = mounted.as_ref() else {
        return RouteError::Proxy(Box::new(rejection(500, "None", "Login could not start.")))
            .into_response();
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
    let Ok(bytes) = to_bytes(body, 0x0010_0000).await else {
        return RouteError::Decode(DecodeError::Limit).into_response();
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
    let destination = return_cookie(&parts.headers);
    let context = RequestContext {
        route,
        base: &base,
        root: &root,
        return_to: destination
            .as_ref()
            .map(|cookie| cookie.value_trimmed().as_bytes()),
        network,
    };
    Box::pin(respond(state, context, bytes))
        .await
        .unwrap_or_else(IntoResponse::into_response)
}

fn return_cookie(headers: &HeaderMap) -> Option<Cookie<'_>> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(Cookie::split_parse)
        .filter_map(Result::ok)
        .filter(|cookie| cookie.name() == "litellm_cp_return_to")
        .last()
}

async fn respond(
    state: &LoginState,
    context: RequestContext<'_>,
    bytes: &[u8],
) -> Result<Response, RouteError> {
    let _installed = Slot::install(&state.server).await;
    let effects = admin::effects(state)?;
    let rows = state.database.as_ref().map(|stores| PostgresLoginRows {
        store: stores.writer.as_ref(),
    });
    let reader = rows.as_ref().map(|row| -> &dyn LoginRows { row });
    let login = login_settings(state);
    let auth = service(state, &login, &effects, reader);
    let (remote, throttle) = login_runtime(state, &context.network).await?;
    let local = Slot::composed(&state.server.auth_key_lookup).map_or_else(
        || Arc::clone(&state.cache),
        |composed| Arc::clone(&composed.cache),
    );
    let flow = Flow::<RedisCache, _, _> {
        settings: &state.server.config.sections.login_return,
        trusted: &state.server.trusted_network.settings,
        urls: &state.urls,
        redis: remote,
        local: local.as_ref(),
        entropy: &OsEntropy,
    };
    Ok(flow.handle(context, bytes, &auth, &throttle).await)
}

async fn login_runtime<'state>(
    state: &'state LoginState,
    network: &NetworkRequest<'_>,
) -> Result<(Option<&'state RedisCache>, LoginThrottle), RouteError> {
    let remote = state
        .redis
        .get_or_try_init(|| redis::build(&state.server))
        .await
        .map_err(|_error| {
            RouteError::Proxy(Box::new(rejection(500, "None", "Login cache unavailable.")))
        })?;
    let mut runtime = state.throttle.clone();
    runtime.redis = remote
        .as_ref()
        .map(|cache| -> Arc<dyn LoginRedis> { Arc::new(RedisLogin::new(Arc::clone(cache))) });
    let throttle = LoginThrottle::from_request(
        network,
        &state.server.config.sections.login_throttle,
        &runtime,
    );
    Ok((remote.as_deref(), throttle))
}

fn service<'state>(
    state: &'state LoginState,
    login: &'state LoginSettings,
    effects: &'state PostgresUserUpdates,
    reader: Option<&'state dyn LoginRows>,
) -> PasswordLogin<'state> {
    let settings = &login.sections;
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
        experimental: &login.codec,
        timezone: &state.zones,
    }
}

// what one login reads from the settings LiteLLM keeps as module attributes, which a stored row replaces
struct LoginSettings {
    codec: SessionTokenCodec<OsNonces, TracingDiagnostics>,
    sections: Sections,
}

// login_utils reads litellm.max_ui_session_budget on every login, so a stored budget applies without a restart
fn login_settings(state: &LoginState) -> LoginSettings {
    let shared = &state.server.shared;
    let budget = shared.config_sync.runtime_overrides.current(
        "max_ui_session_budget",
        &state.sections.password_login.budget,
        |value| parse_max_ui_session_budget(value, &shared.environment),
    );
    let mut sections = state.sections.clone();
    sections.password_login.budget = budget;
    LoginSettings {
        codec: SessionTokenCodec {
            cipher: StoredCipher {
                settings: state.server.config.general_settings.cipher.clone(),
                nonces: OsNonces,
                diagnostics: TracingDiagnostics,
            },
            max_ui_session_budget: budget,
            cli_expiration_hours: sections.session_token_codec.cli_expiration_hours,
        },
        sections,
    }
}
