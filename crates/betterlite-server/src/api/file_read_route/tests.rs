#![cfg(test)]

mod support;

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::file_provider_read::target::{FileListing, ReadAnswer};
use betterlite_core::api::file_read_route::{
    FileMetadata, ListedResponse, MANAGED_HOOK_MISSING_MESSAGE, PROVIDER_OR_TARGET_MESSAGE,
    ROUTER_NOT_INITIALIZED_MESSAGE, TARGET_NAMES_MESSAGE, built_page,
};
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_openai::files::error::StatusError;
use secrecy::ExposeSecret as _;

use self::support::{
    CheckerAccess, FILE, Grants, Hooks, OWNERSHIP_UNAVAILABLE, PAGE, PreCallFake, RAW_FILE, SECOND,
    Sdk, Setup, VERSION, assert_envelope, call, call_with, caller, catalog, context, credentials,
    encoded_file, file, file_reply, header, hidden, listing_reply, managed_id, null_at, number,
    page, text,
};
use super::ports::{FileReadFailure, FileReadState, FileReply, Operation, ReadCall};
use crate::pre_call::route_type::RouteType;

async fn recorded_retrieve(uri: &str, payload: &str, headers: &[(&str, &str)]) -> ReadCall {
    let sdk = Arc::new(Sdk::replying(Some(file_reply(file(FILE)))));
    let state = Setup::new(Arc::clone(&sdk)).state();
    let reply = call_with(&state, Some(&caller()), uri, payload, headers).await;
    assert_eq!(reply.status, StatusCode::OK, "{uri}: {:?}", reply.body);
    sdk.answers().first().cloned().expect("the SDK was called")
}

#[tokio::test]
async fn read_route_aliases() {
    verify_file_aliases().await;
    verify_list_aliases().await;
    verify_alias_authentication().await;
}

async fn verify_file_aliases() {
    let sdk = Arc::new(Sdk::replying(Some(file_reply(file(FILE)))));
    let state = Setup::new(Arc::clone(&sdk)).state();
    assert_file_alias(&state, "/files/f").await;
    assert_file_alias(&state, "/v1/files/f").await;
    assert_file_alias(&state, "/openai/v1/files/f").await;
    let nested = call(&state, Some(&caller()), "/files/folder/f").await;
    assert_eq!(nested.status, StatusCode::OK);
    assert_eq!(
        sdk.answers().last().map(|call| call.file_id.clone()),
        Some(String::from("folder/f"))
    );
    assert_eq!(sdk.answers().len(), 4);
}

async fn assert_file_alias(state: &Arc<FileReadState<support::Catalog, Grants>>, uri: &str) {
    let reply = call(state, Some(&caller()), uri).await;
    assert_eq!(reply.status, StatusCode::OK, "{uri}");
    assert_eq!(text(&reply.body, "/id"), "f");
    assert_eq!(text(&reply.body, "/object"), "file");
    assert_eq!(number(&reply.body, "/bytes"), 3);
    assert_eq!(number(&reply.body, "/created_at"), 1);
    assert_eq!(text(&reply.body, "/filename"), "a.txt");
    assert_eq!(text(&reply.body, "/purpose"), "assistants");
    null_at(&reply.body, "/status");
    null_at(&reply.body, "/expires_at");
    null_at(&reply.body, "/status_details");
}

async fn verify_list_aliases() {
    let listing = FileListing::Files(vec![file(FILE)]);
    let sdk = Arc::new(Sdk::replying(Some(listing_reply(listing))));
    let state = Setup::new(Arc::clone(&sdk)).state();
    for uri in ["/files", "/v1/files", "/openai/v1/files"] {
        let reply = call(&state, Some(&caller()), uri).await;
        assert_eq!(reply.status, StatusCode::OK, "{uri}");
        assert_text_fields(
            &reply.body,
            &[
                ("/object", "list"),
                ("/data/0/id", "f"),
                ("/first_id", "f"),
                ("/last_id", "f"),
            ],
        );
        assert_eq!(
            reply.body.pointer("/has_more").and_then(JsonValue::as_bool),
            Some(false)
        );
    }
    assert!(
        sdk.answers()
            .iter()
            .all(|call| call.operation == Operation::List)
    );
}

fn assert_text_fields(body: &JsonValue, fields: &[(&str, &str)]) {
    for (pointer, expected) in fields {
        assert_eq!(text(body, pointer), *expected, "field {pointer}");
    }
}

