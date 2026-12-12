use axum::Json;
use axum::http::{HeaderValue, header::RETRY_AFTER, request::Parts};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::vector_search_execution::error::SearchError;
use betterlite_core::api::vector_store_http_create_read::error::CreateReadError;
use betterlite_core::api::vector_store_http_write::error::WriteError;
use betterlite_core::api::vector_store_search::error::{
    SdkRaise, VectorStoreSearchError as SdkError, failure,
};
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json as Field;
use betterlite_openai::openai_base_config::Object;
use chrono::Utc;

use super::{Routes, Stores, sdk};
use crate::api::fine_tuning_reply::success_headers;
use crate::api::responses_read_routes::error::{failure_response, pre_call_failure};
use crate::api::responses_read_routes::processor::ProviderFailure;
use crate::api::vector_file_routes::failure::{detail_response, internal_error};
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::{PreCall as _, PreCallInput};
use crate::state::ServerState;

pub(super) async fn run(
    state: &Routes,
    stores: &Stores,
    key: &UserAPIKeyAuth,
    request: &Parts,
    (route_type, data): (RouteType, Object),
) -> Response {
    let version = state.version.as_deref();
    let caller_metadata = data.get("metadata").cloned();
    let input = PreCallInput {
        data,
        request,
        key,
        route_type,
        version,
        model: None,
        skip_guardrails: false,
    };
    let mut processed = match state.step.pre_call(input).await {
        Ok(admitted) => admitted,
        Err(error) => return pre_call_failure(error),
    };
    // Processing adds proxy-only metadata that must stay out of an upstream store.
    processed.data.remove("metadata");
    if let Some(metadata) = caller_metadata {
        processed.data.insert("metadata".to_owned(), metadata);
    }
    let args = match serde_json::from_value(JsonValue::Object(processed.data)) {
        Ok(fields) => fields,
        Err(error) => return detail_response(400, &error.to_string()),
    };
    let task = invoke(
        &state.server,
        stores,
        route_type,
        args,
        &mut processed.logging,
    );
    let result = Box::pin(task).await;
    let id = processed.logging.litellm_call_id.as_str();
    let body = match result {
        Ok(output) => output,
        Err(error) => return sdk_failure(&state.server, &error, Some(id)),
    };
    success(state, key, id, body)
}

fn success(state: &Routes, key: &UserAPIKeyAuth, id: &str, body: Field) -> Response {
    let version = state.version.as_deref();
    let timing = state.server.config.sections.detailed_timing;
    let Ok(mut headers) = success_headers(version.unwrap_or_default(), timing, key, &Object::new())
    else {
        return internal_error();
    };
    if let Ok(value) = HeaderValue::from_str(id) {
        headers.insert("x-litellm-call-id", value);
    }
    (headers, Json(body)).into_response()
}

async fn invoke(
    server: &ServerState,
    stores: &Stores,
    route: RouteType,
    args: sdk::Arguments,
    logging: &mut LoggingState,
) -> Result<Field, SdkError> {
    let env = PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision {
            content: false,
            key_info: false,
        },
        redactor: &server.executor.redactor,
        log: &TracingSink,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now: Utc::now().fixed_offset(),
    };
    let mut log = LogContext {
        state: logging,
        env: &env,
    };
    sdk::execute(server, stores, route, args, &mut log).await
}

fn sdk_failure(server: &ServerState, error: &SdkError, id: Option<&str>) -> Response {
    let redactor = &server.executor.redactor;
    let status = match failure(error, redactor) {
        SdkRaise::Exception(mapped) => mapped.status,
        SdkRaise::TypeError(_) => 400,
    };
    let projected = ProviderFailure::status(status, redactor.redact_string(&error.to_string()));
    let mut response = failure_response(&projected, id);
    if let SdkError::Search {
        source: SearchError::Provider(exception),
        ..
    }
    | SdkError::Create {
        source: CreateReadError::Write(WriteError::Provider(exception)),
        ..
    } = error
    {
        let header = exception.headers.get("retry-after").and_then(|value| {
            if let Field::Text(text) = value {
                HeaderValue::from_str(text).ok()
            } else {
                None
            }
        });
        if let Some(value) = header {
            response.headers_mut().insert(RETRY_AFTER, value);
        }
    }
    response
}
