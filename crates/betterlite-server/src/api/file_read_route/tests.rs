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
    FILE, Grants, Hooks, OWNERSHIP_UNAVAILABLE, PAGE, PreCallFake, RAW_FILE, SECOND, Sdk, Setup,
    VERSION, assert_envelope, call, call_with, caller, catalog, context, credentials, encoded_file,
    file, file_reply, header, hidden, listing_reply, managed_id, null_at, number, page, text,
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
    let sdk = Arc::new(Sdk::replying(Some(file_reply(file(FILE)))));
    let state = Setup::new(Arc::clone(&sdk)).state();
    let reply = call(&state, Some(&caller()), "/files/f").await;
    assert_eq!(reply.status, StatusCode::OK, "/files/f");
    assert_eq!(text(&reply.body, "/id"), "f");
    assert_eq!(text(&reply.body, "/object"), "file");
    assert_eq!(number(&reply.body, "/bytes"), 3);
    assert_eq!(number(&reply.body, "/created_at"), 1);
    assert_eq!(text(&reply.body, "/filename"), "a.txt");
    assert_eq!(text(&reply.body, "/purpose"), "assistants");
    null_at(&reply.body, "/status");
    null_at(&reply.body, "/expires_at");
    null_at(&reply.body, "/status_details");
    let reply = call(&state, Some(&caller()), "/v1/files/f").await;
    assert_eq!(reply.status, StatusCode::OK, "/v1/files/f");
    assert_eq!(text(&reply.body, "/id"), "f");
    assert_eq!(text(&reply.body, "/object"), "file");
    assert_eq!(number(&reply.body, "/bytes"), 3);
    assert_eq!(number(&reply.body, "/created_at"), 1);
    assert_eq!(text(&reply.body, "/filename"), "a.txt");
    assert_eq!(text(&reply.body, "/purpose"), "assistants");
    null_at(&reply.body, "/status");
    null_at(&reply.body, "/expires_at");
    null_at(&reply.body, "/status_details");
    let reply = call(&state, Some(&caller()), "/openai/v1/files/f").await;
    assert_eq!(reply.status, StatusCode::OK, "/openai/v1/files/f");
    assert_eq!(text(&reply.body, "/id"), "f");
    assert_eq!(text(&reply.body, "/object"), "file");
    assert_eq!(number(&reply.body, "/bytes"), 3);
    assert_eq!(number(&reply.body, "/created_at"), 1);
    assert_eq!(text(&reply.body, "/filename"), "a.txt");
    assert_eq!(text(&reply.body, "/purpose"), "assistants");
    null_at(&reply.body, "/status");
    null_at(&reply.body, "/expires_at");
    null_at(&reply.body, "/status_details");
    let nested = call(&state, Some(&caller()), "/files/folder/f").await;
    assert_eq!(nested.status, StatusCode::OK);
    assert_eq!(
        sdk.answers().last().map(|call| call.file_id.clone()),
        Some(String::from("folder/f"))
    );

    let listing = FileListing::Files(vec![file(FILE)]);
    let list_sdk = Arc::new(Sdk::replying(Some(listing_reply(listing))));
    let list_state = Setup::new(Arc::clone(&list_sdk)).state();
    let reply = call(&list_state, Some(&caller()), "/files").await;
    assert_eq!(reply.status, StatusCode::OK, "/files");
    assert_eq!(text(&reply.body, "/object"), "list");
    assert_eq!(text(&reply.body, "/data/0/id"), "f");
    assert_eq!(text(&reply.body, "/first_id"), "f");
    assert_eq!(text(&reply.body, "/last_id"), "f");
    assert_eq!(
        reply.body.pointer("/has_more").and_then(JsonValue::as_bool),
        Some(false)
    );
    let reply = call(&list_state, Some(&caller()), "/v1/files").await;
    assert_eq!(reply.status, StatusCode::OK, "/v1/files");
    assert_eq!(text(&reply.body, "/object"), "list");
    assert_eq!(text(&reply.body, "/data/0/id"), "f");
    assert_eq!(text(&reply.body, "/first_id"), "f");
    assert_eq!(text(&reply.body, "/last_id"), "f");
    assert_eq!(
        reply.body.pointer("/has_more").and_then(JsonValue::as_bool),
        Some(false)
    );
    let reply = call(&list_state, Some(&caller()), "/openai/v1/files").await;
    assert_eq!(reply.status, StatusCode::OK, "/openai/v1/files");
    assert_eq!(text(&reply.body, "/object"), "list");
    assert_eq!(text(&reply.body, "/data/0/id"), "f");
    assert_eq!(text(&reply.body, "/first_id"), "f");
    assert_eq!(text(&reply.body, "/last_id"), "f");
    assert_eq!(
        reply.body.pointer("/has_more").and_then(JsonValue::as_bool),
        Some(false)
    );
    assert!(
        list_sdk
            .answers()
            .iter()
            .all(|call| call.operation == Operation::List)
    );

    let refused = call(&state, None, "/files/f").await;
    assert_envelope(
        &refused,
        StatusCode::UNAUTHORIZED,
        "authentication_error",
        None,
        "401",
    );
    assert_eq!(sdk.answers().len(), 4);
}

