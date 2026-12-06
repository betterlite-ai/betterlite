#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::extract::{RawQuery, State};
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use betterlite_db::database_replica::availability::Availability;
use betterlite_server_management::team_fields::rows::GeneralSettingsMap;
use rstest::rstest;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tower::ServiceExt as _;

use crate::routes::tests::{empty_config, state_for};

use super::{TeamInfoState, handler, query, routes};

#[derive(Deserialize)]
pub(super) struct ErrorEnvelope {
    pub(super) error: ErrorFields,
}

#[derive(Deserialize)]
pub(super) struct ErrorFields {
    #[serde(rename = "type")]
    pub(super) kind: String,
    pub(super) code: String,
    pub(super) param: String,
    pub(super) message: String,
}

#[derive(Deserialize)]
struct ValidationEnvelope {
    detail: Vec<ValidationIssue>,
}

#[derive(Deserialize)]
struct ValidationIssue {
    #[serde(rename = "type")]
    kind: String,
    loc: Vec<String>,
    msg: String,
}

fn state() -> TeamInfoState {
    TeamInfoState {
        server: state_for(&empty_config()),
        store: None,
        availability: Availability::default(),
        general_settings: GeneralSettingsMap {
            entries: BTreeMap::new(),
        },
    }
}

pub(super) async fn body_json<T>(response: Response) -> T
where
    T: DeserializeOwned,
{
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body reads");
    serde_json::from_slice(&body).expect("the response body is JSON")
}

#[tokio::test]
async fn routes_mount_the_team_info_path() {
    let application = routes(&state_for(&empty_config()));
    let response = application
        .oneshot(Request::get("/team/info").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_ne!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn missing_database_answers_500() {
    let response = handler::team_info(
        State(Arc::new(state())),
        None,
        RawQuery(Some(String::from("team_id=t1"))),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    let value: ErrorEnvelope = body_json(response).await;
    assert_eq!(value.error.code, "500");
    assert_eq!(value.error.kind, "auth_error");
    assert_eq!(value.error.param, "None");
}

#[tokio::test]
async fn key_limit_zero_is_rejected_by_the_query() {
    let response = handler::team_info(
        State(Arc::new(state())),
        None,
        RawQuery(Some(String::from("team_id=t1&key_limit=0"))),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let value: ValidationEnvelope = body_json(response).await;
    assert_eq!(value.detail[0].kind, "greater_than");
    assert_eq!(value.detail[0].loc, ["query", "key_limit"]);
    assert_eq!(value.detail[0].msg, "Input should be greater than 0");
}

#[tokio::test]
async fn key_limit_must_be_an_integer() {
    let response = handler::team_info(
        State(Arc::new(state())),
        None,
        RawQuery(Some(String::from("team_id=t1&key_limit=two"))),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let value: ValidationEnvelope = body_json(response).await;
    assert_eq!(value.detail[0].kind, "int_parsing");
}

#[test]
fn parse_reads_the_declared_parameters() {
    let parsed = query::parse(Some("team_id=t1&key_limit=2")).expect("a valid query parses");
    assert_eq!(parsed.team_id.as_deref(), Some("t1"));
    assert_eq!(parsed.key_limit, Some(2));
    let empty = query::parse(None).expect("an absent query parses");
    assert_eq!(empty.team_id, None);
    assert_eq!(empty.key_limit, None);
}

#[rstest]
#[case::zero("0")]
#[case::negative("-1")]
#[tokio::test]
async fn parse_rejects_non_positive_limits(#[case] text: &str) {
    let raw = format!("team_id=t1&key_limit={text}");
    let failure = query::parse(Some(&raw)).expect_err("a non-positive limit is rejected");
    let response = query::failure(failure);
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let value: ValidationEnvelope = body_json(response).await;
    assert_eq!(value.detail[0].kind, "greater_than");
    assert_eq!(value.detail[0].msg, "Input should be greater than 0");
}

#[tokio::test]
async fn parse_rejects_a_non_integer_limit() {
    let failure = query::parse(Some("team_id=t1&key_limit=two"))
        .expect_err("a non-integer limit is rejected");
    let response = query::failure(failure);
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let value: ValidationEnvelope = body_json(response).await;
    assert_eq!(value.detail[0].kind, "int_parsing");
    assert_eq!(
        value.detail[0].msg,
        "Input should be a valid integer, unable to parse string as an integer"
    );
}
