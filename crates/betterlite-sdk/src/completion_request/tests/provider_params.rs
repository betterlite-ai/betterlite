use betterlite_context::non_default_params::Params;
use betterlite_core::api::responses_parameters::error::ResponsesParametersError;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use rstest::rstest;
use secrecy::SecretString;

use super::run;
use super::support::{Fixture, call_of, json, mapping_with};
use crate::completion_call::request::chat_body;
use crate::completion_request::call::{PreparedCall, PreparedOptionalParams, SealedCredential};
use crate::completion_request::error::CompletionRequestError;

fn prepared(provider: &'static str, kwargs: &str) -> Fixture {
    let mut fixture = Fixture::new();
    fixture.metadata.resolved_provider = Some(provider);
    fixture.args.kwargs = serde_json::from_str(kwargs).unwrap();
    fixture
}

async fn params_of(fixture: &Fixture) -> Params {
    call_of(run(fixture).await.unwrap()).options.params
}

fn params(text: &str) -> Params {
    serde_json::from_str(text).unwrap()
}

#[rstest]
#[case::openai("openai", r#"{"extra_body":{"top_k":10,"guided_choice":["a","b"]}}"#)]
#[case::groq("groq", r#"{"extra_body":{"top_k":10,"guided_choice":["a","b"]}}"#)]
#[case::anthropic(
    "anthropic",
    r#"{"top_k":10,"extra_body":{"top_k":5,"guided_choice":["a","b"]}}"#
)]
#[tokio::test]
async fn top_level_kwarg_beats_extra_body(#[case] provider: &'static str, #[case] expected: &str) {
    let kwargs = r#"{"top_k":10,"extra_body":{"top_k":5,"guided_choice":["a","b"]}}"#;
    assert_eq!(
        params_of(&prepared(provider, kwargs)).await,
        params(expected)
    );
}

