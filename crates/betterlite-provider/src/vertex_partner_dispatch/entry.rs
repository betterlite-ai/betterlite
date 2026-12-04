use betterlite_vertex::model_policy::error::VertexAiError;

use super::{VertexPartnerHandlers, VertexPartnerPrepared, VertexPartnerResult};

pub(super) async fn execute<Handlers>(
    prepared: &VertexPartnerPrepared,
    handlers: &Handlers,
) -> Result<VertexPartnerResult, VertexAiError>
where
    Handlers: VertexPartnerHandlers + Sync,
{
    match prepared {
        VertexPartnerPrepared::CodestralFim(call) => handlers.codestral_fim(call).await,
        VertexPartnerPrepared::Claude(call) => handlers.claude(call).await,
        VertexPartnerPrepared::OpenAiLike(call) => handlers.openai_like(call).await,
        VertexPartnerPrepared::Compatible(call) => handlers.compatible(call).await,
        VertexPartnerPrepared::Gemma(call) => handlers.gemma(call).await,
        VertexPartnerPrepared::ModelGarden(call) => handlers.model_garden(call).await,
        VertexPartnerPrepared::CountTokens(call) => handlers.count_tokens(call).await,
    }
}
