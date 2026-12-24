use std::sync::Arc;

use axum::Json as Reply;
use axum::body::Bytes;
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

use super::{Handled, RagRoutes, caller, invalid, rejection, stream};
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
    body: Bytes,
) -> Response {
    state
        .query(intake, parts, &body)
        .await
        .unwrap_or_else(|response| *response)
}

impl RagRoutes {
    async fn query(
        self: Arc<Self>,
        intake: IntakeCaller,
        parts: Parts,
        bytes: &[u8],
    ) -> Handled<Response> {
        let key = caller(&parts)?;
        let data = JsonValue::Object(self.body(&parts, bytes)?.into_iter().collect());
        let request = self.request(&data, &key, &intake).await?;
        let extras: Object = serde_json::to_value(&request.extras)
            .and_then(serde_json::from_value)
            .map_err(|error| QueryError::Encode(error).response())?;
        if !request.stream {
            let answer = self
                .calls
                .query(request)
                .await
                .map_err(|error| QueryError::Provider(error).response())?;
            return self
                .complete(answer, &key, &extras)
                .map_err(QueryError::response);
        }
        let interval = self.interval(&request, &data);
        let produce = async move {
            let answer = self
                .calls
                .query(request)
                .await
                .map_err(QueryError::Provider)?;
            let source = stream::source(answer)?;
            let headers = self.headers(&key, &source.hidden, &extras)?;
            let response = stream::generate(&self, source, headers, (key, parts), extras).await;
            Ok::<_, QueryError>(ProducedResponse::Streaming(response))
        };
        let open = async move { produce.await.map_err(QueryError::sse) };
        open_sse_before_first_byte(open, interval, "text/event-stream", None)
            .await
            .map_err(|error| stream_error(&error))
    }

    fn interval(&self, request: &QueryRequest, data: &JsonValue) -> Option<PingSetting> {
        let deployments = self
            .server
            .shared
            .router_views
            .current()
            .map(|view| view.deployments_for(&request.model))
            .unwrap_or_default();
        let settings = &self.server.config.sections.assistant_keepalive;
        // ast-grep-ignore: no-long-names - the shared setting keeps its wire name
        let global = settings.sse_keepalive_ping_interval_seconds.as_ref();
        ttft_keepalive_interval(data, &deployments, global)
            .map(|time| PingSetting::Seconds(time.as_secs_f64()))
    }

    async fn request(
        &self,
        data: &JsonValue,
        key: &UserAPIKeyAuth,
        intake: &IntakeCaller,
    ) -> Handled<QueryRequest> {
        let retrieval = validate(data)?;
        let resolved = self.authorize(retrieval, key).await?;
        let question: Question = serde_json::from_value(data.clone()).map_err(invalid)?;
        let id = retrieval
            .get("vector_store_id")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        let store = resolved
            .as_ref()
            .get(id)
            .map(registration)
            .transpose()
            .map_err(|error| rejection(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?
            .unwrap_or_default();
        let params: JsonObject =
            serde_json::from_value(JsonValue::Object(store)).map_err(invalid)?;
        let mut config = question.retrieval_config;
        config.extend(params.clone());
        let extras = self.prepare(intake, key)?;
        let provider = if let Some(Json::Text(name)) = config.get("custom_llm_provider") {
            name.as_str()
        } else {
            "None"
        };
        tracing::debug!(
            "RAG Query - model: {}, vector_store_id: {id}, custom_llm_provider: {provider}",
            question.model
        );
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
        &self,
        answer: QueryAnswer,
        key: &UserAPIKeyAuth,
        data: &Object,
    ) -> Result<Response, QueryError> {
        let QueryAnswer::Response(mut body) = answer else {
            return Err(QueryError::UnexpectedStream);
        };
        let hidden = if let Some(Json::Object(fields)) = body.fields.shift_remove("_hidden_params")
        {
            fields
        } else {
            JsonObject::new()
        };
        let headers = self.headers(key, &hidden, data)?;
        Ok((headers, Reply(body)).into_response())
    }

    fn headers(
        &self,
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
            version: Some(self.version.clone()),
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
            self.server.config.sections.detailed_timing,
        ))
    }
}

fn stream_error(error: &SseFailure) -> Box<Response> {
    let code = error
        .status_code
        .and_then(|code| StatusCode::from_u16(code).ok())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let text = error
        .detail
        .as_deref()
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    rejection(code, text.to_owned())
}

fn validate(data: &JsonValue) -> Handled<&JsonValue> {
    for field in ["model", "messages", "retrieval_config"] {
        if !is_truthy(data.get(field)) {
            return Err(invalid(format!("{field} is required")));
        }
    }
    let retrieval = data.get("retrieval_config").unwrap_or(&JsonValue::Null);
    let config = retrieval
        .as_object()
        .ok_or_else(|| invalid("retrieval_config must be an object"))?;
    if !config.contains_key("vector_store_id") {
        return Err(invalid("retrieval_config must contain 'vector_store_id'"));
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

    fn response(self) -> Box<Response> {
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
