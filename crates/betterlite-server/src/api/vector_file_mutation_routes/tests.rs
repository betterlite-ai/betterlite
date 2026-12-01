#![cfg(test)]

pub(crate) mod support;

use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_models::decisions::Json;

use self::support::{build, call, state_with};
use crate::api::vector_file_routes::tests::support::{
    Catalog, Checker, Processor, Setup, context, encoded, header, json, object, proxy_failure,
    settings, store,
};
use crate::pre_call::failure::PreCallFailure;
use crate::pre_call::route_type::RouteType;

const UNIFIED_FILE: &str = "litellm_proxy:file;unified_id,u1;target_model_names,m1,m2;llm_output_file_id, file_a ;llm_output_file_model_id,openai/gpt-4o";
const UNAUTHORIZED: &str = r#"{"error":{"message":"the API key is not valid","type":"auth_error","param":"None","code":"401"}}"#;
const INVALID_BODY: &str = r#"{"error":{"message":"the request body is not valid JSON","type":"invalid_request_error","param":"request_body","code":"400"}}"#;
const RAW_ID_DETAIL: &str = "Raw provider file ids cannot be used when require_managed_files is enabled in litellm_settings. Use the LiteLLM managed file id returned when the file was created.";
const NO_CHECKER_DETAIL: &str = "Managed resource ownership validation is unavailable.";
const FILE_DENIAL: &str = "User does not have permission to call vector store file endpoint vs_a. Ask your administrator to add the necessary permissions to your API key/Team.";
const STORE_DENIAL: &str = "Access denied: You do not have permission to access this vector store";
const RESTRICTED: &str = r#"{"metadata":{"allowed_vector_store_indexes":[{"index_name":"vs_other","index_permissions":["read"]}]}}"#;
const FILE_REPLY: &str = r#"{"id":"file_a","object":"vector_store.file","vector_store_id":"vs_a","status":"in_progress"}"#;
const DELETE_REPLY: &str = r#"{"id":"file_a","object":"vector_store.file.deleted","deleted":true}"#;
const ROUTED_REPLY: &str =
    r#"{"id":"file_a","file_id":"file_a","object":"vector_store.file","vector_store_id":"vs_a"}"#;
const PATH_DATA: &str =
    r#"{"vector_store_id":"vs_a","file_id":"file_a","custom_llm_provider":"openai"}"#;
const CREATE_DATA: &str = r#"{"vector_store_id":"vs_a","file_id":"file_a","attributes":{"tag":"x"},"chunking_strategy":{"type":"auto"},"custom_llm_provider":"openai"}"#;
const UPDATE_DATA: &str = r#"{"vector_store_id":"vs_a","file_id":"file_a","attributes":{"tag":"x"},"custom_llm_provider":"openai"}"#;
const NULL_ATTRIBUTES_DATA: &str = r#"{"vector_store_id":"vs_a","file_id":"file_a","attributes":null,"custom_llm_provider":"openai"}"#;
const NULL_PROVIDER_DATA: &str =
    r#"{"vector_store_id":"vs_a","file_id":"file_a","custom_llm_provider":null}"#;
const BOGUS_PROVIDER_DATA: &str =
    r#"{"vector_store_id":"vs_a","file_id":"file_a","custom_llm_provider":"bogus"}"#;
const STORE_DATA: &str = r#"{"vector_store_id":"vs_a","file_id":"file_a","model":"store-model","api_key":"sk-store","custom_llm_provider":"openai"}"#;
const ROUTED_DATA: &str = r#"{"vector_store_id":"vs_a","file_id":"file_a","model":"m1","api_key":"sk-store","custom_llm_provider":"openai"}"#;
const ROUTED_KEY_DATA: &str = r#"{"vector_store_id":"vs_a","file_id":"file_a","model":"m1","api_key":"sk-m1","custom_llm_provider":"openai"}"#;
const MISSING_PROVIDER_BODY: &str = r#"{"error":{"message":"provider file not found","type":"not_found_error","param":null,"code":"404"}}"#;
const LIMITED_PROVIDER_BODY: &str =
    r#"{"error":{"message":"slow down","type":"rate_limit_error","param":null,"code":"429"}}"#;

