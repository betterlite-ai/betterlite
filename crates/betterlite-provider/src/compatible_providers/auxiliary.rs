use crate::compatible_chat_call::error::CompatibleChatError;
use crate::compatible_chat_call::execution::CompatibleChatExecution;
use crate::compatible_chat_call::send::CompatibleChatOutcome;
use crate::compatible_embedding_call::{SharedEmbedding, send_shared};
use crate::gdc_auth::{
    authenticator::{GdcAuth, GdcValidation},
    error::GdcAuthError,
    headers::Headers as GdcHeaders,
};
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_pre_post::env::PrePostEnv;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::compatible_embedding::error::EmbeddingError;
use betterlite_openai::compatible_models::error::ModelInfoError;
use betterlite_openai::compatible_models::{
    ModelListCache, ModelQuery, TokenLimits, discover_model_limits,
};
use betterlite_openai::embedding::EmbeddingResponse;

// Legacy execution and on-demand discovery are separate operations; ordinary chat never selects them.
pub enum Auxiliary<'call> {
    Gdc {
        auth: &'call GdcAuth,
        validation: GdcValidation<'call>,
    },
    Embedding(&'call SharedEmbedding<'call>),
    Legacy(&'call CompatibleChatExecution<'call>),
    Discover {
        query: &'call ModelQuery<'call>,
        cache: &'call dyn ModelListCache,
    },
}

pub enum AuxiliaryResult {
    Gdc(GdcHeaders),
    Embedding(EmbeddingResponse),
    Legacy(CompatibleChatOutcome),
    Models(TokenLimits),
}

#[derive(Debug, thiserror::Error)]
pub enum AuxiliaryError {
    #[error(transparent)]
    Gdc(#[from] GdcAuthError),
    #[error(transparent)]
    Embedding(#[from] EmbeddingError),
    #[error(transparent)]
    Legacy(#[from] CompatibleChatError),
    #[error(transparent)]
    Models(#[from] ModelInfoError),
}

pub async fn dispatch(
    operation: Auxiliary<'_>,
    client: &ProxiedClient,
    state: &mut LoggingState,
    env: &PrePostEnv<'_>,
) -> Result<AuxiliaryResult, AuxiliaryError> {
    match operation {
        Auxiliary::Gdc { auth, validation } => Ok(AuxiliaryResult::Gdc(
            auth.validate_environment(validation).await?,
        )),
        Auxiliary::Embedding(call) => Ok(AuxiliaryResult::Embedding(
            send_shared(call.handler_call(), client, state, env).await?,
        )),
        Auxiliary::Legacy(execution) => Ok(AuxiliaryResult::Legacy(
            execution.execute(client, state, env).await?,
        )),
        Auxiliary::Discover { query, cache } => Ok(AuxiliaryResult::Models(
            discover_model_limits(client, cache, query).await?,
        )),
    }
}
