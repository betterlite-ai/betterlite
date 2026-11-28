use std::collections::BTreeMap;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_mcp::server_payload::PayloadError;
use betterlite_mcp::server_payload::RequestError;
use betterlite_models::decisions::Json as JsonValue;
use serde::Serialize;

use crate::search_tool_routes::body::BodyError;

use super::AdminError;

const INTERNAL_MESSAGE: &str = "Internal server error";
const INTERNAL_TYPE: &str = "internal_server_error";

// FastAPI's request validation issue: one entry of the list under "detail"
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Issue {
    #[serde(rename = "type")]
    pub(crate) kind: &'static str,
    pub(crate) loc: Vec<String>,
    pub(crate) msg: String,
}

// The details LiteLLM answers with: an object, a plain string, FastAPI's issue list, or the generic 500
pub(crate) enum AdminDetail {
    Object(BTreeMap<String, JsonValue>),
    Text(String),
    Issues(Vec<Issue>),
    Validation(BodyError),
    Generic,
}

#[derive(Serialize)]
struct DetailBody {
    detail: BTreeMap<String, JsonValue>,
}

#[derive(Serialize)]
struct TextBody {
    detail: String,
}

#[derive(Serialize)]
struct IssuesBody {
    detail: Vec<Issue>,
}

#[derive(Serialize)]
struct InternalBody {
    error: InternalMessage,
}

#[derive(Serialize)]
struct InternalMessage {
    message: &'static str,
    #[serde(rename = "type")]
    error_type: &'static str,
}

// the HTTPException detail every object-shaped error carries
pub(crate) fn error_object(text: String) -> BTreeMap<String, JsonValue> {
    let mut fields = BTreeMap::new();
    fields.insert(String::from("error"), JsonValue::Text(text));
    fields
}

impl From<RequestError> for AdminError {
    fn from(error: RequestError) -> Self {
        let message = match &error {
            RequestError::Value(text) => format!("Value error, {text}"),
            RequestError::Shape(source) => source.to_string(),
        };
        let issues = vec![Issue {
            kind: "value_error",
            loc: vec![String::from("body")],
            msg: message,
        }];
        Self::InvalidBody { issues }
    }
}

const fn payload_status(error: &PayloadError) -> StatusCode {
    match error {
        PayloadError::UnknownRequiredFields { .. } => StatusCode::INTERNAL_SERVER_ERROR,
        PayloadError::SeparatorInName { .. }
        | PayloadError::DisplayName { .. }
        | PayloadError::ToolPrefix { .. }
        | PayloadError::UpstreamTokenHeader { .. }
        | PayloadError::IdentifierConflict { .. }
        | PayloadError::MissingRequiredFields { .. } => StatusCode::BAD_REQUEST,
    }
}

