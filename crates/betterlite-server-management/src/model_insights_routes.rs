pub mod error;
mod insights;
pub mod query;
mod tasks;
mod tests;
mod window;
pub mod wire;

use std::sync::Arc;

use axum::extract::{Extension, RawQuery, State};
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use axum::{Json, Router};
use betterlite_db::gateway_request_tracking::GatewayRequestClock;
use betterlite_db::model_usage_reads::{ModelUsageReads, UsageWindow};
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::caller_identity::caller_identity;

use crate::customer_read::scope::customer_activity_is_admin;

use self::error::ModelInsightsError;
use self::query::Metric;

pub const MODEL_INSIGHTS_PATH: &str = "/model-insights";
pub const MODEL_INSIGHT_TASKS_PATH: &str = "/model-insights/tasks";

#[derive(Clone)]
pub struct ModelInsightsState {
    pub reads: Option<Arc<dyn ModelUsageReads>>,
    pub clock: Arc<dyn GatewayRequestClock>,
}

#[derive(Clone, Copy)]
enum InsightReport {
    Models,
    Tasks,
}

impl InsightReport {
    // get_model_insights ranks by tokens and get_model_insight_tasks by spend when no metric is given
    const fn default_metric(self) -> Metric {
        match self {
            Self::Models => Metric::Tokens,
            Self::Tasks => Metric::Spend,
        }
    }
}

// what _resolve_window hands a route once the caller may read deployment-wide usage
struct Admitted<'state> {
    reads: &'state dyn ModelUsageReads,
    window: UsageWindow,
    metric: Metric,
}

pub fn routes(state: ModelInsightsState) -> Router {
    Router::new()
        .route(
            MODEL_INSIGHTS_PATH,
            get(respond).layer(Extension(InsightReport::Models)),
        )
        .route(
            MODEL_INSIGHT_TASKS_PATH,
            get(respond).layer(Extension(InsightReport::Tasks)),
        )
        .with_state(state)
}

async fn respond(
    State(state): State<ModelInsightsState>,
    Extension(report): Extension<InsightReport>,
    caller: Option<Extension<AuthContext>>,
    RawQuery(raw_query): RawQuery,
) -> Result<Response, ModelInsightsError> {
    let admitted = admit(
        &state,
        caller.as_ref(),
        raw_query.as_deref(),
        report.default_metric(),
    )?;
    match report {
        InsightReport::Models => {
            let response =
                insights::respond(admitted.reads, &admitted.window, admitted.metric).await?;
            Ok(Json(response).into_response())
        }
        InsightReport::Tasks => {
            let response = tasks::respond(admitted.reads, admitted.window, admitted.metric).await?;
            Ok(Json(response).into_response())
        }
    }
}

// FastAPI checks the key and the metric literal before the handler; _resolve_window then checks the role, the database and the dates in that order
fn admit<'state>(
    state: &'state ModelInsightsState,
    caller: Option<&Extension<AuthContext>>,
    raw_query: Option<&str>,
    default_metric: Metric,
) -> Result<Admitted<'state>, ModelInsightsError> {
    let Some(Extension(context)) = caller else {
        return Err(ModelInsightsError::Unauthenticated);
    };
    let requested =
        query::decode(raw_query, default_metric).map_err(ModelInsightsError::Validation)?;
    let identity = caller_identity(&context.principal).map_err(ModelInsightsError::Caller)?;
    if !customer_activity_is_admin(identity.user_role.as_deref()) {
        return Err(ModelInsightsError::Forbidden);
    }
    let reads = state
        .reads
        .as_deref()
        .ok_or(ModelInsightsError::NoDatabase)?;
    let window = window::resolve(
        requested.start_date.as_deref(),
        requested.end_date.as_deref(),
        state.clock.utc_now().date_naive(),
    )?;
    Ok(Admitted {
        reads,
        window,
        metric: requested.metric,
    })
}
