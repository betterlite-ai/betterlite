#![cfg(test)]

use std::fs::read;
use std::path::PathBuf;

use axum::http::{Method, StatusCode};
use betterlite_core::routes::CallType;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_models::decisions::Json;
use betterlite_server_guardrails::guardrails::callback_caps::errors::HttpException;
use rstest::rstest;

use crate::search_call_routes::decode::{decode_body, query_tool_name};

mod support;

use self::support::{
    FakeFailure, Harness, INTERNAL, Stage, StageCall, TeamReply, UNAUTHORIZED, denial, described,
    entry, key, object, team_metadata, team_metadata_json, text,
};

#[rstest]
#[case::v1_path("/v1/search/alpha", "{}")]
#[case::path("/search/alpha", "{}")]
#[case::v1_body("/v1/search", r#"{"search_tool_name": "alpha"}"#)]
#[case::body("/search", r#"{"search_tool_name": "alpha"}"#)]
#[tokio::test]
async fn route_call_paths_answer_the_search(#[case] path: &str, #[case] body: &str) {
    let harness = Harness::default();
    let (status, answer) = harness.send(Method::POST, path, body).await;
    assert_eq!(status, StatusCode::OK, "{path}");
    assert_eq!(answer, "\"search-result\"", "{path}");
    let data = harness.pipeline.dispatched().expect("the dispatch ran");
    assert_eq!(data.get("model"), Some(&text("alpha")), "{path}");
}

#[rstest]
#[case::v1("/v1/search/tools")]
#[case::plain("/search/tools")]
#[tokio::test]
async fn route_tools_post_paths_search_the_tools_tool(#[case] path: &str) {
    let harness = Harness::default();
    let (status, body) = harness.send(Method::POST, path, "{}").await;
    assert_eq!(status, StatusCode::OK, "{path}");
    assert_eq!(body, "\"search-result\"", "{path}");
    let data = harness.pipeline.dispatched().expect("the dispatch ran");
    assert_eq!(data.get("search_tool_name"), Some(&text("tools")), "{path}");
    assert_eq!(data.get("model"), Some(&text("tools")), "{path}");
}

#[rstest]
#[case::v1("/v1/search/tools")]
#[case::plain("/search/tools")]
#[tokio::test]
async fn route_list_paths_answer_the_list(#[case] path: &str) {
    let harness = Harness::default();
    harness
        .source
        .set_entries(vec![entry("alpha", Some("perplexity"))]);
    let expected =
        r#"{"object":"list","data":[{"search_tool_name":"alpha","search_provider":"perplexity"}]}"#;
    let (status, body) = harness.send(Method::GET, path, "").await;
    assert_eq!(status, StatusCode::OK, "{path}");
    assert_eq!(body, expected, "{path}");
    assert!(harness.pipeline.stages().is_empty());
}

#[rstest]
#[case::v1_path("/v1/search/alpha")]
#[case::path("/search/alpha")]
#[case::v1_body("/v1/search")]
#[case::body("/search")]
#[tokio::test]
async fn route_call_paths_reject_get(#[case] path: &str) {
    let harness = Harness::default();
    let (status, _) = harness.send(Method::GET, path, "").await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{path}");
}

#[rstest]
#[case::v1_path("/v1/search/alpha")]
#[case::path("/search/alpha")]
#[case::v1_body("/v1/search")]
#[case::body("/search")]
#[case::v1_tools("/v1/search/tools")]
#[case::tools("/search/tools")]
#[tokio::test]
async fn route_call_paths_need_a_key(#[case] path: &str) {
    let harness = Harness::default().without_key();
    let (status, body) = harness.send(Method::POST, path, "{}").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
    assert_eq!(body, UNAUTHORIZED, "{path}");
    assert!(harness.pipeline.stages().is_empty());
}

#[tokio::test]
async fn route_call_paths_check_the_key_before_the_body() {
    let harness = Harness::default().without_key();
    let (status, body) = harness.send(Method::POST, "/v1/search/alpha", "{").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body, UNAUTHORIZED);
    assert!(harness.pipeline.stages().is_empty());
}

