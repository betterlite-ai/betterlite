#![cfg(test)]

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};

use super::failure::MockError;
use super::{
    MockChatChoice, MockChatMessage, MockChatObject, MockResponse, MockToolCall, MockUsage,
    Settings,
};

fn load(source: &str, environment: &BTreeMap<String, String>) -> Result<Settings, ConfigError> {
    ConfigLoader {
        lookup: environment.clone(),
    }
    .load(source)
    .map(|config| config.sections.mock_response)
}

fn deployment(source: &str) -> Result<Option<MockResponse>, ConfigError> {
    let settings = load(source, &BTreeMap::new())?;
    Ok(settings.deployments.first().cloned().unwrap_or_default())
}

#[test]
fn reads_a_string_mock_response() {
    let value = deployment(
        "model_list:\n  - model_name: mock\n    litellm_params:\n      mock_response: This is a mock request\n",
    )
    .expect("config");
    assert_eq!(
        value,
        Some(MockResponse::Text(String::from("This is a mock request")))
    );
}

#[test]
fn reads_an_embedding_vector() {
    let value = deployment(
        "model_list:\n  - model_name: mock\n    litellm_params:\n      mock_response: [0.1, 0.2]\n",
    )
    .expect("config");
    assert_eq!(
        value,
        Some(MockResponse::Numbers(vec![
            serde_json::Number::from_f64(0.1).expect("number"),
            serde_json::Number::from_f64(0.2).expect("number"),
        ]))
    );
}

#[test]
fn reads_a_response_object_with_litellm_defaults() {
    let value = deployment(
        "model_list:\n  - model_name: mock\n    litellm_params:\n      mock_response:\n        id: given\n        created: 5\n        choices:\n          - message: {content: hello}\n",
    )
    .expect("config");
    let Some(MockResponse::Object(object)) = value else {
        panic!("expected an object");
    };
    assert_eq!(object.id.as_deref(), Some("given"));
    assert_eq!(object.created, Some(5));
    assert_eq!(
        object.choices,
        Some(vec![MockChatChoice {
            index: 0,
            message: MockChatMessage {
                role: String::from("assistant"),
                content: Some(String::from("hello")),
                tool_calls: None,
            },
            finish_reason: None,
        }])
    );
}

#[test]
fn reads_tool_calls_and_usage_in_a_response_object() {
    let value = deployment(
        "model_list:\n  - model_name: mock\n    litellm_params:\n      mock_response:\n        choices:\n          - index: 1\n            message:\n              tool_calls:\n                - {id: t, type: function, function: {name: f, arguments: '{}'}}\n        usage: {prompt_tokens: 1, completion_tokens: 2, total_tokens: 3}\n",
    )
    .expect("config");
    let Some(MockResponse::Object(MockChatObject {
        choices: Some(choices),
        usage: Some(usage),
        ..
    })) = value
    else {
        panic!("expected an object with choices and usage");
    };
    assert_eq!(
        choices
            .first()
            .and_then(|choice| choice.message.tool_calls.clone()),
        Some(vec![MockToolCall {
            id: Some(String::from("t")),
            kind: Some(String::from("function")),
            function: super::MockFunctionCall {
                name: String::from("f"),
                arguments: Some(String::from("{}")),
            },
        }])
    );
    assert_eq!(
        usage,
        MockUsage {
            prompt_tokens: 1,
            completion_tokens: 2,
            total_tokens: 3,
        }
    );
}

#[test]
fn reads_a_tool_call_that_leaves_litellm_defaults_open() {
    let value = deployment(
        "model_list:\n  - model_name: mock\n    litellm_params:\n      mock_response:\n        choices:\n          - message:\n              tool_calls:\n                - function: {name: f, arguments: '{\"a\": 1}'}\n",
    )
    .expect("config");
    let Some(MockResponse::Object(MockChatObject {
        choices: Some(choices),
        ..
    })) = value
    else {
        panic!("expected an object with choices");
    };
    let call = choices
        .first()
        .and_then(|choice| choice.message.tool_calls.as_ref())
        .and_then(|calls| calls.first())
        .expect("tool call");
    assert_eq!(call.id, None);
    assert_eq!(call.kind, None);
    assert_eq!(call.function.arguments.as_deref(), Some(r#"{"a": 1}"#));
}

#[test]
fn resolves_an_environment_reference() {
    let environment = BTreeMap::from([(String::from("MOCK_BODY"), String::from("from-env"))]);
    let settings = load(
        "model_list:\n  - model_name: mock\n    litellm_params:\n      mock_response: os.environ/MOCK_BODY\n",
        &environment,
    )
    .expect("config");
    assert_eq!(
        settings.deployments.into_iter().next().flatten(),
        Some(MockResponse::Text(String::from("from-env")))
    );
}

#[rstest]
#[case::missing(
    "model_list:\n  - model_name: mock\n    litellm_params:\n      mock_response: os.environ/UNSET_MOCK\n",
    "missing_environment"
)]
#[case::not_a_mock_value(
    "model_list:\n  - model_name: mock\n    litellm_params:\n      mock_response: true\n",
    "yaml"
)]
#[case::unknown_object_key(
    "model_list:\n  - model_name: mock\n    litellm_params:\n      mock_response: {unexpected: field}\n",
    "yaml"
)]
#[case::mapping_arguments(
    "model_list:\n  - model_name: mock\n    litellm_params:\n      mock_response:\n        choices:\n          - message:\n              tool_calls:\n                - function:\n                    name: f\n                    arguments: {a: 1}\n",
    "yaml"
)]
fn rejects_invalid_mock_values(#[case] source: &str, #[case] category: &str) {
    let error = load(source, &BTreeMap::new()).expect_err("invalid mock value");
    assert_eq!(error.category(), category);
}

