#![cfg(test)]

use indexmap::{IndexMap, IndexSet};
use rstest::rstest;
use secrecy::SecretString;

use crate::openai_invoke::Surface;
use crate::openai_invoke::auth::{HeaderInput, validate_environment};
use crate::request_policy::{BedrockRequestPolicy, RequestValue};

#[rstest]
#[case::disabled(None, None, true)]
#[case::empty(Some(""), None, true)]
#[case::owned_empty(Some("user_api_key_user_id"), None, false)]
#[case::owned_value(Some("user_api_key_user_id"), Some("alice"), false)]
fn invoke_metadata_ownership(
    #[case] field: Option<&str>,
    #[case] identity: Option<&str>,
    #[case] keeps_caller: bool,
) {
    let policy = field.map(|name| BedrockRequestPolicy {
        fields: if name.is_empty() {
            IndexSet::new()
        } else {
            IndexSet::from([name.to_owned()])
        },
    });
    let headers = IndexMap::from([
        (
            "x-AMZN-bedrock-request-metadata".to_owned(),
            "spoof".to_owned(),
        ),
        ("Authorization".to_owned(), "caller".to_owned()),
        (
            "X-Amzn-Bedrock-GuardrailIdentifier".to_owned(),
            "guard".to_owned(),
        ),
    ]);
    let metadata = identity
        .map(|value| {
            (
                "user_api_key_user_id".to_owned(),
                RequestValue::Text(value.to_owned()),
            )
        })
        .into_iter()
        .collect();
    let params = IndexMap::from([("metadata".to_owned(), RequestValue::Mapping(metadata))]);
    let token = SecretString::from("unused-fixture-token");
    let result = validate_environment(
        Surface::Invoke,
        &HeaderInput {
            headers: &headers,
            api_key: Some(&token),
            configured_bearer: Some(&token),
            policy: policy.as_ref(),
            litellm_params: &params,
        },
    )
    .unwrap();
    assert_eq!(
        result.contains_key("x-AMZN-bedrock-request-metadata"),
        keeps_caller
    );
    assert_eq!(result.get("Authorization").unwrap(), "caller");
    assert_eq!(
        result.get("X-Amzn-Bedrock-GuardrailIdentifier").unwrap(),
        "guard"
    );
    assert!(!result.contains_key("Content-Type"));
    assert_eq!(
        result
            .get("X-Amzn-Bedrock-Request-Metadata")
            .map(String::as_str),
        identity.map(|_| r#"{"user_api_key_user_id":"alice"}"#)
    );
}
