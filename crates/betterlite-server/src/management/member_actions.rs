use self::backend::Backend;
use self::error::ActionError;
use crate::app::spend::cli_writer_store;
use crate::error_body::unauthenticated;
use crate::state::ServerState;
use axum::body::Bytes;
use axum::extract::{Extension, MatchedPath, Path, State};
use axum::http::{HeaderMap, Uri};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use axum::{Json, Router};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_logging::logging_metadata::exception::failure_facts;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_management::list_api::problem::{
    ManagementProblem, reject_unknown_query_params,
};
use betterlite_server_management::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};
use betterlite_server_management::management_envelopes::{ProblemDetail, ResourceResponse};
use betterlite_server_management::team_request_contracts::{
    bulk_members::{
        BulkBudgetUpdateRequest, BulkBudgetUpdateResponse, BulkTeamMemberDeleteRequest,
        BulkTeamMemberDeleteResponse,
    },
    decode_team_request,
};
use chrono::Utc;
use jiff::tz::TimeZoneDatabase;
use serde::Serialize;
use std::collections::BTreeSet;
use std::sync::Arc;
use tokio_util::task::TaskTracker;

mod backend;
mod budget_table;
mod effects;
mod error;
mod tests;
mod transaction;

pub const DELETE_PATH: &str = "/management/v1/teams/{team_id}/members/bulk_delete";
pub const UPDATE_PATH: &str = "/management/v1/teams/{team_id}/members/bulk_update";

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    Router::new()
        .route(DELETE_PATH, post(action))
        .route(UPDATE_PATH, post(action))
        .with_state(Arc::clone(state))
}

enum Input {
    Delete(BulkTeamMemberDeleteRequest),
    Update(BulkBudgetUpdateRequest),
}

#[derive(Serialize)]
#[serde(untagged)]
enum Reply {
    Deleted(BulkTeamMemberDeleteResponse),
    Updated(BulkBudgetUpdateResponse),
}

impl Input {
    const fn function(&self) -> &'static str {
        match self {
            Self::Delete(_) => "bulk_delete_team_members_action",
            Self::Update(_) => "bulk_update_team_member_budgets_action",
        }
    }

    const fn failure(&self) -> &'static str {
        match self {
            Self::Delete(_) => "Failed to remove team members.",
            Self::Update(_) => "Failed to update team member budgets.",
        }
    }

    async fn execute(
        &self,
        backend: &Backend<'_>,
        team_id: &str,
        auth: &UserAPIKeyAuth,
        headers: &HeaderMap,
    ) -> Result<Reply, ActionError> {
        match self {
            Self::Delete(data) => backend
                .delete(team_id, &data.members, auth)
                .await
                .map(|rows| Reply::Deleted(ResourceResponse { data: rows })),
            Self::Update(data) => {
                let changed_by = headers
                    .get("litellm-changed-by")
                    .and_then(|value| value.to_str().ok());
                backend
                    .update(team_id, &data.members, auth, changed_by)
                    .await
                    .map(|rows| Reply::Updated(ResourceResponse { data: rows }))
            }
        }
    }
}

async fn action(
    State(state): State<Arc<ServerState>>,
    caller: Option<Extension<AuthContext>>,
    (Path(team_id), matched, uri, headers): (Path<String>, MatchedPath, Uri, HeaderMap),
    tasks: Option<Extension<TaskTracker>>,
    body: Bytes,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    let prepared = prepare(&state, &matched, &uri, &body);
    let input = match prepared {
        Ok(input) => input,
        Err(problem) => return problem.into_response(),
    };
    let auth = match default_management_auth(context.principal.source_key.0.as_ref()) {
        Ok(auth) => auth,
        Err(_) => {
            return problem(
                500,
                "internal-server-error",
                "Internal server error",
                input.failure(),
            )
            .into_response();
        }
    };
    managed(Call {
        state: &state,
        input: &input,
        auth: &auth,
        team_id: &team_id,
        headers: &headers,
        tasks: tasks.as_ref().map(|Extension(tracker)| tracker),
    })
    .await
}

struct Call<'call> {
    state: &'call Arc<ServerState>,
    input: &'call Input,
    auth: &'call UserAPIKeyAuth,
    team_id: &'call str,
    headers: &'call HeaderMap,
    tasks: Option<&'call TaskTracker>,
}

async fn managed(context: Call<'_>) -> Response {
    let limits = ApiLimits::default();
    let effects = NoEffects;
    let call = ManagementCall {
        function_name: context.input.function(),
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: Some(context.auth),
        parent_otel_span: None,
        http_request: None,
    };
    let deps = no_effect_deps(
        &context.state.config.sections.request_body,
        &limits,
        &effects,
        context.auth,
    );
    let wrapped = management_endpoint_wrapper(call, deps, async {
        dispatch(&context).await.map_err(|error| ManagementFailure {
            exception: failure_facts(
                "ManagementProblem",
                error.0.detail.clone(),
                Some(error.0.status),
            ),
            error,
        })
    });
    match Box::pin(wrapped).await {
        Ok(reply) => Json(reply).into_response(),
        Err(error) => error.into_response(),
    }
}

fn prepare(
    state: &ServerState,
    matched: &MatchedPath,
    uri: &Uri,
    body: &[u8],
) -> Result<Input, ManagementProblem> {
    let names = form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
        .map(|(name, _)| name.into_owned())
        .collect::<Vec<_>>();
    reject_unknown_query_params(&names, &BTreeSet::new())?;
    let value = decode_team_request(body).map_err(|error| {
        problem(
            422,
            "invalid-request-body",
            "Invalid request body",
            &error.to_string(),
        )
    })?;
    let decoded = if matched.as_str() == DELETE_PATH {
        BulkTeamMemberDeleteRequest::from_value(&value.json).map(Input::Delete)
    } else {
        let now = Utc::now();
        BulkBudgetUpdateRequest::from_value(
            &value.json,
            &state.config.sections.budget_reset,
            ResetClocks {
                reset_now: now,
                calendar_now: now,
                calendar_timezone: None,
            },
            &TimeZoneDatabase::bundled(),
        )
        .map(Input::Update)
    };
    decoded.map_err(|error| {
        problem(
            422,
            "invalid-request-body",
            "Invalid request body",
            &error.to_string(),
        )
    })
}

async fn dispatch(call: &Call<'_>) -> Result<Reply, ManagementProblem> {
    let store = cli_writer_store(call.state).ok_or_else(|| {
        problem(
            503,
            "database-not-connected",
            "Database not connected",
            CommonProxyErrors::DbNotConnectedError.as_str(),
        )
    })?;
    let tracker = call
        .tasks
        .ok_or_else(|| ActionError::Unavailable.response(call.input.failure()))?;
    let backend = Backend {
        state: call.state,
        store: &store,
        tasks: tracker,
    };
    call.input
        .execute(&backend, call.team_id, call.auth, call.headers)
        .await
        .map_err(|error| error.response(call.input.failure()))
}

fn problem(status: u16, kind: &str, title: &str, detail: &str) -> ManagementProblem {
    ManagementProblem(ProblemDetail {
        r#type: format!("urn:litellm:error:{kind}"),
        title: title.to_owned(),
        status,
        detail: detail.to_owned(),
        allowed: None,
    })
}