async fn verify_alias_authentication() {
    let sdk = Arc::new(Sdk::replying(Some(file_reply(file(FILE)))));
    let state = Setup::new(Arc::clone(&sdk)).state();
    let refused = call(&state, None, "/files/f").await;
    assert_envelope(
        &refused,
        StatusCode::UNAUTHORIZED,
        "authentication_error",
        None,
        "401",
    );
    assert!(sdk.answers().is_empty());
}

#[tokio::test]
async fn retrieve_model_and_provider_order() {
    verify_provider_precedence().await;
    verify_model_credentials().await;
    verify_encoded_file_routing().await;
    verify_unmanaged_team_credentials().await;
}

async fn verify_provider_precedence() {
    let path = recorded_retrieve(
        "/anthropic/v1/files/f?provider=azure&custom_llm_provider=hosted_vllm",
        r#"{"custom_llm_provider":"litellm_proxy"}"#,
        &[("custom-llm-provider", "manus")],
    )
    .await;
    assert_eq!(path.kwargs.custom_llm_provider.0, "anthropic");
    let from_header = recorded_retrieve(
        "/files/f?custom_llm_provider=hosted_vllm",
        r#"{"custom_llm_provider":"litellm_proxy"}"#,
        &[("custom-llm-provider", "manus")],
    )
    .await;
    assert_eq!(from_header.kwargs.custom_llm_provider.0, "manus");
    let from_provider_query = recorded_retrieve(
        "/files/f?provider=azure&custom_llm_provider=hosted_vllm",
        "",
        &[("custom-llm-provider", "manus")],
    )
    .await;
    assert_eq!(from_provider_query.kwargs.custom_llm_provider.0, "azure");
    let from_query = recorded_retrieve(
        "/files/f?provider=azure&custom_llm_provider=hosted_vllm",
        "",
        &[],
    )
    .await;
    assert_eq!(from_query.kwargs.custom_llm_provider.0, "azure");
    let from_custom_query =
        recorded_retrieve("/files/f?custom_llm_provider=hosted_vllm", "", &[]).await;
    assert_eq!(
        from_custom_query.kwargs.custom_llm_provider.0,
        "hosted_vllm"
    );
    let from_body = recorded_retrieve(
        "/files/f",
        r#"{"custom_llm_provider":"litellm_proxy"}"#,
        &[],
    )
    .await;
    assert_eq!(from_body.kwargs.custom_llm_provider.0, "litellm_proxy");
    let defaulted = recorded_retrieve("/files/f", "", &[]).await;
    assert_eq!(defaulted.kwargs.custom_llm_provider.0, "openai");
    assert_eq!(defaulted.file_id, "f");
}

async fn verify_model_credentials() {
    let grants = Arc::new(Grants::default());
    let sdk = Arc::new(Sdk::replying(Some(file_reply(file(FILE)))));
    let pre_call = Arc::new(PreCallFake::default());
    let state = Setup::new(Arc::clone(&sdk))
        .with_catalog(catalog(&[(
            "m",
            credentials("azure", "sk-m", "https://m.mock"),
        )]))
        .with_grants(Arc::clone(&grants))
        .with_pre_call(Arc::clone(&pre_call))
        .state();
    let reply = call(&state, Some(&caller()), "/files/f?model=m").await;
    assert_eq!(reply.status, StatusCode::OK);
    let routed = sdk.answers().first().cloned().expect("the SDK was called");
    assert_eq!(routed.file_id, "f");
    assert_eq!(routed.kwargs.custom_llm_provider.0, "azure");
    assert_eq!(routed.kwargs.api_base.as_deref(), Some("https://m.mock"));
    assert_eq!(
        routed
            .kwargs
            .api_key
            .as_ref()
            .map(|key| key.expose_secret().to_owned()),
        Some(String::from("sk-m"))
    );
    assert_eq!(grants.asked(), vec![String::from("m")]);
    assert_eq!(pre_call.calls()[0].route_type, RouteType::FileRetrieve);
    assert_eq!(pre_call.calls()[0].version.as_deref(), Some(VERSION));
    assert!(!pre_call.calls()[0].skip_guardrails);
}