#[rstest]
#[case::v1("/v1/search/tools")]
#[case::plain("/search/tools")]
#[tokio::test]
async fn route_list_paths_need_a_key(#[case] path: &str) {
    let harness = Harness::default().without_key();
    let (status, body) = harness.send(Method::GET, path, "").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
    assert_eq!(body, UNAUTHORIZED, "{path}");
}

#[tokio::test]
async fn call_path_name_overrides_the_body_name() {
    let harness = Harness::default();
    let body = r#"{"search_tool_name": "body-name"}"#;
    let (status, _) = harness
        .send(Method::POST, "/v1/search/path-name", body)
        .await;
    assert_eq!(status, StatusCode::OK);
    let data = harness.pipeline.dispatched().expect("the dispatch ran");
    assert_eq!(data.get("search_tool_name"), Some(&text("path-name")));
    assert_eq!(data.get("model"), Some(&text("path-name")));
    assert_eq!(harness.checks.key_names(), vec!["path-name".to_owned()]);
}

#[tokio::test]
async fn call_body_name_is_used_without_a_path_name() {
    let harness = Harness::default();
    let body = r#"{"search_tool_name": "body-name"}"#;
    let (status, _) = harness.send(Method::POST, "/v1/search", body).await;
    assert_eq!(status, StatusCode::OK);
    let data = harness.pipeline.dispatched().expect("the dispatch ran");
    assert_eq!(data.get("model"), Some(&text("body-name")));
    assert_eq!(harness.checks.key_names(), vec!["body-name".to_owned()]);
}

#[rstest]
#[case::v1("/v1/search?search_tool_name=alpha")]
#[case::plain("/search?search_tool_name=alpha")]
#[case::percent_encoded("/v1/search?search_tool_name=al%70ha")]
#[tokio::test]
async fn call_query_name_overrides_the_body_name(#[case] path: &str) {
    let harness = Harness::default();
    let body = r#"{"search_tool_name": "body-name"}"#;
    let (status, _) = harness.send(Method::POST, path, body).await;
    assert_eq!(status, StatusCode::OK, "{path}");
    let data = harness.pipeline.dispatched().expect("the dispatch ran");
    assert_eq!(data.get("search_tool_name"), Some(&text("alpha")), "{path}");
    assert_eq!(data.get("model"), Some(&text("alpha")), "{path}");
    assert_eq!(
        harness.checks.key_names(),
        vec!["alpha".to_owned()],
        "{path}"
    );
}

