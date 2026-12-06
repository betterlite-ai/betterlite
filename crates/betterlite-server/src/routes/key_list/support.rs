use std::future::Future;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Json;
use axum::extract::Extension;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_prefetch::permission::lookup::{
    ObjectPermissionCache, PermissionAnswer, PermissionCacheError,
};
use betterlite_auth::auth_prefetch::permission::store::{BoundedPermissionStore, PermissionTable};
use betterlite_auth::auth_read::table::ReadContext;
use betterlite_auth::auth_team_lookup::lookup::{TeamDatabase, TeamLookup};
use betterlite_auth::auth_team_lookup::ports::{TeamCache, TeamCacheError};
use betterlite_auth::auth_team_lookup::store::DatabaseTeamStore;
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::budget_permission_rows::LiteLLMObjectPermissionTable;
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_rows::access_group::AccessGroupTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::key_list::error::authentication_error;
use betterlite_server_management::key_list::query::{QueryIssue, ValidationBody};
use serde::Serialize;
use tokio_util::task::TaskTracker;

use crate::auth::auth_identity::AuthContext;
use crate::error_handlers::handlers::proxy_exception_response;
use crate::error_handlers::request::{ErrorRequest, ProxyFailure, failure_facts};
use crate::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};
use crate::state::ServerState;

// the request facts the local exception handler needs, the same ones LiteLLM's FastAPI handler reads
#[derive(Clone, Copy)]
pub(super) struct RouteRequest<'request> {
    pub method: &'request Method,
    pub path: &'request str,
    pub headers: &'request HeaderMap,
}

// the HTTP boundary these helpers build is proven by the oracle cases in tools/oracle/cases/management/key-list over HTTP, which nextest never mounts
// FastAPI rejects a malformed query before the endpoint runs, so the wrapper never sees it
#[cfg_attr(test, mutants::skip)]
pub(super) fn validation_response(detail: Vec<QueryIssue>) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(ValidationBody { detail }),
    )
        .into_response()
}

// the canonical ProxyException handler the other routes answer through
#[cfg_attr(test, mutants::skip)]
pub(super) fn failure_response(
    state: &Arc<ServerState>,
    request: RouteRequest<'_>,
    exception: &ProxyException,
) -> Response {
    proxy_exception_response(
        ErrorRequest {
            method: request.method,
            path: request.path,
            headers: request.headers,
            span: None,
            span_logger: None,
            otel_v2: false,
            notices: state.proxy_diagnostics.notices.as_ref(),
            include_call_id_in_error_body: state
                .config
                .sections
                .error_body_call_id
                .include_call_id_in_error_body,
        },
        ProxyFailure::Exception(exception),
    )
}

// the wrapper's auth: the caller's resolved key, or LiteLLM's bare auth when the middleware left none
#[cfg_attr(test, mutants::skip)]
fn management_auth(
    state: &Arc<ServerState>,
    request: RouteRequest<'_>,
    source_key: Option<&UserAPIKeyAuth>,
) -> Result<UserAPIKeyAuth, Response> {
    match default_management_auth(source_key) {
        Ok(auth) => Ok(auth),
        Err(error) => {
            let exception = authentication_error(error.to_string());
            Err(failure_response(state, request, &exception))
        }
    }
}

// B865's wrapper around one key-list handler: no alert, no span and no cached key, as the decorator runs with defaults
#[cfg_attr(test, mutants::skip)]
pub(super) async fn manage<R, Body, Fut>(
    state: &Arc<ServerState>,
    caller: &Option<Extension<AuthContext>>,
    request: RouteRequest<'_>,
    function_name: &'static str,
    body: Body,
) -> Result<R, Response>
where
    R: Serialize + Send + Sync,
    Body: FnOnce(UserAPIKeyAuth) -> Fut + Send,
    Fut: Future<Output = Result<R, ProxyException>> + Send,
{
    let source_key = caller
        .as_ref()
        .and_then(|extension| extension.0.principal.source_key.0.clone());
    let auth = management_auth(state, request, source_key.as_ref())?;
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
    let wrapped =
        management_endpoint_wrapper::<R, ProxyException, _, NoEffects, NoEffects, NoEffects>(
            call,
            deps,
            async move {
                body(body_auth).await.map_err(|error| ManagementFailure {
                    exception: failure_facts(
                        "ProxyException",
                        error.message.clone(),
                        error.code.parse().ok(),
                    ),
                    error,
                })
            },
        );
    // the wrapper future is past clippy's size limit, so it lives on the heap here
    match Box::pin(wrapped).await {
        Ok(response) => Ok(response),
        Err(exception) => Err(failure_response(state, request, &exception)),
    }
}