// LiteLLM's router would merge mock_delay into the call; this section loads only mock_response and mock_timeout
#[test]
fn an_operator_mock_delay_parameter_is_not_loaded() {
    let source = "model_list:\n  - model_name: mock\n    litellm_params:\n      mock_response: hi\n      mock_delay: 0.5\n";
    let error = load(source, &BTreeMap::new()).expect_err("unsupported parameter");
    let ConfigError::Unsupported { paths } = error else {
        panic!("expected an unsupported key");
    };
    assert!(
        paths.iter().any(|path| path.ends_with("mock_delay")),
        "{paths:?}"
    );
}

#[test]
fn reads_a_mock_timeout_per_deployment() {
    let settings = load(
        "model_list:\n  - model_name: on\n    litellm_params:\n      mock_timeout: true\n  - model_name: off\n    litellm_params:\n      mock_timeout: false\n  - model_name: absent\n    litellm_params: {}\n  - model_name: explicit-null\n    litellm_params:\n      mock_timeout: null\n",
        &BTreeMap::new(),
    )
    .expect("config");
    assert_eq!(settings.mock_timeouts, vec![true, false, false, false]);
}

// the shipped proxy config spells the flag with YAML 1.1's capital True
#[test]
fn reads_litellm_capital_true_for_a_mock_timeout() {
    let settings = load(
        "model_list:\n  - model_name: mock\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: k\n      mock_timeout: True\n      timeout: 60\n",
        &BTreeMap::new(),
    )
    .expect("config");
    assert_eq!(settings.mock_timeouts, vec![true]);
    assert_eq!(settings.deployments, vec![None]);
}

#[rstest]
#[case::word("mock_timeout: sometimes")]
#[case::quoted_true("mock_timeout: 'true'")]
#[case::number("mock_timeout: 60")]
#[case::list("mock_timeout: [true]")]
#[case::mapping("mock_timeout: {enabled: true}")]
fn rejects_a_mock_timeout_of_another_type(#[case] parameter: &str) {
    let source =
        format!("model_list:\n  - model_name: mock\n    litellm_params:\n      {parameter}\n");
    let error = load(&source, &BTreeMap::new()).expect_err("wrong mock_timeout type");
    let ConfigError::InvalidScalar { path, .. } = error else {
        panic!("expected an invalid scalar");
    };
    assert_eq!(path, "model_list.0.litellm_params.mock_timeout");
}

#[test]
fn keeps_the_position_of_each_deployment() {
    let settings = load(
        "model_list:\n  - model_name: plain\n    litellm_params: {}\n  - model_name: mock\n    litellm_params:\n      mock_response: hi\n",
        &BTreeMap::new(),
    )
    .expect("config");
    assert_eq!(settings.deployments.len(), 2);
    assert_eq!(settings.deployments.first().cloned().flatten(), None);
    assert_eq!(
        settings.deployments.get(1).cloned().flatten(),
        Some(MockResponse::Text(String::from("hi")))
    );
}

#[rstest]
#[case::defaults(BTreeMap::new(), 10, 20)]
#[case::environment(
    BTreeMap::from([
        (String::from("DEFAULT_MOCK_RESPONSE_PROMPT_TOKEN_COUNT"), String::from("3")),
        (String::from("DEFAULT_MOCK_RESPONSE_COMPLETION_TOKEN_COUNT"), String::from("4")),
    ]),
    3,
    4
)]
fn reads_usage_token_count_defaults(
    #[case] environment: BTreeMap<String, String>,
    #[case] prompt: u64,
    #[case] completion: u64,
) {
    let settings = load("model_list: []\n", &environment).expect("config");
    assert_eq!(settings.usage.prompt_tokens, prompt);
    assert_eq!(settings.usage.completion_tokens, completion);
}

#[test]
fn rejects_an_invalid_usage_token_count() {
    let environment = BTreeMap::from([(
        String::from("DEFAULT_MOCK_RESPONSE_PROMPT_TOKEN_COUNT"),
        String::from("many"),
    )]);
    assert!(matches!(
        load("model_list: []\n", &environment),
        Err(ConfigError::Environment { .. })
    ));
}

// this corpus replay runs under the gate's replays_the_config_yaml_corpus filter, as the sibling modules' replays do
#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/mock-response-timeout-*")] path: PathBuf,
) {
    let source = fs::read_to_string(&path).expect("every corpus seed is readable");
    let outcome = load(&source, &BTreeMap::new());
    let refused = path
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.contains("wrong-type"));
    if refused {
        let error = outcome.expect_err("the wrong-type seed stops loading");
        assert!(matches!(error, ConfigError::InvalidScalar { .. }));
    } else {
        outcome.expect("every accepted seed loads with the key claimed");
    }
}

#[rstest]
#[case::rate_limit(MockError::RateLimit, Some(429))]
#[case::context_window(MockError::ContextWindowExceeded, Some(400))]
#[case::content_filter(MockError::ContentFilter, Some(400))]
#[case::object_stream(MockError::ObjectStream, Some(400))]
#[case::too_many_choices(MockError::TooManyChoices { count: 129, limit: 128 }, Some(400))]
#[case::internal(MockError::InternalServerError, Some(500))]
#[case::wrong_type(MockError::WrongType { field: "mock_response" }, Some(500))]
#[case::tool_calls_without_choice(MockError::ToolCallsWithoutChoice, Some(500))]
#[case::streaming(MockError::Streaming, Some(529))]
#[case::timeout(MockError::Timeout, Some(408))]
#[case::embedding(MockError::EmbeddingFailure, None)]
fn a_mock_error_carries_the_litellm_status(#[case] error: MockError, #[case] status: Option<u16>) {
    assert_eq!(error.status(), status);
}
