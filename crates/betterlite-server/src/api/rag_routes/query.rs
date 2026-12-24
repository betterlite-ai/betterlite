use std::sync::Arc;

use axum::Json as Reply;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, request::Parts};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_input_content::is_truthy;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object;
use betterlite_sdk::call_wrapper::error::class_status;
use betterlite_sdk::rag_query_call::pipeline::{QueryAnswer, QueryRequest};
use serde::Deserialize;
use serde_with::{DefaultOnNull, serde_as};
use thiserror::Error;

use super::{RagRoutes, caller, failed, prepare, rejection, stream};
use crate::api::request_intake::IntakeCaller;
use crate::api::vector_search_routes::{registry::registration, selection_error};
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::{CustomHeadersError, CustomHeadersInput, KeyHeaderView};
use crate::first_byte_sse::{ProducedResponse, open_sse_before_first_byte};
use crate::keepalive_interval::{DeploymentLookup as _, PingSetting, ttft_keepalive_interval};
use crate::sse_error_frames::SseFailure;

#[serde_as]
#[derive(Deserialize)]
struct Question {
    model: String,
    messages: Json,
    retrieval_config: JsonObject,
    rerank: Option<JsonObject>,
    #[serde_as(as = "DefaultOnNull")]
    #[serde(default)]
    stream: bool,
}

pub(super) async fn rag_query(
    State(state): State<Arc<RagRoutes>>,
    intake: IntakeCaller,
    parts: Parts,
    body: Body,
) -> Response {
    Box::pin(query(state, intake, parts, body))
        .await
        .unwrap_or_else(|response| *response)
}

async fn query(
    state: Arc<RagRoutes>,
    intake: IntakeCaller,
    parts: Parts,
    body: Body,
) -> Result<Response, Box<Response>> {
    let key = caller(&parts)?;
    let bytes = prepare::buffer(&state, body).await?;
    let data = JsonValue::Object(prepare::body(&state, &parts, &bytes)?.into_iter().collect());
    let request = request(&state, &data, &key, &intake).await?;
    let extras: Object = serde_json::to_value(&request.extras)
        .and_then(serde_json::from_value)
        .map_err(|error| QueryError::Encode(error).response())?;
    if !request.stream {
        let answer = state
            .calls
            .query(request)
            .await
            .map_err(|error| QueryError::Provider(error).response())?;
        return complete(&state, answer, &key, &extras).map_err(|error| Box::new(error.response()));
    }
    let interval = interval(&state, &request, &data);
    let produce = Box::pin(async move {
        let answer = state
            .calls
            .query(request)
            .await
            .map_err(QueryError::Provider)?;
        let source = stream::source(answer)?;
        let headers = headers(&state, &key, &source.hidden, &extras)?;
        let response = stream::generate(&state, source, headers, (key, parts), extras).await;
        Ok::<_, QueryError>(ProducedResponse::Streaming(response))
    });
    let open = async move { produce.await.map_err(QueryError::sse) };
    Box::pin(open_sse_before_first_byte(
        open,
        interval,
        "text/event-stream",
        None,
    ))
    .await
    .map_err(|error| Box::new(stream::error_response(&error)))
}

fn interval(state: &RagRoutes, request: &QueryRequest, data: &JsonValue) -> Option<PingSetting> {
    let deployments = state
        .server
        .shared
        .router_views
        .current()
        .map(|view| view.deployments_for(&request.model))
        .unwrap_or_default();
    let settings = &state.server.config.sections.assistant_keepalive;
    // ast-grep-ignore: no-long-names - the shared setting keeps its wire name
    let global = settings.sse_keepalive_ping_interval_seconds.as_ref();
    ttft_keepalive_interval(data, &deployments, global)
        .map(|time| PingSetting::Seconds(time.as_secs_f64()))
}

async fn request(
    state: &RagRoutes,
    data: &JsonValue,
    key: &UserAPIKeyAuth,
    intake: &IntakeCaller,
) -> Result<QueryRequest, Box<Response>> {
    let retrieval = validate(data)?;
    let resolved = state.authorize(retrieval, key).await?;
    let question: Question = serde_json::from_value(data.clone())
        .map_err(|error| rejection(StatusCode::BAD_REQUEST, error.to_string()))?;
    let id = retrieval
        .get("vector_store_id")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    let store = resolved
        .as_ref()
        .get(id)
        .map(registration)
        .transpose()
        .map_err(|error| failed("Query", error.to_string()))?
        .unwrap_or_default();
    let params: JsonObject = serde_json::from_value(JsonValue::Object(store))
        .map_err(|error| rejection(StatusCode::BAD_REQUEST, error.to_string()))?;
    let mut config = question.retrieval_config;
    config.extend(params.clone());
    let extras = prepare::metadata(state, "Query", intake, key)?;
    log_query(&question.model, id, &config);
    Ok(QueryRequest {
        model: question.model,
        messages: question.messages,
        retrieval_config: config,
        vector_store_params: Some(params),
        stream: question.stream,
        rerank: question.rerank,
        extras,
        router: None,
        logging: None,
    })
}

