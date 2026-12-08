use std::collections::BTreeMap;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_mcp::server_payload::PayloadError;
use betterlite_mcp::server_payload::RequestError;
use betterlite_models::decisions::Json as JsonValue;
use serde::Serialize;

use betterlite_server_base::json_body::BodyError;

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

// The status, response shape and failure-span type each failure takes, decided once
#[derive(Clone, Copy)]
enum FailureClass {
    Validation,
    Database(StatusCode),
    Object(StatusCode),
    Text(StatusCode),
    Internal,
}

impl FailureClass {
    // LiteLLM's exception type for a failure span, and the status the span reports
    const fn exception(self) -> (&'static str, Option<StatusCode>) {
        match self {
            Self::Validation => (
                "RequestValidationError",
                Some(StatusCode::UNPROCESSABLE_ENTITY),
            ),
            Self::Database(status) | Self::Object(status) | Self::Text(status) => {
                ("HTTPException", Some(status))
            }
            Self::Internal => ("Exception", None),
        }
    }
}

impl AdminError {
    const fn class(&self) -> FailureClass {
        match self {
            Self::Body(_) | Self::InvalidBody { .. } => FailureClass::Validation,
            Self::Database(error) => FailureClass::Database(error.status_code()),
            Self::Payload(error) => FailureClass::Object(payload_status(error)),
            Self::CreateForbidden
            | Self::ImportForbidden
            | Self::UpdateForbidden
            | Self::DeleteForbidden
            | Self::PublicForbidden { .. } => FailureClass::Object(StatusCode::FORBIDDEN),
            Self::ReservedId { .. }
            | Self::AlreadyExists { .. }
            | Self::Conflict { .. }
            | Self::DiscoveryNotEligible
            | Self::DcrNotAllowed { .. } => FailureClass::Object(StatusCode::BAD_REQUEST),
            Self::NotFoundUpdate { .. } | Self::NotFoundDelete { .. } => {
                FailureClass::Object(StatusCode::NOT_FOUND)
            }
            Self::PublicNotFound { .. } => FailureClass::Text(StatusCode::NOT_FOUND),
            Self::CreateFailed { .. } => FailureClass::Object(StatusCode::INTERNAL_SERVER_ERROR),
            Self::PublicFailed { .. } | Self::PublicStoreFailed { .. } => {
                FailureClass::Text(StatusCode::INTERNAL_SERVER_ERROR)
            }
            Self::Lookup(_)
            | Self::Resolve(_)
            | Self::Write(_)
            | Self::Registry(_)
            | Self::Redaction(_)
            | Self::DefaultAuth(_) => FailureClass::Internal,
        }
    }

    pub(crate) const fn status(&self) -> StatusCode {
        match self.class() {
            FailureClass::Validation => StatusCode::UNPROCESSABLE_ENTITY,
            FailureClass::Database(status)
            | FailureClass::Object(status)
            | FailureClass::Text(status) => status,
            FailureClass::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    pub(crate) fn detail(self) -> AdminDetail {
        match self {
            Self::Body(error) => AdminDetail::Validation(error),
            Self::InvalidBody { issues } => AdminDetail::Issues(issues),
            Self::Database(error) => {
                let fields = error
                    .detail()
                    .unwrap_or_else(|| error_object(error.to_string()));
                AdminDetail::Object(fields)
            }
            Self::PublicNotFound { server_id } => {
                AdminDetail::Text(format!("MCP Server with ID {server_id} not found"))
            }
            Self::PublicFailed { message } => AdminDetail::Text(message),
            Self::PublicStoreFailed { source } => AdminDetail::Text(source.to_string()),
            Self::Lookup(_)
            | Self::Resolve(_)
            | Self::Write(_)
            | Self::Registry(_)
            | Self::Redaction(_)
            | Self::DefaultAuth(_) => AdminDetail::Generic,
            other @ (Self::Payload(_)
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
            | Self::CreateFailed { .. }) => AdminDetail::Object(error_object(other.to_string())),
        }
    }

    // What a failure span receives in LiteLLM's place: the class, the status and a message with no value in it
    pub(crate) fn facts(&self) -> ExceptionFacts {
        let (class_name, status) = self.class().exception();
        let message = self.to_string();
        exception_facts(class_name, message, status)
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
        if matches!(self.class(), FailureClass::Internal) {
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
