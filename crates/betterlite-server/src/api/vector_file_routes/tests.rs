#![cfg(test)]

mod support;

use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_models::decisions::Json;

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
        registry: Some(vec![store(
            r#"{"vector_store_id":"vs_a","litellm_params":{"api_key":"sk-store"}}"#,
        )]),
        processor: Arc::clone(&processor),
        ..Setup::default()
    });
    (state, processor)
}

fn detail_body(detail: &str) -> Json {
    json(&format!(r#"{{"detail":"{detail}"}}"#))
}

#[tokio::test]
async fn file_list_query_and_routing() {
    let processor = Arc::new(Processor::replying(
        r#"{"object":"list","data":[{"id":"file_a"}],"has_more":false}"#,
    ));
    let state = build(Setup {
        processor: Arc::clone(&processor),
        ..Setup::default()
    });
    let caller = context("{}");
    let query = "?vector_store_id=wrong&after=&before=file_z&limit=7&order=asc&filter=completed";
    let expected = object(
        r#"{"vector_store_id":"vs_a","after":"","before":"file_z","limit":"7","order":"asc","filter":"completed","custom_llm_provider":"openai"}"#,
    );
    let page = json(r#"{"object":"list","data":[{"id":"file_a"}],"has_more":false}"#);
    for path in ["/v1/vector_stores/vs_a/files", "/vector_stores/vs_a/files"] {
        let reply = call(&state, Some(&caller), &format!("{path}{query}")).await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.body, page);
        assert!(!reply.headers.contains_key("content-disposition"));
        let calls = processor.calls();
        let last = calls.last().unwrap();
        assert_eq!(last.data, expected);
        assert_eq!(last.route_type, RouteType::VectorStoreFileList);
        assert_eq!(last.model, None);
        assert_eq!(last.settings, settings());
    }
}

#[tokio::test]
async fn file_list_repeated_limit_and_no_defaults() {
    let processor = Arc::new(Processor::replying("{}"));
    let state = build(Setup {
        processor: Arc::clone(&processor),
        ..Setup::default()
    });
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
        processor: Arc::clone(&processor),
        ..Setup::default()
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
        processor: Arc::clone(&processor),
        ..Setup::default()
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
        registry: Some(vec![store(
            r#"{"vector_store_id":"vs_a","custom_llm_provider":"openai","litellm_params":{"api_key":"sk-store"}}"#,
        )]),
        processor: Arc::clone(&processor),
        ..Setup::default()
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
    let state = build(Setup {
        processor: Arc::clone(&processor),
        ..Setup::default()
    });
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
    let state = build(Setup {
        processor: Arc::clone(&processor),
        ..Setup::default()
    });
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

#[tokio::test]
async fn content_attachment_headers_sanitize() {
    let state = build(Setup::default());
    let caller = context("{}");
    let cases = [
        ("%22a%20b%22", "a b"),
        ("%20%20x%20%20", "x"),
        ("%22%22", "download"),
        ("%22%5C%0D%0A", "download"),
        ("a%5Cb", "ab"),
    ];
    for (file_id, expected) in cases {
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
}

#[tokio::test]
async fn file_read_auth_and_permission_errors() {
    let processor = Arc::new(Processor::replying("{}"));
    let state = build(Setup {
        processor: Arc::clone(&processor),
        ..Setup::default()
    });
    let paths = [
        "/v1/vector_stores/vs_a/files",
        "/vector_stores/vs_a/files",
        "/v1/vector_stores/vs_a/files/file_a",
        "/vector_stores/vs_a/files/file_a",
        "/v1/vector_stores/vs_a/files/file_a/content",
        "/vector_stores/vs_a/files/file_a/content",
    ];
    let unauthorized = json(UNAUTHORIZED);
    for path in paths {
        let reply = call(&state, None, path).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{path}");
        assert_eq!(reply.body, unauthorized, "{path}");
    }
    assert!(processor.calls().is_empty());
}

#[tokio::test]
async fn file_read_permission_denial_before_processing() {
    let processor = Arc::new(Processor::replying("{}"));
    let state = build(Setup {
        processor: Arc::clone(&processor),
        ..Setup::default()
    });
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
    let state = build(Setup {
        processor: Arc::clone(&processor),
        ..Setup::default()
    });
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
        processor: Arc::new(Processor::failing(PreCallFailure::Proxy(proxy_failure(
            "provider file not found",
            "not_found_error",
            404,
        )))),
        ..Setup::default()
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
        processor: Arc::new(
            Processor::failing(PreCallFailure::RateLimited(proxy_failure(
                "slow down",
                "rate_limit_error",
                429,
            )))
            .with_failure_headers(&[("retry-after", "4")]),
        ),
        ..Setup::default()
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
        require_managed_files: true,
        processor: Arc::clone(&processor),
        ..Setup::default()
    });
    let caller = context("{}");
    let raw = detail_body(RAW_ID_DETAIL);
    for uri in [
        "/v1/vector_stores/vs_a/files/file_a",
        "/vector_stores/vs_a/files/file_a/content",
    ] {
        let reply = call(&state, Some(&caller), uri).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{uri}");
        assert_eq!(reply.body, raw, "{uri}");
    }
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
        checker: Some(Arc::new(Checker { allow: false })),
        require_managed_files: true,
        ..Setup::default()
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
        checker: Some(Arc::new(Checker { allow: true })),
        require_managed_files: true,
        ..Setup::default()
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
