#![cfg(test)]

mod support;

use std::sync::Arc;

use axum::http::{Method, StatusCode};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::container_ownership::ContainerForwardingParams;
use betterlite_core::api::container_ownership::errors::ContainerOwnershipError;
use betterlite_prompts::arguments::json::Json;
use rstest::rstest;
use serde_json::Number;

use self::support::{Call, FakeOwners, Fakes, OwnedCall, admin, object, reply};
use super::error::OwnerError;
use crate::api::container_file_requests::tests::support::{
    FakeAccess, FakeProcessing, caller, proxy_failure,
};
use crate::api::container_file_requests::{ContainerRequestData, RequestFailure};
use crate::auth::auth_identity::AuthContext;

const CONTAINER: &str = r#"{"id":"cntr_1"}"#;

fn json(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap()
}

fn route_types(fakes: &Fakes) -> Vec<String> {
    let processed = fakes.processing.processed();
    processed.into_iter().map(|call| call.route_type).collect()
}

#[rstest]
#[case::create_v1(Method::POST, "/v1/containers", Some("acreate_container"), None)]
#[case::create_bare(Method::POST, "/containers", Some("acreate_container"), None)]
#[case::list_v1(Method::GET, "/v1/containers", Some("alist_containers"), None)]
#[case::list_bare(Method::GET, "/containers", Some("alist_containers"), None)]
#[case::retrieve_v1(
    Method::GET,
    "/v1/containers/cntr_1",
    Some("aretrieve_container"),
    None
)]
#[case::retrieve_bare(Method::GET, "/containers/cntr_1", Some("aretrieve_container"), None)]
#[case::delete_v1(
    Method::DELETE,
    "/v1/containers/cntr_1",
    Some("adelete_container"),
    None
)]
#[case::delete_bare(Method::DELETE, "/containers/cntr_1", Some("adelete_container"), None)]
#[case::put_collection(Method::PUT, "/v1/containers", None, Some("POST"))]
#[case::delete_collection(Method::DELETE, "/containers", None, Some("POST"))]
#[case::head_collection(Method::HEAD, "/v1/containers", None, Some("POST"))]
#[case::head_bare_collection(Method::HEAD, "/containers", None, Some("POST"))]
#[case::post_item(Method::POST, "/v1/containers/cntr_1", None, Some("GET"))]
#[case::patch_item(Method::PATCH, "/containers/cntr_1", None, Some("GET"))]
#[case::head_item(Method::HEAD, "/v1/containers/cntr_1", None, Some("GET"))]
#[case::head_bare_item(Method::HEAD, "/containers/cntr_1", None, Some("GET"))]
#[tokio::test]
async fn route_aliases(
    #[case] method: Method,
    #[case] uri: &str,
    #[case] route: Option<&str>,
    #[case] allow: Option<&str>,
) {
    let fakes = Fakes::new(FakeProcessing::replying(reply(CONTAINER)));
    let call = Call {
        method,
        uri,
        header: None,
        body: "{}",
    };
    let (status, allowed) = fakes.status(call, Some(admin())).await;
    match route {
        Some(route_type) => {
            assert_eq!(status, StatusCode::OK, "{uri}");
            assert_eq!(route_types(&fakes), vec![route_type.to_owned()]);
        }
        None => {
            assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{uri}");
            assert_eq!(allowed.as_deref(), allow, "{uri}");
            assert!(route_types(&fakes).is_empty());
        }
    }
}

