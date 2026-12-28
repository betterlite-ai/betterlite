use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::container_ownership::ContainerOwnership;
use betterlite_db::database_availability::message::TRANSIENT_MESSAGE;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_openai::api::container_contracts::catalog::container_endpoints;
use betterlite_server_base::auth_context::testing::master_caller;
use rstest::rstest;
use tower::ServiceExt as _;

use super::{CONTENT, ContainerFileRoutes, FILE_PART, FILES, Fixture, ITEM, PURPOSE, request};
use crate::api::batch_create_route::tests::answer_of;
use crate::api::container_file_requests::RequestFailure;
use crate::api::container_file_requests::ports::OwnershipAccess;
use crate::api::container_file_requests::requests::ContainerFileRequests;
use crate::api::container_file_requests::tests::support::{
    FakeObjects, FakeProcessing, caller, proxy_failure,
};
use crate::api::container_file_routes::router as file_router;
use crate::app::tests::master_key_config;
use crate::auth::auth_identity::AuthContext;
use crate::routes::tests::{ReplicaPair, router, state_for, state_over};

#[rstest]
#[case::list(Method::GET, FILES)]
#[case::retrieve(Method::GET, ITEM)]
#[case::delete(Method::DELETE, ITEM)]
#[case::upload(Method::POST, FILES)]
#[case::content(Method::GET, CONTENT)]
#[tokio::test]
async fn error_bodies(#[case] method: Method, #[case] path: &str) {
    let mut fixture = Fixture::new(FakeProcessing::default());
    Arc::get_mut(&mut fixture.access).unwrap().deny = true;
    let (status, body) = answer_of(fixture.send(request(method, path, FILE_PART)).await).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let denied: JsonValue = serde_json::from_str(r#"{"detail":"Forbidden"}"#).unwrap();
    assert_eq!(body, denied);
    assert_eq!(fixture.access.events(), ["check:box:alice:openai"]);
    assert!(fixture.processing.processed().is_empty());
    assert!(fixture.processing.failures().is_empty());
}

#[tokio::test]
async fn forwarding_denial() {
    let mut fixture = Fixture::new(FakeProcessing::default());
    Arc::get_mut(&mut fixture.access).unwrap().refuse_forwarding = true;
    let (status, body) = answer_of(fixture.send(request(Method::GET, ITEM, "")).await).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["detail"], "Forbidden");
    assert_eq!(fixture.access.events().len(), 2);
    assert!(fixture.processing.failures().is_empty());
}

async fn lookup_response(stores: RoutedStores, identity: AuthContext) -> (StatusCode, JsonValue) {
    let state = state_over(&master_key_config(), Some(stores));
    let app = ContainerFileRoutes::routes(&state);
    let call = Request::get(ITEM)
        .extension(state)
        .extension(identity)
        .body(Body::empty())
        .unwrap();
    answer_of(app.oneshot(call).await.unwrap()).await
}

fn assert_outage(status: StatusCode, body: &JsonValue) {
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"]["message"], TRANSIENT_MESSAGE);
    assert_eq!(body["error"]["type"], "no_db_connection");
    assert_eq!(body["error"]["code"], "503");
    assert_eq!(body["error"]["param"], "None");
}

#[rstest]
#[case::access(caller("alice"))]
#[case::forwarding(master_caller())]
#[tokio::test]
async fn lookup_outage(#[case] identity: AuthContext) {
    let stores = RoutedStores::writer_only(Arc::new(PostgresStore { pool: None }));
    let (status, body) = lookup_response(stores, identity).await;
    assert_outage(status, &body);
}

