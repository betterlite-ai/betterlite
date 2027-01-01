use std::sync::{Arc, Mutex, PoisonError};

use betterlite_bedrock::aws_endpoints::live_reads::AttemptKeys;
use betterlite_http::proxy::ProxiedClient;
use betterlite_openai::chat::MockSettings;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::text_completion_execution::CompletionExecutor;
use betterlite_redact::secret::Redactor;
use rand::SeedableRng as _;

use crate::routes::chat::streaming::ChatCalls;
use crate::server::chat_setup::legacy_providers::LegacyProviders;
use crate::server::chat_setup::provider_call::CallAttempt;

pub(in crate::app::inference::router_completion) fn isolated(
    shared: &ChatCalls,
    client: ProxiedClient,
    mock: MockSettings,
    legacy: Option<LegacyProviders>,
    bedrock: Option<(String, AttemptKeys)>,
) -> ChatCalls {
    let handoff = shared.attempt.handoff.clone();
    let source = &shared.executor;
    let rng = &source.random;
    let random = rng.lock().unwrap_or_else(PoisonError::into_inner).fork();
    let executor = ChatExecutor {
        client: client.clone(),
        mock,
        deployments: Vec::new(),
        random: Mutex::new(random),
        model_cost: Arc::clone(&source.model_cost),
        catalog: source.catalog.clone(),
        redactor: Redactor::clone(&source.redactor),
        clock: source.clock,
        next_id: source.next_id,
        mock_chat: source.mock_chat,
        mock_embedding: source.mock_embedding,
        vertex_chat: source.vertex_chat.as_ref().map(Arc::clone),
        vertex_dispatch_settings: source.vertex_dispatch_settings.clone(),
    };
    ChatCalls {
        executor: Arc::new(executor),
        completion: CompletionExecutor::new(client, Arc::clone(&source.model_cost)),
        counter: Arc::clone(&shared.counter),
        anthropic: Arc::clone(&shared.anthropic),
        owns_bedrock: shared.owns_bedrock,
        attempt: CallAttempt { bedrock, handoff },
        regional: Arc::clone(&shared.regional),
        self_hosted: Arc::clone(&shared.self_hosted),
        subscription: Arc::clone(&shared.subscription),
        azure: Arc::clone(&shared.azure),
        legacy: legacy.map_or_else(|| Arc::clone(&shared.legacy), Arc::new),
        system_first: shared.system_first,
        overrides: Arc::clone(&shared.overrides),
    }
}