#[tokio::test]
async fn retrieve_model_and_provider_order() {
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
    let sdk = Arc::new(Sdk::replying(Some(file_reply(file(FILE)))));
    let state = Setup::new(Arc::clone(&sdk)).state();
    let reply = call(&state, Some(&caller()), &format!("/files/{unified}")).await;
    assert_envelope(
        &reply,
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_server_error",
        None,
        "500",
    );
    assert_eq!(
        text(&reply.body, "/error/message"),
        MANAGED_HOOK_MISSING_MESSAGE
    );
    assert!(sdk.answers().is_empty());

    let state = Setup::new(Arc::new(Sdk::default()))
        .requiring_managed_files()
        .state();
    let reply = call(&state, Some(&caller()), &format!("/files/{unified}")).await;
    assert_envelope(
        &reply,
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_server_error",
        None,
        "500",
    );
    assert_eq!(text(&reply.body, "/error/message"), OWNERSHIP_UNAVAILABLE);

    let state = Setup::new(Arc::new(Sdk::default()))
        .requiring_managed_files()
        .state();
    let reply = call(&state, Some(&caller()), "/files/f").await;
    assert_envelope(
        &reply,
        StatusCode::BAD_REQUEST,
        "invalid_request_error",
        None,
        "400",
    );
    assert_eq!(text(&reply.body, "/error/message"), RAW_FILE);

    let sdk = Arc::new(Sdk::default());
    let state = Setup::new(Arc::clone(&sdk))
        .with_checker(false, true)
        .state();
    let reply = call(&state, Some(&caller()), &format!("/files/{unified}")).await;
    assert_envelope(
        &reply,
        StatusCode::FORBIDDEN,
        "permission_error",
        None,
        "403",
    );
    assert_eq!(
        text(&reply.body, "/error/message"),
        "The caller does not have access to this managed file id."
    );
    assert!(sdk.answers().is_empty());

    let sdk = Arc::new(Sdk::default());
    let state = Setup::new(Arc::clone(&sdk))
        .with_checker(true, true)
        .state();
    let reply = call(&state, Some(&caller()), &format!("/files/{unified}")).await;
    assert_envelope(
        &reply,
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_server_error",
        None,
        "500",
    );
    assert_eq!(
        text(&reply.body, "/error/message"),
        MANAGED_HOOK_MISSING_MESSAGE
    );
    assert!(sdk.answers().is_empty());

    let sdk = Arc::new(Sdk::replying(Some(file_reply(file(FILE)))));
    let state = Setup::new(Arc::clone(&sdk)).state();
    let reply = call(&state, Some(&caller()), "/files/f?model=m").await;
    assert_envelope(
        &reply,
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_server_error",
        None,
        "500",
    );
    assert_eq!(
        text(&reply.body, "/error/message"),
        "{'error': 'Router not initialized. Cannot use model-based routing.'}"
    );
    assert!(sdk.answers().is_empty());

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
    let state = Setup::new(Arc::clone(&sdk))
        .with_catalog(catalog(&[(
            "m",
            credentials("openai", "sk-m", "https://m.mock"),
        )]))
        .with_grants(grants)
        .state();
    let reply = call(&state, Some(&caller()), "/files/f?model=m").await;
    assert_envelope(
        &reply,
        StatusCode::FORBIDDEN,
        "permission_error",
        None,
        "403",
    );
    assert!(sdk.answers().is_empty());
}