fn detail_body(detail: &str) -> Json {
    json(&format!(r#"{{"detail":"{detail}"}}"#))
}

// both create aliases read the body, put the path store id on top and reach the provider unchanged
#[tokio::test]
async fn attach_file_aliases() {
    let processor = Arc::new(Processor::replying(FILE_REPLY));
    let state = build(Setup::plain(Arc::clone(&processor)));
    let caller = context("{}");
    let payload = r#"{"vector_store_id":"wrong","file_id":"file_a","attributes":{"tag":"x"},"chunking_strategy":{"type":"auto"}}"#;
    let provider_data = object(CREATE_DATA);
    for uri in ["/v1/vector_stores/vs_a/files", "/vector_stores/vs_a/files"] {
        let answer = call(&state, Some(&caller), "POST", uri, payload, &[]).await;
        assert_eq!(answer.status, StatusCode::OK, "{uri}");
        assert_eq!(answer.body, json(FILE_REPLY), "{uri}");
        assert!(!answer.headers.contains_key("content-disposition"), "{uri}");
        let recorded = processor.calls().last().unwrap().clone();
        assert_eq!(recorded.data, provider_data, "{uri}");
        assert_eq!(
            recorded.route_type,
            RouteType::VectorStoreFileCreate,
            "{uri}"
        );
        assert_eq!(recorded.model, None, "{uri}");
        assert_eq!(recorded.settings, settings(), "{uri}");
    }
    absent_and_null_file_ids_skip_the_requirement().await;
    create_overlays_access_store_after_routing().await;
}

// update takes both ids from the path; delete starts from the two path ids and never reads a body
#[tokio::test]
async fn update_and_delete_path_ids() {
    let processor = Arc::new(Processor::replying(FILE_REPLY));
    let state = build(Setup::plain(Arc::clone(&processor)));
    let caller = context("{}");
    let payload = r#"{"file_id":"wrong","vector_store_id":"wrong","attributes":{"tag":"x"}}"#;
    let provider_data = object(UPDATE_DATA);
    for uri in [
        "/v1/vector_stores/vs_a/files/file_a",
        "/vector_stores/vs_a/files/file_a",
    ] {
        let answer = call(&state, Some(&caller), "POST", uri, payload, &[]).await;
        assert_eq!(answer.status, StatusCode::OK, "{uri}");
        assert_eq!(answer.body, json(FILE_REPLY), "{uri}");
        assert!(!answer.headers.contains_key("content-disposition"), "{uri}");
        let recorded = processor.calls().last().unwrap().clone();
        assert_eq!(recorded.data, provider_data, "{uri}");
        assert_eq!(
            recorded.route_type,
            RouteType::VectorStoreFileUpdate,
            "{uri}"
        );
    }
    update_attributes_arrive_unchanged().await;
    delete_ignores_body_and_query().await;
}

// the provider chain: store overlay, data, header, query, body, then openai; unknown values skip the index gate
#[tokio::test]
async fn mutation_provider_precedence() {
    registry_provider_beats_header_and_query().await;
    provider_chain_without_registry().await;
    provider_null_and_unknown_values().await;
    managed_id_restored_in_reply().await;
    empty_file_id_is_not_restored().await;
}

// require_managed_files decides whether a raw id reaches the provider at all
#[tokio::test]
async fn mutation_managed_requirement() {
    raw_ids_allowed_by_default().await;
    raw_ids_rejected_on_every_alias().await;
    absent_and_null_file_ids_skip_the_requirement().await;
    unified_id_without_checker_is_500().await;
    ownership_checker_decides_unified_ids().await;
    store_access_precedes_managed_requirement().await;
}

// authentication, body decoding, provider failures and the headers the reply keeps
#[tokio::test]
async fn mutation_auth_body_and_provider_errors() {
    auth_rejects_every_alias().await;
    malformed_body_is_a_request_body_error().await;
    form_body_reaches_the_processor().await;
    provider_failures_keep_status_and_headers().await;
    success_keeps_processor_headers().await;
    routed_credentials_reach_provider().await;
}

// create only calls the managed-file helper when the key is present, and a null id is no id
async fn absent_and_null_file_ids_skip_the_requirement() {
    let processor = Arc::new(Processor::replying("{}"));
    let state = state_with(Arc::clone(&processor), None, None, true, None);
    let caller = context("{}");
    let cases = [
        (
            r#"{"vector_store_id":"wrong"}"#,
            r#"{"vector_store_id":"vs_a","custom_llm_provider":"openai"}"#,
        ),
        (
            r#"{"file_id":null}"#,
            r#"{"vector_store_id":"vs_a","file_id":null,"custom_llm_provider":"openai"}"#,
        ),
    ];
    for (payload, expected) in cases {
        let answer = call(
            &state,
            Some(&caller),
            "POST",
            "/vector_stores/vs_a/files",
            payload,
            &[],
        )
        .await;
        assert_eq!(answer.status, StatusCode::OK, "{payload}");
        assert_eq!(
            processor.calls().last().unwrap().data,
            object(expected),
            "{payload}"
        );
    }
}

// the access-returned store overlays the routed credentials; a second registry read would see the text and answer 500
async fn create_overlays_access_store_after_routing() {
    let unified = encoded(UNIFIED_FILE);
    let processor = Arc::new(Processor::replying(r#"{"id":"file_a"}"#));
    let state = state_with(
        Arc::clone(&processor),
        Some(Catalog::with(&[("m1", r#"{"api_key":"sk-m1"}"#)])),
        None,
        false,
        Some(vec![store(
            r#"{"vector_store_id":"vs_a","litellm_params":"{\"model\":\"store-model\",\"api_key\":\"sk-store\"}"}"#,
        )]),
    );
    let caller = context("{}");
    let payload = format!(r#"{{"file_id":"{unified}"}}"#);
    let answer = call(
        &state,
        Some(&caller),
        "POST",
        "/v1/vector_stores/vs_a/files",
        &payload,
        &[],
    )
    .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(processor.calls().last().unwrap().data, object(STORE_DATA));
}

// a missing or null attributes key reaches the processor as it arrived
async fn update_attributes_arrive_unchanged() {
    let processor = Arc::new(Processor::replying("{}"));
    let state = build(Setup::plain(Arc::clone(&processor)));
    let caller = context("{}");
    let cases = [
        ("{}", PATH_DATA),
        (r#"{"attributes":null}"#, NULL_ATTRIBUTES_DATA),
    ];
    for (payload, expected) in cases {
        let answer = call(
            &state,
            Some(&caller),
            "POST",
            "/v1/vector_stores/vs_a/files/file_a",
            payload,
            &[],
        )
        .await;
        assert_eq!(answer.status, StatusCode::OK, "{payload}");
        assert_eq!(
            processor.calls().last().unwrap().data,
            object(expected),
            "{payload}"
        );
    }
}

// the delete aliases read no body, so ids in the query or the payload never reach the provider
async fn delete_ignores_body_and_query() {
    let processor = Arc::new(Processor::replying(DELETE_REPLY));
    let state = build(Setup::plain(Arc::clone(&processor)));
    let caller = context("{}");
    let cases = [
        (
            "/v1/vector_stores/vs_a/files/file_a?file_id=wrong&vector_store_id=wrong",
            "",
        ),
        (
            "/vector_stores/vs_a/files/file_a?file_id=wrong&vector_store_id=wrong",
            "",
        ),
        (
            "/v1/vector_stores/vs_a/files/file_a",
            r#"{"file_id":"wrong","vector_store_id":"wrong","attributes":{"tag":"dropped"}}"#,
        ),
    ];
    for (uri, payload) in cases {
        let answer = call(&state, Some(&caller), "DELETE", uri, payload, &[]).await;
        assert_eq!(answer.status, StatusCode::OK, "{uri}");
        assert_eq!(answer.body, json(DELETE_REPLY), "{uri}");
        assert!(!answer.headers.contains_key("content-disposition"), "{uri}");
        let recorded = processor.calls().last().unwrap().clone();
        assert_eq!(recorded.data, object(PATH_DATA), "{uri}");
        assert_eq!(
            recorded.route_type,
            RouteType::VectorStoreFileDelete,
            "{uri}"
        );
        assert_eq!(recorded.model, None, "{uri}");
    }
}

// the registry store's provider wins over the header and the query
async fn registry_provider_beats_header_and_query() {
    let processor = Arc::new(Processor::replying("{}"));
    let state = state_with(
        Arc::clone(&processor),
        None,
        None,
        false,
        Some(vec![store(
            r#"{"vector_store_id":"vs_a","custom_llm_provider":"openai"}"#,
        )]),
    );
    let caller = context("{}");
    let uri = "/v1/vector_stores/vs_a/files?custom_llm_provider=bedrock";
    let payload = r#"{"file_id":"file_a"}"#;
    let headers = [("custom-llm-provider", "azure")];
    let answer = call(&state, Some(&caller), "POST", uri, payload, &headers).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(processor.calls().last().unwrap().data, object(PATH_DATA));
}

// without a registry, a truthy body provider beats the header, the header beats the query, and openai is last
async fn provider_chain_without_registry() {
    let processor = Arc::new(Processor::replying("{}"));
    let state = build(Setup::plain(Arc::clone(&processor)));
    let caller = context("{}");
    let azure: &[(&str, &str)] = &[("custom-llm-provider", "azure")];
    let bedrock: &[(&str, &str)] = &[("custom-llm-provider", "bedrock")];
    let none: &[(&str, &str)] = &[];
    let cases = [
        (
            r#"{"file_id":"file_a","custom_llm_provider":"azure"}"#,
            bedrock,
            "?custom_llm_provider=bedrock",
            "azure",
        ),
        (r#"{"file_id":"file_a"}"#, azure, "", "azure"),
        (
            r#"{"file_id":"file_a"}"#,
            none,
            "?custom_llm_provider=bedrock",
            "bedrock",
        ),
        (r#"{"file_id":"file_a"}"#, none, "", "openai"),
    ];
    for (payload, headers, query, expected) in cases {
        let uri = format!("/vector_stores/vs_a/files{query}");
        let answer = call(&state, Some(&caller), "POST", &uri, payload, headers).await;
        assert_eq!(answer.status, StatusCode::OK, "{uri}");
        let data = object(&format!(
            r#"{{"vector_store_id":"vs_a","file_id":"file_a","custom_llm_provider":"{expected}"}}"#
        ));
        assert_eq!(processor.calls().last().unwrap().data, data, "{uri}");
    }
}

// a present null resolves openai for the check yet stays null in the data; an unknown provider skips the check
async fn provider_null_and_unknown_values() {
    let processor = Arc::new(Processor::replying("{}"));
    let state = build(Setup::plain(Arc::clone(&processor)));
    let caller = context("{}");
    let restricted = context(RESTRICTED);
    let uri = "/v1/vector_stores/vs_a/files";
    let null_payload = r#"{"file_id":"file_a","custom_llm_provider":null}"#;
    let denied = call(&state, Some(&restricted), "POST", uri, null_payload, &[]).await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
    assert_eq!(denied.body, detail_body(FILE_DENIAL));
    let forwarded = call(&state, Some(&caller), "POST", uri, null_payload, &[]).await;
    assert_eq!(forwarded.status, StatusCode::OK);
    assert_eq!(
        processor.calls().last().unwrap().data,
        object(NULL_PROVIDER_DATA)
    );
    let bogus_payload = r#"{"file_id":"file_a","custom_llm_provider":"bogus"}"#;
    let unknown = call(&state, Some(&restricted), "POST", uri, bogus_payload, &[]).await;
    assert_eq!(unknown.status, StatusCode::OK);
    assert_eq!(
        processor.calls().last().unwrap().data,
        object(BOGUS_PROVIDER_DATA)
    );
}

// a routed id comes back as the caller sent it, in both response id fields, on update and delete
async fn managed_id_restored_in_reply() {
    let unified = encoded(UNIFIED_FILE);
    let processor = Arc::new(Processor::replying(ROUTED_REPLY));
    let state = state_with(
        Arc::clone(&processor),
        Some(Catalog::with(&[("m1", r#"{"api_key":"sk-m1"}"#)])),
        None,
        false,
        Some(vec![store(
            r#"{"vector_store_id":"vs_a","litellm_params":{"api_key":"sk-store"}}"#,
        )]),
    );
    let caller = context("{}");
    let uri = format!("/v1/vector_stores/vs_a/files/{unified}");
    for (method, payload) in [("POST", "{}"), ("DELETE", "")] {
        let answer = call(&state, Some(&caller), method, &uri, payload, &[]).await;
        assert_eq!(answer.status, StatusCode::OK, "{method}");
        assert_eq!(
            answer.body,
            json(&format!(
                r#"{{"id":"{unified}","file_id":"{unified}","object":"vector_store.file","vector_store_id":"vs_a"}}"#
            )),
            "{method}"
        );
        assert_eq!(
            processor.calls().last().unwrap().data,
            object(ROUTED_DATA),
            "{method}"
        );
    }
}

// a present but empty file_id still routes the model, and its falsey id never rewrites the reply ids
async fn empty_file_id_is_not_restored() {
    let processor = Arc::new(Processor::replying(ROUTED_REPLY));
    let state = state_with(
        Arc::clone(&processor),
        Some(Catalog::with(&[("m1", r#"{"api_key":"sk-m1"}"#)])),
        None,
        false,
        None,
    );
    let caller = context("{}");
    let answer = call(
        &state,
        Some(&caller),
        "POST",
        "/v1/vector_stores/vs_a/files",
        r#"{"file_id":"","model":"m1"}"#,
        &[],
    )
    .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.body, json(ROUTED_REPLY));
    assert_eq!(
        processor.calls().last().unwrap().data,
        object(
            r#"{"vector_store_id":"vs_a","file_id":"","model":"m1","api_key":"sk-m1","custom_llm_provider":"openai"}"#
        )
    );
}

// the routed deployment's key goes upstream, not the proxy caller's
async fn routed_credentials_reach_provider() {
    let unified = encoded(UNIFIED_FILE);
    let processor = Arc::new(Processor::replying("{}"));
    let state = state_with(
        Arc::clone(&processor),
        Some(Catalog::with(&[("m1", r#"{"api_key":"sk-m1"}"#)])),
        None,
        false,
        None,
    );
    let caller = context("{}");
    let uri = format!("/vector_stores/vs_a/files/{unified}");
    let answer = call(&state, Some(&caller), "POST", &uri, "{}", &[]).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(
        processor.calls().last().unwrap().data,
        object(ROUTED_KEY_DATA)
    );
}

async fn raw_ids_allowed_by_default() {
    let processor = Arc::new(Processor::replying("{}"));
    let state = state_with(Arc::clone(&processor), None, None, false, None);
    let caller = context("{}");
    let payload = r#"{"file_id":"file_a"}"#;
    let answer = call(
        &state,
        Some(&caller),
        "POST",
        "/v1/vector_stores/vs_a/files",
        payload,
        &[],
    )
    .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(processor.calls().len(), 1);
}

async fn raw_ids_rejected_on_every_alias() {
    let processor = Arc::new(Processor::replying("{}"));
    let state = state_with(Arc::clone(&processor), None, None, true, None);
    let caller = context("{}");
    let detail = detail_body(RAW_ID_DETAIL);
    let requests = [
        (
            "POST",
            "/v1/vector_stores/vs_a/files",
            r#"{"file_id":"file_a"}"#,
        ),
        (
            "POST",
            "/vector_stores/vs_a/files",
            r#"{"file_id":"file_a"}"#,
        ),
        ("POST", "/v1/vector_stores/vs_a/files/file_a", "{}"),
        ("POST", "/vector_stores/vs_a/files/file_a", "{}"),
        ("DELETE", "/v1/vector_stores/vs_a/files/file_a", ""),
        ("DELETE", "/vector_stores/vs_a/files/file_a", ""),
    ];
    for (method, uri, payload) in requests {
        let answer = call(&state, Some(&caller), method, uri, payload, &[]).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{method} {uri}");
        assert_eq!(answer.body, detail, "{method} {uri}");
    }
    assert!(processor.calls().is_empty());
}

async fn unified_id_without_checker_is_500() {
    let unified = encoded(UNIFIED_FILE);
    let state = state_with(Arc::new(Processor::replying("{}")), None, None, true, None);
    let caller = context("{}");
    let uri = format!("/v1/vector_stores/vs_a/files/{unified}");
    let answer = call(&state, Some(&caller), "POST", &uri, "{}", &[]).await;
    assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(answer.body, detail_body(NO_CHECKER_DETAIL));
}

async fn ownership_checker_decides_unified_ids() {
    let unified = encoded(UNIFIED_FILE);
    let uri = format!("/vector_stores/vs_a/files/{unified}");
    let caller = context("{}");
    let allowed = state_with(
        Arc::new(Processor::replying("{}")),
        Some(Catalog::with(&[("m1", r#"{"api_key":"sk-m1"}"#)])),
        Some(Arc::new(Checker { allow: true })),
        true,
        None,
    );
    let granted = call(&allowed, Some(&caller), "POST", &uri, "{}", &[]).await;
    assert_eq!(granted.status, StatusCode::OK);
    let refused_state = state_with(
        Arc::new(Processor::replying("{}")),
        Some(Catalog::with(&[("m1", r#"{"api_key":"sk-m1"}"#)])),
        Some(Arc::new(Checker { allow: false })),
        true,
        None,
    );
    let refused = call(&refused_state, Some(&caller), "DELETE", &uri, "", &[]).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert_eq!(
        refused.body,
        detail_body("The caller does not have access to this managed file id.")
    );
}

// store access runs before the managed-file requirement, so it answers first
async fn store_access_precedes_managed_requirement() {
    let state = state_with(
        Arc::new(Processor::replying("{}")),
        None,
        None,
        true,
        Some(vec![store(r#"{"vector_store_id":"vs_a","team_id":"t1"}"#)]),
    );
    let caller = context("{}");
    let answer = call(
        &state,
        Some(&caller),
        "DELETE",
        "/vector_stores/vs_a/files/file_a",
        "",
        &[],
    )
    .await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
    assert_eq!(answer.body, detail_body(STORE_DENIAL));
}

async fn auth_rejects_every_alias() {
    let processor = Arc::new(Processor::replying("{}"));
    let state = build(Setup::plain(Arc::clone(&processor)));
    let aliases = [
        ("POST", "/v1/vector_stores/vs_a/files"),
        ("POST", "/vector_stores/vs_a/files"),
        ("POST", "/v1/vector_stores/vs_a/files/file_a"),
        ("POST", "/vector_stores/vs_a/files/file_a"),
        ("DELETE", "/v1/vector_stores/vs_a/files/file_a"),
        ("DELETE", "/vector_stores/vs_a/files/file_a"),
    ];
    for (method, uri) in aliases {
        let answer = call(&state, None, method, uri, "{}", &[]).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{method} {uri}");
        assert_eq!(answer.body, json(UNAUTHORIZED), "{method} {uri}");
    }
    assert!(processor.calls().is_empty());
}

async fn malformed_body_is_a_request_body_error() {
    let processor = Arc::new(Processor::replying("{}"));
    let state = build(Setup::plain(Arc::clone(&processor)));
    let caller = context("{}");
    for uri in [
        "/v1/vector_stores/vs_a/files",
        "/vector_stores/vs_a/files/file_a",
    ] {
        let answer = call(&state, Some(&caller), "POST", uri, "{", &[]).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{uri}");
        assert_eq!(answer.body, json(INVALID_BODY), "{uri}");
    }
    assert!(processor.calls().is_empty());
}

// the content-type header picks the decoder: a urlencoded body reaches the processor as its fields
async fn form_body_reaches_the_processor() {
    let processor = Arc::new(Processor::replying("{}"));
    let state = build(Setup::plain(Arc::clone(&processor)));
    let caller = context("{}");
    let payload = "file_id=file_a&attributes=tag";
    let headers = [("content-type", "application/x-www-form-urlencoded")];
    let answer = call(
        &state,
        Some(&caller),
        "POST",
        "/v1/vector_stores/vs_a/files",
        payload,
        &headers,
    )
    .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(
        processor.calls().last().unwrap().data,
        object(
            r#"{"vector_store_id":"vs_a","file_id":"file_a","attributes":"tag","custom_llm_provider":"openai"}"#
        )
    );
}

// provider failures keep their status, type, code and headers
async fn provider_failures_keep_status_and_headers() {
    let caller = context("{}");
    let uri = "/v1/vector_stores/vs_a/files/file_a";
    let missing_state = build(Setup::plain(Arc::new(Processor::failing(
        PreCallFailure::Proxy(proxy_failure(
            "provider file not found",
            "not_found_error",
            404,
        )),
    ))));
    let missing = call(&missing_state, Some(&caller), "DELETE", uri, "", &[]).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert_eq!(missing.body, json(MISSING_PROVIDER_BODY));
    let limited_state = build(Setup::plain(Arc::new(
        Processor::failing(PreCallFailure::RateLimited(proxy_failure(
            "slow down",
            "rate_limit_error",
            429,
        )))
        .with_failure_headers(&[("retry-after", "4")]),
    )));
    let payload = r#"{"attributes":{"tag":"x"}}"#;
    let limited = call(&limited_state, Some(&caller), "POST", uri, payload, &[]).await;
    assert_eq!(limited.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(header(&limited, "retry-after"), "4");
    assert_eq!(limited.body, json(LIMITED_PROVIDER_BODY));
}

// a successful reply keeps the processor's headers under a JSON content type
async fn success_keeps_processor_headers() {
    let caller = context("{}");
    let state = build(Setup::plain(Arc::new(
        Processor::replying(r#"{"id":"file_a"}"#).with_headers(&[("x-litellm-call-id", "call-1")]),
    )));
    let payload = r#"{"file_id":"file_a"}"#;
    let answer = call(
        &state,
        Some(&caller),
        "POST",
        "/vector_stores/vs_a/files",
        payload,
        &[],
    )
    .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(header(&answer, "x-litellm-call-id"), "call-1");
    assert_eq!(header(&answer, "content-type"), "application/json");
}
