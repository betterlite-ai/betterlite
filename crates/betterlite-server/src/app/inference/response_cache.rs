mod assembled;
pub(crate) mod attempt;
pub(crate) mod embedding;
pub(crate) mod facade;
mod family_tests;
pub(crate) mod kwargs;
mod native_tests;
pub(crate) mod replay;
pub(crate) mod step;
pub(crate) mod tests;

use std::num::TryFromIntError;
use std::sync::Arc;

use betterlite_cache::backend::BackendError;
use betterlite_cache::embedding_merge::error::{MergeError, ProcessError};
use betterlite_cache::embedding_merge::response::CachedEmbeddingResponse;
use betterlite_cache::handler::HandlerError;
use betterlite_cache::replay::ReplayError;
use betterlite_cache::write_completion::result::CacheableResult;
use betterlite_cache::write_completion::store::StoreError;
use betterlite_core::caching::hit_callbacks::context::CacheHitError;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::embedding::EmbeddingInput;
use betterlite_server_ops::cache_routes::admin::CacheAdminError;
use betterlite_tokenizer::count::error::CountError;
use tokio::sync::OnceCell;

use self::replay::CachedAnswer;
use self::step::ResponseCacheStep;
use crate::state::ServerState;

#[derive(Debug, thiserror::Error)]
pub(crate) enum ResponseCacheError {
    #[error("the response cache could not be opened: {source}")]
    Facade {
        #[source]
        source: CacheAdminError,
    },
    #[error("the cache request could not be read: {source}")]
    Handler {
        #[from]
        source: HandlerError,
    },
    #[error("the cached answer could not be replayed: {source}")]
    Replay {
        #[from]
        source: ReplayError,
    },
    #[error("the cached embeddings could not be read: {source}")]
    Embeddings {
        #[from]
        source: ProcessError<CountError>,
    },
    #[error("the cached embeddings could not be merged: {source}")]
    Merge {
        #[from]
        source: MergeError,
    },
    #[error("the answer could not be stored: {source}")]
    Store {
        #[from]
        source: StoreError,
    },
    #[error("the cache hit could not be recorded: {source}")]
    Hit {
        #[from]
        source: CacheHitError,
    },
    #[error("the in-memory cache tier could not be built: {source}")]
    Memory {
        #[source]
        source: BackendError,
    },
    #[error("the bundled token counter could not be loaded")]
    Counter,
    #[error("the request or the answer could not be read for the cache: {source}")]
    Json {
        #[from]
        source: serde_json::Error,
    },
    #[error("a cached embedding count does not fit the answer: {source}")]
    Count {
        #[from]
        source: TryFromIntError,
    },
}

// what the lookup found: no lookup at all, nothing cached, a converted hit, or the cached part of an embedding batch
pub(crate) enum Found {
    Skipped,
    Miss,
    Hit {
        answer: CachedAnswer,
        cache_key: Option<String>,
    },
    Embeddings {
        cached: Option<CachedEmbeddingResponse>,
        complete: bool,
        uncached: EmbeddingInput,
    },
}

// the step is built once per route set, on its first request, since building it needs the server state
pub(crate) type CacheStepSlot = Arc<OnceCell<Option<ResponseCacheStep>>>;

// a step that cannot be built leaves the routes uncached, as LiteLLM answers when litellm.cache is unset
pub(crate) async fn cache_step<'slot>(
    slot: &'slot CacheStepSlot,
    server: &ServerState,
) -> Option<&'slot ResponseCacheStep> {
    let built = slot
        .get_or_init(|| async {
            ResponseCacheStep::new(server)
                .inspect_err(|error| tracing::warn!(%error, "the response cache step is off"))
                .ok()
        })
        .await;
    built.as_ref()
}

// the JSON a stored chat answer is written as: model_dump_json leaves the private hidden params out
pub(crate) fn stored_chat(mut body: JsonObject) -> CacheableResult {
    body.shift_remove("_hidden_params");
    CacheableResult::Chat(Json::Object(body))
}
