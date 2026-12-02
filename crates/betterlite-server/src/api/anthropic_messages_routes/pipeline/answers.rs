use axum::Json as AxumJson;
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse as _;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::AnswerInputs;
use super::CLIENT_MODEL_KEY;
use super::MessagesPipeline;
use super::ROUTE_TYPE;
use crate::api::anthropic_messages_routes::errors::blocked::strip_total_tokens;
use crate::api::anthropic_messages_routes::errors::{FailureKind, MessagesFailure};
use crate::api::anthropic_messages_routes::hooks::SuccessfulCall;
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::anthropic_messages_routes::restamp;
use crate::api::response_tail;
use crate::custom_headers::custom_headers;
use crate::first_byte_sse::ProducedResponse;
use crate::messages_first_chunk::answer::first_chunk_answer;
use crate::shared_stream::call::{SharedCall, SharedSource};

enum HeaderCost {
    Stream,
    Message,
}

impl MessagesPipeline {
    pub(super) async fn stream_answer(
        &self,
        key: MessagesKey,
        inputs: AnswerInputs,
        source: SharedSource,
        parts: Parts,
    ) -> ProducedResponse {
        let AnswerInputs {
            mut data,
            hidden,
            client_model,
            call_id,
        } = inputs;
        let callback = match self
            .hooks
            .post_call_response_headers_hook(&key, ROUTE_TYPE, None, &parts.headers)
            .await
            .map_err(|error| MessagesFailure {
                kind: FailureKind::from(error),
                data: data.clone(),
            }) {
            Ok(callback) => callback,
            Err(failure) => return self.fail(&key, failure, &parts).await,
        };
        let mut headers = self.response_headers(&key, &call_id, &hidden, &data, HeaderCost::Stream);
        if let Some(callback) = callback {
            headers.extend(callback);
        }
        if let Some(model) = client_model.as_deref() {
            data.insert(
                CLIENT_MODEL_KEY.to_owned(),
                JsonValue::String(model.to_owned()),
            );
        }
        let call = SharedCall {
            source,
            key,
            request_data: shared_json_object(data),
            request: Some(parts),
        };
        let body = self
            .generator
            .messages_stream(call, client_model.as_deref());
        first_chunk_answer(
            body,
            headers,
            None,
            self.settings.include_call_id_in_error_body,
        )
        .await
    }

    pub(super) async fn message_answer(
        &self,
        key: &MessagesKey,
        body: JsonMap,
        inputs: AnswerInputs,
        parts: &Parts,
    ) -> ProducedResponse {
        let AnswerInputs {
            data,
            hidden,
            client_model,
            call_id,
        } = inputs;
        let mut body = match self
            .hooks
            .post_call_success_hook(SuccessfulCall {
                key,
                data: &data,
                route_type: ROUTE_TYPE,
                body,
            })
            .await
            .map_err(|error| MessagesFailure {
                kind: FailureKind::from(error),
                data: data.clone(),
            }) {
            Ok(body) => body,
            Err(failure) => return self.fail(key, failure, parts).await,
        };
        restamp::override_model(&mut body, &hidden, &data, client_model.as_deref());
        let mut headers = self.response_headers(key, &call_id, &hidden, &data, HeaderCost::Message);
        response_tail::finish_body(&mut body, &data);
        match self
            .hooks
            .post_call_response_headers_hook(key, ROUTE_TYPE, Some(&body), &parts.headers)
            .await
            .map_err(|error| MessagesFailure {
                kind: FailureKind::from(error),
                data: data.clone(),
            }) {
            Ok(Some(callback)) => headers.extend(callback),
            Ok(None) => {}
            Err(failure) => return self.fail(key, failure, parts).await,
        }
        let serialized = JsonValue::Object(body.clone()).to_string();
        if let Err(error) = betterlite_auth::auth_request_policy::bytes::check_response_size(
            serialized.as_bytes(),
            self.settings.max_response_size_mb,
        ) {
            let failure = MessagesFailure {
                kind: FailureKind::Proxy(Box::new(error.into_proxy_exception())),
                data,
            };
            return self.fail(key, failure, parts).await;
        }
        if self.settings.strip_anthropic_total_tokens {
            strip_total_tokens(&mut body);
        }
        let mut response = (StatusCode::OK, AxumJson(body)).into_response();
        response.headers_mut().extend(headers);
        ProducedResponse::Plain(response)
    }

    // The stream and message paths use distinct cost inputs but share the same header projection.
    fn response_headers(
        &self,
        key: &MessagesKey,
        call_id: &str,
        hidden: &JsonMap,
        data: &JsonMap,
        cost_kind: HeaderCost,
    ) -> HeaderMap {
        let cost = match cost_kind {
            HeaderCost::Stream => hidden.get("response_cost").cloned(),
            HeaderCost::Message => response_tail::header_cost(hidden, data),
        };
        let mut input =
            response_tail::header_input(key.headers.clone(), Some(call_id), hidden, data, cost);
        input.version = Some(self.settings.version.clone());
        custom_headers(&input, self.settings.detailed_timing)
    }
}

fn shared_json_object(data: JsonMap) -> JsonObject {
    data.into_iter()
        .map(|(key, value)| (key, shared_json(value)))
        .collect()
}

fn shared_json(value: JsonValue) -> Json {
    match value {
        JsonValue::Null => Json::Null,
        JsonValue::Bool(flag) => Json::Bool(flag),
        JsonValue::Number(number) => Json::Number(number),
        JsonValue::String(text) => Json::Text(text),
        JsonValue::Array(items) => Json::List(items.into_iter().map(shared_json).collect()),
        JsonValue::Object(fields) => Json::Object(shared_json_object(fields)),
    }
}
