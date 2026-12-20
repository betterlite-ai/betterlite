use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse as _;
use axum::response::Response;
use betterlite_server_management::list_api::problem::problem_response;
use betterlite_server_management::model_management::group_info::ModelGroupInfoProxy;
use serde::Serialize;

use super::ModelHubState;
use super::error::HubProblem;
use super::error::LIST_FAILURE_DETAIL;
use super::error::ModelHubError;
use super::error::NO_ROUTER_DETAIL;
use super::error::hub_problem;
use super::health::attach_legacy_health;
use super::rows::published_rows;

pub async fn legacy_model_hub(State(state): State<ModelHubState>) -> Response {
    match legacy_answer(&state).await {
        Ok(rows) => Json(rows).into_response(),
        Err(ModelHubError::NoRouter) => {
            let body = DetailBody {
                detail: NO_ROUTER_DETAIL.to_owned(),
            };
            (StatusCode::BAD_REQUEST, Json(body)).into_response()
        }
        Err(error) => {
            tracing::error!(%error, "the legacy public model hub failed");
            problem_response(&hub_problem(HubProblem::Internal {
                detail: LIST_FAILURE_DETAIL,
            }))
        }
    }
}

async fn legacy_answer(state: &ModelHubState) -> Result<Vec<ModelGroupInfoProxy>, ModelHubError> {
    let groups = state.public_model_groups.groups();
    let mut rows = published_rows(state.catalog.as_deref(), groups.as_deref())?;
    if let Some(health) = state.health.as_deref() {
        let checks = health.latest().await;
        attach_legacy_health(&mut rows, &checks);
    }
    Ok(rows)
}

#[derive(Serialize)]
struct DetailBody {
    detail: String,
}