// the proxy's team lookup, with the cache writes left out: a fresh read still answers the same way
#[cfg_attr(test, mutants::skip)]
pub(super) fn team_lookup(state: &Arc<ServerState>, store: PostgresStore) -> TeamLookup {
    let tracker = Arc::new(DbLookupStallTracker {
        clock: SystemClock,
        last_hit: Mutex::new(None),
    });
    let context = ReadContext {
        default_deadline_seconds: state.config.sections.database_failures.deadline_seconds,
        tracker: Arc::clone(&tracker),
        tasks: TaskTracker::new(),
    };
    let availability = Arc::new(Availability::default());
    let rows = DatabaseTeamStore {
        reader: store.clone(),
        writer: store.clone(),
        availability: Arc::clone(&availability),
        default_deadline_seconds: context.default_deadline_seconds,
        tracker: Arc::clone(&context.tracker),
        tasks: context.tasks.clone(),
    };
    let permission = Arc::new(BoundedPermissionStore {
        table: Arc::new(PermissionTable {
            reader: store.clone(),
            writer: store,
            availability,
            use_writer: false,
        }),
        context,
    });
    TeamLookup {
        cache: Arc::new(UncachedTeam),
        permission_cache: Arc::new(UncachedTeam),
        database: Some(TeamDatabase {
            store: Arc::new(rows),
            permission_reader: Arc::<BoundedPermissionStore<PermissionTable>>::clone(&permission),
            permission_writer: permission,
        }),
        provisioner: None,
        cadence: Arc::new(Cadence::new(100, Arc::new(WallClock))),
        in_memory_ttl: 0,
    }
}

// every read misses and every write is dropped, so a lookup always takes the database path
struct UncachedTeam;

#[async_trait]
impl TeamCache for UncachedTeam {
    #[cfg_attr(test, mutants::skip)]
    async fn read_team(
        &self,
        _key: &str,
    ) -> Result<Option<LiteLLMTeamTableCachedObj>, TeamCacheError> {
        Ok(None)
    }

    async fn write_team(
        &self,
        _key: &str,
        _team: &LiteLLMTeamTableCachedObj,
        _ttl: f64,
    ) -> Result<(), TeamCacheError> {
        Ok(())
    }

    async fn cache_team(
        &self,
        _team_id: &str,
        _team: &mut LiteLLMTeamTableCachedObj,
    ) -> Result<(), TeamCacheError> {
        Ok(())
    }

    #[cfg_attr(test, mutants::skip)]
    async fn read_access_group(
        &self,
        _key: &str,
    ) -> Result<Option<AccessGroupTable>, TeamCacheError> {
        Ok(None)
    }

    async fn cache_access_group(
        &self,
        _access_group_id: &str,
        _table: &AccessGroupTable,
    ) -> Result<(), TeamCacheError> {
        Ok(())
    }
}

#[async_trait]
impl ObjectPermissionCache for UncachedTeam {
    #[cfg_attr(test, mutants::skip)]
    async fn read(&self, _key: &str) -> PermissionAnswer {
        Ok(None)
    }

    async fn write(
        &self,
        _key: &str,
        _permission: &LiteLLMObjectPermissionTable,
        _ttl: f64,
    ) -> Result<(), PermissionCacheError> {
        Ok(())
    }

    #[cfg_attr(test, mutants::skip)]
    fn management_ttl(&self) -> f64 {
        60.0_f64
    }
}
