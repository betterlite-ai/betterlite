use betterlite_context::non_default_params::Params;
use betterlite_core::api::responses_parameters::error::ResponsesParametersError;
use rstest::rstest;
use secrecy::ExposeSecret as _;

use super::run;
use super::support::{Fixture, args_from, call_of, json, mapping_with};
use crate::completion_call::request::chat_body;
use crate::completion_request::args::JsonObject;
use crate::completion_request::call::{FallbackCall, ModelListCall, PreparedCompletion};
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
    let actual = params_of(&prepared(provider, kwargs)).await;
    assert_eq!(actual, params(expected));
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
#[case::openai("openai", r#"{"extra_body":{"top_k":10}}"#, &[])]
#[case::azure("azure", r#"{"extra_body":{"top_k":10}}"#, &[])]
#[case::vertex_ai("vertex_ai", r#"{"top_k":10,"vertex_project":"p"}"#, &["vertex_credentials"])]
#[case::bedrock("bedrock", r#"{"top_k":10,"aws_region_name":"r"}"#, &["aws_secret_access_key"])]
#[tokio::test]
async fn provider_owned_keys_stay_out(
    #[case] provider: &'static str,
    #[case] expected: &str,
    #[case] credentials: &[&str],
) {
    let options = call_of(run(&prepared(provider, OWNED_KEYS)).await.unwrap()).options;
    assert_eq!(options.params, params(expected));
    let names: Vec<_> = options.credentials.keys().map(String::as_str).collect();
    assert_eq!(names, credentials);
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
    let kwargs = r#"{"aws_secret_access_key":"s3cr3t","allowed_openai_params":["tools"],"additional_drop_params":["tools[0].type"]}"#;
    let mut fixture = prepared("bedrock", kwargs);
    let headers = r#""headers":{"Authorization":"Bearer sentinel"}"#;
    fixture.args.tools = Some(vec![json(&format!(r#"{{"type":"mcp",{headers}}}"#))]);
    let call = call_of(run(&fixture).await.unwrap());
    assert!(!format!("{:?}", call.options.params).contains("s3cr3t"));
    let expected = params(&format!(r#"{{"tools":[{{{headers}}}]}}"#));
    assert_eq!(call.options.params, expected);
    let key = "aws_secret_access_key";
    assert!(call.kwargs.contains_key(key));
    let options = format!("{:?}", call.options);
    assert!(options.contains(key));
    assert!(options.contains("tools"));
    assert!(!options.contains("s3cr3t"));
    assert!(!options.contains("Bearer"));
    assert!(!options.contains("sentinel"));
    let whole = format!("{call:?}");
    assert!(whole.contains("additional_drop_params"));
    assert!(whole.contains("tools"));
    assert!(!whole.contains("s3cr3t"));
    assert!(!whole.contains("Bearer"));
    assert!(!whole.contains("sentinel"));
    assert!(!whole.contains("tools[0].type"));
    let body: Params = serde_json::from_slice(&chat_body(&call).unwrap()).unwrap();
    assert_eq!(body[key], params(kwargs)[key]);
}

#[rstest]
#[case::azure(
    "azure",
    r#"{"azure_ad_token":"sample"}"#,
    r#"{"extra_body":{"azure_ad_token":"sample"}}"#
)]
#[case::nested(
    "openai",
    r#"{"extra_body":{"providers":[{"api_key":"sample"}]}}"#,
    r#"{"extra_body":{"providers":[{"api_key":"sample"}]}}"#
)]
#[case::watsonx("watsonx", r#"{"apikey":"sample"}"#, r#"{"apikey":"sample"}"#)]
#[tokio::test]
async fn provider_values_reach_chat_body(
    #[case] provider: &'static str,
    #[case] kwargs: &str,
    #[case] expected: &str,
) {
    let call = call_of(run(&prepared(provider, kwargs)).await.unwrap());
    assert_eq!(call.options.params, params(expected));
    assert!(!format!("{:?}", call.options).contains("sample"));
    assert!(!format!("{call:?}").contains("sample"));
    let mut body: Params = serde_json::from_slice(&chat_body(&call).unwrap()).unwrap();
    body.retain(|name, _| !matches!(name.as_str(), "model" | "messages" | "stream"));
    assert_eq!(body, call.options.params);
}

const MCP_TOOLS: &str = r#"[{"type":"mcp","server_label":"docs","server_url":"https://mcp.example.test/sse","headers":{"Authorization":"Bearer sentinel-0001"},"authorization":"sentinel-0002"},{"type":"function","function":{"name":"lookup","parameters":{"type":"object","properties":{"token":{"type":"string"}}}}}]"#;
const MASKED_TOOLS: &str = r#"{"tools":[{"type":"mcp","server_label":"docs","server_url":"https://mcp.example.test/sse","headers":{"Authorization":"Bear************0001"},"authorization":"sent*****0002"},{"type":"function","function":{"name":"lookup","parameters":{"type":"object","properties":{"token":{"type":"string"}}}}}]}"#;
const MCP_SERVERS: &str = r#"{"mcp_servers":[{"type":"url","url":"https://mcp.example.test/sse","name":"docs","authorization_token":"sentinel-0004"}]}"#;
const MASKED_SERVERS: &str = r#"{"mcp_servers":[{"type":"url","url":"https://mcp.example.test/sse","name":"docs","authorization_token":"sent*****0004"}]}"#;
const EXTRA_BODY: &str =
    r#"{"extra_body":{"providers":[{"api_key":"sentinel-0003"}],"guided_choice":["a"]}}"#;
const MASKED_EXTRA_BODY: &str =
    r#"{"extra_body":{"providers":[{"api_key":"sent*****0003"}],"guided_choice":["a"]}}"#;
const SESSION_TOKEN: &str =
    r#"{"aws_session_token":"sentinel-0010","aws_region_name":"us-east-1"}"#;

#[rstest]
#[case::mcp_tool(
    "openai",
    r#"{"allowed_openai_params":["tools"]}"#,
    true,
    MASKED_TOOLS,
    "{}"
)]
#[case::extra_body("openai", EXTRA_BODY, false, MASKED_EXTRA_BODY, EXTRA_BODY)]
#[case::mcp_servers("anthropic", MCP_SERVERS, false, MASKED_SERVERS, MCP_SERVERS)]
#[case::top_level_token(
    "bedrock",
    SESSION_TOKEN,
    false,
    r#"{"aws_session_token":"sent*****0010","aws_region_name":"us-east-1"}"#,
    r#"{"aws_region_name":"us-east-1"}"#
)]
#[tokio::test]
async fn logging_copy_masks_tool_credentials(
    #[case] provider: &'static str,
    #[case] kwargs: &str,
    #[case] sends_tools: bool,
    #[case] logged: &str,
    #[case] sent: &str,
) {
    let mut fixture = prepared(provider, kwargs);
    fixture.args.tools = sends_tools.then(|| serde_json::from_str(MCP_TOOLS).unwrap());
    let call = call_of(run(&fixture).await.unwrap());
    let expected: JsonObject = serde_json::from_str(logged).unwrap();
    let mut logged_entries = call.non_default_params.clone();
    logged_entries.retain(|name, _value| expected.contains_key(name));
    assert_eq!(logged_entries, expected);
    assert!(!format!("{:?}", call.non_default_params).contains("sentinel"));
    let mut sent_params = params(sent);
    if sends_tools {
        sent_params.insert(
            String::from("tools"),
            serde_json::from_str(MCP_TOOLS).unwrap(),
        );
    }
    let mut provider_entries = call.options.params.clone();
    provider_entries.retain(|name, _value| sent_params.contains_key(name));
    assert_eq!(provider_entries, sent_params);
    let session = call.options.credentials.get("aws_session_token");
    let clear = session.map(|secret| secret.expose_secret().to_owned());
    let sent_token = (provider == "bedrock").then(|| String::from(r#""sentinel-0010""#));
    assert_eq!(clear, sent_token);
}

#[test]
fn request_debug_hides_values() {
    let deployments =
        r#"[{"model_name":"gpt","litellm_params":{"model":"gpt-4o","api_key":"sentinel-0007"}}]"#;
    let headers = r#""extra_headers":{"Authorization":"Bearer sentinel-0006"}"#;
    let extra_body = r#""extra_body":{"api_key":"sentinel-0008"}"#;
    let args = args_from(&format!(
        r#"{{"model":"gpt-4o","messages":[],"tools":{MCP_TOOLS},{headers},"model_list":{deployments},{extra_body}}}"#
    ));
    let fallback = FallbackCall {
        fallbacks: vec![json(r#"{"model":"gpt-4o","api_key":"sentinel-0009"}"#)],
        args: args.clone(),
    };
    let model_list = ModelListCall {
        deployments: serde_json::from_str(deployments).unwrap(),
        args: args.clone(),
    };
    let shown = [
        format!("{args:?}"),
        format!("{fallback:?}"),
        format!("{model_list:?}"),
        format!("{:?}", PreparedCompletion::Fallbacks(fallback)),
        format!("{:?}", PreparedCompletion::ModelList(model_list)),
    ];
    let names = ["tools", "extra_headers", "kwargs"];
    assert!(
        shown
            .iter()
            .all(|text| names.iter().all(|name| text.contains(name))),
        "{shown:?}"
    );
    assert!(
        shown
            .iter()
            .all(|text| !text.contains("sentinel") && !text.contains("Bearer")),
        "{shown:?}"
    );
}
