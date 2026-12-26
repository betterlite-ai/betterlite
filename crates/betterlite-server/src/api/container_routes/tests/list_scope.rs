use axum::http::{Method, StatusCode};
use betterlite_prompts::arguments::json::Json;
use rstest::rstest;
use serde_json::Number;

use super::support::{Call, Fakes, OwnedCall, admin, object, reply};
use super::{json, route_types};
use crate::api::container_file_requests::ContainerRequestData;
use crate::api::container_file_requests::tests::support::{FakeProcessing, caller};
use crate::auth::auth_identity::AuthContext;

#[tokio::test]
async fn an_admin_reads_one_unfiltered_page() {
    let fakes = Fakes::new(FakeProcessing::replying(reply(r#"{"data":[{"id":"a"}]}"#)));
    let call = Call::new(Method::GET, "/v1/containers?limit=7&after=cntr_9", "");
    let (status, body) = fakes.send(call, Some(admin())).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json(r#"{"data":[{"id":"a"}]}"#));
    let processed = fakes.processing.processed();
    assert_eq!(processed.len(), 1);
    let ContainerRequestData::Json(data) = &processed[0].data else {
        panic!("the list sends JSON");
    };
    assert_eq!(data.get("limit"), Some(&Json::Number(Number::from(7_i64))));
    assert!(fakes.owners.listed().is_empty());
}

#[tokio::test]
async fn another_caller_pages_through_list_owned() {
    let pages = vec![
        Ok(reply(r#"{"data":[{"id":"a"}]}"#)),
        Ok(reply(r#"{"data":[{"id":"b"}]}"#)),
    ];
    let fakes = Fakes::new(FakeProcessing::queued(pages));
    let call = Call::new(Method::GET, "/v1/containers?limit=7&after=cntr_9", "");
    let (status, body) = fakes.send(call, Some(caller("alice"))).await;
    assert_eq!(status, StatusCode::OK);
    let listed = OwnedCall {
        after: Some("cntr_9".to_owned()),
        limit: Some(7),
        provider: "openai".to_owned(),
    };
    assert_eq!(fakes.owners.listed(), vec![listed]);
    let cursors: Vec<ContainerRequestData> = fakes
        .processing
        .processed()
        .into_iter()
        .map(|processed| processed.data)
        .collect();
    assert_eq!(cursors.len(), 2, "one process call per page");
    let second = r#"{"query_params":{"limit":"7","after":"cntr_9"},"model":null,"order":null,"custom_llm_provider":"openai","after":"cntr_100","limit":100}"#;
    assert_eq!(cursors[1], ContainerRequestData::Json(object(second)));
    assert_eq!(body["pages"][1]["data"][0]["id"], "b");
}

#[rstest]
#[case::admin(admin())]
#[case::owner(caller("alice"))]
#[tokio::test]
async fn a_limit_that_is_not_an_integer_answers_422(#[case] context: AuthContext) {
    let fakes = Fakes::new(FakeProcessing::default());
    let (status, body) = fakes
        .send(
            Call::new(Method::GET, "/v1/containers?limit=abc", ""),
            Some(context),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let detail = r#"{"detail":[{"type":"int_parsing","loc":["query","limit"],"msg":"Input should be a valid integer, unable to parse string as an integer"}]}"#;
    assert_eq!(body, json(detail));
    assert!(route_types(&fakes).is_empty());
    assert!(fakes.owners.listed().is_empty());
}