async fn verify_encoded_file_routing() {
    let encoded = encoded_file("f", "m");
    let sdk = Arc::new(Sdk::replying(Some(file_reply(file(FILE)))));
    let state = Setup::new(Arc::clone(&sdk))
        .with_catalog(catalog(&[(
            "m",
            credentials("openai", "sk-routed", "https://routed.mock"),
        )]))
        .state();
    let reply = call(&state, Some(&caller()), &format!("/files/{encoded}")).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(text(&reply.body, "/id"), encoded);
    let called = sdk.answers().first().cloned().expect("the SDK was called");
    assert_eq!(called.file_id, "f");
    assert_eq!(
        called.kwargs.api_base.as_deref(),
        Some("https://routed.mock")
    );

    let empty = r#"{"id":"","object":"file","bytes":3,"created_at":1,"filename":"a.txt","purpose":"assistants"}"#;
    let empty_id_sdk = Arc::new(Sdk::replying(Some(file_reply(file(empty)))));
    let empty_id_state = Setup::new(Arc::clone(&empty_id_sdk))
        .with_catalog(catalog(&[(
            "m",
            credentials("openai", "sk-routed", "https://routed.mock"),
        )]))
        .state();
    let empty_id_reply = call(
        &empty_id_state,
        Some(&caller()),
        &format!("/files/{encoded}"),
    )
    .await;
    assert_eq!(empty_id_reply.status, StatusCode::OK);
    assert_eq!(text(&empty_id_reply.body, "/id"), "");
}

async fn verify_unmanaged_team_credentials() {
    let sdk = Arc::new(Sdk::replying(Some(file_reply(file(FILE)))));
    let state = Setup::new(Arc::clone(&sdk))
        .with_catalog(catalog(&[(
            "gpt-4o",
            credentials("openai", "sk-team", "https://team.mock"),
        )]))
        .state();
    let reply = call(&state, Some(&caller()), "/files/f").await;
    assert_eq!(reply.status, StatusCode::OK);
    let unmanaged = sdk.answers().first().cloned().expect("the SDK was called");
    assert_eq!(unmanaged.kwargs.custom_llm_provider.0, "openai");
    assert_eq!(
        unmanaged.kwargs.api_base.as_deref(),
        Some("https://team.mock")
    );
    assert_eq!(
        unmanaged
            .kwargs
            .api_key
            .as_ref()
            .map(|key| key.expose_secret().to_owned()),
        Some(String::from("sk-team"))
    );
}

#[tokio::test]
async fn retrieve_managed_requirement() {
    let unified = managed_id("file-abc");
    assert_managed_cases(&unified).await;
    assert_managed_model_routing_behavior().await;
}

#[derive(Clone, Copy)]
struct RouteExpectation {
    status: StatusCode,
    error_type: &'static str,
    param: Option<&'static str>,
    code: &'static str,
    message: &'static str,
}

type ManagedCase = (Setup, String, RouteExpectation, Option<Arc<Sdk>>);
const INTERNAL_ERROR: RouteExpectation = RouteExpectation {
    status: StatusCode::INTERNAL_SERVER_ERROR,
    error_type: "internal_server_error",
    param: None,
    code: "500",
    message: MANAGED_HOOK_MISSING_MESSAGE,
};

async fn assert_managed_cases(unified: &str) {
    for (setup, uri, expectation, sdk) in managed_cases(unified) {
        assert_managed_route_error(setup, &uri, expectation, sdk).await;
    }
    assert_raw_file_requires_managed_id().await;
}

fn managed_cases(unified: &str) -> [ManagedCase; 4] {
    let sdk = Arc::new(Sdk::replying(Some(file_reply(file(FILE)))));
    let id = format!("/files/{unified}");
    [
        (
            Setup::new(Arc::clone(&sdk)),
            id.clone(),
            INTERNAL_ERROR,
            Some(sdk),
        ),
        (
            Setup::new(Arc::new(Sdk::default())).requiring_managed_files(),
            id.clone(),
            RouteExpectation {
                message: OWNERSHIP_UNAVAILABLE,
                ..INTERNAL_ERROR
            },
            None,
        ),
        (
            Setup::new(Arc::new(Sdk::default())).with_checker(CheckerAccess::Denied, true),
            id.clone(),
            RouteExpectation {
                status: StatusCode::FORBIDDEN,
                error_type: "permission_error",
                param: None,
                code: "403",
                message: "The caller does not have access to this managed file id.",
            },
            None,
        ),
        (
            Setup::new(Arc::new(Sdk::default())).with_checker(CheckerAccess::Allowed, true),
            id,
            INTERNAL_ERROR,
            None,
        ),
    ]
}

