#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_destination::model::ModelDefaults;
use tokio::net::TcpListener;

use super::harness::{
    Answer, CANCEL_BODY, DELETE_BODY, DELETE_REJECTED, FakeProcessor, FakeReply, GET_BODY,
    ITEMS_BODY, MODEL_BODY, OVERRIDE_BODY, PROVIDER_BUSY, RecordedCall, RecordedProviderCall,
    RecordingPreCall, config, error_member, exchange, live_rig, managed_response_id,
    no_cache_store, operation_for, provider_request, query_params, read_state, router_for, send,
    text_at, timed_provider_exchange,
};
use crate::api::responses_read_routes::processor::ResponsesProcessor;
use crate::auth::auth_identity::AuthContext;
use crate::auth::auth_key_lookup::tests::master_caller;
use crate::routes::tests::state_for;
use crate::routing::simple_shuffle::pick_deployment;
use crate::state::ServerState;

async fn fake_exchange(
    server: &Arc<ServerState>,
    request: Request<Body>,
    reply: FakeReply,
) -> (Answer, Vec<RecordedCall>, Vec<RecordedProviderCall>) {
    let fake = FakeProcessor::new(reply);
    let processor: Arc<dyn ResponsesProcessor> = fake.clone();
    let (state, recorder) = read_state(
        server,
        ModelDefaults::default(),
        processor,
        no_cache_store(),
    );
    let router = router_for(state);
    let answer = send(&router, request).await;
    (answer, recorder.calls(), fake.calls())
}

struct Alias {
    method: Method,
    suffix: &'static str,
    reply: FakeReply,
    route: &'static str,
    id: &'static str,
}

const ALIASES: [Alias; 4] = [
    Alias {
        method: Method::GET,
        suffix: "",
        reply: FakeReply::Get,
        route: "aget_responses",
        id: "resp_get",
    },
    Alias {
        method: Method::DELETE,
        suffix: "",
        reply: FakeReply::Delete,
        route: "adelete_responses",
        id: "resp_delete",
    },
    Alias {
        method: Method::POST,
        suffix: "/cancel",
        reply: FakeReply::Cancel,
        route: "acancel_responses",
        id: "resp_cancel",
    },
    Alias {
        method: Method::GET,
        suffix: "/input_items",
        reply: FakeReply::Items,
        route: "alist_input_items",
        id: "resp_items",
    },
];

fn assert_reply_body(answer: &Answer, reply: FakeReply) {
    let body = answer.json();
    match reply {
        FakeReply::Get => {
            assert_eq!(body.get("id").and_then(JsonValue::as_str), Some("resp_ok"));
        }
        FakeReply::Delete => {
            assert_eq!(
                body.get("id").and_then(JsonValue::as_str),
                Some("resp_deleted")
            );
            assert_eq!(body.get("deleted").and_then(JsonValue::as_bool), Some(true));
        }
        FakeReply::Cancel => {
            assert_eq!(
                body.get("id").and_then(JsonValue::as_str),
                Some("resp_cancelled")
            );
        }
        FakeReply::Items => {
            assert_eq!(body.get("object").and_then(JsonValue::as_str), Some("list"));
        }
    }
}

async fn check_alias(server: &Arc<ServerState>, version: &str, prefix: &str, alias: &Alias) {
    let path = format!("{prefix}/responses/{}{}", alias.id, alias.suffix);
    let fake = FakeProcessor::new(alias.reply);
    let processor: Arc<dyn ResponsesProcessor> = fake.clone();
    let (state, recorder) = read_state(
        server,
        ModelDefaults::default(),
        processor,
        no_cache_store(),
    );
    let router = router_for(state);
    let caller = master_caller();
    let request = provider_request(
        alias.method.clone(),
        &path,
        MODEL_BODY,
        &caller,
        "alias-call",
    );
    let answer = send(&router, request).await;
    assert_eq!(answer.status, StatusCode::OK, "{path}");
    assert_eq!(
        answer.header("x-litellm-call-id").as_deref(),
        Some("alias-call")
    );
    assert_reply_body(&answer, alias.reply);
    check_alias_calls(&recorder, &fake, version, alias, &path);
}

fn check_alias_calls(
    recorder: &Arc<RecordingPreCall>,
    fake: &Arc<FakeProcessor>,
    version: &str,
    alias: &Alias,
    path: &str,
) {
    let pre_calls = recorder.calls();
    assert_eq!(pre_calls.len(), 1, "{path}");
    assert_eq!(<&str>::from(pre_calls[0].route_type), alias.route);
    assert_eq!(pre_calls[0].model, None);
    assert_eq!(pre_calls[0].version.as_deref(), Some(version));
    let provider_calls = fake.calls();
    assert_eq!(provider_calls.len(), 1);
    assert_eq!(provider_calls[0].operation, operation_for(alias.reply));
    assert_eq!(
        text_at(&provider_calls[0].data, "response_id").as_deref(),
        Some(alias.id)
    );
    assert_eq!(
        text_at(&provider_calls[0].data, "model").as_deref(),
        Some("mock-model")
    );
}

