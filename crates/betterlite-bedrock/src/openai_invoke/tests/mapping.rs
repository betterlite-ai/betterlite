#![cfg(test)]

use betterlite_openai::openai_base_config::ConfigFamily;
use rstest::rstest;

use super::support::{Capabilities, catalog, config, mapped};
use crate::model_routes::{ParamMap, ParamValue};
use crate::openai_invoke::params::{MappingError, supported_params};

#[rstest]
#[case::integer("12", "int")]
#[case::large_integer("18446744073709551616000", "int")]
#[case::float("1.0", "float")]
#[case::exponent("1e2", "float")]
#[case::list("[]", "list")]
#[case::mapping("{}", "dict")]
#[tokio::test]
async fn malformed_effort_names_type(#[case] value: &str, #[case] expected: &str) {
    let input = format!(r#"{{"reasoning_effort":{value}}}"#);
    let error = mapped("model", &input, "{}", [false; 3]).await.unwrap_err();
    let MappingError::Effort { model, kind } = &error else {
        panic!("wrong error: {error}");
    };
    assert_eq!(model, "model");
    assert_eq!(*kind, expected);
    assert_eq!(MappingError::STATUS_CODE, 400);
    assert_eq!(
        error.to_string(),
        format!(
            "model takes reasoning_effort as a string on Bedrock's Chat Completions endpoint, not {expected}. Send one of its named efforts, or set `litellm.drop_params = True` to drop it"
        )
    );
}

#[tokio::test]
async fn refused_names_are_sorted_and_raw() {
    let error = mapped(
        "openai.gpt-5.6",
        r#"{"top_p":null,"temperature":0,"frequency_penalty":0}"#,
        "{}",
        [false; 3],
    )
    .await
    .unwrap_err();
    let MappingError::Refused { model, names } = error else {
        panic!("wrong error");
    };
    assert_eq!(model, "openai.gpt-5.6");
    assert_eq!(names, "['frequency_penalty', 'temperature', 'top_p']");
    let existing = mapped(
        "openai.gpt-5.6",
        "{}",
        r#"{"temperature":1,"reasoning_effort":"high"}"#,
        [false; 3],
    )
    .await
    .unwrap();
    assert!(existing.contains_key("temperature"));
}

#[rstest]
#[case::unsupported(false, ConfigFamily::Other)]
#[case::supported(true, ConfigFamily::Other)]
#[case::already_present(false, ConfigFamily::OpenAi)]
#[tokio::test]
async fn supported_list_preserves_order(#[case] supports: bool, #[case] family: ConfigFamily) {
    let mut parent = config();
    parent.family = family;
    let metadata = catalog();
    let base = parent.supported_params("xai.grok", &metadata);
    let mut expected: Vec<&str> = base
        .into_iter()
        .filter(|name| !["n", "frequency_penalty", "presence_penalty"].contains(name))
        .collect();
    if supports && !expected.contains(&"reasoning_effort") {
        expected.push("reasoning_effort");
    }
    let actual =
        supported_params(&parent, &metadata, "xai.grok", &mut Capabilities(supports)).await;
    assert_eq!(actual, expected);
}

#[rstest]
#[case::keep_alias(false)]
#[case::parent_replace(true)]
#[tokio::test]
async fn mapping_retains_existing_and_future_effort(#[case] replace: bool) {
    let actual = mapped("custom", r#"{"max_tokens":1,"max_completion_tokens":2,"reasoning_effort":"future","n":3,"unknown":0}"#, r#"{"custom":false}"#, [false,false,replace]).await.unwrap();
    let expected: ParamMap = serde_json::from_str(
        r#"{"max_completion_tokens":2,"reasoning_effort":"future","custom":false}"#,
    )
    .unwrap();
    assert_eq!(actual, expected);
    assert_eq!(
        mapped("custom", r#"{"reasoning_effort":null}"#, "{}", [false; 3])
            .await
            .unwrap()
            .get("reasoning_effort"),
        Some(&ParamValue::Null)
    );
}
