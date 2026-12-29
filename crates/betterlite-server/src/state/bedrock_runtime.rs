use betterlite_bedrock::invoke_events::DecoderClock;
use betterlite_bedrock::model_routes::ParamMap;
use betterlite_openai::compatible_wire::system_clock;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::SystemTime;

use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_config::sections::claude_platform_inputs::PlatformInputs;
use betterlite_config::types::Config;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_prompts::bedrock_images::remote::{RemoteImage, TRANSPORT_LIMITS};
use betterlite_provider::bedrock_dispatch::Globals;
use betterlite_provider::bedrock_dispatch::runtime::{
    BedrockRuntime, Sources, chat_settings, metadata_policy, user_urls,
};

use super::anthropic_runtime::Slot;
use super::shared::Shared;

// Both chat paths already carry the shared Anthropic catalogs, media fetcher and beta matrix.
pub(super) fn install(config: &Config, shared: &Shared, executor: &ChatExecutor) -> Slot {
    let mut slot = Slot::new(config, shared);
    if let Ok(runtime) = &mut slot.runtime
        && let Some(chat) = Arc::get_mut(runtime)
    {
        let mut bedrock = bedrock_runtime(config, shared, executor);
        assign_runtime_ids(&mut bedrock.ids, executor);
        // The last slot has no file credentials or workspace for a live or user deployment.
        bedrock.ids.push((executor.next_id)().to_string());
        bedrock.settings.deployments.push(AwsSettings::default());
        bedrock.platform.deployments.push(PlatformInputs::default());
        chat.bedrock = Some(bedrock);
    }
    slot
}

// Give colliding public IDs unique runtime keys while keeping the settings in file order.
fn assign_runtime_ids(ids: &mut [String], executor: &ChatExecutor) {
    let mut positions = BTreeMap::<_, Vec<_>>::new();
    for id in ids {
        positions.entry(id.clone()).or_default().push(id);
    }
    let collisions = positions.into_values().filter(|group| group.len() > 1);
    for id in collisions.flatten() {
        *id = (executor.next_id)().to_string();
    }
}

fn bedrock_runtime(config: &Config, shared: &Shared, executor: &ChatExecutor) -> BedrockRuntime {
    let sections = &config.sections;
    BedrockRuntime {
        environment: shared
            .environment
            .iter()
            .filter(|(key, _)| matches!(key.as_str(), "OPENAI_BASE_URL" | "OPENAI_API_BASE"))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
        catalog: executor.catalog.clone(),
        sources: sources(executor),
        policy: metadata_policy(&config.litellm_settings.bedrock_metadata_fields),
        drops: sections.drop_params.clone(),
        ids: executor
            .deployments
            .iter()
            .map(|deployment| deployment.model_id.clone())
            .collect(),
        settings: chat_settings(config, &executor.deployments),
        endpoints: sections.bedrock_aws_endpoints.clone(),
        legacy: sections.bedrock_legacy_models.clone(),
        invoke: sections.bedrock_invoke_request.clone(),
        converse: sections.bedrock_converse_messages.clone(),
        platform: sections.claude_platform_inputs.clone(),
        credentials: shared.aws_credentials.clone(),
        remote: RemoteImage {
            client: shared.client.clone(),
            urls: user_urls(config),
            deadline: TRANSPORT_LIMITS.read_timeout,
            max_download_size_mb: sections.image_url_download.max_download_size_mb,
        },
        globals: Globals {
            api_base: sections.resource_sdk_settings.api_base.clone(),
            api_key: sections.resource_sdk_settings.api_key.clone(),
            mantle: sections.bedrock_mantle_inputs.clone(),
            nova: sections.bedrock_nova_chat.clone(),
            headers: sections.embedding_provider_settings.headers.clone(),
            prompts: ParamMap::new(),
        },
    }
}

fn sources(executor: &ChatExecutor) -> Sources {
    Sources {
        clock: DecoderClock {
            next_id: executor.next_id,
            now: system_clock,
        },
        now: SystemTime::now,
    }
}
