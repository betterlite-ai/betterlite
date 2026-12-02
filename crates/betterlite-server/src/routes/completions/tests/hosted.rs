use super::*;

const HOSTED_CHAT_STREAM: &str = concat!(
    "data: {\"id\":\"chunk-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"upstream\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"answer\"},\"finish_reason\":\"stop\"}]}\n\n",
    "data: [DONE]\n\n",
);

#[tokio::test]
async fn text_endpoint_platforms_stay_unavailable() {
    for (name, slug) in [
        (
            "fireworks",
            "fireworks_ai/accounts/fireworks/models/llama-v3p1-8b-instruct",
        ),
        (
            "together",
            "together_ai/meta-llama/Llama-3.3-70B-Instruct-Turbo",
        ),
    ] {
        let source = format!(
            "model_list:\n  - model_name: hosted-text\n    litellm_params: {{model: {slug}, api_base: 'http://127.0.0.1:1/v1', api_key: oracle-key}}\n"
        );
        let state = state_for(&config(&source));
        let request = Request::post("/v1/completions")
            .header("content-type", "application/json")
            .header("authorization", "Bearer oracle-master")
            .body(Body::from(r#"{"model":"hosted-text","prompt":"hello"}"#))
            .expect("request");
        let response = routes(&state)
            .oneshot(request)
            .await
            .expect("route response");
        assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED, "{name}");
        let body = to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("response body");
        let value: serde_json::Value = serde_json::from_slice(&body).expect("error json");
        let error_type = value
            .get("error")
            .and_then(|error| error.get("type"))
            .expect("error type");
        assert_eq!(error_type, "UnavailableAdapter", "{name}");
    }
}

#[tokio::test]
async fn hosted_text_completion_streams_use_the_gateway_runtime() {
    for (name, model) in [
        ("groq", "groq/llama-3.1-8b-instant"),
        ("perplexity", "perplexity/sonar"),
        ("nvidia_nim", "nvidia_nim/nvidia/nemotron-4-340b-instruct"),
        ("cloudflare", "cloudflare/@cf/meta/llama-3.1-8b-instruct"),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let address = listener.local_addr().expect("address");
        let source = format!(
            "model_list:\n  - model_name: hosted-text\n    litellm_params: {{model: {model}, api_base: 'http://{address}/v1', api_key: oracle-key}}\n"
        );
        let loaded = ConfigLoader {
            lookup: BTreeMap::from([(String::from("CLOUDFLARE_ACCOUNT_ID"), String::from("acct"))]),
        }
        .load(&source)
        .expect("hosted config");
        let state = state_for(&loaded);
        let answered = answered(
            state,
            listener,
            "/v1/completions",
            r#"{"model":"hosted-text","prompt":"hello","stream":true}"#,
            (200, HOSTED_CHAT_STREAM),
        )
        .await;
        assert_eq!(answered.status, StatusCode::OK, "{name}: {}", answered.raw);
        assert!(answered.raw.contains("answer"), "{name}: {}", answered.raw);
        if name == "cloudflare" {
            assert!(
                answered.sent.contains("/openai/deployments/"),
                "{name}: {}",
                answered.sent
            );
        } else {
            assert!(
                answered.sent.contains("/chat/completions"),
                "{name}: {}",
                answered.sent
            );
        }
        assert!(
            answered.sent.contains("\"stream\":true"),
            "{name}: {}",
            answered.sent
        );
    }
}
