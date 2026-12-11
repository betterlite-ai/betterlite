use std::collections::BTreeMap;

use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::chat_content::{ChatContent, Mode, RefuseDownloads};
use betterlite_openai::ovhcloud_chat::request::{
    ChatTransform as OvhCloudTransform, transform_request as ovhcloud_request,
};
use betterlite_openai::sail_chat::SailChatConfig;
use betterlite_openai::sail_common::{PROVIDER as SAIL_PROVIDER, SailSettings};
use betterlite_openai::sambanova_chat;
use betterlite_openai::small_chat_hosts::moonshot;
use betterlite_prompts::arguments::json::Object;

use super::Context;
use super::maritalk;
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
        return ovhcloud_transform(context, optional);
    }
    if provider == ProviderId::Moonshot {
        return moonshot_transform(context, optional);
    }
    if provider == ProviderId::Sambanova {
        return sambanova_transform(context, optional);
    }
    if provider == ProviderId::Sail {
        return sail_transform(context, optional, drop_params);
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

fn ovhcloud_transform(context: &Context<'_>, optional: &Object) -> Result<Object, OperationError> {
    let environment = BTreeMap::<String, String>::new();
    ovhcloud_request(&OvhCloudTransform {
        model: &context.chat.model,
        messages: &context.chat.request.messages,
        optional_params: optional,
        environment: &environment,
        downloads: &RefuseDownloads,
    })
    .map_err(rejected)
}

fn moonshot_transform(context: &Context<'_>, optional: &Object) -> Result<Object, OperationError> {
    let environment = BTreeMap::<String, String>::new();
    let mut mapped = optional.clone();
    moonshot::transform_request(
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
    .map_err(rejected)
}

fn sambanova_transform(context: &Context<'_>, optional: &Object) -> Result<Object, OperationError> {
    let messages =
        sambanova_chat::transform_messages(&context.chat.request.messages).map_err(rejected)?;
    openai_body(
        &context.chat.model,
        &messages,
        optional,
        <&'static str>::from(context.provider),
        &context.deployment.api_base,
    )
}

fn sail_transform(
    context: &Context<'_>,
    optional: &Object,
    drop_params: bool,
) -> Result<Object, OperationError> {
    let environment = BTreeMap::<String, String>::new();
    let content = ChatContent {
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
    let config = SailChatConfig {
        settings: SailSettings {
            global_drop_params: context.settings.drop_params,
        },
    };
    config
        .transform_request(&content, drop_params)
        .map_err(rejected)
}

fn openai_transform(context: &Context<'_>, optional: &Object) -> Result<Object, OperationError> {
    let provider_name = if context.provider == ProviderId::Zai {
        // ChatContent strips cache_control from every provider but a non-hosted openai one, and ZaiChatConfig keeps it
        "openai"
    } else {
        <&'static str>::from(context.provider)
    };
    openai_body(
        &context.chat.model,
        &context.chat.request.messages,
        optional,
        provider_name,
        &context.deployment.api_base,
    )
}