pub(super) async fn route_aliases() {
    let server = state_for(&config(""));
    let version = env!("CARGO_PKG_VERSION");
    for prefix in ["", "/v1", "/openai/v1"] {
        for alias in &ALIASES {
            check_alias(&server, version, prefix, alias).await;
        }
    }
}

fn assert_override(
    answer: &Answer,
    pre_calls: &[RecordedCall],
    provider_calls: &[RecordedProviderCall],
) {
    assert_eq!(answer.status, StatusCode::OK);
    let data = &provider_calls[0].data;
    assert_eq!(text_at(data, "response_id").as_deref(), Some("resp_path"));
    assert_eq!(text_at(data, "model").as_deref(), Some("mock-model"));
    assert_eq!(
        text_at(&pre_calls[0].data, "response_id").as_deref(),
        Some("resp_path")
    );
}

async fn check_override(server: &Arc<ServerState>, method: Method, path: &str, reply: FakeReply) {
    let request = provider_request(method, path, OVERRIDE_BODY, &master_caller(), "body-call");
    let (answer, pre_calls, provider_calls) = fake_exchange(server, request, reply).await;
    assert_override(&answer, &pre_calls, &provider_calls);
}

pub(super) async fn provider_body_precedence() {
    let server = state_for(&config(""));
    check_override(
        &server,
        Method::GET,
        "/v1/responses/resp_path",
        FakeReply::Get,
    )
    .await;
    check_override(
        &server,
        Method::DELETE,
        "/v1/responses/resp_path",
        FakeReply::Delete,
    )
    .await;
    check_override(
        &server,
        Method::POST,
        "/v1/responses/resp_path/cancel",
        FakeReply::Cancel,
    )
    .await;
    check_override(
        &server,
        Method::GET,
        "/v1/responses/resp_path/input_items",
        FakeReply::Items,
    )
    .await;
}

fn default_items_params() -> BTreeMap<String, String> {
    BTreeMap::from([
        (String::from("limit"), String::from("20")),
        (String::from("order"), String::from("desc")),
    ])
}

async fn items_defaults(
    listener: &TcpListener,
    router: &Router,
    recorder: &Arc<RecordingPreCall>,
    caller: &AuthContext,
) {
    let path = "/v1/responses/resp_items/input_items?limit=1&after=item_query&before=before_query&order=asc&include=message.input_image.image_url&api-version=2024-10-21";
    let request = provider_request(Method::GET, path, "{}", caller, "items-call");
    let (answer, call) = exchange(router, request, listener, 200, ITEMS_BODY).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(call.method, "GET");
    let (path, params) = query_params(&call.target);
    assert_eq!(path, "/v1/responses/resp_items/input_items");
    assert_eq!(params, default_items_params());
    let pre_calls = recorder.calls();
    let data = &pre_calls.last().expect("the pre-call ran").data;
    assert_eq!(text_at(data, "response_id").as_deref(), Some("resp_items"));
    assert_eq!(text_at(data, "api_version").as_deref(), Some("2024-10-21"));
    assert!(data.get("after").is_none());
    assert!(data.get("before").is_none());
    assert!(data.get("include").is_none());
    assert!(data.get("limit").is_none());
    assert!(data.get("order").is_none());
}

fn items_body_params() -> BTreeMap<String, String> {
    BTreeMap::from([
        (String::from("after"), String::from("item_body")),
        (String::from("before"), String::from("before_body")),
        (
            String::from("include"),
            String::from("message.input_image.image_url"),
        ),
        (String::from("limit"), String::from("2")),
        (String::from("order"), String::from("asc")),
    ])
}

#[derive(Clone, Copy)]
enum ItemBodyCase {
    Values,
    Nulls,
}

