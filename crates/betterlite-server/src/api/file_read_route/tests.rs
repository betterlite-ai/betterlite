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
use super::ports::{FileReadFailure, FileReply, Operation, ReadCall};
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

async fn assert_file_alias(
    state: &Arc<super::ports::FileReadState<support::Catalog, Grants>>,
    uri: &str,
) {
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
    assert_list_alias(&state, "/files").await;
    assert_list_alias(&state, "/v1/files").await;
    assert_list_alias(&state, "/openai/v1/files").await;
    assert!(
        sdk.answers()
            .iter()
            .all(|call| call.operation == Operation::List)
    );
}

async fn assert_list_alias(
    state: &Arc<super::ports::FileReadState<support::Catalog, Grants>>,
    uri: &str,
) {
    let reply = call(state, Some(&caller()), uri).await;
    assert_eq!(reply.status, StatusCode::OK, "{uri}");
    assert_eq!(text(&reply.body, "/object"), "list");
    assert_eq!(text(&reply.body, "/data/0/id"), "f");
    assert_eq!(text(&reply.body, "/first_id"), "f");
    assert_eq!(text(&reply.body, "/last_id"), "f");
    assert_eq!(
        reply.body.pointer("/has_more").and_then(JsonValue::as_bool),
        Some(false)
    );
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
        "/files/f?provider=azure&custom_llm_provider=hosted_vllm",
        r#"{"custom_llm_provider":"litellm_proxy"}"#,
        &[("custom-llm-provider", "manus")],
    )
    .await;
    assert_eq!(from_header.kwargs.custom_llm_provider.0, "manus");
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
    let sdk = Arc::new(Sdk::replying(Some(file_reply(file(empty)))));
    let state = Setup::new(Arc::clone(&sdk))
        .with_catalog(catalog(&[(
            "m",
            credentials("openai", "sk-routed", "https://routed.mock"),
        )]))
        .state();
    let reply = call(&state, Some(&caller()), &format!("/files/{encoded}")).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(text(&reply.body, "/id"), "");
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
    let sdk_1 = Arc::new(Sdk::replying(Some(file_reply(file(FILE)))));
    let state_1 = Setup::new(Arc::clone(&sdk_1)).state();
    let reply_1 = call(&state_1, Some(&caller()), &format!("/files/{unified}")).await;
    assert_envelope(
        &reply_1,
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_server_error",
        None,
        "500",
    );
    assert_eq!(
        text(&reply_1.body, "/error/message"),
        MANAGED_HOOK_MISSING_MESSAGE
    );
    assert!(sdk_1.answers().is_empty());

    let state_2 = Setup::new(Arc::new(Sdk::default()))
        .requiring_managed_files()
        .state();
    let reply_2 = call(&state_2, Some(&caller()), &format!("/files/{unified}")).await;
    assert_envelope(
        &reply_2,
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_server_error",
        None,
        "500",
    );
    assert_eq!(text(&reply_2.body, "/error/message"), OWNERSHIP_UNAVAILABLE);

    let state_3 = Setup::new(Arc::new(Sdk::default()))
        .requiring_managed_files()
        .state();
    let reply_3 = call(&state_3, Some(&caller()), "/files/f").await;
    assert_envelope(
        &reply_3,
        StatusCode::BAD_REQUEST,
        "invalid_request_error",
        None,
        "400",
    );
    assert_eq!(text(&reply_3.body, "/error/message"), RAW_FILE);

    let sdk_2 = Arc::new(Sdk::default());
    let state_4 = Setup::new(Arc::clone(&sdk_2))
        .with_checker(CheckerAccess::Denied, true)
        .state();
    let reply_4 = call(&state_4, Some(&caller()), &format!("/files/{unified}")).await;
    assert_envelope(
        &reply_4,
        StatusCode::FORBIDDEN,
        "permission_error",
        None,
        "403",
    );
    assert_eq!(
        text(&reply_4.body, "/error/message"),
        "The caller does not have access to this managed file id."
    );
    assert!(sdk_2.answers().is_empty());

    let sdk_3 = Arc::new(Sdk::default());
    let state_5 = Setup::new(Arc::clone(&sdk_3))
        .with_checker(CheckerAccess::Allowed, true)
        .state();
    let reply_5 = call(&state_5, Some(&caller()), &format!("/files/{unified}")).await;
    assert_envelope(
        &reply_5,
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_server_error",
        None,
        "500",
    );
    assert_eq!(
        text(&reply_5.body, "/error/message"),
        MANAGED_HOOK_MISSING_MESSAGE
    );
    assert!(sdk_3.answers().is_empty());

    let sdk_4 = Arc::new(Sdk::replying(Some(file_reply(file(FILE)))));
    let state_6 = Setup::new(Arc::clone(&sdk_4)).state();
    let reply_6 = call(&state_6, Some(&caller()), "/files/f?model=m").await;
    assert_envelope(
        &reply_6,
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_server_error",
        None,
        "500",
    );
    assert_eq!(
        text(&reply_6.body, "/error/message"),
        "{'error': 'Router not initialized. Cannot use model-based routing.'}"
    );
    assert!(sdk_4.answers().is_empty());

    let sdk_5 = Arc::new(Sdk::replying(Some(file_reply(file(FILE)))));
    let grants_1 = Arc::new(Grants::denying(ProxyException::new(ProxyExceptionInit {
        message: String::from("denied"),
        error_type: String::from("permission_error"),
        param: None,
        code: ExceptionCode::Status(403),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })));
    let state_7 = Setup::new(Arc::clone(&sdk_5))
        .with_catalog(catalog(&[(
            "m",
            credentials("openai", "sk-m", "https://m.mock"),
        )]))
        .with_grants(grants_1)
        .state();
    let reply_7 = call(&state_7, Some(&caller()), "/files/f?model=m").await;
    assert_envelope(
        &reply_7,
        StatusCode::FORBIDDEN,
        "permission_error",
        None,
        "403",
    );
    assert!(sdk_5.answers().is_empty());
}

