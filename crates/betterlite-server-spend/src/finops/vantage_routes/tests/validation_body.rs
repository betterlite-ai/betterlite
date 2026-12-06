#![cfg(test)]

use std::sync::Arc;

use axum::http::StatusCode;
use rstest::rstest;

use super::support::FakeStore;
use super::support::admin;
use super::support::app;
use super::support::call;
use super::support::init_request;
use super::support::loc_names;
use super::support::loggers_with;
use super::support::plain_user;
use super::support::settings;
use super::support::update_request;
use super::support::with_caller;
use crate::finops::vantage::store::VantageCallbackList;

fn configured_store() -> Arc<FakeStore> {
    FakeStore::with_settings(settings(
        Some("key-123456789"),
        Some("token-123456789"),
        Some("https://api.vantage.sh"),
    ))
}

fn single_issue(reply: &super::support::Reply) -> super::support::TestIssue {
    let mut issues = reply.issues();
    assert_eq!(issues.len(), 1);
    issues.remove(0)
}

#[tokio::test]
async fn validation_update_rejects_a_blank_credential() {
    let app = app(
        Some(configured_store()),
        loggers_with(VantageCallbackList::Success),
    );
    let reply = call(
        app,
        with_caller(update_request(r#"{"api_key":"   "}"#), Some(&admin())),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let issue = single_issue(&reply);
    assert_eq!(issue.kind, "value_error");
    assert_eq!(loc_names(&issue), vec!["body", "api_key"]);
    assert_eq!(issue.msg, "Value error, must be a non-empty string");
}

#[tokio::test]
async fn validation_update_rejects_a_blank_integration_token() {
    let app = app(
        Some(configured_store()),
        loggers_with(VantageCallbackList::Success),
    );
    let reply = call(
        app,
        with_caller(
            update_request(r#"{"integration_token":"   "}"#),
            Some(&admin()),
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let issue = single_issue(&reply);
    assert_eq!(issue.kind, "value_error");
    assert_eq!(loc_names(&issue), vec!["body", "integration_token"]);
    assert_eq!(issue.msg, "Value error, must be a non-empty string");
}

#[tokio::test]
async fn validation_update_rejects_both_blank_credentials_with_one_issue() {
    let app = app(
        Some(configured_store()),
        loggers_with(VantageCallbackList::Success),
    );
    let reply = call(
        app,
        with_caller(
            update_request(r#"{"api_key":" ","integration_token":" "}"#),
            Some(&admin()),
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let issue = single_issue(&reply);
    assert_eq!(issue.kind, "value_error");
    assert_eq!(loc_names(&issue), vec!["body", "api_key"]);
    assert_eq!(issue.msg, "Value error, must be a non-empty string");
}

#[tokio::test]
async fn validation_update_rejects_a_non_string_field() {
    let app = app(
        Some(configured_store()),
        loggers_with(VantageCallbackList::Success),
    );
    let reply = call(
        app,
        with_caller(update_request(r#"{"api_key":5}"#), Some(&admin())),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let issue = single_issue(&reply);
    assert_eq!(issue.kind, "string_type");
    assert_eq!(loc_names(&issue), vec!["body", "api_key"]);
    assert_eq!(issue.msg, "Input should be a valid string");
}

#[tokio::test]
async fn validation_init_rejects_a_missing_credential() {
    let app = app(
        Some(FakeStore::empty()),
        loggers_with(VantageCallbackList::Success),
    );
    let reply = call(
        app,
        with_caller(
            init_request(r#"{"integration_token":"token-123456789"}"#),
            Some(&admin()),
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let issue = single_issue(&reply);
    assert_eq!(issue.kind, "missing");
    assert_eq!(loc_names(&issue), vec!["body", "api_key"]);
    assert_eq!(issue.msg, "Field required");
}

#[tokio::test]
async fn validation_init_rejects_an_empty_credential() {
    let app = app(
        Some(FakeStore::empty()),
        loggers_with(VantageCallbackList::Success),
    );
    let reply = call(
        app,
        with_caller(
            init_request(r#"{"api_key":"","integration_token":"token-123456789"}"#),
            Some(&admin()),
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let issue = single_issue(&reply);
    assert_eq!(issue.kind, "value_error");
    assert_eq!(loc_names(&issue), vec!["body", "api_key"]);
    assert_eq!(issue.msg, "Value error, must be a non-empty string");
}

#[tokio::test]
async fn validation_update_rejects_an_empty_body() {
    let app = app(
        Some(configured_store()),
        loggers_with(VantageCallbackList::Success),
    );
    let reply = call(app, with_caller(update_request(""), Some(&admin()))).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let issue = single_issue(&reply);
    assert_eq!(issue.kind, "missing");
    assert_eq!(loc_names(&issue), vec!["body"]);
    assert_eq!(issue.msg, "Field required");
}

#[tokio::test]
async fn validation_update_rejects_broken_json() {
    let app = app(
        Some(configured_store()),
        loggers_with(VantageCallbackList::Success),
    );
    let reply = call(app, with_caller(update_request("{"), Some(&admin()))).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let issue = single_issue(&reply);
    assert_eq!(issue.kind, "json_invalid");
    assert_eq!(loc_names(&issue), vec!["body"]);
    assert_eq!(issue.msg, "JSON decode error");
}

#[rstest]
#[case::array("[]")]
#[case::null("null")]
#[case::string("\"abc\"")]
#[case::number("5")]
#[case::boolean("true")]
#[case::array_of_strings("[\"a\",\"b\",\"c\"]")]
#[tokio::test]
async fn validation_rejects_a_non_object_body(#[case] body: &str) {
    let app = app(
        Some(configured_store()),
        loggers_with(VantageCallbackList::Success),
    );
    let reply = call(app, with_caller(update_request(body), Some(&admin()))).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let issue = single_issue(&reply);
    assert_eq!(issue.kind, "model_attributes_type");
    assert_eq!(loc_names(&issue), vec!["body"]);
}

#[tokio::test]
async fn validation_rejects_broken_non_object_json() {
    let app = app(
        Some(configured_store()),
        loggers_with(VantageCallbackList::Success),
    );
    let reply = call(app, with_caller(update_request("}"), Some(&admin()))).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let issue = single_issue(&reply);
    assert_eq!(issue.kind, "json_invalid");
    assert_eq!(loc_names(&issue), vec!["body"]);
    assert_eq!(issue.msg, "JSON decode error");
}

#[tokio::test]
async fn validation_rejects_an_unknown_field() {
    let app = app(
        Some(configured_store()),
        loggers_with(VantageCallbackList::Success),
    );
    let reply = call(
        app,
        with_caller(update_request(r#"{"other":1}"#), Some(&admin())),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let issue = single_issue(&reply);
    assert_eq!(issue.kind, "extra_forbidden");
    assert_eq!(loc_names(&issue), vec!["body", "other"]);
}

#[tokio::test]
async fn validation_init_runs_before_the_role_check() {
    let app = app(
        Some(FakeStore::empty()),
        loggers_with(VantageCallbackList::Success),
    );
    let reply = call(
        app,
        with_caller(
            init_request(r#"{"api_key":"","integration_token":"token-123456789"}"#),
            Some(&plain_user()),
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn validation_runs_before_the_role_check() {
    let app = app(
        Some(configured_store()),
        loggers_with(VantageCallbackList::Success),
    );
    let reply = call(
        app,
        with_caller(update_request(r#"{"api_key":""}"#), Some(&plain_user())),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
}
