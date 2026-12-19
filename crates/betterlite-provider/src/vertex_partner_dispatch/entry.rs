use betterlite_http::proxy::ProxiedClient;
use betterlite_vertex::model_policy::error::VertexAiError;

use super::{VertexPartnerHandlers, VertexPartnerPrepared, VertexPartnerResult};

pub(super) async fn execute<Handlers>(
    prepared: &VertexPartnerPrepared,
    handlers: &Handlers,
    client: &ProxiedClient,
) -> Result<VertexPartnerResult, VertexAiError>
where
    Handlers: VertexPartnerHandlers + Sync,
{
    match prepared {
        VertexPartnerPrepared::CodestralFim(call) => handlers.codestral_fim(client, call).await,
        VertexPartnerPrepared::Claude(call) => handlers.claude(client, call).await,
        VertexPartnerPrepared::OpenAiLike(call) => handlers.openai_like(client, call).await,
        VertexPartnerPrepared::Compatible(call) => handlers.compatible(client, call).await,
        VertexPartnerPrepared::Gemma(call) => handlers.gemma(client, call).await,
        VertexPartnerPrepared::ModelGarden(call) => handlers.model_garden(client, call).await,
        VertexPartnerPrepared::CountTokens(call) => handlers.count_tokens(client, call).await,
    }
}
