use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::assistant_keepalive;
use betterlite_config::sections::assistant_keepalive::PingSetting;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_body::{
    ErrorFacts, JsonObject, ParsedBody, RequestBodyError, RequestBodyInput,
};
use betterlite_core::api::request_form::values::{PartValue, UploadFile};
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_server_passthrough::passthrough_azure_milvus::{
    AzureRelayCall, AzureRouterPort as _, BodyError, RequestBodyPort as _,
};
use betterlite_server_passthrough::passthrough_openai_routes::ports::{
    PassThroughRoutePort as _, RouteCall, RouteParams,
};
use indexmap::IndexMap;
use rstest::rstest;
use serde_json::json;
use tokio::task::spawn_blocking;

use super::{MASTER_KEY, answered, loaded};
use crate::app::pass_through::routes::deps::PassThroughState;
use crate::app::pass_through::routes::vertex_azure::azure_deps::{HandlerRoute, StoredBody};
use crate::app::pass_through::routes::vertex_azure::azure_router::AzureRouter;
use crate::app::pass_through::routes::vertex_azure::rewrite::Authorized;
use crate::app::pass_through::routes::vertex_azure::vertex_deps::endpoint_headers;
use crate::passthrough_route_factory::{EndpointCall, PassThroughRouteParams};
use crate::passthrough_route_helpers::routes::PassThroughRoutes;
use crate::routes::tests::{router, state_for};
use crate::state::ServerState;

const ANSWER: &str = r#"{"id":"chatcmpl-b8608","object":"chat.completion","choices":[]}"#;

pub(super) fn key() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap()
}

fn object(value: JsonValue) -> JsonObject {
    serde_json::from_value(value).unwrap()
}

// The auth stage can buffer a body even when the transport body is empty.
fn body_request(method: &str, content_type: &str, body: &str, auth_read: Option<&str>) -> Request {
    let path = "/milvus/v2/vectordb/entities/search";
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(CONTENT_TYPE, content_type)
        .header(CONTENT_LENGTH, body.len());
    if let Some(read) = auth_read {
        request = request.extension(RequestBodyInput {
            method: method.to_owned(),
            route_path: path.to_owned(),
            headers: BTreeMap::from([("content-type".to_owned(), content_type.to_owned())]),
            query_params: BTreeMap::new(),
            body: read.as_bytes().to_vec(),
            client_requested_model: None,
            cached_body: None,
            form_fields: None,
        });
    }
    request.body(Body::from(body.to_owned())).unwrap()
}

fn stored() -> StoredBody {
    StoredBody {
        settings: RequestBodySettings::default(),
    }
}

fn failure(error: &RequestBodyError) -> BodyError {
    BodyError {
        message: error.to_string(),
        facts: Some(error.facts()),
    }
}

#[test]
fn endpoint_headers_keep_only_the_caller_key_mapping() {
    let config = loaded(
        "general_settings:\n  pass_through_endpoints:\n    - path: /first\n      target: http://127.0.0.1:9/first\n      headers:\n        litellm_user_api_key: x-first-key\n        authorization: Bearer sk-operator-secret\n        x-api-key: operator-api-key\n    - path: /second\n      target: http://127.0.0.1:9/second\n      headers:\n        authorization: Bearer sk-second-secret\n    - path: /third\n      target: http://127.0.0.1:9/third\n",
    );
    let expected = IndexMap::from([(
        "litellm_user_api_key".to_owned(),
        Json::Text("x-first-key".to_owned()),
    )]);
    assert_eq!(
        endpoint_headers(&config.sections.auth_headers),
        vec![expected]
    );
}

#[derive(Default)]
struct Refusing {
    seen: Mutex<Vec<(String, String, Option<bool>, Option<String>)>>,
}

#[async_trait]
impl PassThroughRoutes for Refusing {
    async fn call_route(
        &self,
        params: PassThroughRouteParams,
        _call: EndpointCall<'_>,
    ) -> Result<Response, Box<ProxyException>> {
        self.seen.lock().unwrap().push((
            params.endpoint,
            params.target,
            params.is_streaming_request,
            params.custom_llm_provider,
        ));
        Err(Box::new(ProxyException::new(ProxyExceptionInit {
            message: "slow down".to_owned(),
            error_type: "rate_limit_error".to_owned(),
            param: None,
            code: ExceptionCode::Status(429),
            headers: BTreeMap::new(),
            openai_code: None,
            provider_specific_fields: BTreeMap::new(),
        })))
    }
}