#[tokio::test]
async fn list_limits_and_ignored_cursor() {
    let listing = FileListing::Files(vec![file(FILE), file(SECOND)]);
    let sdk_1 = Arc::new(Sdk::replying(Some(listing_reply(listing.clone()))));
    let pre_call = Arc::new(PreCallFake::default());
    let state_1 = Setup::new(Arc::clone(&sdk_1))
        .with_pre_call(Arc::clone(&pre_call))
        .state();
    let reply_1 = call(&state_1, Some(&caller()), "/files").await;
    assert_eq!(reply_1.status, StatusCode::OK, "/files");
    assert_eq!(text(&reply_1.body, "/data/1/id"), "g");
    assert_eq!(text(&reply_1.body, "/first_id"), "f");
    assert_eq!(text(&reply_1.body, "/last_id"), "g");
    let reply_2 = call(&state_1, Some(&caller()), "/files?limit=1").await;
    assert_eq!(reply_2.status, StatusCode::OK, "/files?limit=1");
    assert_eq!(text(&reply_2.body, "/data/1/id"), "g");
    assert_eq!(text(&reply_2.body, "/first_id"), "f");
    assert_eq!(text(&reply_2.body, "/last_id"), "g");
    let reply_3 = call(&state_1, Some(&caller()), "/files?limit=10000&after=f").await;
    assert_eq!(reply_3.status, StatusCode::OK, "/files?limit=10000&after=f");
    assert_eq!(text(&reply_3.body, "/data/1/id"), "g");
    assert_eq!(text(&reply_3.body, "/first_id"), "f");
    assert_eq!(text(&reply_3.body, "/last_id"), "g");
    let recorded = sdk_1.answers();
    assert_eq!(recorded[0].kwargs.limit, None);
    assert_eq!(recorded[0].kwargs.after, None);
    assert_eq!(recorded[0].purpose, None);
    assert_eq!(recorded[1].kwargs.limit, None);
    assert_eq!(recorded[1].kwargs.after, None);
    assert_eq!(recorded[1].purpose, None);
    assert_eq!(recorded[2].kwargs.limit, None);
    assert_eq!(recorded[2].kwargs.after, None);
    assert_eq!(recorded[2].purpose, None);

    let limit_pre_call = Arc::new(PreCallFake::default());
    let state_2 = Setup::new(Arc::new(Sdk::default()))
        .with_pre_call(Arc::clone(&limit_pre_call))
        .state();
    let reply_4 = call(&state_2, Some(&caller()), "/files?limit=0").await;
    assert_envelope(
        &reply_4,
        StatusCode::BAD_REQUEST,
        "invalid_request_error",
        Some("limit"),
        "400",
    );
    assert_eq!(
        text(&reply_4.body, "/error/message"),
        "Invalid 'limit': integer below minimum value. Expected a value >= 1, but got 0 instead."
    );
    let reply_5 = call(&state_2, Some(&caller()), "/files?limit=10001").await;
    assert_envelope(
        &reply_5,
        StatusCode::BAD_REQUEST,
        "invalid_request_error",
        Some("limit"),
        "400",
    );
    assert_eq!(
        text(&reply_5.body, "/error/message"),
        "Invalid 'limit': integer above maximum value. Expected a value <= 10000, but got 10001 instead."
    );
    let reply_6 = call(&state_2, Some(&caller()), "/files?limit=abc").await;
    assert_eq!(reply_6.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(text(&reply_6.body, "/detail/0/loc/0"), "query");
    assert_eq!(text(&reply_6.body, "/detail/0/loc/1"), "limit");
    assert_eq!(text(&reply_6.body, "/detail/0/type"), "int_parsing");
    assert_eq!(text(&reply_6.body, "/detail/0/input"), "abc");
    assert!(reply_6.body.pointer("/error").is_none());
    assert!(limit_pre_call.calls().is_empty());

    let sdk_2 = Arc::new(Sdk::replying(Some(listing_reply(listing))));
    let state_3 = Setup::new(Arc::clone(&sdk_2))
        .requiring_managed_files()
        .state();
    let reply_7 = call(&state_3, Some(&caller()), "/files").await;
    assert_eq!(reply_7.status, StatusCode::OK);
    assert_eq!(sdk_2.answers().len(), 1);
}

#[tokio::test]
async fn list_target_selection() {
    let listing = FileListing::Files(vec![file(FILE)]);
    let grants_1 = Arc::new(Grants::default());
    let sdk_1 = Arc::new(Sdk::replying(Some(listing_reply(listing.clone()))));
    let state_1 = Setup::new(Arc::clone(&sdk_1))
        .with_catalog(catalog(&[(
            "m",
            credentials("openai", "sk-m", "https://m.mock"),
        )]))
        .with_grants(Arc::clone(&grants_1))
        .state();
    let reply_1 = call(
        &state_1,
        Some(&caller()),
        "/files?model=m&target_model_names=a%2Cb",
    )
    .await;
    assert_eq!(reply_1.status, StatusCode::OK);
    assert_eq!(grants_1.asked(), vec![String::from("m")]);
    assert_eq!(
        sdk_1.answers()[0].kwargs.api_base.as_deref(),
        Some("https://m.mock")
    );

    let state_2 = Setup::new(Arc::new(Sdk::default()))
        .with_catalog(catalog(&[(
            "a",
            credentials("openai", "sk-a", "https://a.mock"),
        )]))
        .state();
    let reply_2 = call(&state_2, Some(&caller()), "/files?target_model_names=a%2Cb").await;
    assert_envelope(
        &reply_2,
        StatusCode::BAD_REQUEST,
        "invalid_request_error",
        None,
        "400",
    );
    assert_eq!(text(&reply_2.body, "/error/message"), TARGET_NAMES_MESSAGE);
    let reply_3 = call(&state_2, Some(&caller()), "/files?target_model_names=a%2C").await;
    assert_envelope(
        &reply_3,
        StatusCode::BAD_REQUEST,
        "invalid_request_error",
        None,
        "400",
    );
    assert_eq!(text(&reply_3.body, "/error/message"), TARGET_NAMES_MESSAGE);

    let state_3 = Setup::new(Arc::new(Sdk::default())).state();
    let reply_4 = call(&state_3, Some(&caller()), "/files?target_model_names=a").await;
    assert_envelope(
        &reply_4,
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_server_error",
        None,
        "500",
    );
    assert_eq!(
        text(&reply_4.body, "/error/message"),
        ROUTER_NOT_INITIALIZED_MESSAGE
    );

    let grants_2 = Arc::new(Grants::default());
    let sdk_2 = Arc::new(Sdk::replying(Some(listing_reply(listing.clone()))));
    let state_4 = Setup::new(Arc::clone(&sdk_2))
        .with_catalog(catalog(&[(
            " a ",
            credentials("openai", "sk-space", "https://space.mock"),
        )]))
        .with_grants(Arc::clone(&grants_2))
        .state();
    let reply_5 = call(
        &state_4,
        Some(&caller()),
        "/files?target_model_names=%20a%20",
    )
    .await;
    assert_eq!(reply_5.status, StatusCode::OK);
    assert_eq!(grants_2.asked(), vec![String::from(" a ")]);
    assert_eq!(
        sdk_2.answers()[0].kwargs.api_base.as_deref(),
        Some("https://space.mock")
    );

    let sdk_3 = Arc::new(Sdk::replying(Some(listing_reply(listing.clone()))));
    let state_5 = Setup::new(Arc::clone(&sdk_3))
        .with_catalog(catalog(&[(
            "gpt-4o",
            credentials("openai", "sk-team", "https://team.mock"),
        )]))
        .state();
    let reply_6 = call(
        &state_5,
        Some(&caller()),
        "/files?target_model_names=&purpose=batch",
    )
    .await;
    assert_eq!(reply_6.status, StatusCode::OK);
    assert_eq!(sdk_3.answers()[0].purpose.as_deref(), Some("batch"));
    assert_eq!(
        sdk_3.answers()[0].kwargs.api_base.as_deref(),
        Some("https://team.mock")
    );
    let reply_7 = call(&state_5, Some(&caller()), "/files?purpose=").await;
    assert_eq!(reply_7.status, StatusCode::OK);
    assert_eq!(
        sdk_3.answers().last().and_then(|call| call.purpose.clone()),
        Some(String::new())
    );

    let path_sdk = Arc::new(Sdk::replying(Some(listing_reply(listing.clone()))));
    let path_state = Setup::new(Arc::clone(&path_sdk))
        .with_catalog(catalog(&[(
            "gpt-4o",
            credentials("openai", "sk-team", "https://team.mock"),
        )]))
        .state();
    let reply_8 = call(
        &path_state,
        Some(&caller()),
        "/openai/v1/files?custom_llm_provider=zzz",
    )
    .await;
    assert_eq!(reply_8.status, StatusCode::OK);
    assert_eq!(
        path_sdk.answers()[0].kwargs.custom_llm_provider.0,
        String::from("openai")
    );
}

#[tokio::test]
async fn list_page_and_hooks() {
    let hooks_1 = Arc::new(Hooks::default());
    let pre_call = Arc::new(PreCallFake::with_call_id("call-1"));
    let state_1 = Setup::new(Arc::new(Sdk::replying(Some(listing_reply(
        FileListing::Files(vec![file(FILE), file(SECOND)]),
    )))))
    .with_hooks(Arc::clone(&hooks_1))
    .with_pre_call(Arc::clone(&pre_call))
    .state();
    let reply_1 = call(&state_1, Some(&caller()), "/files").await;
    assert_eq!(reply_1.status, StatusCode::OK);
    assert_eq!(text(&reply_1.body, "/object"), "list");
    assert_eq!(text(&reply_1.body, "/data/0/id"), "f");
    assert_eq!(text(&reply_1.body, "/data/1/id"), "g");
    assert_eq!(text(&reply_1.body, "/first_id"), "f");
    assert_eq!(text(&reply_1.body, "/last_id"), "g");
    assert_eq!(
        reply_1
            .body
            .pointer("/has_more")
            .and_then(JsonValue::as_bool),
        Some(false)
    );
    assert_eq!(
        pre_call.calls()[0].route_type,
        RouteType::ListFineTuningJobs
    );
    assert_eq!(hooks_1.successes(), vec![String::from("call-1")]);
    assert_eq!(hooks_1.statuses(), vec![String::from("call-1")]);

    let state_2 = Setup::new(Arc::new(Sdk::replying(Some(listing_reply(
        FileListing::Files(Vec::new()),
    )))))
    .state();
    let reply_2 = call(&state_2, Some(&caller()), "/files").await;
    assert_eq!(reply_2.status, StatusCode::OK);
    null_at(&reply_2.body, "/first_id");
    null_at(&reply_2.body, "/last_id");
    assert_eq!(
        reply_2
            .body
            .pointer("/data")
            .and_then(JsonValue::as_array)
            .map(Vec::len),
        Some(0)
    );

    let state_3 = Setup::new(Arc::new(Sdk::replying(Some(listing_reply(
        FileListing::Page(Box::new(page(PAGE))),
    )))))
    .state();
    let reply_3 = call(&state_3, Some(&caller()), "/files").await;
    assert_eq!(reply_3.status, StatusCode::OK);
    assert_eq!(text(&reply_3.body, "/object"), "list");
    assert_eq!(text(&reply_3.body, "/first_id"), "f");
    assert_eq!(
        reply_3
            .body
            .pointer("/has_more")
            .and_then(JsonValue::as_bool),
        Some(true)
    );

    let state_4 = Setup::new(Arc::new(Sdk::replying(None))).state();
    let reply_4 = call(&state_4, Some(&caller()), "/files").await;
    assert_envelope(
        &reply_4,
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_server_error",
        None,
        "500",
    );
    assert_eq!(
        text(&reply_4.body, "/error/message"),
        PROVIDER_OR_TARGET_MESSAGE
    );

    let hooks_2 = Arc::new(Hooks::replacing(ListedResponse::File(FileMetadata::from(
        &file(SECOND),
    ))));
    let state_5 = Setup::new(Arc::new(Sdk::replying(Some(listing_reply(
        FileListing::Files(vec![file(FILE)]),
    )))))
    .with_hooks(Arc::clone(&hooks_2))
    .state();
    let reply_5 = call(&state_5, Some(&caller()), "/files").await;
    assert_eq!(reply_5.status, StatusCode::OK);
    assert_eq!(text(&reply_5.body, "/id"), "g");
    assert_eq!(hooks_2.successes().len(), 1);

    let hooks_3 = Arc::new(Hooks::replacing(ListedResponse::Built(built_page(&[
        file(SECOND),
    ]))));
    let state_6 = Setup::new(Arc::new(Sdk::replying(Some(listing_reply(
        FileListing::Files(vec![file(FILE)]),
    )))))
    .with_hooks(Arc::clone(&hooks_3))
    .state();
    let reply_6 = call(&state_6, Some(&caller()), "/files").await;
    assert_eq!(reply_6.status, StatusCode::OK);
    assert_eq!(text(&reply_6.body, "/data/0/id"), "f");
}

#[tokio::test]
async fn read_headers_and_errors() {
    let hidden_reply = FileReply {
        answer: ReadAnswer::File(Box::new(file(FILE))),
        hidden: hidden(&[
            ("model_id", "d"),
            ("cache_key", "c"),
            ("api_base", "https://mock.test/v1?secret=x"),
        ]),
    };
    let state_1 = Setup::new(Arc::new(Sdk::replying(Some(hidden_reply)))).state();
    let reply_1 = call(&state_1, Some(&caller()), "/files/f").await;
    assert_eq!(reply_1.status, StatusCode::OK);
    assert_eq!(header(&reply_1, "x-litellm-model-id"), "d");
    assert_eq!(header(&reply_1, "x-litellm-cache-key"), "c");
    assert_eq!(
        header(&reply_1, "x-litellm-model-api-base"),
        "https://mock.test/v1"
    );
    assert_eq!(header(&reply_1, "x-litellm-version"), VERSION);
    assert_eq!(header(&reply_1, "content-type"), "application/json");

    let owner = context(r#"{"api_key":"sk-test","allowed_model_region":"eu"}"#);
    let reply_2 = call(&state_1, Some(&owner), "/files/f").await;
    assert_eq!(header(&reply_2, "x-litellm-model-region"), "eu");

    let state_2 = Setup::new(Arc::new(Sdk::replying(Some(file_reply(file(FILE)))))).state();
    let reply_3 = call(&state_2, Some(&caller()), "/files/f").await;
    assert!(!reply_3.headers.contains_key("x-litellm-model-id"));
    assert!(!reply_3.headers.contains_key("x-litellm-cache-key"));
    assert!(!reply_3.headers.contains_key("x-litellm-model-api-base"));
    assert_eq!(header(&reply_3, "x-litellm-version"), VERSION);

    let status_1 = StatusError {
        status: 404,
        message: String::from("Error code: 404 - missing"),
        error_type: Some(String::from("invalid_request_error")),
        param: Some(String::from("file_id")),
        code: Some(String::from("404")),
    };
    let hooks_1 = Arc::new(Hooks::default());
    let state_3 = Setup::new(Arc::new(Sdk::failing(FileReadFailure::Status(Box::new(
        status_1,
    )))))
    .with_hooks(Arc::clone(&hooks_1))
    .state();
    let reply_4 = call(&state_3, Some(&caller()), "/files/f").await;
    assert_envelope(
        &reply_4,
        StatusCode::NOT_FOUND,
        "invalid_request_error",
        Some("file_id"),
        "404",
    );
    assert_eq!(hooks_1.failures(), vec![String::from("status 404")]);

    let state_4 = Setup::new(Arc::new(Sdk::failing(FileReadFailure::Http {
        status: 403,
        detail: String::from("forbidden"),
    })))
    .state();
    let reply_5 = call(&state_4, Some(&caller()), "/files/f").await;
    assert_envelope(
        &reply_5,
        StatusCode::FORBIDDEN,
        "permission_error",
        None,
        "403",
    );

    let state_5 = Setup::new(Arc::new(Sdk::failing(FileReadFailure::Raised(
        String::from("boom"),
    ))))
    .state();
    let reply_6 = call(&state_5, Some(&caller()), "/files/f").await;
    assert_envelope(
        &reply_6,
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_server_error",
        None,
        "500",
    );

    let list_failure = FileReadFailure::Proxy(Box::new(ProxyException::new(ProxyExceptionInit {
        message: String::from("kept"),
        error_type: String::from("permission_error"),
        param: Some(String::from("None")),
        code: ExceptionCode::Status(403),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })));
    let state_6 = Setup::new(Arc::new(Sdk::failing(list_failure))).state();
    let reply_7 = call(&state_6, Some(&caller()), "/files").await;
    assert_envelope(
        &reply_7,
        StatusCode::FORBIDDEN,
        "permission_error",
        None,
        "403",
    );

    let status_2 = StatusError {
        status: 401,
        message: String::from("Error code: 401 - unauthorized"),
        error_type: None,
        param: Some(String::from("None")),
        code: None,
    };
    let state_7 = Setup::new(Arc::new(Sdk::failing(FileReadFailure::Status(Box::new(
        status_2,
    )))))
    .state();
    let reply_8 = call(&state_7, Some(&caller()), "/files/f").await;
    assert_envelope(
        &reply_8,
        StatusCode::UNAUTHORIZED,
        "authentication_error",
        None,
        "401",
    );
}
