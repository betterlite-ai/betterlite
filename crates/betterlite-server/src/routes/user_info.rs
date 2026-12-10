mod support;
mod usage;

use std::convert::Infallible;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Extension;
use axum::Json;
use axum::Router;
use axum::extract::{RawQuery, State};
use axum::http::Uri;
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use betterlite_auth::auth_invalidation::clock::{
    InvalidationClock, SystemClock as InvalidationSystemClock,
};
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::budget_primitives::window_start::DurationParser;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_logging::otel::service::management::ManagementPayload;
use betterlite_logging::otel::v2_callback::live_span::LiveSpan;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::key_info::spend::OwnedDurations;
use betterlite_server_management::proxy_request_contracts::user::info::{
    UserInfoResponse, UserInfoV2Response,
};
use betterlite_server_management::user_info::source::UserInfoStore;
use betterlite_server_management::user_info::source::postgres::PostgresUserInfoStore;
use jiff::tz::TimeZoneDatabase;
use serde::Serialize;
use tokio_util::task::TaskTracker;

use crate::app::callbacks::telemetry::ManagementTelemetry;
use crate::app::spend::cli_writer_store;
use crate::auth::auth_identity::AuthContext;
use crate::management_effects::wrapper::{
    ManagementCall, ManagementDeps, NoEffects, SystemClock, management_endpoint_wrapper,
};
use crate::management_payload::otel_span::{ManagementSpanDeps, ManagementSpanTransport};
use crate::mcp_toolsets_and_sessions::RequestParentSpan;
use crate::state::ServerState;

use self::usage::{BudgetCounters, CountersSource};

const V1_PATH: &str = "/user/info";
const V2_PATH: &str = "/v2/user/info";

// Both routes share one handler; the URI picks the projection LiteLLM's decorator wraps.
#[derive(Clone, Copy)]
enum Projection {
    V1,
    V2,
}

impl Projection {
    #[cfg_attr(test, mutants::skip)]
    fn of(path: &str) -> Self {
        if path == V2_PATH { Self::V2 } else { Self::V1 }
    }

    #[cfg_attr(test, mutants::skip)]
    const fn function_name(self) -> &'static str {
        match self {
            Self::V1 => "user_info",
            Self::V2 => "user_info_v2",
        }
    }
}

// The two projections return different bodies, so the shared handler serializes whichever ran.
#[derive(Serialize)]
#[serde(untagged)]
enum RouteResponse {
    V1(UserInfoResponse),
    // boxed because the V2 body carries the object-permission row and is far larger than V1
    V2(Box<UserInfoV2Response>),
}

// the B865 span port, erased so a test can carry a recording transport
type ErasedManagementSpan = dyn ManagementSpanTransport<Error = Infallible> + Send + Sync;

struct SpanTransport(Arc<ErasedManagementSpan>);

#[async_trait]
impl ManagementSpanTransport for SpanTransport {
    type Error = Infallible;

    async fn success_hook(
        &self,
        payload: &ManagementPayload,
        parent_otel_span: Option<&LiveSpan>,
    ) -> Result<(), Infallible> {
        self.0.success_hook(payload, parent_otel_span).await
    }

    async fn failure_hook(
        &self,
        payload: &ManagementPayload,
        parent_otel_span: Option<&LiveSpan>,
    ) -> Result<(), Infallible> {
        self.0.failure_hook(payload, parent_otel_span).await
    }
}

#[derive(Clone)]
struct RouteState {
    server: Arc<ServerState>,
    database: Option<Arc<PostgresStore>>,
    store: Option<Arc<dyn UserInfoStore>>,
    lookup: Option<Arc<UserLookup>>,
    counters: Arc<dyn CountersSource>,
    management: Option<Arc<SpanTransport>>,
    clock: Arc<dyn InvalidationClock>,
    durations: Arc<dyn DurationParser + Send + Sync>,
}

// The environment-dependent timezone set resolves once, when the router is built, not per request.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let database = cli_writer_store(state);
    let store = database.as_ref().map(|writer| -> Arc<dyn UserInfoStore> {
        Arc::new(PostgresUserInfoStore {
            store: writer.as_ref().clone(),
        })
    });
    Router::new()
        .route(V1_PATH, get(user_info))
        .route(V2_PATH, get(user_info))
        .with_state(RouteState {
            server: Arc::clone(state),
            database,
            store,
            lookup: state.auth_key_validation.user_lookup(state, None),
            counters: Arc::new(BudgetCounters {
                budget: Arc::clone(&state.virtual_key_auth.central_ports.budget),
            }),
            management: state.callback_loggers.management.as_ref().map(|telemetry| {
                let erased: Arc<ErasedManagementSpan> =
                    Arc::<ManagementTelemetry>::clone(telemetry);
                Arc::new(SpanTransport(erased))
            }),
            clock: Arc::new(InvalidationSystemClock),
            durations: Arc::new(OwnedDurations {
                zones: timezone_database(
                    state
                        .config
                        .sections
                        .user_info
                        .timezone_directory
                        .as_deref(),
                ),
            }),
        })
}

// the config loader resolves TZDIR; a missing or unreadable directory needs no fallback beyond UTC
#[cfg_attr(test, mutants::skip)]
fn timezone_database(directory: Option<&Path>) -> TimeZoneDatabase {
    directory.map_or_else(TimeZoneDatabase::none, |path| {
        TimeZoneDatabase::from_dir(path).unwrap_or_else(|_| TimeZoneDatabase::none())
    })
}

// GET /user/info and GET /v2/user/info: both normalize the raw query, then run their projection.
#[cfg_attr(test, mutants::skip)]
async fn user_info(
    State(state): State<RouteState>,
    uri: Uri,
    (caller, parent): (
        Option<Extension<AuthContext>>,
        Option<Extension<RequestParentSpan>>,
    ),
    Extension(tasks): Extension<TaskTracker>,
    RawQuery(raw): RawQuery,
) -> Response {
    let inputs = match support::route_inputs(caller, raw.as_deref(), state.server.as_ref()) {
        Ok(inputs) => inputs,
        Err(response) => return *response,
    };
    let projection = Projection::of(uri.path());
    let body_settings = &state.server.config.sections.request_body;
    let limits = ApiLimits::default();
    let effects = NoEffects;
    let deps = ManagementDeps {
        alert: Option::<&NoEffects>::None,
        span: ManagementSpanDeps {
            transport: state.management.as_deref(),
            otel_v2_enabled: state.server.callback_loggers.otel_v2_enabled,
            body_settings,
            limits: &limits,
        },
        cache: &effects,
        default_auth: &inputs.default_auth,
        clock: Arc::new(SystemClock),
    };
    let call = ManagementCall {
        function_name: projection.function_name(),
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: inputs.source_key.as_ref(),
        parent_otel_span: parent.as_ref().map(|extension| &extension.0.0),
        http_request: None,
    };
    let outcome = support::Outcome {
        server: state.server.as_ref(),
        database: state.database.as_ref(),
        store: state.store.as_deref(),
        lookup: state.lookup.as_deref(),
        counters: state.counters.counters(),
        auth: &inputs.auth,
        tasks: &tasks,
        durations: &state.durations,
        now: state.clock.now(),
        request: &inputs.request,
        availability: Availability::default(),
    };
    let handler = async {
        support::projection_outcome(&outcome, projection)
            .await
            .map_err(|error| support::failure(outcome.server, &error))
    };
    match Box::pin(management_endpoint_wrapper(call, deps, handler)).await {
        Ok(response) => Json(response).into_response(),
        Err(response) => response,
    }
}

mod tests;
