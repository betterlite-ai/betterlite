use std::collections::BTreeMap;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_auth::auth_team_lookup::error::{Detail, TeamLookupError};
use betterlite_models::decisions::Json as JsonValue;
use serde::Serialize;

use betterlite_server_base::proxy_helpers::checks::ProxyCheckError;

// A FastAPI HTTPException: the status it raises and whether its detail is a string or an object
#[derive(Debug)]
pub(crate) enum HttpRefusal {
    Text {
        status: StatusCode,
        detail: String,
    },
    Object {
        status: StatusCode,
        detail: BTreeMap<String, JsonValue>,
    },
}

impl HttpRefusal {
    pub(crate) fn from_database(error: &ProxyCheckError) -> Self {
        let status = error.status_code();
        let detail = error.detail().unwrap_or_else(|| {
            BTreeMap::from([("error".to_owned(), JsonValue::Text(error.to_string()))])
        });
        Self::Object { status, detail }
    }

    pub(crate) fn object(status: StatusCode, detail: BTreeMap<String, String>) -> Self {
        let fields = detail
            .into_iter()
            .map(|(name, text)| (name, JsonValue::Text(text)))
            .collect();
        Self::Object {
            status,
            detail: fields,
        }
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum DetailBody {
    Text { detail: String },
    Object { detail: BTreeMap<String, JsonValue> },
}

impl IntoResponse for HttpRefusal {
    fn into_response(self) -> Response {
        match self {
            Self::Text { status, detail } => {
                (status, Json(DetailBody::Text { detail })).into_response()
            }
            Self::Object { status, detail } => {
                (status, Json(DetailBody::Object { detail })).into_response()
            }
        }
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum TeamDetail {
    Text(String),
    Error { error: String },
}

#[derive(Serialize)]
struct TeamDetailBody {
    detail: TeamDetail,
}

// The team lookup re-raises its HTTPException unchanged, and every other failure is a plain 500
pub(crate) fn team_refusal(team: &TeamLookupError) -> Response {
    let message = team.to_string();
    let (code, detail) = match team.http() {
        Some((status_code, Detail::Error)) => (status_code, TeamDetail::Error { error: message }),
        Some((status_code, Detail::Text)) => (status_code, TeamDetail::Text(message)),
        None => (500_u16, TeamDetail::Text(message)),
    };
    let status = StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(TeamDetailBody { detail })).into_response()
}
