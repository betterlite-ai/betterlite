use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;

use crate::spend::totals::responses::detail_error;

use super::aggregate::{AggregateError, ProviderSpendError};
use super::store::ActivityStoreError;

pub(super) const MISSING_DATES: &str = "Please provide start_date and end_date";

#[derive(Clone, Copy, Debug)]
pub(super) enum Route {
    Activity,
    ModelActivity,
    Provider,
}

impl Route {
    // the status the handler's catch block answers: activity 400, model activity 500, provider 400
    pub(super) const fn caught_status(self) -> StatusCode {
        match self {
            Self::Activity | Self::Provider => StatusCode::BAD_REQUEST,
            Self::ModelActivity => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    // the status the inner helper raises for a missing user id; the outer catch prints it as str(e)
    pub(super) const fn missing_user_status(self) -> u16 {
        match self {
            Self::Activity | Self::ModelActivity => 500_u16,
            Self::Provider => 400_u16,
        }
    }
}

// the two ways the dates can fail before the database check
#[derive(Clone, Copy, Debug)]
pub(super) enum RequestFailure {
    MissingDates,
    Malformed,
}

// every failure inside the handler's try block, rendered as str(e) under the route's caught status
#[derive(Debug, thiserror::Error)]
pub(super) enum CaughtError {
    #[error("{raised}: {{'error': 'No user_id found'}}")]
    MissingUser { raised: u16 },
    #[error(transparent)]
    Identity(#[from] serde_json::Error),
    #[error(transparent)]
    Store(#[from] ActivityStoreError),
    #[error(transparent)]
    Aggregate(#[from] AggregateError),
    #[error(transparent)]
    ProviderSpend(#[from] ProviderSpendError),
}

#[derive(Serialize)]
struct InternalMessage {
    message: &'static str,
    #[serde(rename = "type")]
    kind: &'static str,
}

#[derive(Serialize)]
struct InternalBody {
    error: InternalMessage,
}

// otel_unhandled_exception_handler renders the date parse, which runs outside the try, as this one internal error body
fn internal_error() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(InternalBody {
            error: InternalMessage {
                message: "Internal server error",
                kind: "internal_server_error",
            },
        }),
    )
        .into_response()
}

// the handlers' failure path; the box keeps their Err one pointer wide for the lint table
pub(super) struct RouteFailure(Box<Response>);

impl From<Response> for RouteFailure {
    fn from(response: Response) -> Self {
        Self(Box::new(response))
    }
}

impl IntoResponse for RouteFailure {
    fn into_response(self) -> Response {
        *self.0
    }
}

pub(super) fn request_failure(failure: RequestFailure) -> RouteFailure {
    let response = match failure {
        RequestFailure::MissingDates => detail_error(StatusCode::BAD_REQUEST, MISSING_DATES),
        RequestFailure::Malformed => internal_error(),
    };
    RouteFailure::from(response)
}
