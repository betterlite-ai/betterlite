use std::collections::BTreeMap;
use std::error::Error as _;

use betterlite_config::sections::{cohere_rerank_settings, jina_infinity_rerank};
use betterlite_openai::deepinfra::rerank::RerankError;

use super::{FamilyRerankConfig, deepinfra_failure};
use crate::embedding_rerank_providers::error::FamilyError;
use betterlite_core::embedding_rerank_providers::RerankConfig;

#[test]
fn deepinfra_rerank_failure_keeps_its_typed_source() {
    let failure = deepinfra_failure(RerankError::MissingApiBase);
    assert!(matches!(&failure, FamilyError::DeepinfraRerank(_)));
    assert_eq!(failure.to_string(), RerankError::MissingApiBase.to_string());
    assert_eq!(
        failure.source().map(ToString::to_string).as_deref(),
        Some("Deepinfra API Base is required; set it in the call or in DEEPINFRA_API_BASE")
    );
}

#[test]
fn deepinfra_endpoint_keeps_the_model_and_leaf_error() {
    let cohere = cohere_rerank_settings::Settings::default();
    let host = jina_infinity_rerank::Settings::default();
    let environment = BTreeMap::new();
    let family = FamilyRerankConfig {
        config: RerankConfig::Deepinfra,
        cohere: &cohere,
        host: &host,
        environment: &environment,
    };
    assert_eq!(
        family
            .endpoint(Some("https://api.deepinfra.com/v1/openai"), "reranker")
            .unwrap(),
        "https://api.deepinfra.com/v1/inference/reranker"
    );
    assert!(matches!(
        family.endpoint(None, "reranker"),
        Err(FamilyError::DeepinfraRerank(RerankError::MissingApiBase))
    ));
}
