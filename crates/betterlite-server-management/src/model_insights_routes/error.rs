use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_db::model_usage_reads::ModelUsageReadError;
use betterlite_error::envelope::DetailBody;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_server_base::error_body::unauthenticated;

use crate::organization_update::error::internal_error;
use crate::user_activity::query::QueryIssues;

const FORBIDDEN_DETAIL: &str = "Only proxy admins can view deployment-wide model insights";
const DATE_FORMAT_DETAIL: &str = "Dates must use YYYY-MM-DD";
const RANGE_DETAIL: &str = "Date range must be between 1 and 365 days";

#[derive(Debug, thiserror::Error)]
pub enum ModelInsightsError {
    #[error("the request carries no authenticated caller")]
    Unauthenticated,
    #[error("the query parameters are invalid")]
    Validation(QueryIssues),
    #[error("{FORBIDDEN_DETAIL}")]
    Forbidden,
    #[error("{}", CommonProxyErrors::DbNotConnectedError.as_str())]
    NoDatabase,
    #[error("{DATE_FORMAT_DETAIL}")]
    DateFormat,
    #[error("{RANGE_DETAIL}")]
    Range,
    #[error("the default start date falls before the first representable day")]
    StartBeforeYearOne,
    #[error("a model insight total overflows the decimal range")]
    Overflow,
    #[error("the caller's role could not be read")]
    Caller(#[source] serde_json::Error),
    #[error("the model usage read failed")]
    Read(#[from] ModelUsageReadError),
}

// The HTTPExceptions answer their detail; any other failure is an unhandled exception and gets the proxy's generic 500 body
impl IntoResponse for ModelInsightsError {
    fn into_response(self) -> Response {
        let (status, detail) = match self {
            Self::Unauthenticated => return unauthenticated(),
            Self::Validation(issues) => {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(DetailBody { detail: issues.0 }),
                )
                    .into_response();
            }
            Self::Forbidden => (StatusCode::FORBIDDEN, FORBIDDEN_DETAIL),
            Self::NoDatabase => (
                StatusCode::INTERNAL_SERVER_ERROR,
                CommonProxyErrors::DbNotConnectedError.as_str(),
            ),
            Self::DateFormat => (StatusCode::BAD_REQUEST, DATE_FORMAT_DETAIL),
            Self::Range => (StatusCode::BAD_REQUEST, RANGE_DETAIL),
            Self::StartBeforeYearOne | Self::Overflow | Self::Caller(_) | Self::Read(_) => {
                return internal_error();
            }
        };
        (status, Json(DetailBody { detail })).into_response()
    }
}
