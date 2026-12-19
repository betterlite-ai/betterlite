mod path;

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::{Extension, Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::audit_events::Settings as AuditPolicy;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_management::team_fields::rows::TeamObjectCache;
use betterlite_server_management::team_logging_controls::access::team_access;
use betterlite_server_management::team_logging_controls::audit::postgres_team_callback_audit;
use betterlite_server_management::team_logging_controls::caller::LoggingCaller;
use betterlite_server_management::team_logging_controls::disable::{
    DisableCall, DisableDeps, disable_team_logging,
};
use betterlite_server_management::team_logging_controls::error::{
    TeamLoggingError, TeamLoggingFailure,
};
use betterlite_server_management::team_logging_controls::read::{
    ReadCall, ReadDeps, get_team_callbacks,
};
use betterlite_server_management::team_logging_controls::store::{
    PostgresTeamLoggingStore, TeamLoggingStore,
};
use serde::Serialize;
use tokio_util::task::TaskTracker;

use crate::app::spend::cli_writer_store;
use crate::auth::auth_identity::AuthContext;
use crate::cache_settings_read::route::stored_cipher;
use crate::error_body::denial_response;
use crate::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};
use crate::state::ServerState;
use crate::tracing_routes::router::unauthenticated;
use betterlite_logging::logging_metadata::exception::failure_facts;

use self::path::{CallbackPath, callback_path};

// What both handlers read once per build: the store the writer URL resolves, the configured cipher, the roster lookup and the audit inputs
#[derive(Clone)]
struct TeamLoggingState {
    store: Option<Arc<dyn TeamLoggingStore>>,
    cipher: Arc<DbCipher>,
    access: Arc<TeamAccess>,
    // the audit emitter's config and store; the request's TaskTracker completes it per call
    audit: (AuditPolicy, PostgresStore),
}

// The team logging-control paths LiteLLM serves; every other /team path is FastAPI's 404, before auth
#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let writer = cli_writer_store(state);
    let store: Option<Arc<dyn TeamLoggingStore>> = writer.as_ref().map(|connection| {
        let cloned = PostgresStore::clone(connection);
        let built: Arc<dyn TeamLoggingStore> = Arc::new(PostgresTeamLoggingStore { store: cloned });
        built
    });
    let audit_store = writer
        .as_deref()
        .map_or_else(|| PostgresStore { pool: None }, PostgresStore::clone);
    route_table(TeamLoggingState {
        store,
        cipher: stored_cipher(state.config.general_settings.cipher.clone()),
        access: Arc::new(team_access(
            state.auth_key_validation.user_lookup(state, None),
        )),
        audit: (state.config.sections.audit_events.clone(), audit_store),
    })
}

// matchit routes a static segment before the catch-all, so LiteLLM's {team_id:path} GET also registers on B057's delete shape
#[cfg_attr(test, mutants::skip)]
fn route_table(team_logging: TeamLoggingState) -> Router {
    Router::new()
        .route(
            "/team/{team_id}/disable_logging",
            post(disable_logging).fallback(method_not_allowed),
        )
        .route("/team/{team_id}/callback", get(team_callbacks))
        .route(
            "/team/{team_id}/callback/{callback_name}",
            get(team_callbacks),
        )
        // matchit refuses /team/{*rest} beside the {team_id} parameter, so the alias keeps its catch-all one segment down
        .route("/team/{team_id}/{*rest}", any(team_callbacks))
        .with_state(team_logging)
}

// POST /team/{team_id}/disable_logging: B052's key guard, then B865's wrapper over the domain call
#[cfg_attr(test, mutants::skip)]
async fn disable_logging(
    State(state): State<TeamLoggingState>,
    Extension(tasks): Extension<TaskTracker>,
    caller: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(team_id): Path<String>,
) -> Response {
    if caller.is_none() {
        return unauthenticated();
    }
    let changed_by = changed_by_header(&headers);
    let outcome = manage(caller, "disable_team_logging", move |auth| async move {
        let logging_caller = LoggingCaller::from_auth(&auth)
            .map_err(|source| TeamLoggingError::Caller { source })?;
        let cache = NoTeamCache;
        let (audit_policy, audit_store) = state.audit;
        let audit = postgres_team_callback_audit(audit_policy, audit_store, tasks);
        let deps = DisableDeps {
            store: state.store.as_deref(),
            access: &state.access,
            cache: &cache,
            audit: &audit,
        };
        let call = DisableCall {
            team_id: &team_id,
            caller: &logging_caller,
            litellm_changed_by: changed_by.as_deref(),
        };
        disable_team_logging(&deps, &call, &state.cipher).await
    })
    .await;
    succeeded(outcome)
}