fn complete(
    state: &RagRoutes,
    answer: QueryAnswer,
    key: &UserAPIKeyAuth,
    data: &Object,
) -> Result<Response, QueryError> {
    let QueryAnswer::Response(mut body) = answer else {
        return Err(QueryError::UnexpectedStream);
    };
    let hidden = if let Some(Json::Object(fields)) = body.fields.shift_remove("_hidden_params") {
        fields
    } else {
        JsonObject::new()
    };
    let headers = headers(state, key, &hidden, data)?;
    Ok((headers, Reply(body)).into_response())
}

fn headers(
    state: &RagRoutes,
    key: &UserAPIKeyAuth,
    hidden: &JsonObject,
    data: &Object,
) -> Result<HeaderMap, QueryError> {
    let text = |name: &str| {
        if let Some(Json::Text(value)) = hidden.get(name) {
            value.clone()
        } else {
            String::new()
        }
    };
    let input = CustomHeadersInput {
        key: KeyHeaderView::from_key(key)?,
        call_id: Some(text("litellm_call_id")),
        model_id: Some(text("model_id")),
        cache_key: Some(text("cache_key")),
        api_base: Some(text("api_base")),
        response_cost: hidden
            .get("response_cost")
            .map(serde_json::to_value)
            .transpose()?,
        version: Some(state.version.clone()),
        request_data: data.clone(),
        hidden_params: Object::new(),
        model_region: None,
        fastest_batch: None,
        timeout: None,
        logging: None,
        read_timing_from_logging: true,
        extra: Vec::new(),
    };
    Ok(custom_headers(
        &input,
        state.server.config.sections.detailed_timing,
    ))
}

fn log_query(model: &str, id: &str, config: &JsonObject) {
    let provider = if let Some(Json::Text(name)) = config.get("custom_llm_provider") {
        name.as_str()
    } else {
        "None"
    };
    tracing::debug!(
        "RAG Query - model: {model}, vector_store_id: {id}, custom_llm_provider: {provider}"
    );
}

fn validate(data: &JsonValue) -> Result<&JsonValue, Box<Response>> {
    for field in ["model", "messages", "retrieval_config"] {
        if !is_truthy(data.get(field)) {
            return Err(Box::new(rejection(
                StatusCode::BAD_REQUEST,
                format!("{field} is required"),
            )));
        }
    }
    let retrieval = data.get("retrieval_config").unwrap_or(&JsonValue::Null);
    let config = retrieval.as_object().ok_or_else(|| {
        rejection(
            StatusCode::BAD_REQUEST,
            "retrieval_config must be an object".to_owned(),
        )
    })?;
    if !config.contains_key("vector_store_id") {
        return Err(Box::new(rejection(
            StatusCode::BAD_REQUEST,
            "retrieval_config must contain 'vector_store_id'".to_owned(),
        )));
    }
    if let Some(response) = selection_error(config, "retrieval_config") {
        return Err(Box::new(response));
    }
    Ok(retrieval)
}

#[derive(Debug, Error)]
enum QueryError {
    #[error("{}", class_message(.0))]
    Provider(ErrorClass),
    #[error(transparent)]
    Encode(#[from] serde_json::Error),
    #[error(transparent)]
    Headers(#[from] CustomHeadersError),
    #[error("Expected a query response")]
    UnexpectedStream,
}

impl QueryError {
    fn status(&self) -> Option<u16> {
        match self {
            Self::Provider(class) => class_status(class),
            Self::Encode(_) | Self::Headers(_) | Self::UnexpectedStream => None,
        }
    }

    fn response(&self) -> Response {
        let status = self
            .status()
            .and_then(|code| StatusCode::from_u16(code).ok())
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        tracing::error!("RAG Query failed: {self}");
        rejection(status, self.to_string())
    }

    fn sse(self) -> SseFailure {
        tracing::error!("RAG Query failed: {self}");
        SseFailure {
            status_code: self.status(),
            code: None,
            error_type: None,
            param: None,
            detail: Some(Box::new(JsonValue::String(self.to_string()))),
            provider_specific_fields: None,
        }
    }
}