#[tokio::test]
async fn list_limits_and_ignored_cursor() {
    let listing = FileListing::Files(vec![file(FILE), file(SECOND)]);
    let sdk = Arc::new(Sdk::replying(Some(listing_reply(listing.clone()))));
    let pre_call = Arc::new(PreCallFake::default());
    let state = Setup::new(Arc::clone(&sdk))
        .with_pre_call(Arc::clone(&pre_call))
        .state();
    let reply = call(&state, Some(&caller()), "/files").await;
    assert_eq!(reply.status, StatusCode::OK, "/files");
    assert_eq!(text(&reply.body, "/data/1/id"), "g");
    assert_eq!(text(&reply.body, "/first_id"), "f");
    assert_eq!(text(&reply.body, "/last_id"), "g");
    let reply = call(&state, Some(&caller()), "/files?limit=1").await;
    assert_eq!(reply.status, StatusCode::OK, "/files?limit=1");
    assert_eq!(text(&reply.body, "/data/1/id"), "g");
    assert_eq!(text(&reply.body, "/first_id"), "f");
    assert_eq!(text(&reply.body, "/last_id"), "g");
    let reply = call(&state, Some(&caller()), "/files?limit=10000&after=f").await;
    assert_eq!(reply.status, StatusCode::OK, "/files?limit=10000&after=f");
    assert_eq!(text(&reply.body, "/data/1/id"), "g");
    assert_eq!(text(&reply.body, "/first_id"), "f");
    assert_eq!(text(&reply.body, "/last_id"), "g");
    let recorded = sdk.answers();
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
    let state = Setup::new(Arc::new(Sdk::default()))
        .with_pre_call(Arc::clone(&limit_pre_call))
        .state();
    let reply = call(&state, Some(&caller()), "/files?limit=0").await;
    assert_envelope(
        &reply,
        StatusCode::BAD_REQUEST,
        "invalid_request_error",
        Some("limit"),
        "400",
    );
    assert_eq!(
        text(&reply.body, "/error/message"),
        "Invalid 'limit': integer below minimum value. Expected a value >= 1, but got 0 instead."
    );
    let reply = call(&state, Some(&caller()), "/files?limit=10001").await;
    assert_envelope(
        &reply,
        StatusCode::BAD_REQUEST,
        "invalid_request_error",
        Some("limit"),
        "400",
    );
    assert_eq!(
        text(&reply.body, "/error/message"),
        "Invalid 'limit': integer above maximum value. Expected a value <= 10000, but got 10001 instead."
    );
    let reply = call(&state, Some(&caller()), "/files?limit=abc").await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(text(&reply.body, "/detail/0/loc/0"), "query");
    assert_eq!(text(&reply.body, "/detail/0/loc/1"), "limit");
    assert_eq!(text(&reply.body, "/detail/0/type"), "int_parsing");
    assert_eq!(text(&reply.body, "/detail/0/input"), "abc");
    assert!(reply.body.pointer("/error").is_none());
    assert!(limit_pre_call.calls().is_empty());

    let sdk = Arc::new(Sdk::replying(Some(listing_reply(listing))));
    let state = Setup::new(Arc::clone(&sdk))
        .requiring_managed_files()
        .state();
    let reply = call(&state, Some(&caller()), "/files").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(sdk.answers().len(), 1);
}

#[tokio::test]
async fn list_target_selection() {
    let listing = FileListing::Files(vec![file(FILE)]);
    let grants = Arc::new(Grants::default());
    let sdk = Arc::new(Sdk::replying(Some(listing_reply(listing.clone()))));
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

    let state = Setup::new(Arc::new(Sdk::default()))
        .with_catalog(catalog(&[(
            "a",
            credentials("openai", "sk-a", "https://a.mock"),
        )]))
        .state();
    let reply = call(&state, Some(&caller()), "/files?target_model_names=a%2Cb").await;
    assert_envelope(
        &reply,
        StatusCode::BAD_REQUEST,
        "invalid_request_error",
        None,
        "400",
    );
    assert_eq!(text(&reply.body, "/error/message"), TARGET_NAMES_MESSAGE);
    let reply = call(&state, Some(&caller()), "/files?target_model_names=a%2C").await;
    assert_envelope(
        &reply,
        StatusCode::BAD_REQUEST,
        "invalid_request_error",
        None,
        "400",
    );
    assert_eq!(text(&reply.body, "/error/message"), TARGET_NAMES_MESSAGE);

    let state = Setup::new(Arc::new(Sdk::default())).state();
    let reply = call(&state, Some(&caller()), "/files?target_model_names=a").await;
    assert_envelope(
        &reply,
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_server_error",
        None,
        "500",
    );
    assert_eq!(
        text(&reply.body, "/error/message"),
        ROUTER_NOT_INITIALIZED_MESSAGE
    );

    let grants = Arc::new(Grants::default());
    let sdk = Arc::new(Sdk::replying(Some(listing_reply(listing.clone()))));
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

    let sdk = Arc::new(Sdk::replying(Some(listing_reply(listing.clone()))));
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
    let reply = call(&state, Some(&caller()), "/files?purpose=").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        sdk.answers().last().and_then(|call| call.purpose.clone()),
        Some(String::new())
    );

    let path_sdk = Arc::new(Sdk::replying(Some(listing_reply(listing.clone()))));
    let path_state = Setup::new(Arc::clone(&path_sdk))
        .with_catalog(catalog(&[(
            "gpt-4o",
            credentials("openai", "sk-team", "https://team.mock"),
        )]))
        .state();
    let reply = call(
        &path_state,
        Some(&caller()),
        "/openai/v1/files?custom_llm_provider=zzz",
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        path_sdk.answers()[0].kwargs.custom_llm_provider.0,
        String::from("openai")
    );
}