#[tokio::test]
async fn call_query_name_uses_the_last_value() {
    let harness = Harness::default();
    let (status, _) = harness
        .send(
            Method::POST,
            "/v1/search?search_tool_name=first&search_tool_name=last&other=beta",
            "{}",
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let data = harness.pipeline.dispatched().expect("the dispatch ran");
    assert_eq!(data.get("model"), Some(&text("last")));
    assert_eq!(harness.checks.key_names(), vec!["last".to_owned()]);
}

#[tokio::test]
async fn call_empty_query_name_overrides_the_body_and_counts_as_no_name() {
    let harness = Harness::default();
    let body = r#"{"search_tool_name": "body-name"}"#;
    let (status, _) = harness
        .send(Method::POST, "/v1/search?search_tool_name=", body)
        .await;
    assert_eq!(status, StatusCode::OK);
    let data = harness.pipeline.dispatched().expect("the dispatch ran");
    assert_eq!(data.get("search_tool_name"), Some(&text("")));
    assert_eq!(data.get("model"), None);
    assert!(harness.checks.key_names().is_empty());
}

#[rstest]
#[case::path("/v1/search/path-name?search_tool_name=query-name", "path-name")]
#[case::tools("/v1/search/tools?search_tool_name=query-name", "tools")]
#[tokio::test]
async fn call_path_name_wins_over_the_query_name(#[case] path: &str, #[case] expected: &str) {
    let harness = Harness::default();
    let (status, _) = harness.send(Method::POST, path, "{}").await;
    assert_eq!(status, StatusCode::OK, "{path}");
    let data = harness.pipeline.dispatched().expect("the dispatch ran");
    assert_eq!(data.get("model"), Some(&text(expected)), "{path}");
    assert_eq!(
        harness.checks.key_names(),
        vec![expected.to_owned()],
        "{path}"
    );
}

#[rstest]
#[case::empty(r#"{"search_tool_name": ""}"#)]
#[case::number(r#"{"search_tool_name": 5}"#)]
#[case::absent("{}")]
#[tokio::test]
async fn call_empty_or_non_string_name_is_no_name(#[case] body: &str) {
    let harness = Harness::default();
    let (status, _) = harness.send(Method::POST, "/v1/search", body).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let data = harness.pipeline.dispatched().expect("the dispatch ran");
    assert_eq!(data.get("model"), None, "{body}");
    assert!(harness.checks.key_names().is_empty(), "{body}");
}

#[tokio::test]
async fn call_key_denial_keeps_its_status_and_body() {
    let harness = Harness::default();
    harness
        .checks
        .deny_key(denial("Key not allowed to access search tool: alpha"));
    let (status, body) = harness.send(Method::POST, "/v1/search/alpha", "{}").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        body,
        r#"{"error":{"message":"Key not allowed to access search tool: alpha","type":"key_model_access_denied","param":"search_tool_name","code":"403"}}"#
    );
    assert_eq!(harness.pipeline.dispatched(), None);
    assert!(harness.teams.names().is_empty());
}

#[tokio::test]
async fn call_team_denial_keeps_its_status_and_body() {
    let harness = Harness::default().with_key(key(Some("team-1"), None));
    harness
        .checks
        .deny_team(denial("Team not allowed to access search tool: alpha"));
    let (status, body) = harness.send(Method::POST, "/v1/search/alpha", "{}").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        body,
        r#"{"error":{"message":"Team not allowed to access search tool: alpha","type":"key_model_access_denied","param":"search_tool_name","code":"403"}}"#
    );
    assert_eq!(harness.teams.names(), vec!["team-1".to_owned()]);
    assert_eq!(harness.checks.team_names(), vec!["alpha".to_owned()]);
    assert_eq!(harness.pipeline.dispatched(), None);
}

#[tokio::test]
async fn call_empty_team_id_skips_the_team_lookup_and_still_joins_the_metadata() {
    let harness = Harness::default().with_key(key(Some(""), None));
    let (status, _) = harness.send(Method::POST, "/v1/search/alpha", "{}").await;
    assert_eq!(status, StatusCode::OK);
    assert!(harness.teams.names().is_empty());
    assert!(harness.checks.team_names().is_empty());
    let data = harness.pipeline.dispatched().expect("the dispatch ran");
    assert_eq!(
        data.get("metadata"),
        Some(&Json::Object(object(vec![(
            "user_api_key_team_id",
            text("")
        )])))
    );
}

#[tokio::test]
async fn call_team_lookup_failure_answers_with_its_http_exception() {
    let harness = Harness::default().with_key(key(Some("team-1"), None));
    harness.teams.set_reply(TeamReply::Missing);
    let (status, body) = harness.send(Method::POST, "/v1/search/alpha", "{}").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        body,
        r#"{"detail":{"error":"Team doesn't exist in db. Team=team-1. Create team via `/team/new` call."}}"#
    );
    assert_eq!(harness.pipeline.dispatched(), None);
}

#[tokio::test]
async fn call_team_lookup_without_a_database_is_a_generic_500() {
    let harness = Harness::default().with_key(key(Some("team-1"), None));
    harness.teams.set_reply(TeamReply::NoDatabase);
    let (status, body) = harness.send(Method::POST, "/v1/search/alpha", "{}").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body, INTERNAL);
    assert_eq!(harness.pipeline.dispatched(), None);
}

