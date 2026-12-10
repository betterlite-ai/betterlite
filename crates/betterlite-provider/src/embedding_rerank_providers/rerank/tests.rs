#![cfg(test)]

use betterlite_openai::openai_base_config::Headers as OpenAiHeaders;
use std::collections::BTreeMap;
use std::error::Error as _;
use std::time::Duration;

use betterlite_config::sections::{cohere_rerank_settings, jina_infinity_rerank};
use betterlite_core::embedding_rerank_providers::RerankConfig;
use betterlite_models::decisions::Json;
use betterlite_openai::api::rerank_contracts::records::{RerankDocument, RerankResponse};
use betterlite_openai::deepinfra::rerank::RerankError;

use super::config::map_family_params;
use super::{FamilyRerankConfig, deepinfra_response};
use crate::api::rerank_contracts::{
    BaseRerankConfig as _, EnvironmentRequest, HeaderMap, Headers, MapCohereRerankParams, Params,
};
use crate::embedding_rerank_providers::error::FamilyError;

#[test]
fn deepinfra_rerank_failure_keeps_its_typed_source() {
    let failure = FamilyError::DeepinfraRerank(RerankError::MissingApiBase);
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
    assert_eq!(
        family
            .url(Some("https://api.deepinfra.com/v1/openai"))
            .unwrap(),
        "https://api.deepinfra.com/v1/inference/"
    );
    assert_eq!(
        family.get_complete_url(
            Some("https://api.deepinfra.com/v1/openai"),
            "reranker",
            None
        ),
        "https://api.deepinfra.com/v1/inference/reranker"
    );
    assert!(matches!(
        family.endpoint(None, "reranker"),
        Err(FamilyError::DeepinfraRerank(RerankError::MissingApiBase))
    ));
}

#[test]
fn deepinfra_response_projects_scores_and_request_identity() {
    let response = deepinfra_response(
        br#"{"scores":[0.9],"input_tokens":4,"request_id":"r-1"}"#,
        "deepinfra/reranker",
        RerankResponse::default(),
    );
    assert_eq!(response.id.as_deref(), Some("r-1"));
    assert_eq!(response.results.as_ref().map(Vec::len), Some(1));
    assert_eq!(
        response.hidden_params.get("model"),
        Some(&Json::Text(String::from("deepinfra/reranker")))
    );
}

#[test]
fn deepinfra_family_config_resolves_keys_and_errors() {
    let cohere = cohere_rerank_settings::Settings::default();
    let host = jina_infinity_rerank::Settings::default();
    let environment =
        BTreeMap::from([(String::from("DEEPINFRA_API_KEY"), String::from("env-key"))]);
    let family = FamilyRerankConfig {
        config: RerankConfig::Deepinfra,
        cohere: &cohere,
        host: &host,
        environment: &environment,
    };
    let empty_headers: Headers = BTreeMap::new();
    let headers = family
        .validate_environment(EnvironmentRequest {
            headers: &empty_headers,
            model: "reranker",
            api_key: None,
            optional_params: None,
            litellm_params: None,
        })
        .unwrap();
    assert_eq!(
        headers.get("Authorization").map(String::as_str),
        Some("Bearer env-key")
    );
    assert_eq!(
        family
            .get_error_class(
                "{\"detail\":{\"error\":\"bad key\"}}",
                401,
                HeaderMap::new()
            )
            .message,
        "bad key"
    );
}

#[test]
fn deepinfra_family_config_lists_supported_parameters() {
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
        family.supported_rerank_params("reranker"),
        [String::from("query"), String::from("documents")]
    );
    let request = Params::from([(String::from("query"), Json::Text(String::from("query")))]);
    let headers = OpenAiHeaders::new();
    assert_eq!(
        family
            .transform_rerank_request("reranker", &request, &headers, None)
            .unwrap(),
        request
    );
}

#[test]
fn deepinfra_family_prepare_and_decode_use_leaf_shapes() {
    let headers = OpenAiHeaders::new();
    let body = Params::from([(
        String::from("queries"),
        Json::List(vec![Json::Text(String::from("query"))]),
    )]);
    let prepared = super::prepare(
        RerankConfig::Deepinfra,
        "https://api.deepinfra.com/v1/inference/reranker",
        &headers,
        &body,
        Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(
        prepared.0.url.as_str(),
        "https://api.deepinfra.com/v1/inference/reranker"
    );
    assert_eq!(prepared.0.body, serde_json::to_vec(&body).unwrap());
    let decoded = super::decode(RerankConfig::Deepinfra, 200, br#"{"scores":[0.8]}"#).unwrap();
    assert_eq!(decoded.results.as_ref().map(Vec::len), Some(1));
}

#[test]
fn deepinfra_maps_queries_and_supported_overlays() {
    let mut options: Params =
        serde_json::from_str(r#"{"instruction":"rank","webhook":"https://hook"}"#).unwrap();
    let documents = [RerankDocument::Text(String::from("one"))];
    let request = MapCohereRerankParams {
        non_default_params: &mut options,
        model: "deepinfra/model",
        drop_params: false,
        query: "find it",
        documents: &documents,
        custom_llm_provider: Some("deepinfra"),
        top_n: None,
        rank_fields: None,
        return_documents: None,
        max_chunks_per_doc: None,
        max_tokens_per_doc: None,
        instruction: None,
    };
    let mapped = map_family_params(RerankConfig::Deepinfra, &request);
    assert_eq!(
        mapped.get("queries"),
        Some(&Json::List(vec![Json::Text(String::from("find it"))]))
    );
    assert_eq!(mapped.get("instruction"), options.get("instruction"));
    assert_eq!(mapped.get("webhook"), options.get("webhook"));
}
