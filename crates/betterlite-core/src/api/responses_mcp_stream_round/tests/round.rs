#[tokio::test]
async fn whole_response_base() {
    let mut plain = build("{}", None, Vec::new(), "[]");
    plain.round.base_iterator = Some(BaseIterator::Complete(response("resp_plain", Vec::new())));
    let plain_end = plain
        .round
        .next_step()
        .await
        .expect("a plain whole response ends");
    assert!(matches!(plain_end, RoundStep::Finished));
    assert_eq!(plain.round.phase, Phase::Finished);
    assert!(plain.round.collected_response.is_none());

    let mut quiet = build("{}", None, Vec::new(), AUTO);
    quiet.round.base_iterator = Some(BaseIterator::Complete(response("resp_quiet", Vec::new())));
    let quiet_end = quiet
        .round
        .next_step()
        .await
        .expect("a quiet whole response ends");
    assert!(matches!(quiet_end, RoundStep::Finished));
    assert_eq!(quiet.round.phase, Phase::Finished);
    assert!(quiet.round.base_iterator.is_none());
    assert_eq!(collected_id(&quiet.round), Some("resp_quiet"));
    assert!(quiet.round.collected_response.is_none() || !quiet.round.tool_results_for_response);

    let mut working = build("{}", None, Vec::new(), AUTO);
    working.round.base_iterator = Some(BaseIterator::Complete(response(
        "resp_working",
        vec![function_call("call_1")],
    )));
    let transition = working
        .round
        .next_step()
        .await
        .expect("the whole response defers");
    let RoundStep::ExecuteTools(tool_round) = transition else {
        panic!("auto-execution hands the whole response to B954");
    };
    assert_eq!(tool_round.id, "resp_working");
    assert_eq!(working.round.phase, Phase::ToolExecution);
    let supplied = SuppliedToolRound {
        results: vec![result("call_1")],
        pending_mcp_call_items: vec![pending()],
        follow_up: None,
        failure: None,
    };
    let tool_end = working
        .round
        .advance(supplied)
        .await
        .expect("the whole response round ends");
    assert!(matches!(tool_end, RoundStep::Finished));
    assert!(working.round.collected_response.is_some() && working.round.tool_results_for_response);
    assert_eq!(working.round.output_index_offset, 2_i64);
    assert_eq!(working.round.composed_output.len(), 1);

    let mut orphan = build("{}", None, Vec::new(), "[]");
    orphan.round.stream_error = Some(StreamError {
        status_code: None,
        message: String::from("boom"),
    });
    let frame = orphan
        .round
        .advance(SuppliedToolRound {
            results: Vec::new(),
            pending_mcp_call_items: Vec::new(),
            follow_up: None,
            failure: None,
        })
        .await
        .expect("the orphan advance reports");
    assert_eq!(wire(&frame).as_deref(), Some("error"));
}

fn assert_headers(round: &ResponsesMcpStreamRound) {
    let headers = &round.headers;
    let auth = headers
        .auth_header
        .as_ref()
        .map(secrecy::ExposeSecret::expose_secret);
    assert_eq!(auth, Some("Bearer old"));
    let raw = headers.raw_headers.as_ref().expect("the raw headers");
    assert_eq!(
        raw.get("x-mcp-auth").map(String::as_str),
        Some("Bearer old")
    );
    assert_eq!(
        raw.get("authorization").map(String::as_str),
        Some("Bearer oauth")
    );
    assert_eq!(raw.get("x-client").map(String::as_str), Some("tool"));
    let servers = headers
        .server_auth_headers
        .as_ref()
        .expect("the server headers");
    let alpha = servers.get("alpha").expect("the alpha server");
    let authorization = alpha
        .get("Authorization")
        .map(secrecy::ExposeSecret::expose_secret);
    assert_eq!(authorization, Some("Bearer scoped"));
    let api_key = alpha
        .get("x-api-key")
        .map(secrecy::ExposeSecret::expose_secret);
    assert_eq!(api_key, Some("tool-key"));
    let oauth = headers.oauth2_headers.as_ref().expect("the oauth headers");
    assert_eq!(
        oauth
            .get("Authorization")
            .map(secrecy::ExposeSecret::expose_secret),
        Some("Bearer oauth")
    );
}

