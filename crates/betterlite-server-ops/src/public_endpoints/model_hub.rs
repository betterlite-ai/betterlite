pub mod error;
pub mod health;
pub mod ports;
pub mod rows;
pub mod spec;

mod tests;

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::Path;
use axum::extract::RawQuery;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse as _;
use axum::response::Response;
use axum::routing::get;
use betterlite_server_management::list_api::execute::FacetCall;
use betterlite_server_management::list_api::execute::ListCall;
use betterlite_server_management::list_api::execute::handle_facet;
use betterlite_server_management::list_api::execute::handle_list;
use betterlite_server_management::list_api::memory::InMemoryListExecutor;
use betterlite_server_management::list_api::plan::query::decode_list_query;
use betterlite_server_management::list_api::plan::types::Scope;
use betterlite_server_management::list_api::problem::ManagementProblem;
use betterlite_server_management::list_api::problem::problem_response;
use betterlite_server_management::management_envelopes::FacetListResponse;
use betterlite_server_management::management_envelopes::ListResponse;
use betterlite_server_management::model_management::group_info::ModelGroupInfoProxy;
use serde::Serialize;

use self::error::FACET_FAILURE_DETAIL;
use self::error::HubProblem;
use self::error::LIST_FAILURE_DETAIL;
use self::error::ModelHubError;
use self::error::NO_ROUTER_DETAIL;
use self::error::hub_problem;
use self::health::attach_legacy_health;
use self::health::health_enricher;
use self::ports::HealthSnapshots;
use self::ports::ModelGroupCatalog;
use self::ports::PublicModelGroups;
use self::rows::cell_rows;
use self::rows::published_rows;
use self::spec::facet_field;
use self::spec::list_spec;

pub const MODEL_HUB_LEGACY_PATH: &str = "/public/model_hub";
pub const MODEL_HUB_PATH: &str = "/public/v1/model_hub";
pub const MODEL_HUB_FACET_PATH: &str = "/public/v1/model_hub/{facet}";

// The live sources the composition supplies: the router, litellm.public_model_groups and the database.
#[derive(Clone)]
pub struct ModelHubState {
    pub catalog: Option<Arc<dyn ModelGroupCatalog>>,
    pub public_model_groups: Arc<dyn PublicModelGroups>,
    pub health: Option<Arc<dyn HealthSnapshots>>,
}

pub fn legacy_model_hub_routes(state: ModelHubState) -> Router {
    Router::new()
        .route(MODEL_HUB_LEGACY_PATH, get(legacy_model_hub))
        .with_state(state)
}

// The composition wraps this router with the key check once; the handlers themselves take no caller.
pub fn v1_model_hub_routes(state: ModelHubState) -> Router {
    Router::new()
        .route(MODEL_HUB_PATH, get(model_hub_list))
        .route(MODEL_HUB_FACET_PATH, get(model_hub_facet))
        .with_state(state)
}

async fn legacy_model_hub(State(state): State<ModelHubState>) -> Response {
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

async fn model_hub_list(
    State(state): State<ModelHubState>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let query = raw_query.as_deref().unwrap_or_default();
    match list_answer(&state, query).await {
        Ok(response) => Json(response).into_response(),
        Err(problem) => problem.into_response(),
    }
}

async fn list_answer(
    state: &ModelHubState,
    raw_query: &str,
) -> Result<ListResponse<ModelGroupInfoProxy>, ManagementProblem> {
    let rows = hub_rows(state, LIST_FAILURE_DETAIL)?;
    let requested = decode_list_query(raw_query.as_bytes());
    let enrich_page = state.health.clone().map(health_enricher);
    let executor = InMemoryListExecutor {
        rows: cell_rows(rows),
        enrich_page,
    };
    let scope = Scope::All;
    handle_list(
        &list_spec(),
        &executor,
        ListCall {
            params: &requested.last_value,
            pairs: &requested.pairs,
            scope: &scope,
            path: MODEL_HUB_PATH,
        },
        |row| row,
    )
    .await
}

async fn model_hub_facet(
    State(state): State<ModelHubState>,
    Path(facet): Path<String>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let Some(field) = facet_field(&facet) else {
        return unknown_facet();
    };
    let query = raw_query.as_deref().unwrap_or_default();
    facet_answer(&state, &facet, field, query.as_bytes())
        .await
        .map_or_else(
            |problem| problem_response(&problem.0),
            |response| Json(response).into_response(),
        )
}

async fn facet_answer(
    state: &ModelHubState,
    facet: &str,
    field: &str,
    raw_query: &[u8],
) -> Result<FacetListResponse, ManagementProblem> {
    let rows = hub_rows(state, FACET_FAILURE_DETAIL)?;
    let requested = decode_list_query(raw_query);
    let executor = InMemoryListExecutor {
        rows: cell_rows(rows),
        enrich_page: None,
    };
    let scope = Scope::All;
    let path = format!("{MODEL_HUB_PATH}/{facet}");
    handle_facet(
        &list_spec(),
        &executor,
        FacetCall {
            params: &requested.last_value,
            pairs: &requested.pairs,
            scope: &scope,
            path: &path,
            field,
        },
    )
    .await
}

fn hub_rows(
    state: &ModelHubState,
    failure: &str,
) -> Result<Vec<ModelGroupInfoProxy>, ManagementProblem> {
    let groups = state.public_model_groups.groups();
    published_rows(state.catalog.as_deref(), groups.as_deref()).map_err(|error| match error {
        ModelHubError::NoRouter => ManagementProblem(hub_problem(HubProblem::NoRouter)),
        ModelHubError::Catalog(source) => {
            tracing::error!(%source, "the public model group catalog failed");
            ManagementProblem(hub_problem(HubProblem::Internal { detail: failure }))
        }
    })
}

fn unknown_facet() -> Response {
    let body = ValidationBody {
        detail: vec![ValidationEntry {
            r#type: "literal_error",
            loc: ["path", "facet"],
            msg: "Input should be 'providers', 'modes' or 'features'",
        }],
    };
    (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
}

#[derive(Serialize)]
struct DetailBody {
    detail: String,
}

#[derive(Serialize)]
struct ValidationBody {
    detail: Vec<ValidationEntry>,
}

#[derive(Serialize)]
struct ValidationEntry {
    r#type: &'static str,
    loc: [&'static str; 2],
    msg: &'static str,
}