#[tokio::test]
async fn call_matching_tool_sets_the_provider_and_model_group() {
    let harness = Harness::default();
    harness
        .source
        .set_entries(vec![entry("alpha", Some("perplexity"))]);
    let (status, _) = harness.send(Method::POST, "/v1/search/alpha", "{}").await;
    assert_eq!(status, StatusCode::OK);
    let data = harness.pipeline.dispatched().expect("the dispatch ran");
    assert_eq!(data.get("custom_llm_provider"), Some(&text("perplexity")));
    assert_eq!(
        data.get("metadata"),
        Some(&Json::Object(object(vec![("model_group", text("alpha"))])))
    );
}

#[rstest]
#[case::absent(None)]
#[case::empty(Some(""))]
#[tokio::test]
async fn call_matching_tool_without_a_truthy_provider_leaves_it_unset(
    #[case] provider: Option<&str>,
) {
    let harness = Harness::default();
    harness.source.set_entries(vec![entry("alpha", provider)]);
    let (status, _) = harness.send(Method::POST, "/v1/search/alpha", "{}").await;
    assert_eq!(status, StatusCode::OK);
    let data = harness.pipeline.dispatched().expect("the dispatch ran");
    assert_eq!(data.get("custom_llm_provider"), None, "{provider:?}");
    assert_eq!(
        data.get("metadata"),
        Some(&Json::Object(object(vec![("model_group", text("alpha"))])))
    );
}

#[tokio::test]
async fn call_matching_tool_keeps_existing_metadata() {
    let harness = Harness::default();
    harness
        .source
        .set_entries(vec![entry("alpha", Some("perplexity"))]);
    let body = r#"{"metadata": {"kept": "yes"}}"#;
    let (status, _) = harness.send(Method::POST, "/v1/search/alpha", body).await;
    assert_eq!(status, StatusCode::OK);
    let data = harness.pipeline.dispatched().expect("the dispatch ran");
    assert_eq!(
        data.get("metadata"),
        Some(&Json::Object(object(vec![
            ("kept", text("yes")),
            ("model_group", text("alpha")),
        ])))
    );
}

#[tokio::test]
async fn call_matching_tool_with_a_non_object_metadata_is_a_generic_500() {
    let harness = Harness::default();
    harness
        .source
        .set_entries(vec![entry("alpha", Some("perplexity"))]);
    let (status, body) = harness
        .send(Method::POST, "/v1/search/alpha", r#"{"metadata": "text"}"#)
        .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body, INTERNAL);
    assert!(harness.pipeline.stages().is_empty());
}

#[tokio::test]
async fn call_no_matching_tool_leaves_the_body_alone() {
    let harness = Harness::default();
    harness
        .source
        .set_entries(vec![entry("other", Some("perplexity"))]);
    let (status, _) = harness.send(Method::POST, "/v1/search/alpha", "{}").await;
    assert_eq!(status, StatusCode::OK);
    let data = harness.pipeline.dispatched().expect("the dispatch ran");
    assert_eq!(data.get("model"), Some(&text("alpha")));
    assert_eq!(data.get("custom_llm_provider"), None);
    assert_eq!(data.get("metadata"), Some(&Json::Object(object(vec![]))));
}

#[tokio::test]
async fn call_first_matching_tool_wins() {
    let harness = Harness::default();
    harness.source.set_entries(vec![
        entry("alpha", Some("perplexity")),
        entry("alpha", Some("tavily")),
    ]);
    let (status, _) = harness.send(Method::POST, "/v1/search/alpha", "{}").await;
    assert_eq!(status, StatusCode::OK);
    let data = harness.pipeline.dispatched().expect("the dispatch ran");
    assert_eq!(data.get("custom_llm_provider"), Some(&text("perplexity")));
}

