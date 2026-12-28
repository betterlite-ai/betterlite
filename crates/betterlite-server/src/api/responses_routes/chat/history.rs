use std::sync::Arc;

use betterlite_core::api::bfl::poll::TokioSleeper;
use betterlite_core::api::responses_chat_call::error::AsyncCallError;
use betterlite_core::api::responses_chat_call::handler::async_response_handler;
use betterlite_core::api::responses_chat_call::records::{
    CallOutcome, ResponseCall, ResponseChatCall,
};
use betterlite_core::api::responses_create::error::BridgeError;
use betterlite_core::api::responses_session_history::SessionHistory;
use betterlite_core::api::responses_session_history::error::SessionHistoryError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_spend::responses_session_store::PostgresSessionLogs;

use super::Assembly;
use crate::api::responses_routes::provider::Provider;
use crate::spend::log_payload::cold_storage::ColdStorageHandler;
use crate::spend::log_payload::registry_loggers::RegistryLoggers;

// litellm.aresponses: the session hook puts the previous response's stored turns before the new input
pub(super) async fn replay_session(
    provider: &Provider,
    deps: &ResponseChatCall<'_, Provider>,
    call: ResponseCall<'_, Assembly>,
) -> Result<CallOutcome<Assembly>, BridgeError> {
    let shared = &provider.server.shared;
    let sections = &provider.server.config.sections;
    // prisma_client is None without a database, and LiteLLM's lookup then answers no rows
    let repository = shared.db.as_deref().map(|db| PostgresSessionLogs {
        store: PostgresStore::clone(db),
    });
    let cold_storage = sections
        .spend_storage
        .cold_storage_custom_logger
        .clone()
        .map(|selected| ColdStorageHandler {
            injected: None,
            selected: Some(selected),
            loggers: Arc::new(RegistryLoggers {
                registry: Arc::clone(&shared.callbacks),
            }),
        });
    let history = SessionHistory {
        repository: repository.as_ref(),
        cold_storage: cold_storage.as_ref(),
        sleeper: &TokioSleeper,
        lookup: sections.responses_session_lookup,
        disable_spend_logs: sections.spend_storage.disable_spend_logs == Some(true),
        limits: deps.limits,
        // LiteLLM reads its one TOOL_CALLS_CACHE in both places, and the caller's view stands in for it
        input_cache: &provider.tool_calls,
        tool_calls: &*provider.tool_calls,
    };
    async_response_handler(deps, &history, call)
        .await
        .map_err(|error| {
            let message = error.to_string();
            // exception_type hands the session's BadRequestError back unchanged; every other failure is dispatched as text
            let class =
                if let AsyncCallError::Session(SessionHistoryError::NoMessages(raised)) = error {
                    Some(raised)
                } else {
                    None
                };
            BridgeError { message, class }
        })
}