// The callback paths: the path check comes first, then the method; {team_id:path} keeps slashes, so /team/a/b/callback asks for team "a/b"
#[cfg_attr(test, mutants::skip)]
async fn team_callbacks(
    State(state): State<TeamLoggingState>,
    caller: Option<Extension<AuthContext>>,
    method: Method,
    Path(segments): Path<HashMap<String, String>>,
) -> Response {
    let team_id = match callback_path(&segments) {
        CallbackPath::Team(team_id) => team_id,
        CallbackPath::PartialMatch => return method_not_allowed().await,
        CallbackPath::Unknown => {
            return (
                StatusCode::NOT_FOUND,
                Json(DetailBody {
                    detail: "Not Found",
                }),
            )
                .into_response();
        }
    };
    if method != Method::GET && method != Method::HEAD {
        return method_not_allowed().await;
    }
    if caller.is_none() {
        return unauthenticated();
    }
    let outcome = manage(caller, "get_team_callbacks", move |auth| async move {
        let logging_caller = LoggingCaller::from_auth(&auth)
            .map_err(|source| TeamLoggingError::Caller { source })?;
        let deps = ReadDeps {
            store: state.store.as_deref(),
            access: &state.access,
        };
        let call = ReadCall {
            team_id: &team_id,
            caller: &logging_caller,
        };
        get_team_callbacks(&deps, &call, &state.cipher).await
    })
    .await;
    succeeded(outcome)
}

// B865's management wrapper with no alert, span or cached key, as the decorator runs with defaults
#[cfg_attr(test, mutants::skip)]
fn manage<'run, R, Call, Fut>(
    caller: Option<Extension<AuthContext>>,
    function_name: &'static str,
    body: Call,
) -> Pin<Box<dyn Future<Output = Result<R, TeamLoggingError>> + Send + 'run>>
where
    R: Serialize + Send + Sync + 'run,
    Call: FnOnce(UserAPIKeyAuth) -> Fut + Send + 'run,
    Fut: Future<Output = Result<R, TeamLoggingError>> + Send + 'run,
{
    Box::pin(async move {
        let source_key = caller.and_then(|extension| extension.0.principal.source_key.0);
        let auth = default_management_auth(source_key.as_ref())
            .map_err(|source| TeamLoggingError::DefaultAuth { source })?;
        let limits = ApiLimits::default();
        let body_settings = RequestBodySettings::default();
        let effects = NoEffects;
        let deps = no_effect_deps(&body_settings, &limits, &effects, &auth);
        let call = ManagementCall {
            function_name,
            request_kwargs: JsonObject::new(),
            data: None,
            user_api_key_dict: source_key.as_ref(),
            parent_otel_span: None,
            http_request: None,
        };
        let body_auth = auth.clone();
        // the wrapper future is past clippy's size limit, so it lives on the heap here
        let wrapped =
            management_endpoint_wrapper::<R, TeamLoggingError, _, NoEffects, NoEffects, NoEffects>(
                call,
                deps,
                async move {
                    body(body_auth).await.map_err(|error| {
                        let failure = error.failure();
                        let exception = failure_facts(
                            failure.class_name(),
                            failure.message().to_owned(),
                            failure.status(),
                        );
                        ManagementFailure { exception, error }
                    })
                },
            );
        Box::pin(wrapped).await
    })
}

#[cfg_attr(test, mutants::skip)]
fn succeeded<R>(outcome: Result<R, TeamLoggingError>) -> Response
where
    R: Serialize,
{
    match outcome {
        Ok(value) => Json(value).into_response(),
        Err(error) => failure_response(&error),
    }
}

// FastAPI renders an HTTPException as {"detail": ...}; a ProxyException keeps LiteLLM's {"error": ...} envelope
#[cfg_attr(test, mutants::skip)]
fn failure_response(error: &TeamLoggingError) -> Response {
    match error.failure() {
        TeamLoggingFailure::Detail(http) => (
            http.status,
            Json(DetailBody {
                detail: &http.detail,
            }),
        )
            .into_response(),
        TeamLoggingFailure::Proxy(exception) => denial_response(&exception),
    }
}

// FastAPI reads the litellm_changed_by Header(None) parameter as the litellm-changed-by header
#[cfg_attr(test, mutants::skip)]
fn changed_by_header(headers: &HeaderMap) -> Option<String> {
    headers
        .get("litellm-changed-by")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

#[cfg_attr(test, mutants::skip)]
async fn method_not_allowed() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        Json(DetailBody {
            detail: "Method Not Allowed",
        }),
    )
        .into_response()
}

struct NoTeamCache; // ServerState carries no team-object cache yet, so the refresh call has nowhere to write

#[async_trait]
impl TeamObjectCache for NoTeamCache {
    #[cfg_attr(test, mutants::skip)]
    async fn store_team(
        &self,
        _team_id: &str,
        _team: &mut LiteLLMTeamTableCachedObj,
    ) -> Result<(), InvalidationError> {
        Ok(())
    }
}

#[derive(Serialize)]
struct DetailBody<T> {
    detail: T,
}

mod tests;