#[tokio::test]
async fn call_source_failure_during_the_tool_match_is_a_generic_500() {
    let harness = Harness::default();
    harness.source.fail();
    let (status, body) = harness.send(Method::POST, "/v1/search/alpha", "{}").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body, INTERNAL);
    assert_eq!(harness.pipeline.dispatched(), None);
    assert_eq!(harness.checks.key_names(), vec!["alpha".to_owned()]);
}

#[tokio::test]
async fn call_team_fields_join_the_metadata() {
    let harness = Harness::default().with_key(key(Some("team-1"), Some(team_metadata())));
    let (status, _) = harness.send(Method::POST, "/v1/search/alpha", "{}").await;
    assert_eq!(status, StatusCode::OK);
    let data = harness.pipeline.dispatched().expect("the dispatch ran");
    assert_eq!(
        data.get("metadata"),
        Some(&Json::Object(object(vec![
            ("user_api_key_team_metadata", team_metadata_json()),
            ("user_api_key_team_id", text("team-1")),
        ])))
    );
}

#[tokio::test]
async fn call_team_metadata_alone_joins_the_metadata() {
    let harness = Harness::default().with_key(key(None, Some(team_metadata())));
    let (status, _) = harness.send(Method::POST, "/v1/search/alpha", "{}").await;
    assert_eq!(status, StatusCode::OK);
    let data = harness.pipeline.dispatched().expect("the dispatch ran");
    assert_eq!(
        data.get("metadata"),
        Some(&Json::Object(object(vec![(
            "user_api_key_team_metadata",
            team_metadata_json(),
        )])))
    );
}

#[tokio::test]
async fn call_team_id_alone_joins_the_metadata() {
    let harness = Harness::default().with_key(key(Some("team-1"), None));
    let (status, _) = harness.send(Method::POST, "/v1/search/alpha", "{}").await;
    assert_eq!(status, StatusCode::OK);
    let data = harness.pipeline.dispatched().expect("the dispatch ran");
    assert_eq!(
        data.get("metadata"),
        Some(&Json::Object(object(vec![(
            "user_api_key_team_id",
            text("team-1"),
        )])))
    );
}

#[tokio::test]
async fn call_non_object_metadata_becomes_an_object_before_the_team_keys() {
    let harness = Harness::default().with_key(key(Some("team-1"), Some(team_metadata())));
    let body = r#"{"search_tool_name": "alpha", "metadata": "text"}"#;
    let (status, _) = harness.send(Method::POST, "/v1/search", body).await;
    assert_eq!(status, StatusCode::OK);
    let data = harness.pipeline.dispatched().expect("the dispatch ran");
    assert_eq!(
        data.get("metadata"),
        Some(&Json::Object(object(vec![
            ("user_api_key_team_metadata", team_metadata_json()),
            ("user_api_key_team_id", text("team-1")),
        ])))
    );
}

#[tokio::test]
async fn call_runs_prepare_pre_call_and_dispatch_as_asearch() {
    let harness = Harness::default();
    let (status, _) = harness.send(Method::POST, "/v1/search/alpha", "{}").await;
    assert_eq!(status, StatusCode::OK);
    let stages = harness.pipeline.stages();
    assert_eq!(stages.len(), 3);
    assert_eq!(stages.first(), Some(&StageCall::Prepare));
    assert_eq!(stages.get(1), Some(&StageCall::PreCall(CallType::Asearch)));
    let Some(StageCall::Dispatch(route, _)) = stages.get(2) else {
        panic!("the dispatch ran");
    };
    assert_eq!(*route, CallType::Asearch);
}

#[tokio::test]
async fn call_prepare_failure_runs_the_failure_hook_and_the_shared_answer() {
    let harness = Harness::default();
    harness.pipeline.fail_at(Stage::Prepare, FakeFailure::Proxy);
    let (status, body) = harness.send(Method::POST, "/v1/search/alpha", "{}").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body,
        r#"{"error":{"message":"the search call failed","type":"provider_error","param":null,"code":"500"}}"#
    );
    assert_eq!(
        harness.pipeline.stages(),
        vec![StageCall::Prepare, StageCall::Failure]
    );
}