#[rstest]
#[case::create_v1(Method::POST, "/v1/containers")]
#[case::create_bare(Method::POST, "/containers")]
#[case::list_v1(Method::GET, "/v1/containers")]
#[case::list_bare(Method::GET, "/containers")]
#[case::retrieve_v1(Method::GET, "/v1/containers/cntr_1")]
#[case::retrieve_bare(Method::GET, "/containers/cntr_1")]
#[case::delete_v1(Method::DELETE, "/v1/containers/cntr_1")]
#[case::delete_bare(Method::DELETE, "/containers/cntr_1")]
#[tokio::test]
async fn auth_failures(#[case] method: Method, #[case] uri: &str) {
    let fakes = Fakes::new(FakeProcessing::default());
    let call = Call {
        method,
        uri,
        header: None,
        body: "{}",
    };
    let (status, _body) = fakes.send(call, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
    assert!(route_types(&fakes).is_empty());
    assert!(fakes.access.events().is_empty());
    assert!(fakes.owners.recorded().is_empty());
}

#[rstest]
#[case::header(Some("azure"), "?custom_llm_provider=bedrock", "vertex_ai", "azure")]
#[case::query(None, "?custom_llm_provider=bedrock", "vertex_ai", "bedrock")]
#[case::body(None, "", "vertex_ai", "vertex_ai")]
#[case::default(None, "", "", "openai")]
#[case::empty_values(Some(""), "?custom_llm_provider=", "", "openai")]
#[tokio::test]
async fn create_data(
    #[case] header: Option<&str>,
    #[case] query: &str,
    #[case] in_body: &str,
    #[case] picked: &str,
) {
    let fakes = Fakes::new(FakeProcessing::replying(reply(CONTAINER)));
    let uri = format!("/v1/containers{query}");
    let body = format!(r#"{{"name":"box","custom_llm_provider":"{in_body}"}}"#);
    let call = Call {
        method: Method::POST,
        uri: &uri,
        header,
        body: &body,
    };
    let (status, _answer) = fakes.send(call, Some(caller("alice"))).await;
    assert_eq!(status, StatusCode::OK);
    let processed = fakes.processing.processed();
    assert_eq!(processed.len(), 1);
    assert_eq!(processed[0].route_type, "acreate_container");
    assert_eq!(processed[0].model, None);
    let expected = format!(r#"{{"name":"box","custom_llm_provider":"{picked}"}}"#);
    assert_eq!(
        processed[0].data,
        ContainerRequestData::Json(object(&expected))
    );
    assert!(
        fakes.access.events().is_empty(),
        "create runs no access check"
    );
}

#[rstest]
#[case::recorded(None, StatusCode::OK, None)]
#[case::no_scope(
    Some(OwnerError::Ownership(ContainerOwnershipError::NoIdentityScope)),
    StatusCode::FORBIDDEN,
    Some("Unable to record container ownership: caller has no identity scope.")
)]
#[case::forbidden(
    Some(OwnerError::Ownership(ContainerOwnershipError::Forbidden)),
    StatusCode::FORBIDDEN,
    Some("Forbidden")
)]
#[case::untrackable(
    Some(OwnerError::Ownership(ContainerOwnershipError::ConflictingPurpose)),
    StatusCode::INTERNAL_SERVER_ERROR,
    Some("Unable to track container")
)]
#[case::swallowed(
    Some(OwnerError::Ownership(ContainerOwnershipError::Encode(
        serde_json::from_str::<u8>("x").unwrap_err()
    ))),
    StatusCode::OK,
    None
)]
#[tokio::test]
async fn create_owner(
    #[case] failure: Option<OwnerError>,
    #[case] expected: StatusCode,
    #[case] detail: Option<&str>,
) {
    let mut fakes = Fakes::new(FakeProcessing::replying(reply(CONTAINER)));
    let swallowed = failure.is_some() && detail.is_none();
    if let Some(error) = failure {
        fakes.owners = Arc::new(FakeOwners::failing(error));
    }
    let call = Call::post(
        "/v1/containers?custom_llm_provider=azure",
        r#"{"name":"box"}"#,
    );
    let (status, body) = fakes.send(call, Some(caller("alice"))).await;
    assert_eq!(status, expected);
    let recorded = vec![(object(CONTAINER), "azure".to_owned())];
    assert_eq!(
        fakes.owners.recorded(),
        recorded,
        "recorded once, with the pick"
    );
    assert!(
        fakes.processing.failures().is_empty(),
        "no exception handling"
    );
    match detail {
        Some(text) => assert_eq!(body, json(&format!(r#"{{"detail":"{text}"}}"#))),
        None if swallowed => assert_eq!(body, json(CONTAINER)),
        None => assert_eq!(body, json(r#"{"id":"cntr_1","recorded":true}"#)),
    }
}

#[rstest]
#[case::bare(
    "/v1/containers",
    r#"{"query_params":{},"model":null,"order":null,"custom_llm_provider":"openai","after":null,"limit":null}"#
)]
#[case::declared_and_unknown(
    "/containers?after=cntr_0&limit=5&order=desc&model=gpt&extra=x&extra=y",
    r#"{"query_params":{"after":"cntr_0","limit":"5","order":"desc","model":"gpt","extra":"y"},"model":"gpt","order":"desc","custom_llm_provider":"openai","after":"cntr_0","limit":5}"#
)]
#[case::query_provider(
    "/v1/containers?custom_llm_provider=azure",
    r#"{"query_params":{"custom_llm_provider":"azure"},"model":null,"order":null,"custom_llm_provider":"azure","after":null,"limit":null}"#
)]
#[tokio::test]
async fn list_data(#[case] uri: &str, #[case] expected: &str) {
    let fakes = Fakes::new(FakeProcessing::replying(reply(r#"{"data":[]}"#)));
    let (status, _body) = fakes.send(Call::get(uri), Some(admin())).await;
    assert_eq!(status, StatusCode::OK);
    let processed = fakes.processing.processed();
    assert_eq!(processed.len(), 1);
    assert_eq!(processed[0].route_type, "alist_containers");
    assert_eq!(
        processed[0].data,
        ContainerRequestData::Json(object(expected))
    );
}

mod list_scope {
    use super::*;

    #[tokio::test]
    async fn an_admin_reads_one_unfiltered_page() {
        let fakes = Fakes::new(FakeProcessing::replying(reply(r#"{"data":[{"id":"a"}]}"#)));
        let call = Call::get("/v1/containers?limit=7&after=cntr_9");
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
        let call = Call::get("/v1/containers?limit=7&after=cntr_9");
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
            .map(|call| call.data)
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
            .send(Call::get("/v1/containers?limit=abc"), Some(context))
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let detail = r#"{"detail":[{"type":"int_parsing","loc":["query","limit"],"msg":"Input should be a valid integer, unable to parse string as an integer"}]}"#;
        assert_eq!(body, json(detail));
        assert!(route_types(&fakes).is_empty());
        assert!(fakes.owners.listed().is_empty());
    }
}

#[rstest]
#[case::retrieve_v1(Method::GET, "/v1/containers/cntr_wrapped", "aretrieve_container")]
#[case::retrieve_bare(Method::GET, "/containers/cntr_wrapped", "aretrieve_container")]
#[case::delete_v1(Method::DELETE, "/v1/containers/cntr_wrapped", "adelete_container")]
#[case::delete_bare(Method::DELETE, "/containers/cntr_wrapped", "adelete_container")]
#[tokio::test]
async fn item_flow(#[case] method: Method, #[case] path: &str, #[case] route_type: &str) {
    let mut access = FakeAccess::granting();
    access.forwarding = ContainerForwardingParams {
        container_id: "cntr_upstream".to_owned(),
        custom_llm_provider: "azure".to_owned(),
        model_id: Some("model-1".to_owned()),
    };
    let mut fakes = Fakes::new(FakeProcessing::replying(reply(r#"{"id":"cntr_upstream"}"#)));
    fakes.access = Arc::new(access);
    let uri = format!("{path}?custom_llm_provider=bedrock&extra=1");
    let call = Call {
        method,
        uri: &uri,
        header: None,
        body: "",
    };
    let (status, body) = fakes.send(call, Some(caller("alice"))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json(r#"{"id":"cntr_upstream"}"#),
        "the reply is unchanged"
    );
    assert_eq!(route_types(&fakes), vec![route_type.to_owned()]);
    let forwarded =
        r#"{"container_id":"cntr_upstream","custom_llm_provider":"azure","model_id":"model-1"}"#;
    let processed = fakes.processing.processed();
    assert_eq!(
        processed[0].data,
        ContainerRequestData::Json(object(forwarded))
    );
    let events = vec![
        "check:cntr_wrapped:alice:bedrock".to_owned(),
        "forward:cntr_wrapped:cntr-upstream:openai".to_owned(),
    ];
    assert_eq!(fakes.access.events(), events);
}

#[rstest]
#[case::retrieve(Method::GET)]
#[case::delete(Method::DELETE)]
#[tokio::test]
async fn item_access(#[case] method: Method) {
    let mut access = FakeAccess::granting();
    access.deny = true;
    let mut fakes = Fakes::new(FakeProcessing::default());
    fakes.access = Arc::new(access);
    let call = Call {
        method,
        uri: "/v1/containers/cntr_1?custom_llm_provider=bedrock",
        header: Some("azure"),
        body: "",
    };
    let (status, body) = fakes.send(call, Some(caller("mallory"))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body, json(r#"{"detail":"Forbidden"}"#));
    assert!(route_types(&fakes).is_empty(), "no provider request");
    assert!(fakes.processing.failures().is_empty());
    let checked = vec!["check:cntr_1:mallory:azure".to_owned()];
    assert_eq!(
        fakes.access.events(),
        checked,
        "the header pick reaches the check"
    );
}

mod error_bodies {
    use super::*;

    #[tokio::test]
    async fn a_processing_failure_is_the_mapped_exception() {
        let fakes = Fakes::new(FakeProcessing::failing(proxy_failure()));
        let call = Call::post("/v1/containers", r#"{"name":"box"}"#);
        let (status, body) = fakes.send(call, Some(caller("alice"))).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body["error"]["message"], "mapped failure");
        assert_eq!(body["error"]["type"], "internal_server_error");
        let failures = fakes.processing.failures();
        assert_eq!(failures, vec![RequestFailure::Process(proxy_failure())]);
        assert!(fakes.owners.recorded().is_empty());
    }

    #[tokio::test]
    async fn a_denial_is_a_plain_detail() {
        let mut access = FakeAccess::granting();
        access.deny = true;
        let mut fakes = Fakes::new(FakeProcessing::default());
        fakes.access = Arc::new(access);
        let (status, body) = fakes
            .send(Call::delete("/containers/cntr_1"), Some(caller("mallory")))
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body, json(r#"{"detail":"Forbidden"}"#));
        assert!(body.get("error").is_none());
    }

    #[tokio::test]
    async fn an_untrackable_container_is_a_plain_500_detail() {
        let mut fakes = Fakes::new(FakeProcessing::replying(reply(CONTAINER)));
        let error = OwnerError::Ownership(ContainerOwnershipError::ConflictingPurpose);
        fakes.owners = Arc::new(FakeOwners::failing(error));
        let call = Call::post("/containers", "{}");
        let (status, body) = fakes.send(call, Some(caller("alice"))).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body, json(r#"{"detail":"Unable to track container"}"#));
        assert!(fakes.processing.failures().is_empty());
    }
}