#[rstest]
#[case::ordinary(false)]
#[case::failed_rewrite(true)]
#[tokio::test]
async fn handler_route_calls_the_factory_and_answers_what_it_raises(#[case] failed: bool) {
    let routes = Arc::new(Refusing::default());
    let handler = HandlerRoute {
        routes: Arc::<Refusing>::clone(&routes),
    };
    let params = RouteParams {
        endpoint: "openai/v1/chat".to_owned(),
        target: "https://oracle.example/openai/v1/chat".to_owned(),
        custom_headers: HeaderMap::new(),
        is_streaming_request: true,
        custom_llm_provider: Some("azure".to_owned()),
    };
    let mut request = body_request("POST", "multipart/form-data; boundary=example", "", None);
    if failed {
        let empty = stored().request_body(&mut request).await.unwrap();
        stored().set_parsed_body(&mut request, &empty);
    }
    let call = RouteCall {
        request: &mut request,
        response: Response::new(Body::empty()),
        key: &key(),
    };
    let response = handler.call_route(params, call).await;
    if failed {
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(routes.seen.lock().unwrap().is_empty());
        return;
    }
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let seen = routes.seen.lock().unwrap().clone();
    let expected = (
        "openai/v1/chat".to_owned(),
        "https://oracle.example/openai/v1/chat".to_owned(),
        Some(true),
        Some("azure".to_owned()),
    );
    assert_eq!(seen, vec![expected]);
}

#[rstest]
#[case::empty("", Ok(JsonObject::new()))]
#[case::object(r#"{"collectionName": "a"}"#, Ok(object(json!({"collectionName": "a"}))))]
#[case::list("[1]", Err(failure(&RequestBodyError::NotAnObject)))]
#[case::invalid("{bad", Err(failure(&RequestBodyError::InvalidJson)))]
#[tokio::test]
async fn stored_body_reads_a_body_the_auth_stage_left_unbuffered(
    #[case] body: &str,
    #[case] expected: Result<JsonObject, BodyError>,
) {
    let mut request = body_request("POST", "application/json", body, None);
    assert_eq!(stored().request_body(&mut request).await, expected);
    let left = to_bytes(request.into_body(), usize::MAX).await.unwrap();
    assert_eq!(left, body.as_bytes());
}

#[tokio::test]
async fn stored_body_reads_the_body_the_auth_stage_buffered() {
    let mut request = body_request(
        "POST",
        "application/json",
        "",
        Some(r#"{"model": "oracle-group"}"#),
    );
    let read = stored().request_body(&mut request).await;
    assert_eq!(read, Ok(object(json!({"model": "oracle-group"}))));
}

fn unsupported(content_type: &str) -> BodyError {
    BodyError {
        message: format!("Unsupported content type: {content_type}"),
        facts: Some(ErrorFacts {
            status: 415,
            error_type: "invalid_request_error",
            param: "request_body",
            code: "415",
        }),
    }
}

// get_request_body: only a POST is read, a form POST decodes as a form, and any other media type is refused
#[rstest]
#[case::put_json(
    "PUT",
    "application/json",
    r#"{"collectionName": "a"}"#,
    Ok(JsonObject::new())
)]
#[case::get_json(
    "GET",
    "application/json",
    r#"{"collectionName": "a"}"#,
    Ok(JsonObject::new())
)]
#[case::form(
    "POST",
    "application/x-www-form-urlencoded",
    "collectionName=a",
    Ok(object(json!({"collectionName": "a"})))
)]
#[case::invalid_list(
    "POST",
    "application/x-www-form-urlencoded",
    "tag=one&tag[]=two",
    Err(failure(&RequestBodyError::UndecodedForm))
)]
#[case::multipart(
    "POST",
    "multipart/form-data; boundary=example",
    "--example\r\nContent-Disposition: form-data; name=\"collectionName\"\r\n\r\na\r\n--example--\r\n",
    Ok(object(json!({"collectionName": "a"})))
)]
#[case::binary_collection(
    "POST",
    "multipart/form-data; boundary=example",
    "--example\r\nContent-Disposition: form-data; name=\"collectionName\"; filename=\"file.bin\"\r\n\r\na\r\n--example--\r\n",
    Err(failure(&RequestBodyError::UndecodedForm))
)]
#[case::text("POST", "text/plain", "collectionName", Err(unsupported("text/plain")))]
#[case::binary(
    "POST",
    "application/protobuf",
    "{}",
    Err(unsupported("application/protobuf"))
)]
#[case::untyped("POST", "", "{}", Err(unsupported("")))]
#[tokio::test]
async fn stored_body_reads_only_what_get_request_body_reads(
    #[case] method: &str,
    #[case] content_type: &str,
    #[case] body: &str,
    #[case] expected: Result<JsonObject, BodyError>,
) {
    let mut request = body_request(method, content_type, body, None);
    assert_eq!(stored().request_body(&mut request).await, expected);
}