#[tokio::test]
async fn call_pre_call_failure_answers_with_its_http_exception() {
    let harness = Harness::default();
    harness.pipeline.fail_at(Stage::PreCall, FakeFailure::Http);
    let (status, body) = harness.send(Method::POST, "/v1/search/alpha", "{}").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        r#"{"error":{"message":"the guardrail blocked the request","type":"invalid_request_error","param":null,"code":"400"}}"#
    );
    let stages = harness.pipeline.stages();
    assert_eq!(
        stages,
        vec![
            StageCall::Prepare,
            StageCall::PreCall(CallType::Asearch),
            StageCall::Failure,
        ]
    );
    assert_eq!(harness.pipeline.dispatched(), None);
}

#[tokio::test]
async fn call_guardrail_failure_keeps_its_status() {
    let harness = Harness::default();
    harness
        .pipeline
        .fail_at(Stage::PreCall, FakeFailure::Guardrail);
    let (status, body) = harness.send(Method::POST, "/v1/search/alpha", "{}").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        r#"{"error":{"message":"the guardrail blocked the request","type":"invalid_request_error","param":null,"code":"400"}}"#
    );
}

#[tokio::test]
async fn call_rejected_request_failure_keeps_its_400() {
    let harness = Harness::default();
    harness
        .pipeline
        .fail_at(Stage::Dispatch, FakeFailure::Rejected);
    let (status, body) = harness.send(Method::POST, "/v1/search/alpha", "{}").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        r#"{"error":{"message":"the guardrail rejected the request","type":"invalid_request_error","param":null,"code":"400"}}"#
    );
    assert_eq!(harness.pipeline.stages().last(), Some(&StageCall::Failure));
}

#[tokio::test]
async fn call_sensitive_data_failure_answers_500_with_the_route() {
    let harness = Harness::default();
    harness
        .pipeline
        .fail_at(Stage::Dispatch, FakeFailure::Sensitive);
    let (status, body) = harness.send(Method::POST, "/v1/search/alpha", "{}").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body,
        r#"{"error":{"message":"sensitive data detected in the request, routing to safe-model","type":"internal_server_error","param":null,"code":"500"}}"#
    );
}

#[tokio::test]
async fn call_modify_response_failure_answers_500_with_its_message() {
    let harness = Harness::default();
    harness
        .pipeline
        .fail_at(Stage::Dispatch, FakeFailure::Modified);
    let (status, body) = harness.send(Method::POST, "/v1/search/alpha", "{}").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body,
        r#"{"error":{"message":"the response was replaced","type":"internal_server_error","param":null,"code":"500"}}"#
    );
}

#[tokio::test]
async fn call_dispatch_failure_answers_with_the_hook_error() {
    let harness = Harness::default();
    harness
        .pipeline
        .fail_at(Stage::Dispatch, FakeFailure::Other);
    let (status, body) = harness.send(Method::POST, "/v1/search/alpha", "{}").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body,
        r#"{"error":{"message":"the search failed","type":"internal_server_error","param":null,"code":"500"}}"#
    );
    let stages = harness.pipeline.stages();
    assert_eq!(stages.len(), 4);
    assert_eq!(stages.last(), Some(&StageCall::Failure));
}

#[tokio::test]
async fn call_transformed_failure_uses_the_hook_exception() {
    let harness = Harness::default();
    harness.pipeline.transform(HttpException {
        status: 502,
        detail: "upstream refused".to_owned(),
    });
    harness
        .pipeline
        .fail_at(Stage::Dispatch, FakeFailure::Proxy);
    let (status, body) = harness.send(Method::POST, "/v1/search/alpha", "{}").await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(
        body,
        r#"{"error":{"message":"upstream refused","type":"internal_server_error","param":null,"code":"502"}}"#
    );
}