async fn assert_managed_route_error(
    setup: Setup,
    uri: &str,
    expectation: RouteExpectation,
    sdk: Option<Arc<Sdk>>,
) {
    let state = setup.state();
    assert_route_error(&state, uri, expectation).await;
    if let Some(sdk) = sdk {
        assert!(sdk.answers().is_empty());
    }
}

async fn assert_raw_file_requires_managed_id() {
    let setup = Setup::new(Arc::new(Sdk::default())).requiring_managed_files();
    assert_managed_route_error(
        setup,
        "/files/f",
        RouteExpectation {
            status: StatusCode::BAD_REQUEST,
            error_type: "invalid_request_error",
            param: None,
            code: "400",
            message: RAW_FILE,
        },
        None,
    )
    .await;
}

async fn assert_managed_model_routing_behavior() {
    assert_missing_model_router().await;
    assert_forbidden_model_grant().await;
}

async fn assert_missing_model_router() {
    let sdk = Arc::new(Sdk::replying(Some(file_reply(file(FILE)))));
    let missing_model_router_state = Setup::new(Arc::clone(&sdk)).state();
    assert_route_error(
        &missing_model_router_state,
        "/files/f?model=m",
        RouteExpectation {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            error_type: "internal_server_error",
            param: None,
            code: "500",
            message: "{'error': 'Router not initialized. Cannot use model-based routing.'}",
        },
    )
    .await;
    assert!(sdk.answers().is_empty());
}

async fn assert_forbidden_model_grant() {
    let sdk = Arc::new(Sdk::replying(Some(file_reply(file(FILE)))));
    let grants = Arc::new(Grants::denying(ProxyException::new(ProxyExceptionInit {
        message: String::from("denied"),
        error_type: String::from("permission_error"),
        param: None,
        code: ExceptionCode::Status(403),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })));
    let forbidden_model_grant_state = Setup::new(Arc::clone(&sdk))
        .with_catalog(catalog(&[(
            "m",
            credentials("openai", "sk-m", "https://m.mock"),
        )]))
        .with_grants(grants)
        .state();
    assert_route_error(
        &forbidden_model_grant_state,
        "/files/f?model=m",
        RouteExpectation {
            status: StatusCode::FORBIDDEN,
            error_type: "permission_error",
            param: None,
            code: "403",
            message: "",
        },
    )
    .await;
    assert!(sdk.answers().is_empty());
}

async fn assert_route_error(
    state: &Arc<FileReadState<support::Catalog, Grants>>,
    uri: &str,
    expectation: RouteExpectation,
) {
    let response = call(state, Some(&caller()), uri).await;
    assert_envelope(
        &response,
        expectation.status,
        expectation.error_type,
        expectation.param,
        expectation.code,
    );
    if !expectation.message.is_empty() {
        assert_eq!(text(&response.body, "/error/message"), expectation.message);
    }
}

#[tokio::test]
async fn list_limits_and_ignored_cursor() {
    assert_provider_ignores_list_parameters().await;
    assert_invalid_list_limits().await;
    assert_managed_list_is_allowed().await;
}

