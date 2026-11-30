fn chat_spec() -> InputSpec {
    let mut spec = InputSpec::base();
    spec.url_route = "https://api.cohere.ai/v2/chat".to_owned();
    spec.response_text = r#"{"id":"c1"}"#.to_owned();
    spec.response_body = Some(body_object(r#"{"id":"c1"}"#));
    spec.request_body = map_of(r#"{"messages":[]}"#);
    spec
}

async fn payload_of(
    leaves: &Arc<RecordingLeaves>,
    spec: &InputSpec,
) -> NormalizedPassthroughPayload {
    let dispatcher = ProviderLogDispatcher::new(handlers(leaves));
    let mut inputs = Inputs::new(spec);
    dispatcher
        .normalize_llm_passthrough_logging_payload(inputs.input(spec))
        .await
        .expect("the selected handler logs the call")
}

async fn dispatch(leaves: &Arc<RecordingLeaves>, spec: &InputSpec) {
    payload_of(leaves, spec).await;
}

#[test]
fn adapter_branch_names_are_the_handler_slugs() {
    assert_eq!(branch_name(ProviderBranch::Gemini), "gemini");
    assert_eq!(branch_name(ProviderBranch::Vertex), "vertex");
    assert_eq!(branch_name(ProviderBranch::Anthropic), "anthropic");
    assert_eq!(branch_name(ProviderBranch::Cohere), "cohere");
    assert_eq!(branch_name(ProviderBranch::OpenAi), "openai");
    assert_eq!(branch_name(ProviderBranch::Cursor), "cursor");
    assert_eq!(
        branch_name(ProviderBranch::ComprehendMedical),
        "comprehend_medical"
    );
    assert_eq!(branch_name(ProviderBranch::Tinyfish), "tinyfish");
    assert_eq!(branch_name(ProviderBranch::AzureSpeech), "azure_speech");
    assert_eq!(branch_name(ProviderBranch::Transcribe), "transcribe");
    assert_eq!(branch_name(ProviderBranch::Typesafe), "typesafe");
    assert_eq!(branch_name(ProviderBranch::VertexAiLive), "vertex_ai_live");
    assert_eq!(
        branch_name(ProviderBranch::DeepgramListen),
        "deepgram_listen"
    );
    assert_eq!(branch_name(ProviderBranch::FalAi), "fal_ai");
}

#[tokio::test]
async fn adapter_vertex_ai_live_receives_the_websocket_messages() {
    let leaves = RecordingLeaves::new();
    let mut spec = InputSpec::base();
    spec.url_route = "https://proxy.example/vertex_ai/live".to_owned();
    spec.response_body = Some(body_list(
        r#"[{"usageMetadata":{"promptTokenCount":3}},{"serverContent":{}}]"#,
    ));
    spec.request_body = map_of(r#"{"model":"gemini-live"}"#);
    spec.kwargs = kwargs_of(&[("model", Json::Text("gemini-live".to_owned()))]);
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::VertexAiLive {
            websocket_messages: vec![
                decision_of(r#"{"usageMetadata":{"promptTokenCount":3}}"#),
                decision_of(r#"{"serverContent":{}}"#),
            ],
            url_route: spec.url_route.clone(),
            start_time: spec.start_time.to_rfc3339(),
            end_time: spec.end_time.to_rfc3339(),
            request_body: map_of(r#"{"model":"gemini-live"}"#),
            kwargs: spec.kwargs.clone(),
        }]
    );
}

#[tokio::test]
async fn adapter_vertex_ai_live_sends_no_messages_for_a_non_list_body() {
    let leaves = RecordingLeaves::new();
    let mut spec = InputSpec::base();
    spec.url_route = "https://proxy.example/vertex_ai/live".to_owned();
    spec.response_body = Some(body_object(r#"{"usageMetadata":{"promptTokenCount":3}}"#));
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::VertexAiLive {
            websocket_messages: Vec::new(),
            url_route: spec.url_route.clone(),
            start_time: spec.start_time.to_rfc3339(),
            end_time: spec.end_time.to_rfc3339(),
            request_body: JsonMap::new(),
            kwargs: PassThroughLoggingKwargs::default(),
        }]
    );
}

#[tokio::test]
async fn adapter_gemini_receives_raw_bytes_headers_and_request_body() {
    let leaves = RecordingLeaves::new();
    let mut spec = InputSpec::base();
    spec.url_route =
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-1.5:predictLongRunning"
            .to_owned();
    spec.custom_llm_provider = Some("gemini".to_owned());
    spec.response_text = r#"{"name":"operations/1"}"#.to_owned();
    spec.request_body = map_of(r#"{"contents":[]}"#);
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::Gemini {
            url_route: spec.url_route.clone(),
            response_headers: vec!["content-type".to_owned()],
            response_body: spec.response_text.as_bytes().to_vec(),
            request_body: object_of(r#"{"contents":[]}"#),
            start_time: spec.start_time.to_rfc3339(),
            end_time: spec.end_time.to_rfc3339(),
            kwargs: spec.kwargs.clone(),
        }]
    );
}

#[tokio::test]
async fn adapter_gemini_unread_body_sends_empty_bytes() {
    let leaves = RecordingLeaves::new();
    let mut spec = InputSpec::base();
    spec.url_route =
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-1.5:predictLongRunning"
            .to_owned();
    spec.custom_llm_provider = Some("gemini".to_owned());
    spec.response_text = r#"{"name":"operations/1"}"#.to_owned();
    spec.response_not_read = true;
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::Gemini {
            url_route: spec.url_route.clone(),
            response_headers: vec!["content-type".to_owned()],
            response_body: Vec::new(),
            request_body: object_of("{}"),
            start_time: spec.start_time.to_rfc3339(),
            end_time: spec.end_time.to_rfc3339(),
            kwargs: spec.kwargs.clone(),
        }]
    );
}

#[tokio::test]
async fn adapter_vertex_receives_status_bytes_and_request_body() {
    let leaves = RecordingLeaves::new();
    let mut spec = InputSpec::base();
    spec.url_route = "https://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/l/publishers/google/models/gemini:predict".to_owned();
    spec.status = StatusCode::CREATED;
    spec.response_text = r#"{"predictions":[]}"#.to_owned();
    spec.request_body = map_of(r#"{"instances":[]}"#);
    spec.result = "predicted".to_owned();
    spec.cache_hit = true;
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::Vertex {
            status: 201,
            url_route: spec.url_route.clone(),
            response_headers: vec!["content-type".to_owned()],
            response_body: spec.response_text.as_bytes().to_vec(),
            request_body: Some(map_of(r#"{"instances":[]}"#)),
            result: "predicted".to_owned(),
            start_time: spec.start_time.to_rfc3339(),
            end_time: spec.end_time.to_rfc3339(),
            cache_hit: true,
            kwargs: spec.kwargs.clone(),
        }]
    );
}

#[tokio::test]
async fn adapter_anthropic_receives_status_text_object_body_and_headers() {
    let leaves = RecordingLeaves::new();
    let mut spec = InputSpec::base();
    spec.url_route = "https://api.anthropic.com/v1/messages".to_owned();
    spec.status = StatusCode::TOO_MANY_REQUESTS;
    spec.response_text = r#"{"type":"message","id":"msg-1"}"#.to_owned();
    spec.response_body = Some(body_object(r#"{"type":"message","id":"msg-1"}"#));
    spec.request_body = map_of(r#"{"model":"claude-x"}"#);
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::Anthropic {
            status_code: 429,
            response_headers: vec!["content-type".to_owned()],
            response_text: spec.response_text.clone(),
            response_body: object_of(r#"{"type":"message","id":"msg-1"}"#),
            url_route: spec.url_route.clone(),
            start_time: spec.start_time.to_rfc3339(),
            end_time: spec.end_time.to_rfc3339(),
            request_body: object_of(r#"{"model":"claude-x"}"#),
            kwargs: spec.kwargs.clone(),
        }]
    );
}

#[tokio::test]
async fn adapter_anthropic_list_body_becomes_an_empty_object() {
    let leaves = RecordingLeaves::new();
    let mut spec = InputSpec::base();
    spec.url_route = "https://api.anthropic.com/v1/messages".to_owned();
    spec.response_text = r#"[{"type":"content_block_delta"}]"#.to_owned();
    spec.response_body = Some(body_list(r#"[{"type":"content_block_delta"}]"#));
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::Anthropic {
            status_code: 200,
            response_headers: vec!["content-type".to_owned()],
            response_text: spec.response_text.clone(),
            response_body: object_of("{}"),
            url_route: spec.url_route.clone(),
            start_time: spec.start_time.to_rfc3339(),
            end_time: spec.end_time.to_rfc3339(),
            request_body: object_of("{}"),
            kwargs: spec.kwargs.clone(),
        }]
    );
}

#[tokio::test]
async fn adapter_anthropic_unread_body_records_empty_text() {
    let leaves = RecordingLeaves::new();
    let mut spec = InputSpec::base();
    spec.url_route = "https://api.anthropic.com/v1/messages".to_owned();
    spec.response_text = r#"{"type":"message"}"#.to_owned();
    spec.response_not_read = true;
    spec.response_body = Some(body_object(r#"{"type":"message"}"#));
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::Anthropic {
            status_code: 200,
            response_headers: vec!["content-type".to_owned()],
            response_text: String::new(),
            response_body: object_of(r#"{"type":"message"}"#),
            url_route: spec.url_route.clone(),
            start_time: spec.start_time.to_rfc3339(),
            end_time: spec.end_time.to_rfc3339(),
            request_body: object_of("{}"),
            kwargs: spec.kwargs.clone(),
        }]
    );
}

#[tokio::test]
async fn adapter_cohere_receives_the_chat_arguments() {
    let leaves = RecordingLeaves::new();
    let spec = chat_spec();
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::Chat {
            branch: ProviderBranch::Cohere,
            status: 200,
            body: spec.response_text.as_bytes().to_vec(),
            response_body: object_of(r#"{"id":"c1"}"#),
            url_route: spec.url_route.clone(),
            start_time: spec.start_time.to_rfc3339(),
            end_time: spec.end_time.to_rfc3339(),
            request_body: object_of(r#"{"messages":[]}"#),
            kwargs: Box::new(ResponseLoggingKwargs {
                passthrough_request_body: Some(object_of(r#"{"messages":[]}"#)),
                ..ResponseLoggingKwargs::default()
            }),
        }]
    );
}

#[tokio::test]
async fn adapter_openai_receives_the_chat_arguments() {
    let leaves = RecordingLeaves::new();
    let mut spec = InputSpec::base();
    spec.url_route = "https://api.openai.com/v1/chat/completions".to_owned();
    spec.response_text = r#"{"id":"chat-1"}"#.to_owned();
    spec.response_body = Some(body_object(r#"{"id":"chat-1"}"#));
    spec.request_body = map_of(r#"{"model":"gpt-4"}"#);
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::Chat {
            branch: ProviderBranch::OpenAi,
            status: 200,
            body: spec.response_text.as_bytes().to_vec(),
            response_body: object_of(r#"{"id":"chat-1"}"#),
            url_route: spec.url_route.clone(),
            start_time: spec.start_time.to_rfc3339(),
            end_time: spec.end_time.to_rfc3339(),
            request_body: object_of(r#"{"model":"gpt-4"}"#),
            kwargs: Box::new(ResponseLoggingKwargs {
                passthrough_request_body: Some(object_of(r#"{"model":"gpt-4"}"#)),
                ..ResponseLoggingKwargs::default()
            }),
        }]
    );
}

#[tokio::test]
async fn adapter_chat_splits_typed_kwargs_for_the_leaf() {
    let leaves = RecordingLeaves::new();
    let spec = InputSpec {
        kwargs: kwargs_of(&[
            ("response_cost", decision_of("0.25")),
            ("model", Json::Text("command-r".to_owned())),
            (
                "litellm_params",
                decision_of(r#"{"custom_llm_provider":"cohere"}"#),
            ),
            (
                "standard_logging_object",
                decision_of(r#"{"id":"payload-1"}"#),
            ),
            ("unknown", Json::Bool(true)),
        ]),
        ..chat_spec()
    };
    dispatch(&leaves, &spec).await;
    let seen = leaves.seen();
    let Some(Seen::Chat { kwargs, .. }) = seen.first() else {
        panic!("the Cohere handler reads the chat shape");
    };
    assert_eq!(
        **kwargs,
        ResponseLoggingKwargs {
            response_cost: Some(Decimal::new(25, 2)),
            model: Some("command-r".to_owned()),
            litellm_params: object_of(r#"{"custom_llm_provider":"cohere"}"#),
            standard_logging_object: Some(decision_of(r#"{"id":"payload-1"}"#)),
            passthrough_request_body: Some(object_of(r#"{"messages":[]}"#)),
        }
    );
}

#[tokio::test]
async fn adapter_chat_parses_a_text_response_cost() {
    let leaves = RecordingLeaves::new();
    let spec = InputSpec {
        kwargs: kwargs_of(&[("response_cost", Json::Text("0.75".to_owned()))]),
        ..chat_spec()
    };
    dispatch(&leaves, &spec).await;
    let seen = leaves.seen();
    let Some(Seen::Chat { kwargs, .. }) = seen.first() else {
        panic!("the Cohere handler reads the chat shape");
    };
    assert_eq!(kwargs.response_cost, Some(Decimal::new(75, 2)));
}

#[tokio::test]
async fn adapter_chat_null_values_take_their_defaults() {
    let leaves = RecordingLeaves::new();
    let spec = InputSpec {
        kwargs: kwargs_of(&[
            ("response_cost", Json::Null),
            ("model", Json::Null),
            ("litellm_params", Json::Null),
            ("standard_logging_object", Json::Null),
        ]),
        ..chat_spec()
    };
    let payload = payload_of(&leaves, &spec).await;
    // response_cost stays because a null cannot be read as the leaf's Decimal.
    assert_eq!(payload.kwargs, kwargs_of(&[("response_cost", Json::Null)]));
}

#[tokio::test]
async fn adapter_chat_keeps_untyped_kwargs_in_the_remainder() {
    let leaves = RecordingLeaves::new();
    let spec = InputSpec {
        kwargs: kwargs_of(&[
            ("response_cost", Json::Bool(true)),
            ("model", Json::Null),
            ("litellm_params", decision_of("[]")),
        ]),
        ..chat_spec()
    };
    let payload = payload_of(&leaves, &spec).await;
    assert_eq!(
        payload.kwargs,
        kwargs_of(&[
            ("response_cost", Json::Bool(true)),
            ("litellm_params", decision_of("[]")),
        ])
    );
}

#[tokio::test]
async fn adapter_chat_outcome_puts_the_leaf_kwargs_over_the_remainder() {
    let leaves = RecordingLeaves::with_chat_kwargs(ResponseLoggingKwargs {
        response_cost: Some(Decimal::new(5, 1)),
        model: Some("logged".to_owned()),
        litellm_params: object_of(r#"{"api_base":"x"}"#),
        standard_logging_object: Some(decision_of(r#"{"id":"slo"}"#)),
        passthrough_request_body: None,
    });
    let spec = InputSpec {
        kwargs: kwargs_of(&[
            ("unknown", Json::Bool(true)),
            ("model", Json::Text("caller".to_owned())),
            ("response_cost", decision_of("9")),
        ]),
        ..chat_spec()
    };
    let payload = payload_of(&leaves, &spec).await;
    assert_eq!(
        payload.kwargs,
        kwargs_of(&[
            ("unknown", Json::Bool(true)),
            ("response_cost", decision_of("0.5")),
            ("model", Json::Text("logged".to_owned())),
            ("litellm_params", decision_of(r#"{"api_base":"x"}"#)),
            ("standard_logging_object", decision_of(r#"{"id":"slo"}"#)),
        ])
    );
}

#[tokio::test]
async fn adapter_cursor_receives_method_json_bodies_and_result() {
    let leaves = RecordingLeaves::new();
    let mut spec = InputSpec::base();
    spec.url_route = "https://api.cursor.com/v0/agents".to_owned();
    spec.response_text = r#"{"id":"agent-1"}"#.to_owned();
    spec.response_body = Some(body_object(r#"{"id":"agent-1"}"#));
    spec.request_body = map_of(r#"{"prompt":"hi"}"#);
    spec.result = "created".to_owned();
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::Cursor {
            method: "POST".to_owned(),
            url_route: spec.url_route.clone(),
            response_body: decision_of(r#"{"id":"agent-1"}"#),
            request_body: decision_of(r#"{"prompt":"hi"}"#),
            result: "created".to_owned(),
            start_time: spec.start_time.to_rfc3339(),
            end_time: spec.end_time.to_rfc3339(),
            cache_hit: false,
            kwargs: spec.kwargs.clone(),
        }]
    );
}

#[tokio::test]
async fn adapter_cursor_list_body_becomes_an_empty_object() {
    let leaves = RecordingLeaves::new();
    let mut spec = InputSpec::base();
    spec.url_route = "https://api.cursor.com/v0/agents".to_owned();
    spec.response_body = Some(body_list(r#"[{"id":"agent-1"}]"#));
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::Cursor {
            method: "POST".to_owned(),
            url_route: spec.url_route.clone(),
            response_body: decision_of("{}"),
            request_body: decision_of("{}"),
            result: String::new(),
            start_time: spec.start_time.to_rfc3339(),
            end_time: spec.end_time.to_rfc3339(),
            cache_hit: false,
            kwargs: spec.kwargs.clone(),
        }]
    );
}

#[tokio::test]
async fn adapter_comprehend_medical_receives_headers_and_request_body() {
    let leaves = RecordingLeaves::new();
    let mut spec = InputSpec::base();
    spec.url_route = "https://comprehendmedical.us-east-1.amazonaws.com/".to_owned();
    spec.custom_llm_provider = Some("comprehendmedical".to_owned());
    spec.request_body = map_of(r#"{"Text":"pain"}"#);
    spec.result = "ok".to_owned();
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::ComprehendMedical {
            request_headers: vec!["x-amz-target".to_owned()],
            request_body: decision_of(r#"{"Text":"pain"}"#),
            url_route: spec.url_route.clone(),
            result: "ok".to_owned(),
            start_time: spec.start_time.to_rfc3339(),
            end_time: spec.end_time.to_rfc3339(),
            cache_hit: false,
            kwargs: spec.kwargs.clone(),
        }]
    );
}

#[tokio::test]
async fn adapter_tinyfish_receives_the_object_body() {
    let leaves = RecordingLeaves::new();
    let mut spec = InputSpec::base();
    spec.url_route = "https://example.invalid/run".to_owned();
    spec.custom_llm_provider = Some("tinyfish".to_owned());
    spec.response_body = Some(body_object(r#"{"run_id":"r1"}"#));
    spec.result = "queued".to_owned();
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::Tinyfish {
            response_body: Some(decision_of(r#"{"run_id":"r1"}"#)),
            result: "queued".to_owned(),
            kwargs: spec.kwargs.clone(),
        }]
    );
}

#[tokio::test]
async fn adapter_tinyfish_list_body_becomes_none() {
    let leaves = RecordingLeaves::new();
    let mut spec = InputSpec::base();
    spec.url_route = "https://example.invalid/run".to_owned();
    spec.custom_llm_provider = Some("tinyfish".to_owned());
    spec.response_body = Some(body_list(r#"[{"run_id":"r1"}]"#));
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::Tinyfish {
            response_body: None,
            result: String::new(),
            kwargs: spec.kwargs.clone(),
        }]
    );
}

#[tokio::test]
async fn adapter_azure_speech_receives_raw_bytes_and_no_upload() {
    let leaves = RecordingLeaves::new();
    let mut spec = InputSpec::base();
    spec.url_route = "https://eastus.api.cognitiveservices.azure.com/speech/recognition/conversation/cognitiveservices/v1".to_owned();
    spec.custom_llm_provider = Some("azure_speech".to_owned());
    spec.response_text = r#"{"Duration":10000000,"Offset":0}"#.to_owned();
    spec.response_body = Some(body_object(r#"{"Duration":10000000,"Offset":0}"#));
    spec.request_body = map_of(r#"{"audio":"ignored"}"#);
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::AzureSpeech {
            url_route: spec.url_route.clone(),
            response_body: spec.response_text.as_bytes().to_vec(),
            request_body: None,
            result: String::new(),
            kwargs: spec.kwargs.clone(),
        }]
    );
}

#[tokio::test]
async fn adapter_transcribe_receives_headers_body_and_zero_cost() {
    let leaves = RecordingLeaves::new();
    let mut spec = InputSpec::base();
    spec.url_route = "https://transcribe.us-east-1.amazonaws.com/".to_owned();
    spec.custom_llm_provider = Some("transcribe".to_owned());
    spec.request_body = map_of(r#"{"TranscriptionJobName":"job"}"#);
    spec.result = "ok".to_owned();
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::Transcribe {
            request_headers: vec!["x-amz-target".to_owned()],
            request_body: map_of(r#"{"TranscriptionJobName":"job"}"#),
            url_route: spec.url_route.clone(),
            result: "ok".to_owned(),
            start_time: spec.start_time.to_rfc3339(),
            end_time: spec.end_time.to_rfc3339(),
            cache_hit: false,
            response_cost: "0".to_owned(),
            kwargs: spec.kwargs.clone(),
        }]
    );
}

#[tokio::test]
async fn adapter_typesafe_receives_provider_and_empty_object_default() {
    let leaves = RecordingLeaves::new();
    let mut spec = InputSpec::base();
    spec.url_route = "https://example.invalid/request".to_owned();
    spec.custom_llm_provider = Some("typesafe".to_owned());
    spec.response_body = Some(body_list(r#"[{"model":"m"}]"#));
    spec.request_body = map_of(r#"{"model":"m"}"#);
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::Typesafe {
            response_body: decision_of("{}"),
            request_body: decision_of(r#"{"model":"m"}"#),
            custom_llm_provider: "typesafe".to_owned(),
            url_route: spec.url_route.clone(),
            result: String::new(),
            start_time: spec.start_time.to_rfc3339(),
            end_time: spec.end_time.to_rfc3339(),
            cache_hit: false,
            kwargs: spec.kwargs.clone(),
        }]
    );
}

#[tokio::test]
async fn adapter_typesafe_provider_defaults_to_empty_when_absent() {
    let leaves = RecordingLeaves::new();
    let mut spec = InputSpec::base();
    spec.url_route = "https://example.invalid/request".to_owned();
    spec.response_body = Some(body_object(r#"{"model":"m"}"#));
    spec.request_body = map_of(r#"{"model":"m"}"#);
    let adapter = handlers(&leaves).typesafe;
    let mut inputs = Inputs::new(&spec);
    adapter
        .handle(inputs.input(&spec))
        .await
        .expect("the Typesafe handler logs the call");
    assert_eq!(
        leaves.seen(),
        vec![Seen::Typesafe {
            response_body: decision_of(r#"{"model":"m"}"#),
            request_body: decision_of(r#"{"model":"m"}"#),
            custom_llm_provider: String::new(),
            url_route: spec.url_route.clone(),
            result: String::new(),
            start_time: spec.start_time.to_rfc3339(),
            end_time: spec.end_time.to_rfc3339(),
            cache_hit: false,
            kwargs: spec.kwargs.clone(),
        }]
    );
}

#[tokio::test]
async fn adapter_deepgram_receives_object_members_and_the_upstream_url() {
    let leaves = RecordingLeaves::new();
    let mut spec = InputSpec::base();
    spec.url_route = "https://api.deepgram.com/deepgram/v1/listen".to_owned();
    spec.request_url = "https://api.deepgram.com/deepgram/v1/listen?model=nova-2".to_owned();
    spec.response_body = Some(body_list(r#"[{"type":"Results"},{"type":"Metadata"}]"#));
    spec.kwargs = kwargs_of(&[("user", Json::Text("u".to_owned()))]);
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::Deepgram {
            upstream_url: spec.request_url.clone(),
            messages: vec![
                decision_of(r#"{"type":"Results"}"#),
                decision_of(r#"{"type":"Metadata"}"#),
            ],
            kwargs: spec.kwargs.clone(),
        }]
    );
}

#[tokio::test]
async fn adapter_deepgram_object_body_has_no_messages() {
    let leaves = RecordingLeaves::new();
    let mut spec = InputSpec::base();
    spec.url_route = "https://api.deepgram.com/deepgram/v1/listen".to_owned();
    spec.request_url = "https://api.deepgram.com/deepgram/v1/listen".to_owned();
    spec.response_body = Some(body_object(r#"{"type":"Results"}"#));
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::Deepgram {
            upstream_url: spec.request_url.clone(),
            messages: Vec::new(),
            kwargs: spec.kwargs.clone(),
        }]
    );
}

#[tokio::test]
async fn adapter_fal_ai_receives_the_object_bodies() {
    let leaves = RecordingLeaves::new();
    let mut spec = InputSpec::base();
    spec.url_route = "https://queue.fal.run/fal-ai/flux".to_owned();
    spec.custom_llm_provider = Some("fal_ai".to_owned());
    spec.response_body = Some(body_object(r#"{"request_id":"r1"}"#));
    spec.request_body = map_of(r#"{"prompt":"cat"}"#);
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::Fal {
            url_route: spec.url_route.clone(),
            response_body: decision_of(r#"{"request_id":"r1"}"#),
            request_body: object_of(r#"{"prompt":"cat"}"#),
            kwargs: spec.kwargs.clone(),
        }]
    );
}

#[tokio::test]
async fn adapter_fal_ai_list_body_becomes_an_empty_object() {
    let leaves = RecordingLeaves::new();
    let mut spec = InputSpec::base();
    spec.url_route = "https://queue.fal.run/fal-ai/flux".to_owned();
    spec.custom_llm_provider = Some("fal_ai".to_owned());
    spec.response_body = Some(body_list(r#"[{"request_id":"r1"}]"#));
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::Fal {
            url_route: spec.url_route.clone(),
            response_body: decision_of("{}"),
            request_body: object_of("{}"),
            kwargs: spec.kwargs.clone(),
        }]
    );
}
