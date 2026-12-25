use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::RawQuery;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use axum::{Json, Router};
use betterlite_error::envelope::DetailBody;
use betterlite_error::proxy_exception::body::ProxyErrorBody;
use betterlite_router::classifier_verdict::rubric::ClassificationRubric;
use betterlite_server_management::model_prompt_preview::preview::{
    DefaultPromptQuery, PreviewError, default_prompt, preview,
};
use betterlite_server_management::model_prompt_preview::request::{
    DEFAULT_CONTEXT_WINDOW_SIZE, PreviewRequest,
};
use serde::Deserialize as _;
use serde::Serialize;
use serde::de::value::{Error as ValueError, StrDeserializer};

use crate::state::ServerState;
use crate::tracing_routes::router::ValidationIssue;
use betterlite_server_base::json_body::decode_body;

const PATH: &str = "/auto_router/classifier/default_prompt";
const CONTEXT_WINDOW_SIZE: &str = "context_window_size";
const TIER_LABELS: &str = "tier_labels";
const CLASSIFICATION_RUBRIC: &str = "classification_rubric";

const INT_PARSING: &str = "Input should be a valid integer, unable to parse string as an integer";
const RUBRIC_ENUM: &str = "Input should be 'legacy', 'agentic', 'chat' or 'business'";

#[derive(Serialize)]
struct PromptResponse {
    system_prompt: String,
}

#[derive(Serialize)]
struct ErrorEnvelope {
    error: ProxyErrorBody,
}

struct QueryValues {
    context_window_size: Option<i64>,
    tier_labels: Option<String>,
    classification_rubric: Option<ClassificationRubric>,
}

enum QueryError {
    ContextWindowSize,
    ClassificationRubric,
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(_state: &Arc<ServerState>) -> Router {
    // both transports serve the one path LiteLLM mounts, with the method picking the handler
    Router::new().route(PATH, get(get_prompt).post(post_preview))
}

// get_auto_router_classifier_default_prompt: the query binds as FastAPI would, then the endpoint body runs
async fn get_prompt(RawQuery(raw_query): RawQuery) -> Response {
    let raw = raw_query.as_deref().unwrap_or_default();
    let values = match parse_query(raw) {
        Ok(values) => values,
        Err(QueryError::ContextWindowSize) => {
            return query_failure(CONTEXT_WINDOW_SIZE, "int_parsing", INT_PARSING);
        }
        Err(QueryError::ClassificationRubric) => {
            return query_failure(CLASSIFICATION_RUBRIC, "enum", RUBRIC_ENUM);
        }
    };
    let query = DefaultPromptQuery {
        context_window_size: values
            .context_window_size
            .unwrap_or(DEFAULT_CONTEXT_WINDOW_SIZE),
        tier_labels: values.tier_labels.as_deref(),
        classification_rubric: values.classification_rubric,
    };
    match default_prompt(&query) {
        Ok(prompt) => Json(PromptResponse {
            system_prompt: prompt,
        })
        .into_response(),
        Err(error) => proxy_failure(&error),
    }
}

// FastAPI keeps the last occurrence of a repeated scalar query parameter and validates only that one
fn parse_query(raw: &str) -> Result<QueryValues, QueryError> {
    let mut window_text = None;
    let mut tier_labels = None;
    let mut rubric_text = None;
    for (key, value) in form_urlencoded::parse(raw.as_bytes()) {
        match key.as_ref() {
            CONTEXT_WINDOW_SIZE => window_text = Some(value.into_owned()),
            TIER_LABELS => tier_labels = Some(value.into_owned()),
            CLASSIFICATION_RUBRIC => rubric_text = Some(value.into_owned()),
            _ => {}
        }
    }
    let context_window_size = match window_text {
        Some(number) => Some(
            number
                .parse::<i64>()
                .map_err(|_integer| QueryError::ContextWindowSize)?,
        ),
        None => None,
    };
    let classification_rubric = match rubric_text.as_deref() {
        Some(text) => {
            let Ok(rubric) =
                ClassificationRubric::deserialize(StrDeserializer::<ValueError>::new(text))
            else {
                return Err(QueryError::ClassificationRubric);
            };
            Some(rubric)
        }
        None => None,
    };
    Ok(QueryValues {
        context_window_size,
        tier_labels,
        classification_rubric,
    })
}

// preview_auto_router_classifier_prompt: the body binds through the same normalization the request model runs
async fn post_preview(body: Bytes) -> Response {
    let request: PreviewRequest = match decode_body(&body) {
        Ok(request) => request,
        Err(error) => return error.into_response(),
    };
    match preview(&request) {
        Ok(prompt) => Json(PromptResponse {
            system_prompt: prompt,
        })
        .into_response(),
        Err(error) => proxy_failure(&error),
    }
}

fn query_failure(parameter: &'static str, kind: &'static str, msg: &'static str) -> Response {
    let body = DetailBody {
        detail: vec![ValidationIssue {
            kind,
            loc: vec!["query".to_owned(), parameter.to_owned()],
            msg,
        }],
    };
    (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
}

// Each owned failure is a ProxyException the dashboard reads by type, param and code
fn proxy_failure(error: &PreviewError) -> Response {
    let failure = error.response();
    let status = StatusCode::from_u16(failure.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = ProxyErrorBody {
        message: error.to_string(),
        error_type: failure.error_type.to_string(),
        param: failure.param,
        code: failure.code,
        provider_specific_fields: BTreeMap::new(),
    };
    (status, Json(ErrorEnvelope { error: body })).into_response()
}

mod tests;