async fn assert_provider_ignores_list_parameters() {
    let listing = FileListing::Files(vec![file(FILE), file(SECOND)]);
    let listing_sdk = Arc::new(Sdk::replying(Some(listing_reply(listing.clone()))));
    let pre_call = Arc::new(PreCallFake::default());
    let listing_state = Setup::new(Arc::clone(&listing_sdk))
        .with_pre_call(Arc::clone(&pre_call))
        .state();
    let default_list_reply = call(&listing_state, Some(&caller()), "/files").await;
    assert_eq!(default_list_reply.status, StatusCode::OK, "/files");
    assert_eq!(text(&default_list_reply.body, "/data/1/id"), "g");
    assert_eq!(text(&default_list_reply.body, "/first_id"), "f");
    assert_eq!(text(&default_list_reply.body, "/last_id"), "g");
    let limited_list_reply = call(&listing_state, Some(&caller()), "/files?limit=1").await;
    assert_eq!(limited_list_reply.status, StatusCode::OK, "/files?limit=1");
    assert_eq!(text(&limited_list_reply.body, "/data/1/id"), "g");
    assert_eq!(text(&limited_list_reply.body, "/first_id"), "f");
    assert_eq!(text(&limited_list_reply.body, "/last_id"), "g");
    let cursor_list_reply = call(
        &listing_state,
        Some(&caller()),
        "/files?limit=10000&after=f",
    )
    .await;
    assert_eq!(
        cursor_list_reply.status,
        StatusCode::OK,
        "/files?limit=10000&after=f"
    );
    assert_eq!(text(&cursor_list_reply.body, "/data/1/id"), "g");
    assert_eq!(text(&cursor_list_reply.body, "/first_id"), "f");
    assert_eq!(text(&cursor_list_reply.body, "/last_id"), "g");
    let recorded = listing_sdk.answers();
    assert_eq!(recorded[0].kwargs.limit, None);
    assert_eq!(recorded[0].kwargs.after, None);
    assert_eq!(recorded[0].purpose, None);
    assert_eq!(recorded[1].kwargs.limit, None);
    assert_eq!(recorded[1].kwargs.after, None);
    assert_eq!(recorded[1].purpose, None);
    assert_eq!(recorded[2].kwargs.limit, None);
    assert_eq!(recorded[2].kwargs.after, None);
    assert_eq!(recorded[2].purpose, None);
}

async fn assert_invalid_list_limits() {
    let limit_pre_call = Arc::new(PreCallFake::default());
    let limit_state = Setup::new(Arc::new(Sdk::default()))
        .with_pre_call(Arc::clone(&limit_pre_call))
        .state();
    assert_out_of_range_limits(&limit_state).await;
    assert_unparsable_limit(&limit_state).await;
    assert!(limit_pre_call.calls().is_empty());
}

async fn assert_out_of_range_limits(state: &Arc<FileReadState<support::Catalog, Grants>>) {
    assert_out_of_range_limit(
        state,
        "0",
        "Invalid 'limit': integer below minimum value. Expected a value >= 1, but got 0 instead.",
    )
    .await;
    assert_out_of_range_limit(
        state,
        "10001",
        "Invalid 'limit': integer above maximum value. Expected a value <= 10000, but got 10001 instead.",
    )
    .await;
}

async fn assert_out_of_range_limit(
    state: &Arc<FileReadState<support::Catalog, Grants>>,
    value: &str,
    message: &str,
) {
    let reply = call(state, Some(&caller()), &format!("/files?limit={value}")).await;
    assert_envelope(
        &reply,
        StatusCode::BAD_REQUEST,
        "invalid_request_error",
        Some("limit"),
        "400",
    );
    assert_eq!(text(&reply.body, "/error/message"), message);
}

async fn assert_unparsable_limit(state: &Arc<FileReadState<support::Catalog, Grants>>) {
    let reply = call(state, Some(&caller()), "/files?limit=abc").await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_text_fields(
        &reply.body,
        &[
            ("/detail/0/loc/0", "query"),
            ("/detail/0/loc/1", "limit"),
            ("/detail/0/type", "int_parsing"),
            ("/detail/0/input", "abc"),
        ],
    );
    assert!(reply.body.pointer("/error").is_none());
}

async fn assert_managed_list_is_allowed() {
    let sdk = Arc::new(Sdk::replying(Some(listing_reply(FileListing::Files(
        vec![file(FILE)],
    )))));
    let state = Setup::new(Arc::clone(&sdk))
        .requiring_managed_files()
        .state();
    let reply = call(&state, Some(&caller()), "/files").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(sdk.answers().len(), 1);
}

#[tokio::test]
async fn list_target_selection() {
    assert_model_precedes_list_targets().await;
    assert_invalid_list_targets().await;
    assert_single_target_and_team_credentials().await;
    assert_provider_path_precedence().await;
}