async fn assert_items_body_case(
    listener: &TcpListener,
    router: &Router,
    recorder: &Arc<RecordingPreCall>,
    caller: &AuthContext,
    body: &str,
    expected_params: BTreeMap<String, String>,
    case: ItemBodyCase,
) {
    let request = provider_request(
        Method::GET,
        "/v1/responses/resp_items_body/input_items",
        body,
        caller,
        "items-call",
    );
    let (answer, call) = exchange(router, request, listener, 200, ITEMS_BODY).await;
    assert_eq!(answer.status, StatusCode::OK);
    let (path, params) = query_params(&call.target);
    assert_eq!(path, "/v1/responses/resp_items_body/input_items");
    assert_eq!(params, expected_params);
    let pre_calls = recorder.calls();
    let data = &pre_calls.last().expect("the pre-call ran").data;
    match case {
        ItemBodyCase::Values => {
            assert_eq!(text_at(data, "after").as_deref(), Some("item_body"));
            assert_eq!(text_at(data, "before").as_deref(), Some("before_body"));
            assert_eq!(data.get("limit").and_then(JsonValue::as_i64), Some(2));
            assert_eq!(
                data.get("include")
                    .and_then(JsonValue::as_array)
                    .map(Vec::len),
                Some(1)
            );
        }
        ItemBodyCase::Nulls => {
            assert_eq!(data.get("after"), Some(&JsonValue::Null));
            assert_eq!(data.get("before"), Some(&JsonValue::Null));
            assert_eq!(data.get("limit"), Some(&JsonValue::Null));
            assert_eq!(data.get("order"), Some(&JsonValue::Null));
            assert_eq!(
                data.get("include")
                    .and_then(JsonValue::as_array)
                    .map(Vec::len),
                Some(0)
            );
        }
    }
}

async fn items_polling_id_stays_provider(
    listener: &TcpListener,
    router: &Router,
    recorder: &Arc<RecordingPreCall>,
    caller: &AuthContext,
) {
    let request = provider_request(
        Method::GET,
        "/v1/responses/litellm_poll_x/input_items",
        "{}",
        caller,
        "items-call",
    );
    let (answer, call) = exchange(router, request, listener, 200, ITEMS_BODY).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert!(answer.json().get("detail").is_none());
    let (path, params) = query_params(&call.target);
    assert_eq!(path, "/v1/responses/litellm_poll_x/input_items");
    assert_eq!(params, default_items_params());
    let pre_calls = recorder.calls();
    let call = pre_calls.last().expect("the pre-call ran");
    assert_eq!(<&str>::from(call.route_type), "alist_input_items");
    assert_eq!(
        text_at(&call.data, "response_id").as_deref(),
        Some("litellm_poll_x")
    );
}

pub(super) async fn input_items_query_and_body() {
    let (listener, _server, router, recorder) = live_rig().await;
    let caller = master_caller();
    items_defaults(&listener, &router, &recorder, &caller).await;
    assert_items_body_case(
        &listener,
        &router,
        &recorder,
        &caller,
        r#"{"model":"mock-model","after":"item_body","before":"before_body","include":["message.input_image.image_url"],"limit":2,"order":"asc"}"#,
        items_body_params(),
        ItemBodyCase::Values,
    )
    .await;
    assert_items_body_case(
        &listener,
        &router,
        &recorder,
        &caller,
        r#"{"model":"mock-model","after":null,"before":null,"include":[],"limit":null,"order":null}"#,
        BTreeMap::new(),
        ItemBodyCase::Nulls,
    )
    .await;
    items_polling_id_stays_provider(&listener, &router, &recorder, &caller).await;
}

#[derive(Clone, Copy)]
enum SuccessRoute {
    Get,
    Delete,
    Cancel,
    Items,
}

async fn assert_success_case(
    listener: &TcpListener,
    router: &Router,
    server: &Arc<ServerState>,
    caller: &AuthContext,
    managed: &str,
    route: SuccessRoute,
) {
    let (method, suffix, reply, upstream, request_body) = match route {
        SuccessRoute::Get => (Method::GET, "", GET_BODY, "/v1/responses/resp_ok", ""),
        SuccessRoute::Delete => (
            Method::DELETE,
            "",
            DELETE_BODY,
            "/v1/responses/resp_del",
            "",
        ),
        SuccessRoute::Cancel => (
            Method::POST,
            "/cancel",
            CANCEL_BODY,
            "/v1/responses/resp_cancel/cancel",
            "{}",
        ),
        SuccessRoute::Items => (
            Method::GET,
            "/input_items",
            ITEMS_BODY,
            "/v1/responses/resp_items/input_items",
            "",
        ),
    };
    let path = format!("/v1/responses/{managed}{suffix}");
    let request = provider_request(method.clone(), &path, MODEL_BODY, caller, "live-call");
    let (answer, call) = exchange(router, request, listener, 200, reply).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(
        answer.header("x-litellm-call-id").as_deref(),
        Some("live-call")
    );
    assert_eq!(call.method, method.as_str());
    assert_eq!(query_params(&call.target).0, upstream);
    assert_eq!(call.body, request_body);
    match route {
        SuccessRoute::Get => {
            assert_eq!(
                answer.json().get("status").and_then(JsonValue::as_str),
                Some("completed")
            );
            let deployment =
                pick_deployment(server.executor.as_ref(), "mock-model").expect("deployment");
            assert_eq!(
                answer.header("x-litellm-model-id").as_deref(),
                Some(deployment.model_id.as_str())
            );
            assert_eq!(
                answer.header("x-litellm-model-api-base").as_deref(),
                Some(deployment.api_base.as_str())
            );
            assert_eq!(
                answer.header("x-litellm-version").as_deref(),
                Some(env!("CARGO_PKG_VERSION"))
            );
        }
        SuccessRoute::Delete => assert_eq!(
            answer.json().get("deleted").and_then(JsonValue::as_bool),
            Some(true)
        ),
        SuccessRoute::Cancel => assert_eq!(
            answer.json().get("status").and_then(JsonValue::as_str),
            Some("cancelled")
        ),
        SuccessRoute::Items => assert_eq!(
            answer.json().get("object").and_then(JsonValue::as_str),
            Some("list")
        ),
    }
}