#[rstest]
#[case::statement_timeout(
    "57014",
    "canceling statement due to statement timeout",
    StatusCode::SERVICE_UNAVAILABLE
)]
#[case::lock_timeout(
    "55P03",
    "canceling statement due to lock timeout",
    StatusCode::SERVICE_UNAVAILABLE
)]
#[case::stale_plan(
    "0A000",
    "cached plan must not change result type",
    StatusCode::SERVICE_UNAVAILABLE
)]
#[case::user_cancel(
    "57014",
    "canceling statement due to user request",
    StatusCode::INTERNAL_SERVER_ERROR
)]
#[case::nowait(
    "55P03",
    "could not obtain lock on row",
    StatusCode::INTERNAL_SERVER_ERROR
)]
#[case::unsupported("0A000", "feature not supported", StatusCode::INTERNAL_SERVER_ERROR)]
#[tokio::test]
async fn lookup_diagnostics(
    #[case] code: &str,
    #[case] diagnostic: &str,
    #[case] expected: StatusCode,
    // Admins bypass the owner check and hit the stored ID lookup for forwarding.
    #[values(caller("alice"), master_caller())] identity: AuthContext,
) {
    let pair = ReplicaPair::open().await;
    let fault = format!(
        r#"
        ALTER TABLE "LiteLLM_ManagedObjectTable" RENAME TO saved_objects;
        CREATE FUNCTION failed_lookup() RETURNS SETOF saved_objects LANGUAGE plpgsql AS $$
        BEGIN
            RAISE EXCEPTION USING ERRCODE = '{code}', MESSAGE = '{diagnostic}';
        END; $$;
        CREATE VIEW "LiteLLM_ManagedObjectTable" AS SELECT * FROM failed_lookup();
        "#
    );
    pair.seed(&fault).await;
    let (status, body) = lookup_response(pair.stores.clone(), identity).await;
    pair.close().await;
    assert_eq!(status, expected, "{body}");
    if expected == StatusCode::SERVICE_UNAVAILABLE {
        assert_outage(status, &body);
    } else {
        assert_eq!(body["error"]["message"], "Internal server error");
        assert_eq!(body["error"]["type"], "internal_server_error");
    }
}

#[tokio::test]
async fn missing_ownership_table() {
    let pair = ReplicaPair::open().await;
    pair.seed(r#"ALTER TABLE "LiteLLM_ManagedObjectTable" RENAME TO missing_objects"#)
        .await;
    let state = state_over(&master_key_config(), Some(pair.stores.clone()));
    let app = ContainerFileRoutes::routes(&state);
    let call = request(Method::POST, FILES, FILE_PART);
    let (status, body) = answer_of(app.oneshot(call).await.unwrap()).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["error"]["message"], "Internal server error");
    drop(state);
    pair.close().await;
}

#[tokio::test]
async fn cache_failure() {
    let ownership = ContainerOwnership::new(FakeObjects::default(), Arc::new(|| f64::NAN)).unwrap();
    let routes = ContainerFileRoutes {
        catalog: container_endpoints().unwrap(),
        requests: ContainerFileRequests {
            access: Arc::new(OwnershipAccess { ownership }),
            processing: Arc::new(FakeProcessing::default()),
        },
    };
    let call = request(Method::GET, CONTENT, "");
    let (status, body) = answer_of(file_router(routes).unwrap().oneshot(call).await.unwrap()).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["error"]["type"], "internal_server_error");
}

