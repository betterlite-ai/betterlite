use thiserror::Error;

#[derive(Debug, Error)]
pub enum EnrichmentError {
    #[error("the template's llm_enrichment has no parameter")]
    MissingParameter,
    #[error("the template's llm_enrichment has no prompt")]
    MissingPrompt,
    #[error("the blocked word entries could not be serialized")]
    Serialize {
        #[source]
        source: serde_json::Error,
    },
}
