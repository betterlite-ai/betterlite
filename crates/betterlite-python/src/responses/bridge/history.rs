use std::convert::Infallible;

use betterlite_config::api::responses_session_history::SessionLookupSettings;
use betterlite_core::api::bfl::poll::TokioSleeper;
use betterlite_core::api::responses_chat_call::completions::CompletionClient;
use betterlite_core::api::responses_chat_call::handler::async_response_handler;
use betterlite_core::api::responses_chat_call::records::{
    CallOutcome, ResponseCall, ResponseChatCall,
};
use betterlite_core::api::responses_create::error::BridgeError;
use betterlite_core::api::responses_session_history::{
    ColdStorageReader, SessionHistory, SessionLog, SpendLogQuery,
};
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use super::Assembly;

// prisma_client is None in an SDK process, so no spend log or cold copy can be read and no value of this type exists
#[derive(Clone, Copy)]
enum NoSessionStore {}

impl SpendLogQuery for NoSessionStore {
    #[cfg_attr(test, mutants::skip)]
    fn session_logs(
        &self,
        _sql: &'static str,
        _request_id: &str,
    ) -> impl Future<Output = Result<Vec<SessionLog>, TableError>> + Send {
        let &never = self;
        async move { match never {} }
    }
}

impl ColdStorageReader for NoSessionStore {
    type Error = Infallible;

    #[cfg_attr(test, mutants::skip)]
    fn proxy_server_request(
        &self,
        _object_key: &str,
    ) -> impl Future<Output = Result<Option<IndexMap<String, Json>>, Infallible>> + Send {
        let &never = self;
        async move { match never {} }
    }
}

// litellm.aresponses over a chat model: the session hook finds no rows, so only the request's own messages are merged
pub(super) async fn merged<Completions>(
    deps: &ResponseChatCall<'_, Completions>,
    call: ResponseCall<'_, Assembly>,
) -> Result<CallOutcome<Assembly>, BridgeError>
where
    Completions: CompletionClient + Sync,
{
    let history = SessionHistory {
        repository: None::<&NoSessionStore>,
        cold_storage: None::<&NoSessionStore>,
        sleeper: &TokioSleeper,
        lookup: SessionLookupSettings::default(),
        disable_spend_logs: false,
        limits: deps.limits,
        input_cache: &deps.cache,
        tool_calls: &*deps.cache,
    };
    async_response_handler(deps, &history, call)
        .await
        .map_err(BridgeError::from)
}

mod tests;