async fn assert_provider_error(
    listener: &TcpListener,
    router: &Router,
    caller: &AuthContext,
    managed: &str,
    method: Method,
    upstream_status: u16,
    reply: &str,
    error_type: JsonValue,
    error_code: JsonValue,
) {
    let path = format!("/v1/responses/{managed}");
    let request = provider_request(method.clone(), &path, MODEL_BODY, caller, "live-call");
    let (answer, call) = exchange(router, request, listener, upstream_status, reply).await;
    assert_eq!(answer.status.as_u16(), upstream_status);
    assert_eq!(error_member(&answer.json(), "type"), error_type);
    assert_eq!(error_member(&answer.json(), "param"), JsonValue::Null);
    assert_eq!(error_member(&answer.json(), "code"), error_code);
    assert_eq!(
        answer.header("x-litellm-call-id").as_deref(),
        Some("live-call")
    );
    assert_eq!(call.method, method.as_str());
}

pub(super) async fn provider_flow_headers_and_errors() {
    let (listener, server, router, recorder) = live_rig().await;
    let caller = master_caller();
    let principal = &caller.principal;
    let get_id = managed_response_id(&server, principal, "resp_ok");
    let delete_id = managed_response_id(&server, principal, "resp_del");
    let cancel_id = managed_response_id(&server, principal, "resp_cancel");
    let items_id = managed_response_id(&server, principal, "resp_items");
    let rate_id = managed_response_id(&server, principal, "resp_rate");
    let bad_id = managed_response_id(&server, principal, "resp_bad");
    assert_success_case(
        &listener,
        &router,
        &server,
        &caller,
        &get_id,
        SuccessRoute::Get,
    )
    .await;
    assert_success_case(
        &listener,
        &router,
        &server,
        &caller,
        &delete_id,
        SuccessRoute::Delete,
    )
    .await;
    assert_success_case(
        &listener,
        &router,
        &server,
        &caller,
        &cancel_id,
        SuccessRoute::Cancel,
    )
    .await;
    assert_success_case(
        &listener,
        &router,
        &server,
        &caller,
        &items_id,
        SuccessRoute::Items,
    )
    .await;
    assert_provider_error(
        &listener,
        &router,
        &caller,
        &rate_id,
        Method::GET,
        429,
        PROVIDER_BUSY,
        JsonValue::String(String::from("throttling_error")),
        JsonValue::String(String::from("429")),
    )
    .await;
    assert_provider_error(
        &listener,
        &router,
        &caller,
        &bad_id,
        Method::DELETE,
        400,
        DELETE_REJECTED,
        JsonValue::Null,
        JsonValue::Null,
    )
    .await;
    let route_names: Vec<&str> = recorder
        .calls()
        .iter()
        .map(|call| <&str>::from(call.route_type))
        .collect();
    assert_eq!(
        route_names,
        [
            "aget_responses",
            "adelete_responses",
            "acancel_responses",
            "alist_input_items",
            "aget_responses",
            "adelete_responses"
        ]
    );
}

pub(super) async fn provider_options_reach_all_operations() {
    let (listener, server, router, _recorder) = live_rig().await;
    let listener = Arc::new(listener);
    let caller = master_caller();
    let operations = [
        (Method::GET, "", "resp_get"),
        (Method::DELETE, "", "resp_delete"),
        (Method::POST, "/cancel", "resp_cancel"),
        (Method::GET, "/input_items", "resp_items"),
    ];
    for (method, suffix, response) in operations {
        let managed = managed_response_id(&server, &caller.principal, response);
        let path = format!("/v1/responses/{managed}{suffix}");
        let request = provider_request(
            method,
            &path,
            r#"{"model":"mock-model","extra_headers":{"x-caller-option":"forwarded"},"timeout":0.03}"#,
            &caller,
            "options-call",
        );
        let (answer, call, elapsed) = timed_provider_exchange(
            &router,
            request,
            Arc::clone(&listener),
            Duration::from_millis(200),
        )
        .await;
        assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            elapsed < Duration::from_millis(150),
            "timeout was not applied: {elapsed:?}"
        );
        assert_eq!(
            call.headers.get("x-caller-option").map(String::as_str),
            Some("forwarded")
        );
    }
}
