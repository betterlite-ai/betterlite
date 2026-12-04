use super::*;

pub async fn prepare(
    input: VertexPartnerInput,
    catalog: &ModelCatalog,
    handlers: &ProductionHandlers,
) -> Result<VertexPartnerPrepared, VertexAiError> {
    let configured = betterlite_vertex::token_cache::access_token_source::configured_credentials(
        input.vertex_credentials.as_ref(),
    )
    .map_err(|error| VertexAiError {
        status_code: 500,
        message: error.to_string(),
        headers: None,
    })?;
    let access_token = handlers
        .credentials
        .get_access_token(configured.as_ref(), input.vertex_project.as_deref())
        .await
        .map_err(|error| VertexAiError {
            status_code: 500,
            message: error.to_string(),
            headers: None,
        })?;
    prepare_with_token(input, access_token, catalog)
}

pub async fn execute<Handlers>(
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
