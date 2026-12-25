use std::collections::BTreeMap;

use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::chat_content::{ChatContent, Mode, RefuseDownloads};
use betterlite_openai::ovhcloud_chat::request::{
    ChatTransform as OvhCloudTransform, transform_request as ovhcloud_request,
};
use betterlite_openai::sail_common::PROVIDER as SAIL_PROVIDER;
use betterlite_openai::sambanova_chat;
use betterlite_openai::small_chat_hosts::moonshot;
use betterlite_prompts::arguments::json::Object;

use super::Context;
use super::params::sail_config;
use crate::compatible_providers_m_z::support::rejected;
use crate::operation::OperationError;
use crate::regional_host_dispatch::compatible_gateway::openai_body;

pub(super) fn transform(
    context: &Context<'_>,
    optional: &Object,
    drop_params: bool,
) -> Result<Object, OperationError> {
    let provider = context.provider;
    let model = &context.chat.model;
    let messages = &context.chat.request.messages;
    let base = &context.deployment.api_base;
    if provider == ProviderId::Ovhcloud {
        let environment = BTreeMap::<String, String>::new();
        return ovhcloud_request(&OvhCloudTransform {
            model,
            messages,
            optional_params: optional,
            environment: &environment,
            downloads: &RefuseDownloads,
        })
        .map_err(rejected);
    }
    if provider == ProviderId::Moonshot || provider == ProviderId::Sail {
        return configured_transform(context, optional, drop_params);
    }
    // Both hosts transform the messages but preserve the caller's tool schemas.
    if matches!(provider, ProviderId::Maritalk | ProviderId::Zai) {
        let mut body = openai_body(model, messages, &Object::new(), "openai", base)?;
        body.extend(optional.clone());
        return Ok(body);
    }
    let flattened = (provider == ProviderId::Sambanova)
        .then(|| sambanova_chat::transform_messages(messages))
        .transpose()
        .map_err(rejected)?;
    openai_body(
        model,
        flattened.as_deref().unwrap_or(messages),
        optional,
        <&'static str>::from(provider),
        base,
    )
}

fn configured_transform(
    context: &Context<'_>,
    optional: &Object,
    drop_params: bool,
) -> Result<Object, OperationError> {
    let environment = BTreeMap::<String, String>::new();
    if context.provider == ProviderId::Moonshot {
        let mut mapped = optional.clone();
        return moonshot::transform_request(
            &context.reasoning,
            moonshot::TransformInput {
                model: &context.chat.model,
                messages: &context.chat.request.messages,
                optional_params: &mut mapped,
                environment: &environment,
                downloads: &RefuseDownloads,
            },
            Mode::Sync,
        )
        .map_err(rejected);
    }
    let request = ChatContent {
        model: &context.chat.model,
        messages: &context.chat.request.messages,
        optional_params: optional,
        provider: Some(SAIL_PROVIDER),
        api_base: Some(&context.deployment.api_base),
        global_api_base: None,
        openai_system_messages_first: false,
        environment: &environment,
        downloads: &RefuseDownloads,
    };
    sail_config(context.settings)
        .transform_request(&request, drop_params)
        .map_err(rejected)
}
