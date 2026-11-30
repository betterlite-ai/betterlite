use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderValue, Method, StatusCode};
use betterlite_core::api::request_body::{ParsedBody, RequestBodyInput};
use rstest::rstest;
use tracing::Level;

use super::support::{
    FakeProcessor, FakeRouter, FakeTokens, auth, body_json, caller_response, capture_async_logs,
    captured, deps, json, json_object, request,
};
use crate::bedrock_llm_route::{BedrockRouteInput, BedrockRouter, bedrock_llm_proxy_route};

const AUTH: &str = r#"{"api_key": "sk-test", "user_id": "user-1"}"#;

fn extension(cached_body: Option<ParsedBody>) -> RequestBodyInput {
    RequestBodyInput {
        method: String::from("POST"),
        route_path: String::from("/bedrock/model/direct-model/invoke"),
        headers: BTreeMap::from([(
            String::from("content-type"),
            String::from("application/json"),
        )]),
        query_params: BTreeMap::new(),
        body: br#"{"marker":"extension"}"#.to_vec(),
        client_requested_model: None,
        cached_body,
        form_fields: None,
    }
}

#[rstest]
#[case::count_tokens_invalid_json("/count_tokens", "{not json")]
#[case::direct_invalid_json("/model/direct-model/invoke", "{not json")]
#[case::array_body("/model/direct-model/invoke", "[1,2]")]
#[tokio::test]
async fn an_invalid_body_answers_400_before_the_count_check_and_the_dispatch(
    #[case] endpoint: &str,
    #[case] body: &str,
) {
    let auth = auth(AUTH);
    let processor = FakeProcessor::done();
    let tokens = FakeTokens::answering(json("{}"));
    let hop: Arc<dyn BedrockRouter> = Arc::new(FakeRouter::new(&[], Vec::new()));
    let deps = deps(&processor, &tokens, Some(hop));
    let input = BedrockRouteInput {
        endpoint,
        request: request("POST", "/bedrock/x", body),
        response: caller_response(),
        auth: &auth,
    };
    let response = bedrock_llm_proxy_route(input, None, &deps).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{endpoint}");
    assert!(tokens.calls().is_empty(), "{endpoint}");
    assert!(processor.take_calls().is_empty(), "{endpoint}");
}

