use betterlite_anthropic::headers::AnthropicHeaders;
use betterlite_core::api::messages_native_call::error::NativeMessagesFailure;
use betterlite_core::api::messages_native_call::seams::NativeMessagesCall;
use betterlite_core::vertex_embedding_dispatch::{
    Defaults, Resolution, SelectionRequest, select as select_deployment,
};
use betterlite_models::decisions::{Extra, Json};
use betterlite_prompts::arguments::json::{Json as PromptJson, Object as PromptObject};
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::MessagesFailure;
use betterlite_provider::api::messages_native_prepare::anthropic_send::request::forwarded_headers;
use betterlite_vertex::credential_sources::getters::VertexParams;
use betterlite_vertex::vertex_messages::environment::{Environment, EnvironmentRequest};

use super::super::prompt_request;
use super::{GatewayHost, GatewayMessagesConfig, VERTEX_PROVIDER, authenticate, convert};

pub(super) struct SelectedRequest {
    model: String,
    pub(super) messages: Vec<PromptJson>,
    pub(super) params: PromptObject,
    resolution: Resolution,
}

pub(super) fn select(
    host: &GatewayHost,
    call: &NativeMessagesCall<GatewayMessagesConfig>,
    model: &str,
) -> Result<SelectedRequest, NativeMessagesFailure> {
    let (messages, request_params) = prompt_request(call).map_err(|error| *error)?;
    let mut extra: Extra = call.kwargs.clone();
    extra.extend(convert::<_, Extra>(&request_params)?);
    extra.insert("stream".to_owned(), Json::Bool(call.stream));
    let resolution = select_deployment(
        SelectionRequest {
            model,
            api_base: call.resolved_api_base(false),
            optional_params: &extra,
            pinned: host
                .vertex_pinned
                .get(&call.model)
                .or_else(|| host.vertex_pinned.get(model)),
        },
        Defaults {
            vertex: &host.vertex,
            embedding: &host.vertex_embedding,
        },
        &host.anthropic.catalog,
    )
    .map_err(|error| {
        MessagesFailure::with_status(400_u16, "BadRequestError", error.to_string()).into_native()
    })?;
    let params = convert(&resolution.optional_params)?;
    Ok(SelectedRequest {
        model: model.to_owned(),
        messages,
        params,
        resolution,
    })
}

impl SelectedRequest {
    pub(super) async fn environment(
        &self,
        host: &GatewayHost,
        kwargs: &Extra,
    ) -> Result<Environment, NativeMessagesFailure> {
        let values = forwarded_headers(kwargs, VERTEX_PROVIDER)
            .map_err(|error| MessagesFailure::plain(error.to_string()).into_native())?;
        let headers = AnthropicHeaders { values };
        let environment = EnvironmentRequest {
            headers: &headers,
            model: &self.model,
            messages: &self.messages,
            optional_params: &self.params,
            params: VertexParams {
                project: self.resolution.project.as_deref(),
                ai_project: None,
                location: self.resolution.location.as_deref(),
                ai_location: None,
                credentials: self.resolution.credentials.as_ref(),
                ai_credentials: None,
            },
            settings: &host.vertex,
            catalog: &host.anthropic.catalog,
            api_base: self.resolution.api_base.as_deref(),
        };
        authenticate(host, &environment).await
    }
}
