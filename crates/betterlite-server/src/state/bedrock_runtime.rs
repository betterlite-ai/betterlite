use betterlite_bedrock::model_routes::ParamMap;
use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_prompts::bedrock_images::remote::{RemoteImage, TRANSPORT_LIMITS};
use betterlite_provider::bedrock_dispatch::Globals;
use betterlite_provider::bedrock_dispatch::runtime::{BedrockRuntime, user_urls};

use super::anthropic_runtime::Slot;
use super::shared::Shared;

// Both chat paths already carry the shared Anthropic catalogs, media fetcher and beta matrix.
pub(super) fn install(config: &Config, shared: &Shared, executor: &ChatExecutor) -> Slot {
    let mut slot = Slot::new(config, shared);
    if let Ok(runtime) = &mut slot.runtime
        && let Some(chat) = Arc::get_mut(runtime)
    {
        let sections = &config.sections;
        let globals = Globals {
            api_base: sections.resource_sdk_settings.api_base.clone(),
            api_key: sections.resource_sdk_settings.api_key.clone(),
            environment: shared.environment.clone(),
            nova_key: sections.bedrock_nova_chat.amazon_nova_api_key.clone(),
            headers: BTreeMap::new(),
            prompts: ParamMap::new(),
        };
        chat.bedrock = Some(BedrockRuntime {
            ids: executor
                .deployments
                .iter()
                .map(|deployment| deployment.model_id.clone())
                .collect(),
            settings: sections.bedrock_settings.clone(),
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
            globals,
        });
    }
    slot
}
