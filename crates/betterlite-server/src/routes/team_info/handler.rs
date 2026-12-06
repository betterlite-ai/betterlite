use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Extension;
use axum::Json;
use axum::extract::{RawQuery, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::model_budget_values::budget_config::BudgetRuntime;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::body::ProxyErrorBody;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::team_access::access::{OrgRoles, TeamAccess};
use betterlite_server_base::team_access::error::TeamAccessError;
use betterlite_server_management::team_info::error::TeamInfoError;
use betterlite_server_management::team_info::response::{
    MemberBudgetSource, TeamBudgetPolicy, TeamInfoResponse,
};
use betterlite_server_management::team_info::source::postgres::PostgresTeamInfoStore;
use betterlite_server_management::team_info::{
    NoSpendCache, TeamInfoRequest, team_info as run_team_info,
};
use betterlite_server_management::team_limits::durations::ZoneDurations;
use betterlite_server_spend::team_budget_source::{
    TeamMemberBudgetSource, member_budget_source as server_member_budget_source,
    team_default_budget_id,
};
use chrono::Utc;
use jiff::tz::TimeZoneDatabase;
use serde::Serialize;

use crate::auth::auth_identity::AuthContext;
use crate::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};

use super::TeamInfoState;
use super::query::{self, TeamInfoQuery};

mod tests;

// Team membership is the only scope read here, so a missing lookup denies instead of reaching an org.
struct NoOrgRoles;

#[async_trait]
impl OrgRoles for NoOrgRoles {
    async fn is_org_admin(
        &self,
        _user_id: &str,
        _organization_id: &str,
    ) -> Result<bool, TeamAccessError> {
        Ok(false)
    }
}

// B10151's two decisions reach the endpoint through a port, since spend depends on management.
struct SpendBudgetPolicy;

impl TeamBudgetPolicy for SpendBudgetPolicy {
    fn default_budget_id<'metadata>(
        &self,
        metadata: Option<&'metadata BTreeMap<String, JsonData>>,
    ) -> Option<&'metadata str> {
        team_default_budget_id(metadata)
    }

    fn member_budget_source(
        &self,
        budget_id: Option<&str>,
        default_budget_id: Option<&str>,
    ) -> MemberBudgetSource {
        match server_member_budget_source(budget_id, default_budget_id) {
            TeamMemberBudgetSource::TeamDefault => MemberBudgetSource::TeamDefault,
            TeamMemberBudgetSource::Custom => MemberBudgetSource::Custom,
            TeamMemberBudgetSource::NoBudget => MemberBudgetSource::NoBudget,
        }
    }
}

// B865's wrapper around /team/info: no alert, no span and no cached key, as the decorator runs with defaults
fn manage<'handler, R, Call, Fut>(
    caller: Option<Extension<AuthContext>>,
    function_name: &'static str,
    body: Call,
) -> Pin<Box<dyn Future<Output = Result<R, TeamInfoError<Infallible>>> + Send + 'handler>>
where
    R: Serialize + Send + Sync + 'handler,
    Call: FnOnce(UserAPIKeyAuth) -> Fut + Send + 'handler,
    Fut: Future<Output = Result<R, TeamInfoError<Infallible>>> + Send + 'handler,
{
    Box::pin(async move {
        let source_key = caller.and_then(|extension| extension.0.principal.source_key.0);
        let auth = default_management_auth(source_key.as_ref()).map_err(TeamInfoError::Auth)?;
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
        let wrapped = management_endpoint_wrapper::<
            R,
            TeamInfoError<Infallible>,
            _,
            NoEffects,
            NoEffects,
            NoEffects,
        >(call, deps, async move {
            body(body_auth).await.map_err(to_management_failure)
        });
        Box::pin(wrapped).await
    })
}

fn to_management_failure(
    error: TeamInfoError<Infallible>,
) -> ManagementFailure<TeamInfoError<Infallible>> {
    ManagementFailure {
        exception: error.facts(),
        error,
    }
}

async fn run(
    state: &TeamInfoState,
    query: &TeamInfoQuery,
    caller: &UserAPIKeyAuth,
) -> Result<TeamInfoResponse, TeamInfoError<Infallible>> {
    let lookup = state
        .server
        .auth_key_validation
        .user_lookup(&state.server, None);
    let access = match lookup {
        Some(users) => TeamAccess::from(users),
        None => TeamAccess {
            org_roles: Arc::new(NoOrgRoles),
        },
    };
    let database = state.store.as_deref().map(|store| PostgresTeamInfoStore {
        store,
        availability: &state.availability,
    });
    let zones = TimeZoneDatabase::from_env();
    let durations = ZoneDurations { database: &zones };
    let runtime = BudgetRuntime {
        durations: &durations,
        now: Utc::now(),
    };
    let policy = SpendBudgetPolicy;
    let request = TeamInfoRequest {
        team_id: query.team_id.as_deref(),
        key_limit: query.key_limit,
        caller,
        access: &access,
        general_settings: &state.general_settings,
        budget_policy: &policy,
        runtime,
    };
    run_team_info(request, database.as_ref(), None::<&NoSpendCache>).await
}

pub(crate) async fn team_info(
    State(state): State<Arc<TeamInfoState>>,
    caller: Option<Extension<AuthContext>>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let parsed = match query::parse(raw_query.as_deref()) {
        Ok(parsed) => parsed,
        Err(failure) => return query::failure(failure),
    };
    let outcome = manage(caller, "team_info", move |auth| async move {
        run(&state, &parsed, &auth).await
    })
    .await;
    match outcome {
        Ok(response) => Json(response).into_response(),
        Err(error) => {
            tracing::error!(
                error = %error,
                traceback = %error.traceback(),
                "litellm.proxy.management_endpoints.team_endpoints.py::team_info - Exception occurred"
            );
            error_response(error)
        }
    }
}

#[derive(Serialize)]
struct ProxyErrorEnvelope {
    error: ProxyErrorBody,
}

fn error_response(error: TeamInfoError<Infallible>) -> Response {
    let exception = error.into_proxy_exception();
    let status = status_from_code(&exception.code);
    (
        status,
        Json(ProxyErrorEnvelope {
            error: exception.to_body(),
        }),
    )
        .into_response()
}

fn status_from_code(code: &str) -> StatusCode {
    code.parse::<u16>()
        .ok()
        .and_then(|value| StatusCode::from_u16(value).ok())
        .unwrap_or(StatusCode::BAD_REQUEST)
}