async fn assert_model_precedes_list_targets() {
    let listing = FileListing::Files(vec![file(FILE)]);
    let grants = Arc::new(Grants::default());
    let sdk = Arc::new(Sdk::replying(Some(listing_reply(listing))));
    let state = Setup::new(Arc::clone(&sdk))
        .with_catalog(catalog(&[(
            "m",
            credentials("openai", "sk-m", "https://m.mock"),
        )]))
        .with_grants(Arc::clone(&grants))
        .state();
    let reply = call(
        &state,
        Some(&caller()),
        "/files?model=m&target_model_names=a%2Cb",
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(grants.asked(), vec![String::from("m")]);
    assert_eq!(
        sdk.answers()[0].kwargs.api_base.as_deref(),
        Some("https://m.mock")
    );
}

async fn assert_invalid_list_targets() {
    let state = Setup::new(Arc::new(Sdk::default()))
        .with_catalog(catalog(&[(
            "a",
            credentials("openai", "sk-a", "https://a.mock"),
        )]))
        .state();
    for uri in [
        "/files?target_model_names=a%2Cb",
        "/files?target_model_names=a%2C",
    ] {
        let reply = call(&state, Some(&caller()), uri).await;
        assert_envelope(
            &reply,
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            None,
            "400",
        );
        assert_eq!(text(&reply.body, "/error/message"), TARGET_NAMES_MESSAGE);
    }
    let no_router = Setup::new(Arc::new(Sdk::default())).state();
    let no_router_reply = call(&no_router, Some(&caller()), "/files?target_model_names=a").await;
    assert_envelope(
        &no_router_reply,
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_server_error",
        None,
        "500",
    );
    assert_eq!(
        text(&no_router_reply.body, "/error/message"),
        ROUTER_NOT_INITIALIZED_MESSAGE
    );
}

async fn assert_single_target_and_team_credentials() {
    let listing = FileListing::Files(vec![file(FILE)]);
    let grants = Arc::new(Grants::default());
    let sdk = Arc::new(Sdk::replying(Some(listing_reply(listing))));
    let state = Setup::new(Arc::clone(&sdk))
        .with_catalog(catalog(&[(
            " a ",
            credentials("openai", "sk-space", "https://space.mock"),
        )]))
        .with_grants(Arc::clone(&grants))
        .state();
    let reply = call(&state, Some(&caller()), "/files?target_model_names=%20a%20").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(grants.asked(), vec![String::from(" a ")]);
    assert_eq!(
        sdk.answers()[0].kwargs.api_base.as_deref(),
        Some("https://space.mock")
    );

    assert_purpose_values_are_preserved().await;
}

async fn assert_purpose_values_are_preserved() {
    let sdk = Arc::new(Sdk::replying(Some(listing_reply(FileListing::Files(
        vec![file(FILE)],
    )))));
    let state = Setup::new(Arc::clone(&sdk))
        .with_catalog(catalog(&[(
            "gpt-4o",
            credentials("openai", "sk-team", "https://team.mock"),
        )]))
        .state();
    let reply = call(
        &state,
        Some(&caller()),
        "/files?target_model_names=&purpose=batch",
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(sdk.answers()[0].purpose.as_deref(), Some("batch"));
    assert_eq!(
        sdk.answers()[0].kwargs.api_base.as_deref(),
        Some("https://team.mock")
    );
    let empty_purpose = call(&state, Some(&caller()), "/files?purpose=").await;
    assert_eq!(empty_purpose.status, StatusCode::OK);
    assert_eq!(
        sdk.answers().last().and_then(|call| call.purpose.clone()),
        Some(String::new())
    );
}

async fn assert_provider_path_precedence() {
    let sdk = Arc::new(Sdk::replying(Some(listing_reply(FileListing::Files(
        vec![file(FILE)],
    )))));
    let state = Setup::new(Arc::clone(&sdk))
        .with_catalog(catalog(&[(
            "gpt-4o",
            credentials("openai", "sk-team", "https://team.mock"),
        )]))
        .state();
    let reply = call(
        &state,
        Some(&caller()),
        "/openai/v1/files?custom_llm_provider=zzz",
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        sdk.answers()[0].kwargs.custom_llm_provider.0,
        String::from("openai")
    );
}

#[tokio::test]
async fn list_page_and_hooks() {
    assert_file_list_projection_and_hooks().await;
    assert_empty_list_and_existing_page().await;
    assert_null_listing_error().await;
    assert_list_hook_replacements().await;
}

async fn assert_file_list_projection_and_hooks() {
    let hooks = Arc::new(Hooks::default());
    let pre_call = Arc::new(PreCallFake::with_call_id("call-1"));
    let state = Setup::new(Arc::new(Sdk::replying(Some(listing_reply(
        FileListing::Files(vec![file(FILE), file(SECOND)]),
    )))))
    .with_hooks(Arc::clone(&hooks))
    .with_pre_call(Arc::clone(&pre_call))
    .state();
    let reply = call(&state, Some(&caller()), "/files").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(text(&reply.body, "/object"), "list");
    assert_eq!(text(&reply.body, "/data/0/id"), "f");
    assert_eq!(text(&reply.body, "/data/1/id"), "g");
    assert_eq!(text(&reply.body, "/first_id"), "f");
    assert_eq!(text(&reply.body, "/last_id"), "g");
    assert_eq!(
        reply.body.pointer("/has_more").and_then(JsonValue::as_bool),
        Some(false)
    );
    assert_eq!(
        pre_call.calls()[0].route_type,
        RouteType::ListFineTuningJobs
    );
    assert_eq!(hooks.successes(), vec![String::from("call-1")]);
    assert_eq!(hooks.statuses(), vec![String::from("call-1")]);
}

async fn assert_empty_list_and_existing_page() {
    let empty = Setup::new(Arc::new(Sdk::replying(Some(listing_reply(
        FileListing::Files(Vec::new()),
    )))))
    .state();
    let reply = call(&empty, Some(&caller()), "/files").await;
    assert_eq!(reply.status, StatusCode::OK);
    null_at(&reply.body, "/first_id");
    null_at(&reply.body, "/last_id");
    assert_eq!(
        reply
            .body
            .pointer("/data")
            .and_then(JsonValue::as_array)
            .map(Vec::len),
        Some(0)
    );

    let existing = Setup::new(Arc::new(Sdk::replying(Some(listing_reply(
        FileListing::Page(Box::new(page(PAGE))),
    )))))
    .state();
    let page_reply = call(&existing, Some(&caller()), "/files").await;
    assert_eq!(page_reply.status, StatusCode::OK);
    assert_eq!(text(&page_reply.body, "/object"), "list");
    assert_eq!(text(&page_reply.body, "/first_id"), "f");
    assert_eq!(
        page_reply
            .body
            .pointer("/has_more")
            .and_then(JsonValue::as_bool),
        Some(true)
    );
}

async fn assert_null_listing_error() {
    let state = Setup::new(Arc::new(Sdk::replying(None))).state();
    let reply = call(&state, Some(&caller()), "/files").await;
    assert_envelope(
        &reply,
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_server_error",
        None,
        "500",
    );
    assert_eq!(
        text(&reply.body, "/error/message"),
        PROVIDER_OR_TARGET_MESSAGE
    );
}

async fn assert_list_hook_replacements() {
    let hooks = Arc::new(Hooks::replacing(ListedResponse::File(FileMetadata::from(
        &file(SECOND),
    ))));
    let state = Setup::new(Arc::new(Sdk::replying(Some(listing_reply(
        FileListing::Files(vec![file(FILE)]),
    )))))
    .with_hooks(Arc::clone(&hooks))
    .state();
    let reply = call(&state, Some(&caller()), "/files").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(text(&reply.body, "/id"), "g");
    assert_eq!(hooks.successes().len(), 1);

    let built_page_hooks = Arc::new(Hooks::replacing(ListedResponse::Built(built_page(&[
        file(SECOND),
    ]))));
    let built_page_state = Setup::new(Arc::new(Sdk::replying(Some(listing_reply(
        FileListing::Files(vec![file(FILE)]),
    )))))
    .with_hooks(built_page_hooks)
    .state();
    let built_page_reply = call(&built_page_state, Some(&caller()), "/files").await;
    assert_eq!(built_page_reply.status, StatusCode::OK);
    assert_eq!(text(&built_page_reply.body, "/data/0/id"), "f");
}

#[tokio::test]
async fn read_headers_and_errors() {
    assert_hidden_response_headers().await;
    assert_upstream_status_and_http_errors().await;
    assert_raised_proxy_and_normalized_errors().await;
}

async fn assert_hidden_response_headers() {
    let hidden_reply = FileReply {
        answer: ReadAnswer::File(Box::new(file(FILE))),
        hidden: hidden(&[
            ("model_id", "d"),
            ("cache_key", "c"),
            ("api_base", "https://mock.test/v1?secret=x"),
        ]),
    };
    let hidden_response_state = Setup::new(Arc::new(Sdk::replying(Some(hidden_reply)))).state();
    let reply = call(&hidden_response_state, Some(&caller()), "/files/f").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(header(&reply, "x-litellm-model-id"), "d");
    assert_eq!(header(&reply, "x-litellm-cache-key"), "c");
    assert_eq!(
        header(&reply, "x-litellm-model-api-base"),
        "https://mock.test/v1"
    );
    assert_eq!(header(&reply, "x-litellm-version"), VERSION);
    assert_eq!(header(&reply, "content-type"), "application/json");

    let owner_context = context(r#"{"api_key":"sk-test","allowed_model_region":"eu"}"#);
    let owner_reply = call(&hidden_response_state, Some(&owner_context), "/files/f").await;
    assert_eq!(header(&owner_reply, "x-litellm-model-region"), "eu");

    let missing = Setup::new(Arc::new(Sdk::replying(Some(file_reply(file(FILE)))))).state();
    let missing_reply = call(&missing, Some(&caller()), "/files/f").await;
    assert!(!missing_reply.headers.contains_key("x-litellm-model-id"));
    assert!(!missing_reply.headers.contains_key("x-litellm-cache-key"));
    assert!(
        !missing_reply
            .headers
            .contains_key("x-litellm-model-api-base")
    );
    assert_eq!(header(&missing_reply, "x-litellm-version"), VERSION);
}

async fn assert_upstream_status_and_http_errors() {
    let status = StatusError {
        status: 404,
        message: String::from("Error code: 404 - missing"),
        error_type: Some(String::from("invalid_request_error")),
        param: Some(String::from("file_id")),
        code: Some(String::from("404")),
    };
    let hooks = Arc::new(Hooks::default());
    let state = Setup::new(Arc::new(Sdk::failing(FileReadFailure::Status(Box::new(
        status,
    )))))
    .with_hooks(Arc::clone(&hooks))
    .state();
    let reply = call(&state, Some(&caller()), "/files/f").await;
    assert_envelope(
        &reply,
        StatusCode::NOT_FOUND,
        "invalid_request_error",
        Some("file_id"),
        "404",
    );
    assert_eq!(hooks.failures(), vec![String::from("status 404")]);

    let http_failure_state = Setup::new(Arc::new(Sdk::failing(FileReadFailure::Http {
        status: 403,
        detail: String::from("forbidden"),
    })))
    .state();
    let http_failure_reply = call(&http_failure_state, Some(&caller()), "/files/f").await;
    assert_envelope(
        &http_failure_reply,
        StatusCode::FORBIDDEN,
        "permission_error",
        None,
        "403",
    );
}

async fn assert_raised_proxy_and_normalized_errors() {
    let state = Setup::new(Arc::new(Sdk::failing(FileReadFailure::Raised(
        String::from("boom"),
    ))))
    .state();
    let reply = call(&state, Some(&caller()), "/files/f").await;
    assert_envelope(
        &reply,
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_server_error",
        None,
        "500",
    );

    let proxy = ProxyException::new(ProxyExceptionInit {
        message: String::from("kept"),
        error_type: String::from("permission_error"),
        param: Some(String::from("None")),
        code: ExceptionCode::Status(403),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    });
    let proxy_failure_state = Setup::new(Arc::new(Sdk::failing(FileReadFailure::Proxy(Box::new(
        proxy,
    )))))
    .state();
    let proxy_failure_reply = call(&proxy_failure_state, Some(&caller()), "/files").await;
    assert_envelope(
        &proxy_failure_reply,
        StatusCode::FORBIDDEN,
        "permission_error",
        Some("None"),
        "403",
    );

    let proxy_retrieval_reply = call(&proxy_failure_state, Some(&caller()), "/files/f").await;
    assert_envelope(
        &proxy_retrieval_reply,
        StatusCode::FORBIDDEN,
        "permission_error",
        None,
        "403",
    );

    assert_literal_none_error_param_is_normalized().await;
}

async fn assert_literal_none_error_param_is_normalized() {
    let status = StatusError {
        status: 401,
        message: String::from("Error code: 401 - unauthorized"),
        error_type: None,
        param: Some(String::from("None")),
        code: None,
    };
    let state = Setup::new(Arc::new(Sdk::failing(FileReadFailure::Status(Box::new(
        status,
    )))))
    .state();
    let reply = call(&state, Some(&caller()), "/files/f").await;
    assert_envelope(
        &reply,
        StatusCode::UNAUTHORIZED,
        "authentication_error",
        None,
        "401",
    );
}