#[tokio::test]
async fn a_count_endpoint_reaches_the_backend_before_model_extraction() {
    let auth = auth(AUTH);
    let processor = FakeProcessor::done();
    let tokens = FakeTokens::answering(json(r#"{"inputTokens":3}"#));
    let hop: Arc<dyn BedrockRouter> = Arc::new(FakeRouter::new(&[], Vec::new()));
    let deps = deps(&processor, &tokens, Some(hop));
    // /count_tokens carries no model segment, so a successful count proves extraction never ran
    let input = BedrockRouteInput {
        endpoint: "/count_tokens",
        request: request(
            "POST",
            "/bedrock/count_tokens",
            r#"{"model":"anthropic.claude-v2"}"#,
        ),
        response: caller_response(),
        auth: &auth,
    };
    let response = bedrock_llm_proxy_route(input, None, &deps).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_json(response).await, json(r#"{"inputTokens":3}"#));
    let calls = tokens.calls();
    assert_eq!(calls[0].resolved_model, "anthropic.claude-v2");
    assert!(processor.take_calls().is_empty());
}

#[tokio::test]
async fn an_extraction_error_answers_400_with_the_endpoint_error_text() {
    let auth = auth(AUTH);
    let processor = FakeProcessor::done();
    let tokens = FakeTokens::answering(json("{}"));
    let hop: Arc<dyn BedrockRouter> = Arc::new(FakeRouter::new(&[], Vec::new()));
    let deps = deps(&processor, &tokens, Some(hop));
    let input = BedrockRouteInput {
        endpoint: "no-model-here",
        request: request("POST", "/bedrock/no-model-here", "{}"),
        response: caller_response(),
        auth: &auth,
    };
    let response = bedrock_llm_proxy_route(input, None, &deps).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json(response).await,
        json(
            r#"{"detail": {"error": "'model' keyword not found and unable to extract model from endpoint. Expected format: /model/{modelId}/{action}. Got: no-model-here"}}"#
        )
    );
    assert!(processor.take_calls().is_empty());
}

#[tokio::test]
async fn a_known_router_model_takes_the_router_path() {
    let auth = auth(AUTH);
    let processor = FakeProcessor::done();
    let tokens = FakeTokens::answering(json("{}"));
    let hop: Arc<dyn BedrockRouter> = Arc::new(FakeRouter::new(&["router-model"], Vec::new()));
    let catalog: &dyn BedrockRouter = hop.as_ref();
    let deps = deps(&processor, &tokens, Some(Arc::clone(&hop)));
    let input = BedrockRouteInput {
        endpoint: "/model/router-model/invoke",
        request: request(
            "POST",
            "/bedrock/model/router-model/invoke",
            r#"{"prompt":"hi"}"#,
        ),
        response: caller_response(),
        auth: &auth,
    };
    let response = bedrock_llm_proxy_route(input, Some(catalog), &deps)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let calls = processor.take_calls();
    assert_eq!(
        calls[0].record.get("model"),
        Some(&json(r#""router-model""#))
    );
    assert_eq!(
        calls[0].record.get("data"),
        Some(&json(r#"{"prompt":"hi"}"#))
    );
    assert_eq!(calls[0].model.as_deref(), Some("router-model"));
    assert!(tokens.calls().is_empty());
}

#[tokio::test]
async fn an_unknown_model_takes_the_direct_record_without_a_model_key() {
    let auth = auth(AUTH);
    let processor = FakeProcessor::done();
    let tokens = FakeTokens::answering(json("{}"));
    let hop: Arc<dyn BedrockRouter> = Arc::new(FakeRouter::new(&["other-model"], Vec::new()));
    let catalog: &dyn BedrockRouter = hop.as_ref();
    let deps = deps(&processor, &tokens, Some(Arc::clone(&hop)));
    let input = BedrockRouteInput {
        endpoint: "/model/direct-model/converse",
        request: request(
            "POST",
            "/bedrock/model/direct-model/converse",
            r#"{"prompt":"hi"}"#,
        ),
        response: caller_response(),
        auth: &auth,
    };
    let response = bedrock_llm_proxy_route(input, Some(catalog), &deps)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let calls = processor.take_calls();
    let keys: Vec<&str> = calls[0].record.keys().map(String::as_str).collect();
    assert_eq!(keys, ["method", "endpoint", "data", "custom_llm_provider"]);
    assert_eq!(calls[0].record.get("method"), Some(&json(r#""POST""#)));
    assert_eq!(
        calls[0].record.get("endpoint"),
        Some(&json(r#""/model/direct-model/converse""#))
    );
    assert_eq!(
        calls[0].record.get("data"),
        Some(&json(r#"{"prompt":"hi"}"#))
    );
    assert!(calls[0].router.is_some());
    assert!(tokens.calls().is_empty());
}

#[tokio::test]
async fn the_direct_path_logs_the_model_and_forwards_the_callers_response() {
    let auth = auth(AUTH);
    let processor = FakeProcessor::done();
    let tokens = FakeTokens::answering(json("{}"));
    let hop: Arc<dyn BedrockRouter> = Arc::new(FakeRouter::new(&["other-model"], Vec::new()));
    let catalog: &dyn BedrockRouter = hop.as_ref();
    let deps = deps(&processor, &tokens, Some(Arc::clone(&hop)));
    let input = BedrockRouteInput {
        endpoint: "/model/direct-model/converse",
        request: request(
            "POST",
            "/bedrock/model/direct-model/converse",
            r#"{"prompt":"hi"}"#,
        ),
        response: caller_response(),
        auth: &auth,
    };
    let (response, lines) = capture_async_logs(async {
        bedrock_llm_proxy_route(input, Some(catalog), &deps)
            .await
            .unwrap()
    })
    .await;
    let expected = "Bedrock passthrough: Using direct Bedrock model 'direct-model' for endpoint '/model/direct-model/converse'";
    assert!(
        captured(&lines, Level::DEBUG)
            .iter()
            .any(|line| line.contains(expected))
    );
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let calls = processor.take_calls();
    assert_eq!(calls[0].model.as_deref(), Some("direct-model"));
    let headers = &calls[0].response_headers;
    assert_eq!(
        headers.get("x-caller"),
        Some(&HeaderValue::from_static("yes"))
    );
    assert!(tokens.calls().is_empty());
}

#[tokio::test]
async fn without_a_catalog_a_known_model_still_takes_the_direct_record() {
    let auth = auth(AUTH);
    let processor = FakeProcessor::done();
    let tokens = FakeTokens::answering(json("{}"));
    let hop: Arc<dyn BedrockRouter> = Arc::new(FakeRouter::new(&["direct-model"], Vec::new()));
    let deps = deps(&processor, &tokens, Some(hop));
    let input = BedrockRouteInput {
        endpoint: "/model/direct-model/invoke",
        request: request("POST", "/bedrock/model/direct-model/invoke", "{}"),
        response: caller_response(),
        auth: &auth,
    };
    let response = bedrock_llm_proxy_route(input, None, &deps).await.unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let calls = processor.take_calls();
    assert!(calls[0].record.get("model").is_none());
    assert_eq!(calls[0].model.as_deref(), Some("direct-model"));
    assert!(calls[0].router.is_some());
}

#[tokio::test]
async fn a_buffered_read_keeps_the_callers_content_type() {
    let auth = auth(AUTH);
    let processor = FakeProcessor::done();
    let tokens = FakeTokens::answering(json("{}"));
    let hop: Arc<dyn BedrockRouter> = Arc::new(FakeRouter::new(&[], Vec::new()));
    let deps = deps(&processor, &tokens, Some(hop));
    let form_request = Request::builder()
        .method(Method::from_bytes(b"POST").unwrap())
        .uri("/bedrock/model/direct-model/invoke")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from("model=direct-model&prompt=hi"))
        .unwrap();
    let input = BedrockRouteInput {
        endpoint: "/model/direct-model/invoke",
        request: form_request,
        response: caller_response(),
        auth: &auth,
    };
    let response = bedrock_llm_proxy_route(input, None, &deps).await.unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let calls = processor.take_calls();
    assert_eq!(
        calls[0].record.get("data"),
        Some(&json(r#"{"model":"direct-model","prompt":"hi"}"#))
    );
}

#[tokio::test]
async fn a_cached_body_is_used_instead_of_the_stream() {
    let auth = auth(AUTH);
    let processor = FakeProcessor::done();
    let tokens = FakeTokens::answering(json("{}"));
    let hop: Arc<dyn BedrockRouter> = Arc::new(FakeRouter::new(&[], Vec::new()));
    let deps = deps(&processor, &tokens, Some(hop));
    let mut cached_request = request(
        "POST",
        "/bedrock/model/direct-model/invoke",
        r#"{"marker":"stream"}"#,
    );
    let cached = ParsedBody::from_client_body(json_object(r#"{"marker":"cached"}"#));
    cached_request
        .extensions_mut()
        .insert(extension(Some(cached)));
    let input = BedrockRouteInput {
        endpoint: "/model/direct-model/invoke",
        request: cached_request,
        response: caller_response(),
        auth: &auth,
    };
    bedrock_llm_proxy_route(input, None, &deps).await.unwrap();
    let calls = processor.take_calls();
    assert_eq!(
        calls[0].record.get("data"),
        Some(&json(r#"{"marker":"cached"}"#))
    );
}

#[tokio::test]
async fn an_uncached_body_is_read_from_the_stream() {
    let auth = auth(AUTH);
    let processor = FakeProcessor::done();
    let tokens = FakeTokens::answering(json("{}"));
    let hop: Arc<dyn BedrockRouter> = Arc::new(FakeRouter::new(&[], Vec::new()));
    let deps = deps(&processor, &tokens, Some(hop));
    let mut stream_request = request(
        "POST",
        "/bedrock/model/direct-model/invoke",
        r#"{"marker":"stream"}"#,
    );
    stream_request.extensions_mut().insert(extension(None));
    let input = BedrockRouteInput {
        endpoint: "/model/direct-model/invoke",
        request: stream_request,
        response: caller_response(),
        auth: &auth,
    };
    bedrock_llm_proxy_route(input, None, &deps).await.unwrap();
    let calls = processor.take_calls();
    assert_eq!(
        calls[0].record.get("data"),
        Some(&json(r#"{"marker":"stream"}"#))
    );
}