#[tokio::test]
async fn caller_extra_body_is_kept() {
    let body = r#""extra_body":{"guided_choice":["a","b"],"model":"other","skip":1}"#;
    let kept = prepared(
        "openai",
        &format!(r#"{{{body},"additional_drop_params":["skip"]}}"#),
    );
    let expected = params(r#"{"extra_body":{"guided_choice":["a","b"]}}"#);
    assert_eq!(params_of(&kept).await, expected);
    let dropped = format!(r#"{{{body},"additional_drop_params":["extra_body"]}}"#);
    let dropped_params = params_of(&prepared("openai", &dropped)).await;
    assert!(!dropped_params.contains_key("extra_body"));
    let plain = params_of(&prepared("openai", "{}")).await;
    assert_eq!(plain, params(r#"{"extra_body":{}}"#));
}

const OWNED_KEYS: &str = r#"{"top_k":10,"vertex_project":"p","vertex_credentials":"{}","aws_region_name":"r","aws_secret_access_key":"s","aws_bedrock_project_id":"b","model_info":{"base_model":"gpt-4o"}}"#;

#[rstest]
#[case::openai("openai", r#"{"extra_body":{"top_k":10}}"#, 0)]
#[case::azure("azure", r#"{"extra_body":{"top_k":10}}"#, 0)]
#[case::vertex_ai(
    "vertex_ai",
    r#"{"top_k":10,"vertex_project":"p","vertex_credentials":null}"#,
    1
)]
#[case::bedrock(
    "bedrock",
    r#"{"top_k":10,"aws_region_name":"r","aws_secret_access_key":null}"#,
    1
)]
#[tokio::test]
async fn provider_owned_keys_stay_out(
    #[case] provider: &'static str,
    #[case] expected: &str,
    #[case] sealed: usize,
) {
    let options = call_of(run(&prepared(provider, OWNED_KEYS)).await.unwrap()).options;
    assert_eq!(options.params, params(expected));
    assert_eq!(options.credentials.len(), sealed);
}

#[test]
fn standard_names_are_not_searched_for_credentials() {
    let schema = r#""response_format":{"type":"json_schema","json_schema":{"schema":{"properties":{"password":{"type":"string"}}}}}"#;
    let mut options = PreparedOptionalParams {
        params: params(&format!(
            r#"{{"prompt_cache_key":"c",{schema},"API-KEY":"s3cr3t","max_tokens":5}}"#
        )),
        credentials: Vec::new(),
        dropped_fields: Vec::new(),
    };
    let before = options.params.clone();
    options.seal_credentials().unwrap();
    let mut expected = before.clone();
    expected.insert(String::from("API-KEY"), JsonValue::Null);
    assert_eq!(options.params, expected);
    assert_eq!(options.credentials.len(), 1);
    assert_eq!(options.body_params().unwrap(), before);
}

fn sealed_options(text: &str) -> serde_json::Result<PreparedOptionalParams> {
    let mut options = PreparedOptionalParams {
        params: params(text),
        credentials: Vec::new(),
        dropped_fields: Vec::new(),
    };
    options.seal_credentials()?;
    Ok(options)
}

#[rstest]
#[case::filled_placeholder(r#"["top_k"]"#)]
#[case::missing_field(r#"["gone"]"#)]
#[case::missing_item(r#"["extra_body","items","3"]"#)]
#[case::scalar_parent(r#"["top_k","inner"]"#)]
#[case::empty_path("[]")]
fn credential_without_its_place_is_an_error(#[case] path: &str) {
    let options = PreparedOptionalParams {
        params: params(r#"{"top_k":10,"extra_body":{"items":[null]}}"#),
        credentials: vec![SealedCredential {
            path: serde_json::from_str(path).unwrap(),
            value: SecretString::from(r#""s3cr3t""#),
        }],
        dropped_fields: Vec::new(),
    };
    let error = options.body_params().unwrap_err();
    assert_eq!(error.to_string(), "a sealed credential lost its place");
}

#[test]
fn reordered_credentials_return_to_their_own_fields() {
    let text = r#"{"extra_body":{"a_token":"one","b_token":"two","items":[{"secret":"three"}]}}"#;
    let mut options = sealed_options(text).unwrap();
    let Some(JsonValue::Object(body)) = options.params.get_mut("extra_body") else {
        panic!("extra_body stays an object");
    };
    body.reverse();
    let restored = options.body_params().unwrap();
    let Some(JsonValue::Object(fields)) = restored.get("extra_body") else {
        panic!("extra_body stays an object");
    };
    assert_eq!(
        fields.get("a_token"),
        Some(&JsonValue::Text(String::from("one")))
    );
    assert_eq!(
        fields.get("b_token"),
        Some(&JsonValue::Text(String::from("two")))
    );
    assert_eq!(restored, params(text));
}

#[test]
fn mcp_tool_credentials_stay_sealed_until_the_body() {
    let tools = r#"[{"type":"mcp","server_label":"s","headers":{"Authorization":"Bearer s3cr3t"}},{"type":"function","function":{"name":"f","parameters":{"properties":{"password":{"type":"string"}}}}}]"#;
    let shown = r#"[{"type":"mcp","server_label":"s","headers":{"Authorization":null}},{"type":"function","function":{"name":"f","parameters":{"properties":{"password":{"type":"string"}}}}}]"#;
    let mut call = PreparedCall::default();
    call.options.params = params(&format!(r#"{{"tools":{tools}}}"#));
    call.options.seal_credentials().unwrap();
    assert_eq!(
        call.options.params,
        params(&format!(r#"{{"tools":{shown}}}"#))
    );
    let printed = format!("{:?} {call:?}", call.options.params);
    assert!(!printed.contains("s3cr3t"), "{printed}");
    let body = json(&String::from_utf8(chat_body(&call).unwrap()).unwrap());
    let Json::Object(fields) = &body else {
        panic!("the chat body is an object");
    };
    assert_eq!(fields.get("tools"), Some(&json(tools)));
}

#[tokio::test]
async fn watsonx_apikey_stays_sealed_until_the_body() {
    let call = call_of(
        run(&prepared("watsonx", r#"{"top_k":10,"apikey":"s3cr3t"}"#))
            .await
            .unwrap(),
    );
    assert_eq!(call.options.params.get("apikey"), Some(&JsonValue::Null));
    let printed = format!("{:?} {call:?}", call.options);
    assert!(!printed.contains("s3cr3t"), "{printed}");
    let body = String::from_utf8(chat_body(&call).unwrap()).unwrap();
    assert!(body.contains(r#""apikey":"s3cr3t""#), "{body}");
}

#[rstest]
#[case::at_the_limit(99_999, true)]
#[case::over_the_limit(100_000, false)]
fn credential_search_is_bounded(#[case] items: usize, #[case] accepted: bool) {
    let list = vec!["0"; items].join(",");
    let sealed = sealed_options(&format!(r#"{{"guided_choice":[{list}]}}"#));
    assert_eq!(sealed.is_ok(), accepted);
}

#[rstest]
#[case::azure_ad_token(
    "azure",
    r#"{"top_k":10,"azure_ad_token":"s3cr3t"}"#,
    r#"{"extra_body":{"top_k":10,"azure_ad_token":null}}"#,
    r#"{"top_k":10,"azure_ad_token":"s3cr3t"}"#
)]
#[case::provider_api_key(
    "openai",
    r#"{"extra_body":{"providers":[{"name":"p","api_key":"s3cr3t"}]}}"#,
    r#"{"extra_body":{"providers":[{"name":"p","api_key":null}]}}"#,
    r#"{"providers":[{"name":"p","api_key":"s3cr3t"}]}"#
)]
#[tokio::test]
async fn nested_credentials_stay_sealed_until_the_body(
    #[case] provider: &'static str,
    #[case] kwargs: &str,
    #[case] expected: &str,
    #[case] sent_extra_body: &str,
) {
    let call = call_of(run(&prepared(provider, kwargs)).await.unwrap());
    assert_eq!(call.options.params, params(expected));
    let printed = format!("{:?} {:?}", call.options.params, call.options.credentials);
    assert!(!printed.contains("s3cr3t"), "{printed}");
    let body = json(&String::from_utf8(chat_body(&call).unwrap()).unwrap());
    let Json::Object(fields) = &body else {
        panic!("the chat body is an object");
    };
    assert_eq!(fields.get("extra_body"), Some(&json(sent_extra_body)));
}

#[rstest]
#[case::extra_body_entry(
    r#"{"top_k":10,"extra_body":{"guided_choice":["a","b"],"keep":1},"additional_drop_params":["extra_body.guided_choice"]}"#,
    false,
    r#"{"extra_body":{"keep":1,"top_k":10}}"#
)]
#[case::top_level_entry(
    r#"{"top_k":10,"additional_drop_params":["response_format.json_schema.strict"]}"#,
    true,
    r#"{"response_format":{"type":"json_schema","json_schema":{"name":"n"}},"extra_body":{"top_k":10}}"#
)]
#[tokio::test]
async fn caller_nested_drops_apply(
    #[case] kwargs: &str,
    #[case] maps_format: bool,
    #[case] expected: &str,
) {
    let mut fixture = prepared("openai", kwargs);
    if maps_format {
        let format = json(r#"{"type":"json_schema","json_schema":{"name":"n","strict":true}}"#);
        fixture.metadata.mapping = Some(mapping_with(&[("response_format", format)], &[]));
    }
    assert_eq!(params_of(&fixture).await, params(expected));
}

#[tokio::test]
async fn caller_drop_path_over_the_limit_is_refused() {
    let path = format!("extra_body.{}", "k".repeat(600));
    let kwargs = format!(r#"{{"top_k":10,"additional_drop_params":["{path}"]}}"#);
    let error = run(&prepared("openai", &kwargs)).await.unwrap_err();
    assert!(matches!(
        error,
        CompletionRequestError::NestedDrops(ResponsesParametersError::DropPath { .. })
    ));
}

#[rstest]
#[case::allowed(
    r#"{"allowed_openai_params":["seed"]}"#,
    r#"{"seed":7,"extra_body":{}}"#
)]
#[case::not_allowed("{}", r#"{"extra_body":{}}"#)]
#[tokio::test]
async fn caller_allowed_params_return(#[case] kwargs: &str, #[case] expected: &str) {
    let mut fixture = prepared("openai", kwargs);
    fixture.args.seed = Some(7);
    assert_eq!(params_of(&fixture).await, params(expected));
}

#[tokio::test]
async fn prepared_options_debug_hides_credentials() {
    let kwargs = r#"{"top_k":10,"aws_secret_access_key":"s3cr3t","aws_session_token":"s3cr3t"}"#;
    let call = call_of(run(&prepared("bedrock", kwargs)).await.unwrap());
    assert!(call.kwargs.contains_key("aws_secret_access_key"));
    let printed = format!("{:?} {:?}", call.options.params, call.options.credentials);
    assert!(!printed.contains("s3cr3t"), "{printed}");
    assert!(printed.contains("top_k"), "{printed}");
    let body = String::from_utf8(chat_body(&call).unwrap()).unwrap();
    assert!(
        body.contains(r#""aws_secret_access_key":"s3cr3t""#),
        "{body}"
    );
    assert!(body.contains(r#""aws_session_token":"s3cr3t""#), "{body}");
    let options = format!("{:?}", call.options);
    assert!(!options.contains("s3cr3t"), "{options}");
    assert!(options.contains("aws_secret_access_key"), "{options}");
    let whole = format!("{call:?}");
    assert!(!whole.contains("s3cr3t"), "{whole}");
    assert!(whole.contains("kwargs"), "{whole}");
}
