#![cfg(test)]

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;

use super::error::BatchCreateRouteError;
use super::input::create_input;
use super::metadata::sanitize_metadata;
use super::{BatchCreateHints, BatchCreatePlan, BatchCreateRouteInput, plan, single_target};
use crate::api::batch_provider_create::BatchProvider;

fn body(source: &str) -> JsonObject {
    serde_json::from_str(source).expect("the test body parses")
}

fn unified(models: &str) -> String {
    let text = format!(
        "litellm_proxy:application/octet-stream;unified_id,7f2c;target_model_names,{models}"
    );
    URL_SAFE_NO_PAD.encode(text)
}

fn request(data: &str) -> BatchCreateRouteInput {
    BatchCreateRouteInput {
        data: body(data),
        path_provider: None,
        header_provider: None,
        hints: BatchCreateHints {
            query_model: None,
            header_model: None,
        },
        team_metadata: None,
        router_model: None,
    }
}

fn planned(input: BatchCreateRouteInput) -> BatchCreatePlan {
    plan(input).expect("the create request plans").plan
}

#[rstest]
#[case::path_first(
    Some("azure"),
    r#"{"custom_llm_provider":"vertex_ai"}"#,
    Some("xai"),
    "azure",
    false
)]
#[case::body_before_header(
    None,
    r#"{"custom_llm_provider":"vertex_ai"}"#,
    Some("xai"),
    "vertex_ai",
    true
)]
#[case::header_last(None, "{}", Some("xai"), "xai", true)]
#[case::openai_default(None, "{}", None, "openai", true)]
fn provider_precedence(
    #[case] path: Option<&str>,
    #[case] data: &str,
    #[case] header: Option<&str>,
    #[case] expected: &str,
    #[case] popped: bool,
) {
    let mut input = request(data);
    input.path_provider = path.map(str::to_owned);
    input.header_provider = header.map(str::to_owned);
    let result = plan(input).expect("the create request plans");
    let BatchCreatePlan::Provider { provider, .. } = result.plan else {
        panic!("no model means the provider fallback");
    };
    assert_eq!(provider, expected);
    // a path provider short-circuits the `or`, so the body keeps its own value
    assert_eq!(!result.data.contains_key("custom_llm_provider"), popped);
}

#[rstest]
#[case::two_targets("gpt-a,gpt-b", 2)]
#[case::no_target("", 0)]
fn managed_ids_need_one_target(#[case] models: &str, #[case] count: usize) {
    let input = request(&format!(r#"{{"input_file_id":"{}"}}"#, unified(models)));
    let BatchCreatePlan::Managed { targets, .. } = planned(input) else {
        panic!("a unified id is the managed branch");
    };
    let error = single_target(&targets).expect_err("a managed id names one model");
    assert_eq!(error, BatchCreateRouteError::TargetCount { count });
    assert_eq!(error.status(), 400);
}

#[test]
fn a_managed_id_routes_to_its_model() {
    let file_id = unified("gpt-a");
    let input = request(&format!(r#"{{"input_file_id":"{file_id}"}}"#));
    let BatchCreatePlan::Managed {
        targets,
        input_file_id,
        ..
    } = planned(input)
    else {
        panic!("a unified id is the managed branch");
    };
    assert_eq!(single_target(&targets), Ok("gpt-a"));
    assert_eq!(input_file_id, file_id);
}

#[rstest]
#[case::body(r#"{"model":"body-model"}"#, Some("query-model"), "body-model")]
#[case::query("{}", Some("query-model"), "query-model")]
#[case::header("{}", None, "header-model")]
fn model_hints_in_order(#[case] data: &str, #[case] query: Option<&str>, #[case] expected: &str) {
    let mut input = request(data);
    input.hints = BatchCreateHints {
        query_model: query.map(str::to_owned),
        header_model: Some("header-model".to_owned()),
    };
    assert_eq!(
        planned(input),
        BatchCreatePlan::Model {
            model: expected.to_owned()
        }
    );
}

#[rstest]
#[case::missing_seconds(r#"{"enforced_batch_output_expires_after":{"anchor":"created_at"}}"#)]
#[case::not_a_mapping(r#"{"enforced_batch_output_expires_after":"3600"}"#)]
fn malformed_team_expiry_is_500(#[case] metadata: &str) {
    let mut input = request("{}");
    input.team_metadata = Some(body(metadata));
    let error = plan(input).expect_err("the team expiry is malformed");
    assert_eq!(error, BatchCreateRouteError::ExpiryMalformed);
    assert_eq!((error.status(), error.is_detail()), (500, true));
}

#[test]
fn team_expiry_replaces_the_request_value() {
    let mut input = request(r#"{"output_expires_after":{"anchor":"created_at","seconds":60}}"#);
    input.team_metadata = Some(body(
        r#"{"enforced_batch_output_expires_after":{"anchor":"created_at","seconds":"7200"}}"#,
    ));
    let result = plan(input).expect("the team expiry applies");
    assert_eq!(
        result.data.get("output_expires_after"),
        Some(&Json::Object(body(
            r#"{"anchor":"created_at","seconds":7200}"#
        )))
    );
}

#[test]
fn metadata_keeps_string_values() {
    let mut data = body(r#"{"metadata":{"job":"nightly","count":3,"applied_guardrails":"x"}}"#);
    sanitize_metadata(&mut data).expect("an object metadata sanitizes");
    assert_eq!(
        data.get("metadata"),
        Some(&Json::Object(body(r#"{"job":"nightly"}"#)))
    );
}

#[test]
fn create_input_reads_its_keywords_only() {
    let data = body(
        r#"{"input_file_id":"file-1","endpoint":"/v1/chat/completions","completion_window":"24h","litellm_call_id":"call-1","api_key":"sk-a","proxy_server_request":{"url":"x"}}"#,
    );
    let input = create_input(&data, "openai").expect("the keywords read");
    assert_eq!(input.input_file_id, "file-1");
    assert_eq!(input.custom_llm_provider, BatchProvider::Openai);
    assert!(input.is_async);
    let unknown = create_input(&data, "cohere").expect_err("cohere has no batch create");
    assert_eq!(unknown.status(), 400);
}