#[test]
fn constructor_defaults_and_headers() {
    let defaults = build("{}", None, Vec::new(), "[]");
    assert_defaults(&defaults.round);
    let params = r#"{"secret_fields":{"raw_headers":{"x-mcp-auth":"Bearer old","x-mcp-alpha-authorization":"Bearer scoped","authorization":"Bearer oauth"}},"tools":[{"type":"mcp","headers":{"x-mcp-alpha-x-api-key":"tool-key","x-client":"tool"}}]}"#;
    let merged = build(params, None, Vec::new(), "[]");
    assert_headers(&merged.round);
}

fn assert_defaults(round: &ResponsesMcpStreamRound) {
    assert_metadata_defaults(round);
    assert_counter_defaults(round);
    assert_queue_defaults(round);
    assert_error_defaults(round);
    assert_flag_defaults(round);
}

fn assert_metadata_defaults(round: &ResponsesMcpStreamRound) {
    assert_eq!(round.model, "unknown");
    assert_eq!(round.phase, Phase::InitialResponse);
    assert!(round.litellm_metadata.is_empty());
    assert!(round.custom_llm_provider.is_none());
}

fn assert_counter_defaults(round: &ResponsesMcpStreamRound) {
    assert!(!round.finished);
    assert!(round.is_async);
    assert!(round.mcp_discovery_generated);
    assert_eq!(round.last_sequence_number, 0_i64);
    assert_eq!(round.round_index, 0_i64);
    assert_eq!(round.output_index_offset, 0_i64);
    assert_eq!(round.round_max_output_index, -1_i64);
}

fn assert_queue_defaults(round: &ResponsesMcpStreamRound) {
    assert!(round.headers.raw_headers.is_none());
    assert!(round.mcp_discovery_events.is_empty());
    assert!(round.tool_execution_events.is_empty());
    assert!(round.composed_output.is_empty());
    assert!(round.pending_mcp_call_items.is_empty());
    assert!(round.tool_results.is_empty());
    assert!(round.base_iterator.is_none());
    assert!(round.collected_response.is_none());
}

fn assert_error_defaults(round: &ResponsesMcpStreamRound) {
    assert!(round.initial_creation_error.is_none());
    assert!(round.stream_error.is_none());
    assert!(round.cached_response_id.is_none());
}

fn assert_flag_defaults(round: &ResponsesMcpStreamRound) {
    assert!(!round.should_auto_execute);
    assert!(!round.initial_events_emitted);
    assert!(!round.error_event_emitted);
}

#[test]
fn stream_error_frame() {
    let mut built = build("{}", None, Vec::new(), "[]");
    built.round.last_sequence_number = 8_i64;
    built.round.stream_error = Some(StreamError {
        status_code: Some(502_u16),
        message: String::from("upstream failed"),
    });
    let frame = built.round.make_stream_error_event();
    assert_eq!(field(&frame, "type"), Some(text("error")));
    assert_eq!(field(&frame, "sequence_number"), Some(number(9)));
    let Some(Json::Object(frame_error)) = field(&frame, "error") else {
        panic!("the frame carries an error");
    };
    assert_eq!(frame_error.get("type"), Some(&text("mcp_gateway_error")));
    assert_eq!(frame_error.get("code"), Some(&text("502")));
    assert_eq!(frame_error.get("message"), Some(&text("upstream failed")));
    assert_eq!(frame_error.get("param"), Some(&Json::Null));
    built.round.stream_error = None;
    let fallback = built.round.make_stream_error_event();
    let Some(Json::Object(fallback_error)) = field(&fallback, "error") else {
        panic!("the fallback carries an error");
    };
    assert_eq!(fallback_error.get("code"), Some(&text("internal_error")));
    assert_eq!(
        fallback_error.get("message"),
        Some(&text("MCP gateway stream failed"))
    );
    assert_eq!(field(&fallback, "type"), Some(text("error")));
}

#[tokio::test]
async fn advance_without_a_collected_round_ends_quietly() {
    let mut built = build("{}", None, Vec::new(), "[]");
    let step = built
        .round
        .advance(SuppliedToolRound {
            results: Vec::new(),
            pending_mcp_call_items: Vec::new(),
            follow_up: None,
            failure: None,
        })
        .await
        .expect("a quiet advance");
    assert!(matches!(step, RoundStep::Finished));
    assert!(!built.round.error_event_emitted);
}
