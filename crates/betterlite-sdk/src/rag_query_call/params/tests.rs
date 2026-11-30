#![cfg(test)]

use betterlite_core::api::vector_search_execution::config::Params;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;

use crate::rag_query_call::error::RagQueryError;
use crate::rag_query_call::params::{
    Declared, RerankSettings, RetrievalConfig, build_search_params,
};

fn object(source: &str) -> JsonObject {
    serde_json::from_str(source).expect("the fixture is an object")
}

fn json(source: &str) -> Json {
    serde_json::from_str(source).expect("the fixture is JSON")
}

fn config(source: &str) -> RetrievalConfig {
    RetrievalConfig::from_fields(&object(source)).expect("the fixture is a retrieval config")
}

fn params(source: &str) -> Params {
    serde_json::from_str(source).expect("the fixture is a params map")
}

#[test]
fn retrieval_config_kept_absent_and_null_apart() {
    let absent = config(r#"{"vector_store_id":"vs"}"#);
    assert_eq!(absent.custom_llm_provider, Declared::Absent);
    assert_eq!(absent.top_k, Declared::Absent);

    let null = config(r#"{"vector_store_id":"vs","custom_llm_provider":null,"top_k":null}"#);
    assert_eq!(null.custom_llm_provider, Declared::Null);
    assert_eq!(null.top_k, Declared::Null);

    let given = config(r#"{"vector_store_id":"vs","custom_llm_provider":"bedrock","top_k":4}"#);
    assert_eq!(
        given.custom_llm_provider,
        Declared::Value(String::from("bedrock"))
    );
    assert_eq!(given.top_k, Declared::Value(4));
}

#[test]
fn retrieval_config_requires_a_string_vector_store_id() {
    let missing = RetrievalConfig::from_fields(&object("{}")).unwrap_err();
    assert!(matches!(
        missing,
        RagQueryError::MissingField("vector_store_id")
    ));

    let null = RetrievalConfig::from_fields(&object(r#"{"vector_store_id":null}"#)).unwrap_err();
    assert!(matches!(
        null,
        RagQueryError::MissingField("vector_store_id")
    ));

    let wrong = RetrievalConfig::from_fields(&object(r#"{"vector_store_id":5}"#)).unwrap_err();
    assert!(matches!(
        wrong,
        RagQueryError::Field {
            field: "vector_store_id",
            ..
        }
    ));
}

#[test]
fn retrieval_config_rejects_wrong_typed_fields() {
    let provider = RetrievalConfig::from_fields(&object(
        r#"{"vector_store_id":"vs","custom_llm_provider":5}"#,
    ))
    .unwrap_err();
    assert!(matches!(
        provider,
        RagQueryError::Field {
            field: "custom_llm_provider",
            ..
        }
    ));

    let text_top_k =
        RetrievalConfig::from_fields(&object(r#"{"vector_store_id":"vs","top_k":"10"}"#))
            .unwrap_err();
    assert!(matches!(
        text_top_k,
        RagQueryError::Field { field: "top_k", .. }
    ));

    let fractional =
        RetrievalConfig::from_fields(&object(r#"{"vector_store_id":"vs","top_k":10.5}"#))
            .unwrap_err();
    assert!(matches!(
        fractional,
        RagQueryError::Field { field: "top_k", .. }
    ));
}

#[test]
fn rerank_settings_default_to_disabled() {
    let absent = RerankSettings::from_fields(&object("{}")).unwrap();
    assert!(!absent.enabled);
    assert_eq!(absent.model, None);
    assert_eq!(absent.top_n, Declared::Absent);

    let null = RerankSettings::from_fields(&object(r#"{"enabled":null}"#)).unwrap();
    assert!(!null.enabled);

    let disabled = RerankSettings::from_fields(&object(r#"{"enabled":false}"#)).unwrap();
    assert!(!disabled.enabled);

    let enabled = RerankSettings::from_fields(&object(r#"{"enabled":true}"#)).unwrap();
    assert!(enabled.enabled);
}

#[test]
fn rerank_settings_reject_a_non_boolean_enabled() {
    let error = RerankSettings::from_fields(&object(r#"{"enabled":1}"#)).unwrap_err();
    assert!(matches!(
        error,
        RagQueryError::Field {
            field: "enabled",
            ..
        }
    ));
}

#[test]
fn rerank_settings_keep_absent_and_null_top_n_apart() {
    let given = RerankSettings::from_fields(&object(r#"{"enabled":true,"top_n":3}"#)).unwrap();
    assert_eq!(given.top_n, Declared::Value(3));

    let null = RerankSettings::from_fields(&object(r#"{"enabled":true,"top_n":null}"#)).unwrap();
    assert_eq!(null.top_n, Declared::Null);

    let wrong =
        RerankSettings::from_fields(&object(r#"{"enabled":true,"top_n":"3"}"#)).unwrap_err();
    assert!(matches!(wrong, RagQueryError::Field { field: "top_n", .. }));
}

#[test]
fn build_search_params_merge_the_layers_in_order() {
    let configured = config(
        r#"{"vector_store_id":"vs","aws_region_name":"us-east-1","embedding_model":"emb","filters":{"team":"config"}}"#,
    );
    let extras = object(r#"{"temperature":0.5,"top_p":1,"aws_region_name":"eu-west-1"}"#);
    let store = object(r#"{"temperature":0.1,"api_key":"secret"}"#);
    let top_level = json(r#"{"team":"top"}"#);
    let merged = build_search_params(&configured, Some(&top_level), &extras, Some(&store)).unwrap();
    assert_eq!(
        merged.fields,
        params(
            r#"{"aws_region_name":"eu-west-1","embedding_model":"emb","temperature":0.1,"top_p":1,"filters":{"team":"config"},"api_key":"secret"}"#
        )
    );
}

#[test]
fn build_search_params_take_filters_from_retrieval_filter_first() {
    let all = config(r#"{"vector_store_id":"vs","retrieval_filter":{"r":1},"filters":{"f":2}}"#);
    let top_level = json(r#"{"t":3}"#);
    let retrieval_merged =
        build_search_params(&all, Some(&top_level), &JsonObject::new(), None).unwrap();
    assert_eq!(
        retrieval_merged.fields.get("filters"),
        Some(&json(r#"{"r":1}"#))
    );

    let empty_retrieval =
        config(r#"{"vector_store_id":"vs","retrieval_filter":{},"filters":{"f":2}}"#);
    let filters_merged =
        build_search_params(&empty_retrieval, Some(&top_level), &JsonObject::new(), None).unwrap();
    assert_eq!(
        filters_merged.fields.get("filters"),
        Some(&json(r#"{"f":2}"#))
    );

    let empty_both = config(r#"{"vector_store_id":"vs","retrieval_filter":{},"filters":null}"#);
    let top_merged =
        build_search_params(&empty_both, Some(&top_level), &JsonObject::new(), None).unwrap();
    assert_eq!(top_merged.fields.get("filters"), Some(&json(r#"{"t":3}"#)));

    let empty_top = json("{}");
    let empty_merged =
        build_search_params(&empty_both, Some(&empty_top), &JsonObject::new(), None).unwrap();
    assert!(!empty_merged.fields.contains_key("filters"));
}

#[rstest]
#[case("aws_region_name")]
#[case("vector_bucket_name")]
#[case("embedding_model")]
#[case("litellm_embedding_model")]
#[case("litellm_embedding_config")]
#[case("litellm_credential_name")]
fn build_search_params_forward_each_allowlisted_key(#[case] name: &str) {
    let configured = config(&format!(
        r#"{{"vector_store_id":"vs","{name}":"sentinel"}}"#
    ));
    let merged = build_search_params(&configured, None, &JsonObject::new(), None).unwrap();
    assert_eq!(merged.fields.get(name), Some(&json(r#""sentinel""#)));
}

#[test]
fn build_search_params_drop_keys_outside_the_allowlist() {
    let configured = config(
        r#"{"vector_store_id":"vs","api_base":"https://evil.example","api_key":"secret","litellm_credential_name":"cred"}"#,
    );
    let merged = build_search_params(&configured, None, &JsonObject::new(), None).unwrap();
    assert_eq!(
        merged.fields,
        params(r#"{"litellm_credential_name":"cred"}"#)
    );
}

#[test]
fn build_search_params_forward_a_present_null_forwardable() {
    let configured = config(r#"{"vector_store_id":"vs","aws_region_name":null}"#);
    let merged = build_search_params(&configured, None, &JsonObject::new(), None).unwrap();
    assert_eq!(merged.fields, params(r#"{"aws_region_name":null}"#));
}

#[test]
fn build_search_params_drop_the_pipeline_set_store_keys() {
    let store = object(
        r#"{"vector_store_id":"other","query":"other","max_num_results":1,"custom_llm_provider":"other","router":{},"api_key":"secret"}"#,
    );
    let configured = config(r#"{"vector_store_id":"vs"}"#);
    let merged = build_search_params(&configured, None, &JsonObject::new(), Some(&store)).unwrap();
    assert_eq!(merged.fields, params(r#"{"api_key":"secret"}"#));
}

#[rstest]
#[case("vector_store_id")]
#[case("query")]
#[case("max_num_results")]
#[case("custom_llm_provider")]
#[case("router")]
fn build_search_params_reject_a_caller_extra_named_like_a_pipeline_key(#[case] name: &str) {
    let configured = config(r#"{"vector_store_id":"vs"}"#);
    let extras = object(&format!(r#"{{"{name}":1}}"#));
    let error = build_search_params(&configured, None, &extras, None).unwrap_err();
    let message = error.to_string();
    assert_eq!(
        message,
        format!("asearch() got multiple values for keyword argument '{name}'")
    );
    assert!(matches!(error, RagQueryError::DuplicateArgument(_)));
}
