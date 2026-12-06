use axum::Json;
use axum::extract::{Extension, RawQuery, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use serde::Serialize;

use crate::auth::auth_identity::AuthContext;
use crate::cache_activity_routes::date::parse_date;
use crate::cache_activity_routes::error::DATABASE_MISSING_ERROR;
use crate::spend::totals::responses::detail_error;
use crate::tracing_routes::router::unauthenticated;

use super::error::{MISSING_DATES, internal_error};
use super::query::decode_chart_query;
use super::rows::{
    DeploymentExceptionChart, DeploymentExceptionDay, DeploymentExceptionRow, ExceptionChart,
    ExceptionDay, ExceptionRow,
};
use super::state::DiagnosticsState;
use super::store::ChartRequest;

const TOP_DEPLOYMENTS: usize = 10;

// the two exception charts differ only in grouping and in the status their catch block answers
#[derive(Clone, Copy)]
pub(super) enum ChartRoute {
    Deployment,
    Exceptions,
}

impl ChartRoute {
    // get_global_activity_exceptions catches into 400, the per-deployment chart into 500
    pub(super) const fn caught_status(self) -> StatusCode {
        match self {
            Self::Deployment => StatusCode::INTERNAL_SERVER_ERROR,
            Self::Exceptions => StatusCode::BAD_REQUEST,
        }
    }
}

#[derive(Clone, Debug)]
struct ChartInput {
    model_group: String,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
}

#[derive(Clone, Copy, Debug)]
enum ChartFailure {
    MissingModelGroup,
    MissingDates,
    MalformedDates,
}

#[derive(Serialize)]
struct ValidationIssue {
    #[serde(rename = "type")]
    kind: &'static str,
    loc: [&'static str; 2],
    msg: &'static str,
}

#[derive(Serialize)]
struct ValidationBody {
    detail: [ValidationIssue; 1],
}

// FastAPI validates model_group first, then the handler checks the dates before the database
fn chart_input(raw: &[u8]) -> Result<ChartInput, ChartFailure> {
    let query = decode_chart_query(raw);
    let Some(model_group) = query.model_group else {
        return Err(ChartFailure::MissingModelGroup);
    };
    let (Some(start_text), Some(end_text)) =
        (query.start_date.as_deref(), query.end_date.as_deref())
    else {
        return Err(ChartFailure::MissingDates);
    };
    let (Some(start), Some(end)) = (parse_date(start_text), parse_date(end_text)) else {
        return Err(ChartFailure::MalformedDates);
    };
    Ok(ChartInput {
        model_group,
        start,
        end,
    })
}

// FastAPI rejects the missing required model_group query parameter before the handler runs
fn chart_failure(failure: ChartFailure) -> Response {
    match failure {
        ChartFailure::MissingModelGroup => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(ValidationBody {
                detail: [ValidationIssue {
                    kind: "missing",
                    loc: ["query", "model_group"],
                    msg: "Field required",
                }],
            }),
        )
            .into_response(),
        ChartFailure::MissingDates => detail_error(StatusCode::BAD_REQUEST, MISSING_DATES),
        ChartFailure::MalformedDates => internal_error(),
    }
}

pub(super) async fn exceptions_respond(
    State(state): State<DiagnosticsState>,
    Extension(route): Extension<ChartRoute>,
    identity: Option<Extension<AuthContext>>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    if identity.is_none() {
        return unauthenticated();
    }
    let input = match chart_input(raw_query.unwrap_or_default().as_bytes()) {
        Ok(input) => input,
        Err(failure) => return chart_failure(failure),
    };
    chart_answer(&state, &input, route).await
}

async fn chart_answer(state: &DiagnosticsState, input: &ChartInput, route: ChartRoute) -> Response {
    let Some(store) = state.store.as_deref() else {
        return detail_error(route.caught_status(), DATABASE_MISSING_ERROR);
    };
    let request = ChartRequest {
        start: input.start,
        end: input.end,
        model_group: &input.model_group,
    };
    match route {
        ChartRoute::Deployment => match store.deployment_exceptions(request).await {
            Ok(None) => Json(Vec::<DeploymentExceptionChart>::new()).into_response(),
            Ok(Some(rows)) => match deployment_chart(&rows) {
                Ok(chart) => Json(chart).into_response(),
                Err(error) => detail_error(route.caught_status(), &error.to_string()),
            },
            Err(error) => detail_error(route.caught_status(), &error.to_string()),
        },
        ChartRoute::Exceptions => match store.exceptions(request).await {
            Ok(None) => Json(Vec::<ExceptionChart>::new()).into_response(),
            Ok(Some(rows)) => match exception_chart(&rows) {
                Ok(chart) => Json(chart).into_response(),
                Err(error) => detail_error(route.caught_status(), &error.to_string()),
            },
            Err(error) => detail_error(route.caught_status(), &error.to_string()),
        },
    }
}

#[derive(Debug, thiserror::Error)]
enum ChartError {
    #[error("summing the exception counts overflowed i64's range")]
    CountOverflow,
}

// the dict is insertion ordered, so a tie in the stable descending sort keeps the deployment that appeared first
fn deployment_chart(
    rows: &[DeploymentExceptionRow],
) -> Result<Vec<DeploymentExceptionChart>, ChartError> {
    let mut deployments: IndexMap<String, DeploymentExceptionChart> = IndexMap::new();
    for row in rows {
        let chart =
            deployments
                .entry(row.api_base.clone())
                .or_insert_with(|| DeploymentExceptionChart {
                    api_base: row.api_base.clone(),
                    daily_data: Vec::new(),
                    sum_num_rate_limit_exceptions: 0,
                });
        chart.daily_data.push(DeploymentExceptionDay {
            api_base: row.api_base.clone(),
            date: row.date.format("%b %d").to_string(),
            num_rate_limit_exceptions: row.num_rate_limit_exceptions,
        });
        chart.sum_num_rate_limit_exceptions = chart
            .sum_num_rate_limit_exceptions
            .checked_add(row.num_rate_limit_exceptions)
            .ok_or(ChartError::CountOverflow)?;
    }
    let mut ranked: Vec<DeploymentExceptionChart> = deployments.into_values().collect();
    ranked.sort_by(|left, right| {
        right
            .sum_num_rate_limit_exceptions
            .cmp(&left.sum_num_rate_limit_exceptions)
    });
    ranked.truncate(TOP_DEPLOYMENTS);
    for chart in &mut ranked {
        chart
            .daily_data
            .sort_by(|left, right| left.date.cmp(&right.date));
    }
    Ok(ranked)
}

fn exception_chart(rows: &[ExceptionRow]) -> Result<ExceptionChart, ChartError> {
    let mut daily_data: Vec<ExceptionDay> = rows
        .iter()
        .map(|row| ExceptionDay {
            date: row.date.format("%b %d").to_string(),
            num_rate_limit_exceptions: row.num_rate_limit_exceptions,
        })
        .collect();
    daily_data.sort_by(|left, right| left.date.cmp(&right.date));
    let mut sum_num_rate_limit_exceptions: i64 = 0;
    for row in rows {
        sum_num_rate_limit_exceptions = sum_num_rate_limit_exceptions
            .checked_add(row.num_rate_limit_exceptions)
            .ok_or(ChartError::CountOverflow)?;
    }
    Ok(ExceptionChart {
        daily_data,
        sum_num_rate_limit_exceptions,
    })
}
