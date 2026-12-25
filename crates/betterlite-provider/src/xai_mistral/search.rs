pub(super) mod events;
use super::{
    Body, ChatOperation, Deployment, Object, OperationError, PreparedChat, ProxiedClient, Upstream,
    convert, failed, success, unavailable,
};
use crate::api::rerank_operations::logging::logging_state;
use async_trait::async_trait;
use betterlite_context::non_default_params::Params;
use betterlite_context::non_default_params::reasoning_aliases::strip_reasoning_aliases;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::response_chat_dispatch::{
    error::DispatchError,
    handler::completion,
    input::{BridgeCall, StreamStamps},
    port::{
        Answer, BridgeOutput, BridgeResponse, ResponsePayload, ResponsesCall, ResponsesExecution,
    },
};
use betterlite_core::api::response_chat_result::records::ModelResponse;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_openai::xai_responses;
use chrono::Utc;
use indexmap::IndexMap;
use tokio::sync::OnceCell;
use uuid::Uuid;

pub(super) fn kwargs(
    chat: &ChatOperation,
    model: &str,
    stream: bool,
    optional: &Body,
) -> Result<Vec<u8>, OperationError> {
    let mut bridged = with_reasoning_summary(optional, chat.request.reasoning_effort.as_deref())?;
    bridged.insert("stream".to_owned(), convert(stream)?);
    let mut args = IndexMap::from([
        ("model", Json::Text(model.to_owned())),
        ("custom_llm_provider", Json::Text("xai".to_owned())),
        ("messages", convert(&chat.request.messages)?),
        // the validated and mapped options the bridge reads, never a rebuild from the raw fields
        ("optional_params", convert(&bridged)?),
        ("stream", Json::Bool(stream)),
        ("acompletion", Json::Bool(true)),
    ]);
    for field in ["litellm_params", "headers", "model_response", "logging_obj"] {
        args.insert(field, Json::Object(IndexMap::new()));
    }
    serde_json::to_vec(&args).map_err(|source| OperationError::Encode { source })
}

// main.py moves reasoningSummary and reasoning_summary into reasoning_effort before the bridge reads the options
fn with_reasoning_summary(
    optional: &Body,
    original_effort: Option<&str>,
) -> Result<Body, OperationError> {
    let params: Params = convert(optional)?;
    let (mut stripped, alias) = strip_reasoning_aliases(&params);
    let Some(summary) = alias else {
        return convert(stripped);
    };
    let effort = stripped
        .remove("reasoning_effort")
        .or_else(|| original_effort.map(|value| JsonValue::Text(value.to_owned())));
    let mut fields = match effort {
        Some(JsonValue::Object(fields)) => fields,
        Some(JsonValue::Null) | None => IndexMap::new(),
        Some(value) => IndexMap::from([(String::from("effort"), value)]),
    };
    fields.insert(String::from("summary"), summary);
    stripped.insert(String::from("reasoning_effort"), JsonValue::Object(fields));
    convert(stripped)
}

struct Search<'call> {
    client: &'call ProxiedClient,
    chat: &'call PreparedChat,
    response: OnceCell<UpstreamResponse>,
    connection: OnceCell<events::Connection>,
}