#[rstest]
#[case::missing(format!("{PURPOSE}--parts--\r\n"), "Missing required 'file' field")]
#[case::missing_reserved(format!("{}--parts--\r\n", PURPOSE.replace("purpose", "api_base")), "Missing required 'file' field")]
#[case::mixed_list(
    format!("{}{}--parts--\r\n",
        FILE_PART.trim_end_matches("--parts--\r\n").replace("name=\"file\"", "name=\"file[]\""),
        PURPOSE.replace("purpose", "file[]")),
    "the upload list of form field file holds a value without a read method at position 1"
)]
#[case::malformed("data".to_owned(), "There was an error parsing the body")]
#[case::scalar_append(format!("{PURPOSE}{}",FILE_PART.replace("name=\"file\"", "name=\"purpose[]\"")), "the form field purpose already holds a scalar, so a purpose[] entry cannot append to it")]
#[case::destination(format!("{}{FILE_PART}", PURPOSE.replace("purpose", "api_base")), "api_base is reserved for server configuration")]
#[case::array_destination(format!("{}{FILE_PART}", PURPOSE.replace("purpose", "base_url[]")), "base_url is reserved for server configuration")]
#[case::mock(format!("{}{FILE_PART}", PURPOSE.replace("purpose", "mock_response")), "mock_response is reserved for server configuration")]
#[case::headers(format!("{}{FILE_PART}", PURPOSE.replace("purpose", "extra_headers")), "extra_headers is reserved for server configuration")]
#[tokio::test]
async fn form_before_access(#[case] input: String, #[case] detail: &str) {
    let mut fixture = Fixture::new(FakeProcessing::default());
    Arc::get_mut(&mut fixture.access).unwrap().deny = true;
    let (status, body) = answer_of(fixture.send(request(Method::POST, FILES, &input)).await).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"], detail);
    assert!(body.get("error").is_none());
    assert!(fixture.access.events().is_empty());
    assert!(fixture.processing.failures().is_empty());
}

#[rstest]
#[case::json(Method::DELETE, ITEM, true)]
#[case::content(Method::GET, CONTENT, true)]
#[case::upload(Method::POST, FILES, true)]
#[case::disabled(Method::GET, ITEM, false)]
#[tokio::test]
async fn mapped_once(#[case] method: Method, #[case] path: &str, #[case] include: bool) {
    let fixture = Fixture::new(FakeProcessing::failing(proxy_failure()));
    let mapped = ProxyException::new(ProxyExceptionInit {
        message: "provider refused".to_owned(),
        error_type: "bad_request_error".to_owned(),
        code: ExceptionCode::Status(400),
        param: Some("file".to_owned()),
        headers: BTreeMap::from([("x-litellm-call-id".to_owned(), "failed".to_owned())]),
        openai_code: None,
        provider_specific_fields: BTreeMap::from([("reason".to_owned(), JsonValue::from("quota"))]),
    });
    *fixture.processing.mapped.lock().unwrap() = Some(mapped);
    let mut config = master_key_config();
    config
        .sections
        .error_body_call_id
        .include_call_id_in_error_body = include;
    let mut call = request(method, path, FILE_PART);
    call.extensions_mut().insert(state_for(&config));
    let response = fixture.send(call).await;
    assert_eq!(response.headers()["x-litellm-call-id"], "failed");
    let (status, body) = answer_of(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["type"], "bad_request_error");
    assert_eq!(body["error"]["message"], "provider refused");
    assert_eq!(body["error"]["param"], "file");
    assert_eq!(body["error"]["code"], "400");
    assert_eq!(body["error"]["provider_specific_fields"]["reason"], "quota");
    let expected = include.then(|| JsonValue::from("failed"));
    assert_eq!(body["error"].get("litellm_call_id"), expected.as_ref());
    assert_eq!(
        fixture.processing.failures(),
        [RequestFailure::Process(proxy_failure())]
    );
}

#[tokio::test]
async fn mounted_exception_headers() {
    let mut config = master_key_config();
    config
        .sections
        .error_body_call_id
        .include_call_id_in_error_body = true;
    let state = state_for(&config);
    let app = router(state, Router::new(), Router::new());
    let form = format!("{}{FILE_PART}", PURPOSE.replace("purpose", "extra_body"));
    let call = Request::post(FILES)
        .header("authorization", "Bearer sk-master")
        .header("content-type", "multipart/form-data; boundary=parts")
        .header("x-litellm-call-id", "failed-upload")
        .body(Body::from(form))
        .unwrap();
    let response = app.oneshot(call).await.unwrap();
    assert_eq!(response.headers()["x-litellm-call-id"], "failed-upload");
    let (status, body) = answer_of(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"]["litellm_call_id"], "failed-upload");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("extra_body")
    );
}
