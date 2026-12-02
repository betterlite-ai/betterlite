use axum::Json as AxumJson;
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse as _;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::AnswerInputs;
use super::CLIENT_MODEL_KEY;
use super::MessagesPipeline;
use super::ROUTE_TYPE;
use crate::api::anthropic_messages_routes::errors::MessagesFailure;
use crate::api::anthropic_messages_routes::errors::blocked::{decision_object, strip_total_tokens};
use crate::api::anthropic_messages_routes::hooks::MessagesHooks;
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::anthropic_messages_routes::restamp;
use crate::api::response_tail;
use crate::custom_headers::custom_headers;
use crate::first_byte_sse::ProducedResponse;
use crate::messages_first_chunk::answer::first_chunk_answer;
use crate::shared_stream::call::{SharedCall, SharedSource};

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
        let callback = match self.headers_callback(&key, None, &data, &parts).await {
            Ok(callback) => callback,
            Err(failure) => return self.fail(&key, failure, &parts).await,
        };
        let mut headers = self.stream_headers(&key, &call_id, &hidden, &data);
        if let Some(callback) = callback {
            headers.extend(callback);
        }
        let call = messages_call(key, client_model.as_deref(), &mut data, source, parts);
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
        let mut body = match self.success_body(key, &data, body).await {
            Ok(body) => body,
            Err(failure) => return self.fail(key, failure, parts).await,
        };
        restamp::override_model(&mut body, &hidden, &data, client_model.as_deref());
        let mut headers = self.message_headers(key, &call_id, &hidden, &data);
        response_tail::finish_body(&mut body, &data);
        match self.headers_callback(key, Some(&body), &data, parts).await {
            Ok(Some(callback)) => headers.extend(callback),
            Ok(None) => {}
            Err(failure) => return self.fail(key, failure, parts).await,
        }
        if self.settings.strip_anthropic_total_tokens {
            strip_total_tokens(&mut body);
        }
        let mut response = (StatusCode::OK, AxumJson(body)).into_response();
        response.headers_mut().extend(headers);
        ProducedResponse::Plain(response)
    }

    // post_call_response_headers_hook: the callback's headers join the tail, and its failure becomes the answer
    async fn headers_callback(
        &self,
        key: &MessagesKey,
        body: Option<&JsonMap>,
        data: &JsonMap,
        parts: &Parts,
    ) -> Result<Option<HeaderMap>, MessagesFailure> {
        self.hooks
            .post_call_response_headers_hook(key, ROUTE_TYPE, body, &parts.headers)
            .await
            .map_err(|error| MessagesFailure::from_hook(error, data.clone()))
    }

    async fn success_body(
        &self,
        key: &MessagesKey,
        data: &JsonMap,
        body: JsonMap,
    ) -> Result<JsonMap, MessagesFailure> {
        self.hooks
            .post_call_success_hook(key, data, ROUTE_TYPE, body)
            .await
            .map_err(|error| MessagesFailure::from_hook(error, data.clone()))
    }

    // _stream_response_headers: hidden response_cost, the version, the key's headers and the callback's
    fn stream_headers(
        &self,
        key: &MessagesKey,
        call_id: &str,
        hidden: &JsonMap,
        data: &JsonMap,
    ) -> HeaderMap {
        let stream_cost = hidden.get("response_cost").cloned();
        let mut input = response_tail::header_input(
            key.headers.clone(),
            Some(call_id),
            hidden,
            data,
            stream_cost,
        );
        input.version = Some(self.settings.version.clone());
        custom_headers(&input, self.settings.detailed_timing)
    }

    // get_custom_headers on the message tail: the guardrail-aware response cost, then the same fields
    fn message_headers(
        &self,
        key: &MessagesKey,
        call_id: &str,
        hidden: &JsonMap,
        data: &JsonMap,
    ) -> HeaderMap {
        let cost = response_tail::header_cost(hidden, data);
        let mut input =
            response_tail::header_input(key.headers.clone(), Some(call_id), hidden, data, cost);
        input.version = Some(self.settings.version.clone());
        custom_headers(&input, self.settings.detailed_timing)
    }
}