#[tokio::test]
async fn call_bad_json_is_a_generic_500() {
    let harness = Harness::default();
    let (status, body) = harness.send(Method::POST, "/v1/search/alpha", "{").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body, INTERNAL);
    assert!(harness.pipeline.stages().is_empty());
}

#[tokio::test]
async fn call_non_object_body_is_a_generic_500() {
    let harness = Harness::default();
    let (status, body) = harness.send(Method::POST, "/v1/search/alpha", "[]").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body, INTERNAL);
    assert!(harness.pipeline.stages().is_empty());
}

#[tokio::test]
async fn call_body_over_the_transport_limit_is_a_generic_500() {
    let harness = Harness::default();
    let oversized = "x".repeat(TransportLimits::DEFAULT.body_bytes + 1);
    let (status, body) = harness
        .send(Method::POST, "/v1/search/alpha", &oversized)
        .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body, INTERNAL);
    assert!(harness.pipeline.stages().is_empty());
}

#[rstest]
fn call_replays_the_search_call_body_corpus(
    #[files("fuzz/corpus/search_call_body/*")] path: PathBuf,
) {
    let body = read(path).expect("a corpus seed");
    drop(decode_body(&body));
    drop(query_tool_name(&body));
}

#[tokio::test]
async fn list_without_tools_is_an_empty_list() {
    let harness = Harness::default();
    let (status, body) = harness.send(Method::GET, "/v1/search/tools", "").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"object":"list","data":[]}"#);
}

#[tokio::test]
async fn list_items_carry_the_name_the_provider_and_the_description() {
    let harness = Harness::default();
    harness.source.set_entries(vec![
        described(entry("alpha", Some("perplexity")), text("Alpha search")),
        entry("beta", None),
    ]);
    let (status, body) = harness.send(Method::GET, "/v1/search/tools", "").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        r#"{"object":"list","data":[{"search_tool_name":"alpha","search_provider":"perplexity","description":"Alpha search"},{"search_tool_name":"beta","search_provider":null}]}"#
    );
}

#[tokio::test]
async fn list_description_is_omitted_when_it_is_not_a_non_empty_string() {
    let harness = Harness::default();
    harness.source.set_entries(vec![
        described(entry("alpha", None), text("")),
        described(entry("beta", None), Json::Bool(true)),
        described(entry("gamma", None), Json::Null),
    ]);
    let (status, body) = harness.send(Method::GET, "/search/tools", "").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        r#"{"object":"list","data":[{"search_tool_name":"alpha","search_provider":null},{"search_tool_name":"beta","search_provider":null},{"search_tool_name":"gamma","search_provider":null}]}"#
    );
}

#[tokio::test]
async fn list_info_without_a_string_description_adds_none() {
    let harness = Harness::default();
    let mut without_description = entry("alpha", None);
    without_description.search_tool_info = Some(Json::Object(object(vec![("label", text("x"))])));
    let mut not_an_object = entry("beta", None);
    not_an_object.search_tool_info = Some(text("plain text"));
    harness
        .source
        .set_entries(vec![without_description, not_an_object]);
    let (status, body) = harness.send(Method::GET, "/v1/search/tools", "").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        r#"{"object":"list","data":[{"search_tool_name":"alpha","search_provider":null},{"search_tool_name":"beta","search_provider":null}]}"#
    );
}

#[tokio::test]
async fn list_missing_tool_name_serializes_null() {
    let harness = Harness::default();
    let mut tool = entry("alpha", Some("perplexity"));
    tool.search_tool_name = None;
    harness.source.set_entries(vec![tool]);
    let (status, body) = harness.send(Method::GET, "/v1/search/tools", "").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        r#"{"object":"list","data":[{"search_tool_name":null,"search_provider":"perplexity"}]}"#
    );
}

#[tokio::test]
async fn list_source_failure_answers_500_with_the_error_text() {
    let harness = Harness::default();
    harness.source.fail();
    let (status, body) = harness.send(Method::GET, "/v1/search/tools", "").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body, r#"{"detail":"the search tools could not be read"}"#);
}