#[tokio::test]
async fn list_page_and_hooks() {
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

    let state = Setup::new(Arc::new(Sdk::replying(Some(listing_reply(
        FileListing::Files(Vec::new()),
    )))))
    .state();
    let reply = call(&state, Some(&caller()), "/files").await;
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

    let state = Setup::new(Arc::new(Sdk::replying(Some(listing_reply(
        FileListing::Page(Box::new(page(PAGE))),
    )))))
    .state();
    let reply = call(&state, Some(&caller()), "/files").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(text(&reply.body, "/object"), "list");
    assert_eq!(text(&reply.body, "/first_id"), "f");
    assert_eq!(
        reply.body.pointer("/has_more").and_then(JsonValue::as_bool),
        Some(true)
    );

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

    let hooks = Arc::new(Hooks::replacing(ListedResponse::Built(built_page(vec![
        file(SECOND),
    ]))));
    let state = Setup::new(Arc::new(Sdk::replying(Some(listing_reply(
        FileListing::Files(vec![file(FILE)]),
    )))))
    .with_hooks(Arc::clone(&hooks))
    .state();
    let reply = call(&state, Some(&caller()), "/files").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(text(&reply.body, "/data/0/id"), "f");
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
    let state = Setup::new(Arc::new(Sdk::replying(Some(hidden_reply)))).state();
    let reply = call(&state, Some(&caller()), "/files/f").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(header(&reply, "x-litellm-model-id"), "d");
    assert_eq!(header(&reply, "x-litellm-cache-key"), "c");
    assert_eq!(
        header(&reply, "x-litellm-model-api-base"),
        "https://mock.test/v1"
    );
    assert_eq!(header(&reply, "x-litellm-version"), VERSION);
    assert_eq!(header(&reply, "content-type"), "application/json");

    let owner = context(r#"{"api_key":"sk-test","allowed_model_region":"eu"}"#);
    let reply = call(&state, Some(&owner), "/files/f").await;
    assert_eq!(header(&reply, "x-litellm-model-region"), "eu");

    let state = Setup::new(Arc::new(Sdk::replying(Some(file_reply(file(FILE)))))).state();
    let reply = call(&state, Some(&caller()), "/files/f").await;
    assert!(!reply.headers.contains_key("x-litellm-model-id"));
    assert!(!reply.headers.contains_key("x-litellm-cache-key"));
    assert!(!reply.headers.contains_key("x-litellm-model-api-base"));
    assert_eq!(header(&reply, "x-litellm-version"), VERSION);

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

    let state = Setup::new(Arc::new(Sdk::failing(FileReadFailure::Http {
        status: 403,
        detail: String::from("forbidden"),
    })))
    .state();
    let reply = call(&state, Some(&caller()), "/files/f").await;
    assert_envelope(
        &reply,
        StatusCode::FORBIDDEN,
        "permission_error",
        None,
        "403",
    );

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

    let list_failure = FileReadFailure::Proxy(Box::new(ProxyException::new(ProxyExceptionInit {
        message: String::from("kept"),
        error_type: String::from("permission_error"),
        param: Some(String::from("None")),
        code: ExceptionCode::Status(403),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })));
    let state = Setup::new(Arc::new(Sdk::failing(list_failure))).state();
    let reply = call(&state, Some(&caller()), "/files").await;
    assert_envelope(
        &reply,
        StatusCode::FORBIDDEN,
        "permission_error",
        None,
        "403",
    );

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