#[async_trait]
impl ResponsesExecution<ProxiedClient> for Search<'_> {
    type Error = OperationError;
    async fn aresponses(
        &self,
        call: ResponsesCall<'_, ProxiedClient>,
    ) -> Result<Answer, OperationError> {
        let mut outgoing = self.chat.clone();
        let mut body: Object = convert(call.params)?;
        let model = call.params.model.trim_start_matches("xai/");
        body.insert("model".to_owned(), convert(model)?);
        xai_responses::map_openai_params(&mut body);
        outgoing.http.body =
            serde_json::to_vec(&body).map_err(|source| OperationError::Encode { source })?;
        let client = call.client.unwrap_or(self.client);
        let streaming = call.params.stream == Some(Some(true));
        let raw = match outgoing.send(client, streaming).await? {
            Upstream::Buffered(raw) => raw,
            Upstream::Streaming(stream) => {
                let (events, connection) = events::receive(stream, true);
                self.connection
                    .set(connection)
                    .map_err(|_established| unavailable())?;
                return Ok(Answer::Events(events));
            }
            Upstream::Anthropic(_) => return Err(unavailable()),
        };
        let mut response = success(raw)?;
        let mut reply = serde_json::from_slice(&response.body)
            .map_err(|source| OperationError::Encode { source })?;
        xai_responses::restate_response_usage(&mut reply);
        response.body.clear();
        self.response
            .set(response)
            .map_err(|_buffered| unavailable())?;
        Ok(Answer::Response(Box::new(BridgeResponse {
            payload: ResponsePayload::Typed(Box::new(reply)),
            existing_hidden: Object::new(),
            stream_hidden: Object::new(),
        })))
    }

    async fn responses(
        &self,
        call: ResponsesCall<'_, ProxiedClient>,
    ) -> Result<Answer, OperationError> {
        if call.client.is_none() {
            return Err(unavailable());
        }
        self.aresponses(call).await
    }
}

pub(super) async fn execute(
    chat: &PreparedChat,
    client: &ProxiedClient,
    deployment: &Deployment,
    model: &str,
) -> Result<Upstream, OperationError> {
    let search = Search {
        chat,
        client,
        response: OnceCell::new(),
        connection: OnceCell::new(),
    };
    let runtime = deployment.anthropic.as_deref().ok_or_else(unavailable)?;
    let args = serde_json::from_slice(&chat.http.body)
        .map_err(|source| OperationError::Encode { source })?;
    let id = Uuid::new_v4().to_string();
    let logging = logging_state(&runtime.redactor, "acompletion", model, &id, &args)
        .map_err(|error| failed(error.to_string()))?;
    let model_response = empty_model_response(id, model);
    let call = BridgeCall {
        kwargs: &args,
        model_response,
        logging,
        client: Some(client),
        limits: ApiLimits::default(),
        reasoning_auto_summary: false,
        post_stream: None,
        stamps: StreamStamps::default(),
    };
    deliver(search, call).await
}

// the bridge expects a model response before the search handler fills in its choices and usage
fn empty_model_response(id: String, model: &str) -> ModelResponse {
    ModelResponse {
        id,
        created: Utc::now().timestamp(),
        model: Some(model.to_owned()),
        object: "chat.completion".to_owned(),
        system_fingerprint: None,
        choices: Vec::new(),
        usage: None,
        extra: Object::new(),
        hidden_params: Object::new(),
    }
}

async fn deliver(
    search: Search<'_>,
    call: BridgeCall<'_, ProxiedClient>,
) -> Result<Upstream, OperationError> {
    let output = completion(&search, call)
        .await
        .map_err(|error| match error {
            DispatchError::Provider(original) => original,
            other @ (DispatchError::Input(_)
            | DispatchError::Request(_)
            | DispatchError::Transform(_)
            | DispatchError::Translate(_)
            | DispatchError::Json(_)
            | DispatchError::Completion { .. }
            | DispatchError::UnexpectedPayload
            | DispatchError::MissingCompletedResponse
            | DispatchError::Stream { .. }
            | DispatchError::PostStream(_)) => failed(other.to_string()),
        })?;
    let reply = match output {
        BridgeOutput::Stream(stream) => {
            let connection = search.connection.into_inner().ok_or_else(unavailable)?;
            return Ok(connection.deliver(stream));
        }
        BridgeOutput::Response(reply) => reply,
        BridgeOutput::Chat(_) => return Err(unavailable()),
    };
    let mut upstream = search.response.into_inner().ok_or_else(unavailable)?;
    upstream.body =
        serde_json::to_vec(&reply).map_err(|source| OperationError::Encode { source })?;
    Ok(Upstream::Buffered(upstream))
}
