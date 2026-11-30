#![cfg(test)]

mod support;

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use rstest::rstest;

use self::support::{
    Catalog, Checker, Grants, Processor, Setup, build, call, call_with, context, encoded, header,
    json, object, proxy_failure, settings, store,
};
use crate::api::vector_file_routes::state::VectorFileRoutesState;
use crate::pre_call::failure::PreCallFailure;
use crate::pre_call::route_type::RouteType;

const UNIFIED_FILE: &str = "litellm_proxy:file;unified_id,u1;target_model_names,m1,m2;llm_output_file_id, file_a ;llm_output_file_model_id,openai/gpt-4o";
const UNAUTHORIZED: &str = r#"{"error":{"message":"the API key is not valid","type":"auth_error","param":"None","code":"401"}}"#;
const RAW_ID_DETAIL: &str = "Raw provider file ids cannot be used when require_managed_files is enabled in litellm_settings. Use the LiteLLM managed file id returned when the file was created.";
const NO_CHECKER_DETAIL: &str = "Managed resource ownership validation is unavailable.";

fn unified_state(reply: &str) -> (Arc<VectorFileRoutesState<Catalog, Grants>>, Arc<Processor>) {
    let processor = Arc::new(Processor::replying(reply));
    let state = build(Setup {
        catalog: Some(Catalog::with(&[("m1", r#"{"api_key":"sk-m1"}"#)])),
        grants: Grants::default(),
        checker: None,
        require_managed_files: false,
        registry: Some(vec![store(
            r#"{"vector_store_id":"vs_a","litellm_params":{"api_key":"sk-store"}}"#,
        )]),
        processor: Arc::clone(&processor),
    });
    (state, processor)
}

fn detail_body(detail: &str) -> Json {
    json(&format!(r#"{{"detail":"{detail}"}}"#))
}

// ProxyModelNotFoundError and the router check carry {"error": <text>} as the detail
fn nested_detail_body(detail: &str) -> Json {
    json(&format!(r#"{{"detail":{{"error":"{detail}"}}}}"#))
}

async fn assert_missing_bearer(state: &Arc<VectorFileRoutesState<Catalog, Grants>>, path: &str) {
    let reply = call(state, None, path).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{path}");
    assert_eq!(reply.body, json(UNAUTHORIZED), "{path}");
}

#[tokio::test]
async fn file_list_query_and_routing() {
    let processor = Arc::new(Processor::replying(
        r#"{"object":"list","data":[{"id":"file_a"}],"has_more":false}"#,
    ));
    let state = build(Setup::plain(Arc::clone(&processor)));
    let caller = context("{}");
    let query = "?vector_store_id=wrong&after=&before=file_z&limit=7&order=asc&filter=completed";
    let expected = object(
        r#"{"vector_store_id":"vs_a","after":"","before":"file_z","limit":"7","order":"asc","filter":"completed","custom_llm_provider":"openai"}"#,
    );
    let page = json(r#"{"object":"list","data":[{"id":"file_a"}],"has_more":false}"#);
    let versioned = call(
        &state,
        Some(&caller),
        &format!("/v1/vector_stores/vs_a/files{query}"),
    )
    .await;
    assert_eq!(versioned.status, StatusCode::OK);
    assert_eq!(versioned.body, page);
    assert!(!versioned.headers.contains_key("content-disposition"));
    let versioned_call = processor.calls().last().unwrap().clone();
    assert_eq!(versioned_call.data, expected);
    assert_eq!(versioned_call.route_type, RouteType::VectorStoreFileList);
    assert_eq!(versioned_call.model, None);
    assert_eq!(versioned_call.settings, settings());
    let bare = call(
        &state,
        Some(&caller),
        &format!("/vector_stores/vs_a/files{query}"),
    )
    .await;
    assert_eq!(bare.status, StatusCode::OK);
    assert_eq!(bare.body, page);
    assert!(!bare.headers.contains_key("content-disposition"));
    let bare_call = processor.calls().last().unwrap().clone();
    assert_eq!(bare_call.data, expected);
    assert_eq!(bare_call.route_type, RouteType::VectorStoreFileList);
    assert_eq!(bare_call.model, None);
    assert_eq!(bare_call.settings, settings());
}

#[tokio::test]
async fn file_list_repeated_limit_and_no_defaults() {
    let processor = Arc::new(Processor::replying("{}"));
    let state = build(Setup::plain(Arc::clone(&processor)));
    let caller = context("{}");
    call(
        &state,
        Some(&caller),
        "/vector_stores/vs_a/files?limit=1&limit=bad",
    )
    .await;
    let data = processor.calls().last().unwrap().data.clone();
    assert_eq!(data.get("limit"), Some(&Json::Text("bad".to_owned())));
    assert!(!data.contains_key("after"));
    call(&state, Some(&caller), "/vector_stores/vs_a/files").await;
    assert_eq!(
        processor.calls().last().unwrap().data,
        object(r#"{"vector_store_id":"vs_a","custom_llm_provider":"openai"}"#)
    );
}

#[tokio::test]
async fn file_list_model_query_beats_header_and_authorizes() {
    let processor = Arc::new(Processor::replying("{}"));
    let state = build(Setup {
        catalog: Some(Catalog::with(&[("m1", r#"{"api_key":"sk-m1"}"#)])),
        grants: Grants::default(),
        checker: None,
        require_managed_files: false,
        registry: None,
        processor: Arc::clone(&processor),
    });
    let caller = context("{}");
    call_with(
        &state,
        Some(&caller),
        "/vector_stores/vs_a/files?model=m1",
        "",
        &[("x-litellm-model", "m2")],
    )
    .await;
    assert_eq!(
        processor.calls().last().unwrap().data,
        object(
            r#"{"vector_store_id":"vs_a","model":"m1","api_key":"sk-m1","custom_llm_provider":"openai"}"#
        )
    );
    assert_eq!(state.grants.asked(), vec![String::from("m1")]);
}

#[tokio::test]
async fn file_list_api_key_empty_bypasses_fallback() {
    let processor = Arc::new(Processor::replying("{}"));
    let state = build(Setup {
        catalog: Some(Catalog::with(&[("m1", r#"{"api_key":"sk-m1"}"#)])),
        grants: Grants::default(),
        checker: None,
        require_managed_files: false,
        registry: None,
        processor: Arc::clone(&processor),
    });
    let caller = context("{}");
    call(
        &state,
        Some(&caller),
        "/v1/vector_stores/vs_a/files?model=m1&api_key=",
    )
    .await;
    assert_eq!(
        processor.calls().last().unwrap().data,
        object(
            r#"{"vector_store_id":"vs_a","model":"m1","api_key":"","custom_llm_provider":"openai"}"#
        )
    );
    assert!(state.grants.asked().is_empty());
}

#[tokio::test]
async fn file_list_registry_overlay_replaces_query_fields() {
    let processor = Arc::new(Processor::replying("{}"));
    let state = build(Setup {
        catalog: None,
        grants: Grants::default(),
        checker: None,
        require_managed_files: false,
        registry: Some(vec![store(
            r#"{"vector_store_id":"vs_a","custom_llm_provider":"openai","litellm_params":{"api_key":"sk-store"}}"#,
        )]),
        processor: Arc::clone(&processor),
    });
    let caller = context("{}");
    call(
        &state,
        Some(&caller),
        "/vector_stores/vs_a/files?api_key=sk-query&limit=3",
    )
    .await;
    assert_eq!(
        processor.calls().last().unwrap().data,
        object(
            r#"{"vector_store_id":"vs_a","limit":"3","api_key":"sk-store","custom_llm_provider":"openai"}"#
        )
    );
}

#[tokio::test]
async fn retrieve_and_content_restore_managed_id() {
    let unified = encoded(UNIFIED_FILE);
    let (retrieve_state, retrieve_processor) = unified_state(
        r#"{"id":"file_a","file_id":"file_a","object":"vector_store.file","vector_store_id":"vs_a"}"#,
    );
    let caller = context("{}");
    let reply = call_with(
        &retrieve_state,
        Some(&caller),
        &format!("/v1/vector_stores/vs_a/files/{unified}?file_id=wrong&vector_store_id=wrong"),
        r#"{"file_id":"wrong"}"#,
        &[],
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(!reply.headers.contains_key("content-disposition"));
    assert_eq!(
        reply.body,
        json(&format!(
            r#"{{"id":"{unified}","file_id":"{unified}","object":"vector_store.file","vector_store_id":"vs_a"}}"#
        ))
    );
    let routed = retrieve_processor.calls().last().unwrap().clone();
    assert_eq!(
        routed.data,
        object(
            r#"{"vector_store_id":"vs_a","file_id":"file_a","model":"m1","api_key":"sk-store","custom_llm_provider":"openai"}"#
        )
    );
    assert_eq!(routed.route_type, RouteType::VectorStoreFileRetrieve);
    let (content_state, content_processor) =
        unified_state(r#"{"data":[{"type":"text","text":"hello"}]}"#);
    let content = call(
        &content_state,
        Some(&caller),
        &format!("/vector_stores/vs_a/files/{unified}/content"),
    )
    .await;
    assert_eq!(content.status, StatusCode::OK);
    assert_eq!(
        content.body,
        json(r#"{"data":[{"type":"text","text":"hello"}]}"#)
    );
    assert_eq!(
        content_processor.calls().last().unwrap().data,
        object(
            r#"{"vector_store_id":"vs_a","file_id":"file_a","model":"m1","api_key":"sk-store","custom_llm_provider":"openai"}"#
        )
    );
    assert_eq!(
        content_processor.calls().last().unwrap().route_type,
        RouteType::VectorStoreFileContent
    );
}

#[tokio::test]
async fn raw_file_id_unchanged() {
    let processor = Arc::new(Processor::replying(r#"{"id":"file_a","file_id":"file_a"}"#));
    let state = build(Setup::plain(Arc::clone(&processor)));
    let caller = context("{}");
    let reply = call(&state, Some(&caller), "/v1/vector_stores/vs_a/files/file_a").await;
    assert_eq!(reply.body, json(r#"{"id":"file_a","file_id":"file_a"}"#));
    assert_eq!(
        processor.calls().last().unwrap().data,
        object(r#"{"vector_store_id":"vs_a","file_id":"file_a","custom_llm_provider":"openai"}"#)
    );
}

#[tokio::test]
async fn content_attachment_headers() {
    let processor = Arc::new(
        Processor::replying(r#"{"data":[{"type":"text","text":"hello"}]}"#)
            .with_headers(&[("x-litellm-call-id", "call-1")]),
    );
    let state = build(Setup::plain(Arc::clone(&processor)));
    let caller = context("{}");
    let content = call(
        &state,
        Some(&caller),
        "/v1/vector_stores/vs_a/files/file_a/content",
    )
    .await;
    assert_eq!(content.status, StatusCode::OK);
    assert_eq!(
        content.body,
        json(r#"{"data":[{"type":"text","text":"hello"}]}"#)
    );
    assert_eq!(
        header(&content, "content-disposition"),
        r#"attachment; filename="file_a""#
    );
    assert_eq!(header(&content, "x-content-type-options"), "nosniff");
    assert_eq!(header(&content, "x-litellm-call-id"), "call-1");
    assert_eq!(header(&content, "content-type"), "application/json");
    let retrieve = call(&state, Some(&caller), "/vector_stores/vs_a/files/file_a").await;
    assert!(!retrieve.headers.contains_key("content-disposition"));
    let list = call(&state, Some(&caller), "/vector_stores/vs_a/files").await;
    assert!(!list.headers.contains_key("content-disposition"));
    let (managed_state, _) = unified_state("{}");
    let unified = encoded(UNIFIED_FILE);
    let managed = call(
        &managed_state,
        Some(&caller),
        &format!("/vector_stores/vs_a/files/{unified}/content"),
    )
    .await;
    assert_eq!(managed.status, StatusCode::OK);
    assert_eq!(
        header(&managed, "content-disposition"),
        format!(r#"attachment; filename="{unified}""#)
    );
}

#[rstest]
#[case::quoted("%22a%20b%22", "a b")]
#[case::surrounded("%20%20x%20%20", "x")]
#[case::empty("%22%22", "download")]
#[case::control("%22%5C%0D%0A", "download")]
#[case::backslash("a%5Cb", "ab")]
#[tokio::test]
async fn content_attachment_headers_sanitize(
    #[case] file_id: &'static str,
    #[case] expected: &'static str,
) {
    let state = build(Setup::default());
    let caller = context("{}");
    let reply = call(
        &state,
        Some(&caller),
        &format!("/v1/vector_stores/vs_a/files/{file_id}/content"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{file_id}");
    assert_eq!(
        header(&reply, "content-disposition"),
        format!(r#"attachment; filename="{expected}""#),
        "{file_id}"
    );
}

#[tokio::test]
async fn file_read_auth_and_permission_errors() {
    let processor = Arc::new(Processor::replying("{}"));
    let state = build(Setup::plain(Arc::clone(&processor)));
    assert_missing_bearer(&state, "/v1/vector_stores/vs_a/files").await;
    assert_missing_bearer(&state, "/vector_stores/vs_a/files").await;
    assert_missing_bearer(&state, "/v1/vector_stores/vs_a/files/file_a").await;
    assert_missing_bearer(&state, "/vector_stores/vs_a/files/file_a").await;
    assert_missing_bearer(&state, "/v1/vector_stores/vs_a/files/file_a/content").await;
    assert_missing_bearer(&state, "/vector_stores/vs_a/files/file_a/content").await;
    assert!(processor.calls().is_empty());
}

#[tokio::test]
async fn file_read_permission_denial_before_processing() {
    let processor = Arc::new(Processor::replying("{}"));
    let state = build(Setup::plain(Arc::clone(&processor)));
    let caller = context(
        r#"{"metadata":{"allowed_vector_store_indexes":[{"index_name":"vs_other","index_permissions":["read"]}]}}"#,
    );
    let reply = call(&state, Some(&caller), "/v1/vector_stores/vs_a/files").await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(
        reply.body,
        detail_body(
            "User does not have permission to call vector store file endpoint vs_a. Ask your administrator to add the necessary permissions to your API key/Team."
        )
    );
    assert!(processor.calls().is_empty());
}

#[tokio::test]
async fn invalid_provider_skips_index_checks() {
    let processor = Arc::new(Processor::replying("{}"));
    let state = build(Setup::plain(Arc::clone(&processor)));
    let caller = context(
        r#"{"metadata":{"allowed_vector_store_indexes":[{"index_name":"vs_other","index_permissions":["read"]}]}}"#,
    );
    let reply = call(
        &state,
        Some(&caller),
        "/vector_stores/vs_a/files?custom_llm_provider=bogus",
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        processor.calls().last().unwrap().data,
        object(r#"{"vector_store_id":"vs_a","custom_llm_provider":"bogus"}"#)
    );
}

#[tokio::test]
async fn file_read_processor_error_statuses() {
    let caller = context("{}");
    let missing = build(Setup {
        catalog: None,
        grants: Grants::default(),
        checker: None,
        require_managed_files: false,
        registry: None,
        processor: Arc::new(Processor::failing(PreCallFailure::Proxy(proxy_failure(
            "provider file not found",
            "not_found_error",
            404,
        )))),
    });
    let reply = call(
        &missing,
        Some(&caller),
        "/v1/vector_stores/vs_a/files/file_a",
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(
        reply.body,
        json(
            r#"{"error":{"message":"provider file not found","type":"not_found_error","param":null,"code":"404"}}"#
        )
    );
    let limited = build(Setup {
        catalog: None,
        grants: Grants::default(),
        checker: None,
        require_managed_files: false,
        registry: None,
        processor: Arc::new(
            Processor::failing(PreCallFailure::RateLimited(proxy_failure(
                "slow down",
                "rate_limit_error",
                429,
            )))
            .with_failure_headers(&[("retry-after", "4")]),
        ),
    });
    let reply = call(
        &limited,
        Some(&caller),
        "/v1/vector_stores/vs_a/files/file_a/content",
    )
    .await;
    assert_eq!(reply.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(header(&reply, "retry-after"), "4");
    assert_eq!(
        reply.body,
        json(
            r#"{"error":{"message":"slow down","type":"rate_limit_error","param":null,"code":"429"}}"#
        )
    );
}

#[tokio::test]
async fn attached_read_managed_requirement() {
    let processor = Arc::new(Processor::replying("{}"));
    let state = build(Setup {
        catalog: None,
        grants: Grants::default(),
        checker: None,
        require_managed_files: true,
        registry: None,
        processor: Arc::clone(&processor),
    });
    let caller = context("{}");
    let raw = detail_body(RAW_ID_DETAIL);
    let retrieved = call(&state, Some(&caller), "/v1/vector_stores/vs_a/files/file_a").await;
    assert_eq!(retrieved.status, StatusCode::BAD_REQUEST);
    assert_eq!(retrieved.body, raw);
    let content = call(
        &state,
        Some(&caller),
        "/vector_stores/vs_a/files/file_a/content",
    )
    .await;
    assert_eq!(content.status, StatusCode::BAD_REQUEST);
    assert_eq!(content.body, raw);
    let unified = encoded(UNIFIED_FILE);
    let reply = call(
        &state,
        Some(&caller),
        &format!("/vector_stores/vs_a/files/{unified}"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.body, detail_body(NO_CHECKER_DETAIL));
    assert!(processor.calls().is_empty());
    let listed = call(&state, Some(&caller), "/vector_stores/vs_a/files").await;
    assert_eq!(listed.status, StatusCode::OK);
    assert_eq!(processor.calls().len(), 1);
}

#[tokio::test]
async fn attached_read_managed_checker_decides() {
    let unified = encoded(UNIFIED_FILE);
    let caller = context("{}");
    let denied = build(Setup {
        catalog: Some(Catalog::with(&[("m1", r#"{"api_key":"sk-m1"}"#)])),
        grants: Grants::default(),
        checker: Some(Arc::new(Checker { allow: false })),
        require_managed_files: true,
        registry: None,
        processor: Arc::new(Processor::replying("{}")),
    });
    let reply = call(
        &denied,
        Some(&caller),
        &format!("/v1/vector_stores/vs_a/files/{unified}"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(
        reply.body,
        detail_body("The caller does not have access to this managed file id.")
    );
    let allowed = build(Setup {
        catalog: Some(Catalog::with(&[("m1", r#"{"api_key":"sk-m1"}"#)])),
        grants: Grants::default(),
        checker: Some(Arc::new(Checker { allow: true })),
        require_managed_files: true,
        registry: None,
        processor: Arc::new(Processor::replying("{}")),
    });
    let reply = call(
        &allowed,
        Some(&caller),
        &format!("/vector_stores/vs_a/files/{unified}"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
}

#[tokio::test]
async fn attached_read_raw_id_allowed_by_default() {
    let state = build(Setup::default());
    let caller = context("{}");
    let reply = call(&state, Some(&caller), "/v1/vector_stores/vs_a/files/file_a").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body, json("{}"));
}

#[tokio::test]
async fn file_list_model_hint_router_missing_is_nested_detail() {
    let processor = Arc::new(Processor::replying("{}"));
    let state = build(Setup::plain(Arc::clone(&processor)));
    let caller = context("{}");
    let reply = call(&state, Some(&caller), "/vector_stores/vs_a/files?model=m1").await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.body,
        nested_detail_body("Router not initialized. Cannot use model-based routing.")
    );
    assert_eq!(state.grants.asked(), vec![String::from("m1")]);
    assert!(processor.calls().is_empty());
}

#[rstest]
#[case::list("/vector_stores/vs_a/files")]
#[case::retrieve("/v1/vector_stores/vs_a/files/file_a")]
#[case::content("/v1/vector_stores/vs_a/files/file_a/content")]
#[tokio::test]
async fn registry_store_unreadable_params_answer_internal_error(#[case] uri: &'static str) {
    let processor = Arc::new(Processor::replying("{}"));
    let state = build(Setup {
        catalog: None,
        grants: Grants::default(),
        checker: None,
        require_managed_files: false,
        registry: Some(vec![store(
            r#"{"vector_store_id":"vs_a","litellm_params":5}"#,
        )]),
        processor: Arc::clone(&processor),
    });
    let caller = context("{}");
    let expected =
        json(r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#);
    let reply = call(&state, Some(&caller), uri).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR, "{uri}");
    assert_eq!(reply.body, expected, "{uri}");
    assert!(processor.calls().is_empty());
}

#[rstest]
#[case::list("/v1/vector_stores/vs_a/files")]
#[case::retrieve("/v1/vector_stores/vs_a/files/file_a")]
#[case::content("/v1/vector_stores/vs_a/files/file_a/content")]
#[tokio::test]
async fn team_store_access_denial_stops_every_read_route(#[case] uri: &'static str) {
    let processor = Arc::new(Processor::replying("{}"));
    let state = build(Setup {
        catalog: None,
        grants: Grants::default(),
        checker: None,
        require_managed_files: false,
        registry: Some(vec![store(r#"{"vector_store_id":"vs_a","team_id":"t1"}"#)]),
        processor: Arc::clone(&processor),
    });
    let caller = context("{}");
    let denial =
        detail_body("Access denied: You do not have permission to access this vector store");
    let reply = call(&state, Some(&caller), uri).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{uri}");
    assert_eq!(reply.body, denial, "{uri}");
    assert!(processor.calls().is_empty());
}

#[rstest]
#[case::retrieve("/v1/vector_stores/vs_a/files/file_a")]
#[case::content("/vector_stores/vs_a/files/file_a/content")]
#[tokio::test]
async fn file_read_index_permission_denial_before_processing(#[case] uri: &'static str) {
    let processor = Arc::new(Processor::replying("{}"));
    let state = build(Setup::plain(Arc::clone(&processor)));
    let caller = context(
        r#"{"metadata":{"allowed_vector_store_indexes":[{"index_name":"vs_other","index_permissions":["read"]}]}}"#,
    );
    let denial = detail_body(
        "User does not have permission to call vector store file endpoint vs_a. Ask your administrator to add the necessary permissions to your API key/Team.",
    );
    let reply = call(&state, Some(&caller), uri).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{uri}");
    assert_eq!(reply.body, denial, "{uri}");
    assert!(processor.calls().is_empty());
}

#[tokio::test]
async fn file_list_team_fallback_denial() {
    let processor = Arc::new(Processor::replying("{}"));
    let denial = ProxyException::new(ProxyExceptionInit {
        message: String::from("team model denied"),
        error_type: String::from("proxy_exception"),
        param: None,
        code: ExceptionCode::Status(403),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    });
    let state = build(Setup {
        catalog: Some(Catalog::with(&[(
            "m1",
            r#"{"custom_llm_provider":"openai","api_key":"sk-m1"}"#,
        )])),
        grants: Grants::denying(denial),
        checker: None,
        require_managed_files: false,
        registry: None,
        processor: Arc::clone(&processor),
    });
    let caller = context(r#"{"team_models":["m1"]}"#);
    let reply = call(&state, Some(&caller), "/v1/vector_stores/vs_a/files").await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(
        reply.body,
        json(
            r#"{"error":{"message":"team model denied","type":"proxy_exception","param":null,"code":"403"}}"#
        )
    );
    assert_eq!(state.grants.asked(), vec![String::from("m1")]);
    assert!(processor.calls().is_empty());
}