impl AdminError {
    pub(crate) const fn status(&self) -> StatusCode {
        match self {
            Self::Database(error) => error.status_code(),
            Self::Payload(error) => payload_status(error),
            Self::Body(_) | Self::InvalidBody { .. } => StatusCode::UNPROCESSABLE_ENTITY,
            Self::CreateForbidden
            | Self::ImportForbidden
            | Self::UpdateForbidden
            | Self::DeleteForbidden
            | Self::PublicForbidden { .. } => StatusCode::FORBIDDEN,
            Self::ReservedId { .. }
            | Self::AlreadyExists { .. }
            | Self::Conflict { .. }
            | Self::DiscoveryNotEligible
            | Self::DcrNotAllowed { .. } => StatusCode::BAD_REQUEST,
            Self::NotFoundUpdate { .. }
            | Self::NotFoundDelete { .. }
            | Self::PublicNotFound { .. } => StatusCode::NOT_FOUND,
            Self::CreateFailed { .. }
            | Self::PublicFailed { .. }
            | Self::Lookup(_)
            | Self::Resolve(_)
            | Self::Write(_)
            | Self::Registry(_)
            | Self::Redaction(_)
            | Self::DefaultAuth(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    pub(crate) fn detail(self) -> AdminDetail {
        match self {
            Self::Body(error) => AdminDetail::Validation(error),
            Self::InvalidBody { issues } => AdminDetail::Issues(issues),
            Self::Database(error) => {
                let fields = match error.detail() {
                    Some(fields) => fields,
                    None => error_object(error.to_string()),
                };
                AdminDetail::Object(fields)
            }
            http @ (Self::Payload(_)
            | Self::CreateForbidden
            | Self::ImportForbidden
            | Self::UpdateForbidden
            | Self::DeleteForbidden
            | Self::PublicForbidden { .. }
            | Self::ReservedId { .. }
            | Self::AlreadyExists { .. }
            | Self::Conflict { .. }
            | Self::DiscoveryNotEligible
            | Self::DcrNotAllowed { .. }
            | Self::NotFoundUpdate { .. }
            | Self::NotFoundDelete { .. }
            | Self::CreateFailed { .. }) => AdminDetail::Object(error_object(http.to_string())),
            Self::PublicNotFound { server_id } => {
                AdminDetail::Text(format!("MCP Server with ID {server_id} not found"))
            }
            Self::PublicFailed { message } => AdminDetail::Text(message),
            Self::Lookup(_)
            | Self::Resolve(_)
            | Self::Write(_)
            | Self::Registry(_)
            | Self::Redaction(_)
            | Self::DefaultAuth(_) => AdminDetail::Generic,
        }
    }

    // What a failure span receives in LiteLLM's place: the class, the status and a message with no value in it
    pub(crate) fn facts(&self) -> ExceptionFacts {
        let (class_name, status) = match self {
            Self::Body(_) | Self::InvalidBody { .. } => (
                "RequestValidationError",
                Some(StatusCode::UNPROCESSABLE_ENTITY),
            ),
            Self::Lookup(_)
            | Self::Resolve(_)
            | Self::Write(_)
            | Self::Registry(_)
            | Self::Redaction(_)
            | Self::DefaultAuth(_) => ("Exception", None),
            Self::Database(_)
            | Self::Payload(_)
            | Self::CreateForbidden
            | Self::ImportForbidden
            | Self::UpdateForbidden
            | Self::DeleteForbidden
            | Self::PublicForbidden { .. }
            | Self::ReservedId { .. }
            | Self::AlreadyExists { .. }
            | Self::Conflict { .. }
            | Self::DiscoveryNotEligible
            | Self::DcrNotAllowed { .. }
            | Self::NotFoundUpdate { .. }
            | Self::NotFoundDelete { .. }
            | Self::PublicNotFound { .. }
            | Self::CreateFailed { .. }
            | Self::PublicFailed { .. } => ("HTTPException", Some(self.status())),
        };
        exception_facts(class_name, self.to_string(), status)
    }
}

// Every field named: the fact payload a failure span receives, with the status as its only extra
fn exception_facts(
    class_name: &str,
    message: String,
    status: Option<StatusCode>,
) -> ExceptionFacts {
    let status_code = status.as_ref().map(StatusCode::as_u16);
    ExceptionFacts {
        class_name: class_name.to_owned(),
        class: None,
        message: Some(message),
        code: None,
        status_code,
        response_status_code: status_code,
        llm_provider: None,
        category: None,
        rate_limit_type: None,
        budget_entity_type: None,
        budget_entity_id: None,
        budget_limit: None,
        budget_spend: None,
        proxy_type: None,
        headers: None,
        response_headers: None,
        litellm_response_headers: None,
        traceback_lines: Vec::new(),
    }
}

impl IntoResponse for AdminError {
    fn into_response(self) -> Response {
        let status = self.status();
        let internal = matches!(
            self,
            Self::Lookup(_)
                | Self::Resolve(_)
                | Self::Write(_)
                | Self::Registry(_)
                | Self::Redaction(_)
                | Self::DefaultAuth(_)
        );
        if internal {
            tracing::error!(error = %self, "the MCP server admin request failed");
        }
        match self.detail() {
            AdminDetail::Object(fields) => {
                (status, Json(DetailBody { detail: fields })).into_response()
            }
            AdminDetail::Text(text) => (status, Json(TextBody { detail: text })).into_response(),
            AdminDetail::Issues(issues) => {
                (status, Json(IssuesBody { detail: issues })).into_response()
            }
            AdminDetail::Validation(error) => error.into_response(),
            AdminDetail::Generic => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(InternalBody {
                    error: InternalMessage {
                        message: INTERNAL_MESSAGE,
                        error_type: INTERNAL_TYPE,
                    },
                }),
            )
                .into_response(),
        }
    }
}
