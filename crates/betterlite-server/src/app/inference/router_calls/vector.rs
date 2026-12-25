use crate::state::ServerState;
use betterlite_openai::chat::deployment::OpenAiDefaults;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_transcribe::vector_store_contracts::executor::DirectEmbeddingExecutor;
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysRng};
use std::sync::{Arc, Mutex, Weak};

// B1058 owns its executor by value. Reuse the server's transport and model catalog without rebuilding TLS.
pub(super) fn direct(weak: &Weak<ServerState>) -> Result<DirectEmbeddingExecutor, GenericError> {
    let state = weak
        .upgrade()
        .ok_or_else(|| GenericError::from(plain_error("router closed")))?;
    let shared = &state.executor;
    let executor = embedding_client(shared)?;
    let sdk = &state.config.sections.resource_sdk_settings;
    let bases = [&sdk.api_base, &sdk.openai_base_url, &sdk.openai_api_base];
    let keys = [&sdk.api_key, &sdk.openai_key, &sdk.openai_api_key];
    let defaults = OpenAiDefaults {
        request_timeout: state.config.litellm_settings.request_timeout,
        api_bases: bases.into_iter().flatten().cloned().collect(),
        api_keys: keys.into_iter().flatten().cloned().collect(),
        organization: sdk
            .organization
            .clone()
            .or_else(|| sdk.openai_organization.clone()),
        global_drop_params: state.config.sections.drop_params.policy.global_drop_params,
    };
    Ok(DirectEmbeddingExecutor {
        executor,
        deployments: shared.deployments.clone(),
        defaults,
        catalog: Arc::clone(&shared.bundled_catalog),
    })
}

fn embedding_client(shared: &ChatExecutor) -> Result<ChatExecutor, GenericError> {
    let random = StdRng::try_from_rng(&mut SysRng)
        .map_err(|error| GenericError::from(plain_error(&error.to_string())))?;
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)
        .map_err(|error| GenericError::from(plain_error(&error.to_string())))?;
    Ok(ChatExecutor {
        deployments: Vec::new(),
        client: shared.client.clone(),
        vertex_dispatch_settings: shared.vertex_dispatch_settings.clone(),
        vertex_chat: shared.vertex_chat.as_ref().map(Arc::clone),
        bundled_catalog: Arc::clone(&shared.bundled_catalog),
        catalog: shared.catalog.clone(),
        random: Mutex::new(random),
        clock: shared.clock,
        next_id: shared.next_id,
        mock: shared.mock.clone(),
        mock_chat: shared.mock_chat,
        mock_embedding: shared.mock_embedding,
        redactor,
    })
}