#[rstest]
#[case::buffered(true)]
#[case::unbuffered(false)]
#[tokio::test]
async fn form_lists_survive_the_auth_cache(#[case] buffered: bool) {
    let media = "application/x-www-form-urlencoded";
    let fields = "tag[]=one&tag[]=two&metadata=%7B%7D&collectionName=a&collectionName=b";
    let mut request = body_request("POST", media, fields, buffered.then_some(fields));
    if let Some(input) = request.extensions_mut().get_mut::<RequestBodyInput>() {
        let cached = object(json!({"tag[]": "two", "metadata": {}, "collectionName": "b"}));
        input.cached_body = Some(ParsedBody::from_client_body(cached));
    }
    let expected = object(json!({"tag": ["one", "two"], "metadata": "{}", "collectionName": "b"}));
    assert_eq!(stored().request_body(&mut request).await.unwrap(), expected);
    let left = to_bytes(request.into_body(), 4096).await.unwrap();
    assert_eq!(left, fields.as_bytes());
}

#[tokio::test]
async fn azure_keeps_upload_bytes_out_of_the_stream_flag() {
    let media = "multipart/form-data; boundary=example";
    let body = "--example\r\nContent-Disposition: form-data; name=\"stream\"; filename=\"file.bin\"\r\n\r\ntrue\r\n--example--\r\n";
    let mut request = body_request("POST", media, body, None);
    *request.uri_mut() = "/azure/openai/deployments/oracle-group/audio/transcriptions"
        .parse()
        .unwrap();
    let read = stored().request_body(&mut request).await.unwrap();
    assert_eq!(read.get("stream"), Some(&JsonValue::Null));
    let original = to_bytes(request.into_body(), 4096).await.unwrap();
    assert_eq!(original, body.as_bytes());
}

#[rstest]
#[case::unbuffered(false)]
#[case::buffered(true)]
#[tokio::test]
async fn milvus_rewrites_only_the_collection_in_a_multipart_upload(#[case] buffered: bool) {
    let media = "multipart/form-data; boundary=example";
    let body = concat!(
        "--example\r\nContent-Disposition: form-data; name=\"collectionName\"\r\n\r\nlogical\r\n",
        "--example\r\nContent-Disposition: form-data; name=\"data\"; filename=\"file.bin\"\r\n",
        "Content-Type: application/octet-stream\r\n\r\nlogical\r\n--example--\r\n",
    );
    let mut request = body_request("POST", media, body, buffered.then_some(body));
    let mut parsed = stored().request_body(&mut request).await.unwrap();
    assert_eq!(parsed.get("data"), Some(&JsonValue::Null));
    parsed.insert("collectionName".to_owned(), json!("physical"));
    stored().set_parsed_body(&mut request, &parsed);
    assert_eq!(stored().request_body(&mut request).await.unwrap(), parsed);
    assert!(!request.headers().contains_key(CONTENT_LENGTH));
    if buffered {
        let input = request.extensions().get::<RequestBodyInput>().unwrap();
        assert_eq!(input.cached_body.as_ref().unwrap().visible(), parsed);
        assert!(input.body.is_empty());
    }
    let authorized = request.extensions_mut().remove::<Authorized>().unwrap();
    let parts = authorized.form.unwrap().items;
    assert_eq!(parts.len(), 2);
    let collection = parts.first().unwrap();
    assert_eq!(collection.name, "collectionName");
    assert_eq!(collection.value, PartValue::Text("physical".to_owned()));
    let file = parts.last().unwrap();
    assert_eq!(file.name, "data");
    let upload = UploadFile {
        filename: "file.bin".to_owned(),
        content_type: Some("application/octet-stream".to_owned()),
        content: b"logical".to_vec(),
        size: Some(7),
    };
    assert_eq!(file.value, PartValue::Upload(upload));
    assert!(to_bytes(request.into_body(), 0).await.unwrap().is_empty());
}

