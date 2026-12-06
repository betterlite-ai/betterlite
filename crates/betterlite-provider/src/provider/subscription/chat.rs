use betterlite_config::sections::copilot_chat::Settings as CopilotChatSettings;
use betterlite_core::api::copilot_chat::messages::{
    CopilotMessage, transform_messages as transform_copilot_messages,
};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use http::Method;
use indexmap::IndexMap;
use url::Url;

use crate::operation::{ChatOperation, OperationError};
use crate::prepared::body::{chat_fields, convert, encode};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedHttp, PreparedRequest, Upstream};
use crate::transform_retry::TransformRetry;

use super::headers::Authenticated;
use super::{
    Subscription, SubscriptionOperation, SubscriptionPrepared, failure, headers,
    take_extra_headers, unavailable,
};

pub(super) fn prepare(
    member: Subscription,
    operation: &ChatOperation,
    stream: bool,
    deployment: &Deployment,
    catalog: &CatalogCapabilities,
) -> Result<PreparedRequest, OperationError> {
    let runtime = deployment.subscription.as_deref().ok_or_else(unavailable)?;
    let mut body = chat_fields(&operation.request, &operation.model, catalog, deployment)?;
    // completion() lifts extra_headers out of the optional parameters before the body is sent
    let extra_headers = take_extra_headers(&mut body)?;
    match member {
        // ChatGPTConfig.map_openai_params sets stream to false when the request leaves it out
        Subscription::Chatgpt => {
            body.entry(String::from("stream"))
                .or_insert(JsonValue::Bool(false));
        }
        // B1514's system to assistant conversion, unless copilot_chat.disable_system_to_assistant
        Subscription::GithubCopilot => {
            copilot_messages(&mut body, &runtime.copilot_chat)?;
        }
    }
    let prepared = SubscriptionPrepared {
        member,
        operation: SubscriptionOperation::Chat(Box::new(operation.clone())),
        stream,
        body: encode(body)?,
        client_model: operation.request.model.clone(),
        extra_headers,
    };
    Ok(PreparedRequest::Subscription(prepared))
}

// transform_messages reads only the role and keeps every other field of each message as it came
fn copilot_messages(
    body: &mut IndexMap<String, JsonValue>,
    settings: &CopilotChatSettings,
) -> Result<(), OperationError> {
    let Some(messages) = body.get_mut("messages") else {
        return Ok(());
    };
    let parsed: Vec<CopilotMessage> = convert(messages.clone())?;
    *messages = convert(transform_copilot_messages(parsed, settings))?;
    Ok(())
}

pub(super) async fn execute(
    prepared: &SubscriptionPrepared,
    operation: &ChatOperation,
    stream: bool,
    client: &ProxiedClient,
    deployment: &Deployment,
) -> Result<Upstream, OperationError> {
    let runtime = deployment.subscription.as_deref().ok_or_else(unavailable)?;
    let authenticated = match prepared.member {
        Subscription::Chatgpt => {
            headers::chatgpt(
                runtime,
                deployment,
                &operation.model,
                prepared.extra_headers.as_ref(),
            )
            .await?
        }
        Subscription::GithubCopilot => {
            // validate_environment reads the roles as the request sent them, before the system to assistant body transform
            let messages: Vec<CopilotMessage> = convert(operation.request.messages.clone())?;
            headers::copilot_chat(
                runtime,
                deployment,
                &operation.model,
                &messages,
                prepared.extra_headers.as_ref(),
            )
            .await?
        }
    };
    send(prepared, authenticated, stream, client, deployment).await
}

async fn send(
    prepared: &SubscriptionPrepared,
    authenticated: Authenticated,
    stream: bool,
    client: &ProxiedClient,
    deployment: &Deployment,
) -> Result<Upstream, OperationError> {
    let url = Url::parse(&authenticated.url).map_err(|source| {
        failure(format!(
            "the subscription URL {} cannot be read: {source}",
            authenticated.url
        ))
    })?;
    let chat = PreparedChat {
        http: PreparedHttp {
            method: Method::POST,
            url,
            headers: authenticated.headers,
            body: prepared.body.clone(),
            deadline: deployment.timeout,
            body_limit: None,
        },
        retry: TransformRetry::DISABLED,
        client_model: prepared.client_model.clone(),
    };
    chat.send(client, stream).await
}
