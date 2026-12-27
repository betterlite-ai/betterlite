#[rstest]
#[case::openai_prefix("openai/sora-2", "sora-2")]
#[case::anthropic_prefix("anthropic/claude-video", "anthropic/claude-video")]
#[case::unprefixed("custom-video-model", "custom-video-model")]
fn endpoint_video_custom_provider_model_handling(#[case] model: &str, #[case] expected: &str) {
    let text = format!(r#"{{"model":"{model}","prompt":"cat","custom_llm_provider":"openai"}}"#);
    let (result, line, _head, body) = call_server(
        "avideo_generation",
        arguments(&text),
        r#"{"id":"vid-1","object":"video","status":"queued"}"#,
    );
    assert!(line.starts_with("POST /v1/videos "), "{line}");
    assert!(body.contains(expected), "{body}");
    let GenericOutcome::Json(Json::Object(fields)) = result.unwrap() else {
        panic!("expected a video object")
    };
    let Some(Json::Text(id)) = fields.get("id") else {
        panic!("expected wrapped id")
    };
    let decoded = decode_video_id_with_provider(id);
    assert_eq!(decoded.video_id, "vid-1");
    assert_eq!(decoded.custom_llm_provider.as_deref(), Some("openai"));
    assert_eq!(decoded.model_id.as_deref(), Some(expected));
}
#[test]
fn endpoint_video_empty_provider_id_default() {
    let server = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            r#"{"id":"vid-1","object":"video","status":"completed"}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let mut args = arguments(
        r#"{"video_id":"video_bGl0ZWxsbTpjdXN0b21fbGxtX3Byb3ZpZGVyOjttb2RlbF9pZDo7dmlkZW9faWQ6dmlkLTE="}"#,
    );
    args.insert("api_key".to_owned(), Json::Text("sk-test".to_owned()));
    args.insert(
        "api_base".to_owned(),
        Json::Text(format!("http://{}/v1", server.address)),
    );
    let GenericOutcome::Json(Json::Object(fields)) = dispatch("avideo_status", args).unwrap()
    else {
        panic!("expected a video object")
    };
    let request = server.finish().unwrap();
    assert!(
        request.line.starts_with("GET /v1/videos/vid-1 "),
        "{}",
        request.line
    );
    let Some(Json::Text(id)) = fields.get("id") else {
        panic!("expected wrapped id")
    };
    let decoded = decode_video_id_with_provider(id);
    assert_eq!(decoded.video_id, "vid-1");
    assert_eq!(decoded.custom_llm_provider.as_deref(), Some("openai"));
}