#[rstest]
#[case::buffered_json("application/json", true)]
#[case::unbuffered_json("application/json", false)]
#[case::buffered_form("application/x-www-form-urlencoded", true)]
#[case::unbuffered_form("application/x-www-form-urlencoded", false)]
#[tokio::test]
async fn stored_body_puts_the_rewritten_body_where_the_handler_reads_it(
    #[case] media: &str,
    #[case] auth_read: bool,
) {
    let original = if media == "application/json" {
        r#"{"collectionName": "oracle-index"}"#
    } else {
        "collectionName=oracle-index"
    };
    let mut request = body_request("POST", media, original, auth_read.then_some(original));
    let rewritten = object(json!({"collectionName": "provider-index"}));
    stored().set_parsed_body(&mut request, &rewritten);
    assert!(request.headers().get(CONTENT_LENGTH).is_none());
    assert_eq!(
        request.headers().get(CONTENT_TYPE).unwrap(),
        "application/json"
    );
    if auth_read {
        let input = request.extensions().get::<RequestBodyInput>().unwrap();
        assert_eq!(input.cached_body.as_ref().unwrap().visible(), rewritten);
        assert_eq!(
            input.headers.get("content-type").unwrap(),
            "application/json"
        );
    }
    assert_eq!(
        stored().request_body(&mut request).await.unwrap(),
        rewritten
    );
    let authorized = request.extensions_mut().remove::<Authorized>().unwrap();
    assert!(authorized.form.is_none());
    assert_eq!(authorized.parsed, rewritten);
}

fn routed_state(api_base: &str) -> Arc<ServerState> {
    let config = loaded(&format!(
        "general_settings:\n  master_key: {MASTER_KEY}\nmodel_list:\n  - model_name: oracle-group\n    litellm_params:\n      model: azure/oracle-azure-dep\n      api_base: {api_base}\n      api_key: oracle-b8608-deployment-key\n      api_version: \"2024-10-21\"\n"
    ));
    let state = state_for(&config);
    let construction = RouterConstruction::default();
    let swapped = state
        .shared
        .router
        .install_from_config(&state.config, false, construction)
        .unwrap();
    assert!(swapped);
    state
}

fn installed(api_base: &str) -> PassThroughState {
    PassThroughState::new(&routed_state(api_base)).unwrap()
}

fn adapter(ps: &PassThroughState) -> AzureRouter {
    AzureRouter {
        hop: Arc::clone(ps.pipeline.router_hop.as_ref().unwrap()),
        views: Arc::clone(&ps.pipeline.processor.processor.views.views),
        keepalive: assistant_keepalive::Settings::default(),
    }
}

#[rstest]
#[case::group("oracle-group", true)]
#[case::deployment("oracle-azure-dep", false)]
#[case::unknown("gpt-4o", false)]
fn azure_router_knows_only_its_model_groups(#[case] model: &str, #[case] known: bool) {
    let azure = adapter(&installed("http://127.0.0.1:9"));
    assert_eq!(azure.uses_router_model(model), known);
}

#[test]
fn azure_router_lists_the_models_a_group_serves() {
    let azure = adapter(&installed("http://127.0.0.1:9"));
    let served = azure.models_served_by_group("oracle-group");
    assert_eq!(served, vec!["oracle-azure-dep".to_owned()]);
}

