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
use super::maritalk;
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
    if provider == ProviderId::Ovhcloud {
        let environment = BTreeMap::<String, String>::new();
        return ovhcloud_request(&OvhCloudTransform {
            model: &context.chat.model,
            messages: &context.chat.request.messages,
            optional_params: optional,
            environment: &environment,
            downloads: &RefuseDownloads,
        })
        .map_err(rejected);
    }
    if provider == ProviderId::Moonshot || provider == ProviderId::Sail {
        return configured_transform(context, optional, drop_params);
    }
    if provider == ProviderId::Maritalk {
        return maritalk::body(
            &context.chat.model,
            &context.chat.request.messages,
            optional,
            &context.deployment.api_base,
        );
    }
    openai_transform(context, optional)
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

fn openai_transform(context: &Context<'_>, optional: &Object) -> Result<Object, OperationError> {
    let messages = if context.provider == ProviderId::Sambanova {
        sambanova_chat::transform_messages(&context.chat.request.messages).map_err(rejected)?
    } else {
        context.chat.request.messages.clone()
    };
    openai_body(
        &context.chat.model,
        &messages,
        optional,
        wire_provider(context.provider),
        &context.deployment.api_base,
    )
}

// ChatContent strips cache_control from every provider but a non-hosted openai one, and ZaiChatConfig keeps it
fn wire_provider(provider: ProviderId) -> &'static str {
    if provider == ProviderId::Zai {
        "openai"
    } else {
        <&'static str>::from(provider)
    }
}
