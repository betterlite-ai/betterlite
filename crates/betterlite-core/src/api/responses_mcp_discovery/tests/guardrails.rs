use betterlite_logging::logging_metadata::params::MetadataMap;
use betterlite_models::decisions::Json;
use rstest::rstest;

use super::super::context::resolve_guardrail_context;
use super::super::error::DiscoveryPrepError;
use super::super::records::MetadataBucket;
use super::request_json;

fn json(source: &str) -> Json {
    serde_json::from_str(source).unwrap()
}

#[tokio::test]
async fn guardrail_context_merges_both_buckets() {
    let request = request_json(
        r#"{
            "litellm_metadata": {
                "guardrails": ["a"],
                "guardrail_config": {"p": 1},
                "_guardrail_pipelines": ["one"],
                "tags": ["lite"],
                "other": "dropped"
            },
            "metadata": {
                "guardrails": ["b"],
                "_guardrail_pipelines": ["two"],
                "applied_policies": {"x": true}
            },
            "guardrails": ["c"],
            "guardrail_config": {"q": 2},
            "model": "gpt-x"
        }"#,
    );
    let context = resolve_guardrail_context(&request).unwrap();
    assert_eq!(context.model, Some("gpt-x".to_owned()));
    let keys: Vec<&str> = context.metadata.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        vec![
            "guardrails",
            "guardrail_config",
            "_guardrail_pipelines",
            "tags",
            "applied_policies"
        ]
    );
    assert_eq!(context.metadata["guardrails"], json(r#"["a","b","c"]"#));
    assert_eq!(
        context.metadata["guardrail_config"],
        json(r#"{"p":1,"q":2}"#)
    );
    assert_eq!(context.metadata["_guardrail_pipelines"], json(r#"["two"]"#));
    assert_eq!(context.metadata["tags"], json(r#"["lite"]"#));
    assert_eq!(context.metadata["applied_policies"], json(r#"{"x":true}"#));
}

#[tokio::test]
async fn guardrail_context_omits_an_absent_model() {
    let request = request_json(r#"{"metadata":{"guardrails":null,"guardrail_config":null}}"#);
    let context = resolve_guardrail_context(&request).unwrap();
    assert_eq!(context.model, None);
    assert_eq!(context.metadata["guardrails"], json("[]"));
    assert_eq!(context.metadata["guardrail_config"], json("{}"));
}

#[rstest]
#[case::litellm_guardrails(
    r#"{"litellm_metadata":{"guardrails":"a"}}"#,
    "litellm_metadata.guardrails"
)]
#[case::metadata_guardrails(r#"{"metadata":{"guardrails":0}}"#, "metadata.guardrails")]
#[case::litellm_config(
    r#"{"litellm_metadata":{"guardrail_config":[]}}"#,
    "litellm_metadata.guardrail_config"
)]
#[case::metadata_config(
    r#"{"metadata":{"guardrail_config":"x"}}"#,
    "metadata.guardrail_config"
)]
#[tokio::test]
async fn guardrail_context_refuses_the_wrong_shape(
    #[case] source: &str,
    #[case] expected_field: &'static str,
) {
    let request = request_json(source);
    let error = resolve_guardrail_context(&request).unwrap_err();
    let actual_field = match error {
        DiscoveryPrepError::GuardrailsNotList { field: actual }
        | DiscoveryPrepError::GuardrailConfigNotObject { field: actual } => actual,
        DiscoveryPrepError::Parameters(_)
        | DiscoveryPrepError::Tags(_)
        | DiscoveryPrepError::Limit(_)
        | DiscoveryPrepError::Payload(_) => panic!("unexpected error from guardrail resolver"),
    };
    assert_eq!(actual_field, expected_field);
}

#[test]
fn a_bucket_flattens_its_typed_auth() {
    let bucket: MetadataBucket<String> =
        serde_json::from_str(r#"{"user_api_key_auth":"key-1","tags":["a"]}"#).unwrap();
    assert_eq!(bucket.user_api_key_auth, Some("key-1".to_owned()));
    let fields: MetadataMap = bucket.fields;
    assert_eq!(fields["tags"], json(r#"["a"]"#));
}