#[rstest]
#[case::streaming(json!({"stream": true}), true)]
#[case::buffered(json!({"stream": false}), false)]
#[case::absent(json!({"messages": []}), false)]
fn azure_router_streams_only_on_a_true_stream_flag(
    #[case] body: JsonValue,
    #[case] streaming: bool,
) {
    let azure = adapter(&installed("http://127.0.0.1:9"));
    assert_eq!(azure.is_streaming(&object(body)), streaming);
}

#[tokio::test]
async fn azure_router_relays_through_the_router_hop() {
    let upstream = serve(
        reply("200 OK", &[("content-type", "application/json")], ANSWER),
        Duration::ZERO,
    )
    .unwrap();
    let azure = adapter(&installed(&format!("http://{}", upstream.address)));
    let body = r#"{"messages": [{"role": "user", "content": "Say hello."}]}"#;
    let request = Request::builder()
        .method("POST")
        .uri("/azure/openai/deployments/oracle-group/chat/completions?api-version=2024-10-21")
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    let call = AzureRelayCall {
        model: "oracle-group".to_owned(),
        endpoint: "openai/deployments/oracle-group/chat/completions".to_owned(),
        request,
        body: object(json!({"messages": [{"role": "user", "content": "Say hello."}]})),
        streaming: false,
        ping_interval_seconds: None,
        key: key(),
    };
    let response = azure.relay(call).await;
    assert_eq!(response.status(), StatusCode::OK);
    let relayed = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(relayed, ANSWER.as_bytes());
    let received = spawn_blocking(move || upstream.finish())
        .await
        .unwrap()
        .unwrap();
    assert!(
        received.line.contains("chat/completions"),
        "{}",
        received.line
    );
}

// _relay_late_response: once a ping opened the stream, a buffered upstream error arrives as one data frame and [DONE]
#[tokio::test]
async fn azure_router_frames_a_late_upstream_error_after_a_keepalive_ping() {
    let refusal = r#"{"error":{"message":"oracle deployment refused"}}"#;
    let upstream = serve(
        reply(
            "400 Bad Request",
            &[("content-type", "application/json")],
            refusal,
        ),
        Duration::from_millis(400),
    )
    .unwrap();
    let azure = adapter(&installed(&format!("http://{}", upstream.address)));
    let request = Request::builder()
        .method("POST")
        .uri("/azure/openai/deployments/oracle-group/chat/completions?api-version=2024-10-21")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"stream": true, "messages": []}"#))
        .unwrap();
    let call = AzureRelayCall {
        model: "oracle-group".to_owned(),
        endpoint: "openai/deployments/oracle-group/chat/completions".to_owned(),
        request,
        body: object(json!({"stream": true, "messages": []})),
        streaming: true,
        ping_interval_seconds: Some(PingSetting::Seconds(0.05_f64)),
        key: key(),
    };
    let response = azure.relay(call).await;
    assert_eq!(response.status(), StatusCode::OK);
    let relayed = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8(relayed.to_vec()).unwrap();
    assert!(text.starts_with(": ping\n\n"), "{text}");
    let frames = format!("data: {refusal}\n\ndata: [DONE]\n\n");
    assert!(text.ends_with(&frames), "{text}");
    spawn_blocking(move || upstream.finish())
        .await
        .unwrap()
        .unwrap();
}

// a router installed before the app is built gives the mounted /azure route its hop, so a group in the path relays
#[tokio::test]
async fn the_booted_azure_route_relays_a_router_model_in_its_path() {
    let upstream = serve(
        reply("200 OK", &[("content-type", "application/json")], ANSWER),
        Duration::ZERO,
    )
    .unwrap();
    let state = routed_state(&format!("http://{}", upstream.address));
    let app = router(state, Router::new(), Router::new());
    let request = Request::builder()
        .method("POST")
        .uri("/azure/openai/deployments/oracle-group/chat/completions?api-version=2024-10-21")
        .header("authorization", format!("Bearer {MASTER_KEY}"))
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"messages": [{"role": "user", "content": "Say hello."}]}"#,
        ))
        .unwrap();
    let (status, text) = answered(&app, request).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(text, ANSWER);
    let received = spawn_blocking(move || upstream.finish())
        .await
        .unwrap()
        .unwrap();
    assert!(
        received.line.contains("chat/completions"),
        "{}",
        received.line
    );
}
