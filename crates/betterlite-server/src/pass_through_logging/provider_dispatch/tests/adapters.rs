fn chat_spec() -> InputSpec {
    InputSpec {
        url_route: "https://api.cohere.ai/v2/chat".to_owned(),
        response_text: r#"{"id":"c1"}"#.to_owned(),
        response_body: body_object(r#"{"id":"c1"}"#),
        request_body: map_of(r#"{"messages":[]}"#),
        ..InputSpec::default()
    }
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
async fn adapter_vertex_ai_live_reports_not_built() {
    let spec = InputSpec {
        url_route: "https://proxy.example/vertex_ai/live".to_owned(),
        ..InputSpec::default()
    };
    let mut inputs = Inputs::new(&spec);
    let error = VertexAiLiveAdapter
        .handle(inputs.input(&spec))
        .await
        .expect_err("the Vertex Live handler is not built");
    assert!(matches!(
        error,
        ProviderLogError::NotBuilt {
            branch: "vertex_ai_live"
        }
    ));
}

#[tokio::test]
async fn adapter_gemini_receives_raw_bytes_headers_and_request_body() {
    let leaves = RecordingLeaves::new();
    let spec = InputSpec {
        url_route:
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-1.5:predictLongRunning"
                .to_owned(),
        custom_llm_provider: Some("gemini".to_owned()),
        response_text: r#"{"name":"operations/1"}"#.to_owned(),
        request_body: map_of(r#"{"contents":[]}"#),
        ..InputSpec::default()
    };
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::Gemini {
            url_route: spec.url_route.clone(),
            response_headers: vec!["content-type".to_owned()],
            response_body: spec.response_text.as_bytes().to_vec(),
            request_body: object_of(r#"{"contents":[]}"#),
            kwargs: spec.kwargs.clone(),
        }]
    );
}

#[tokio::test]
async fn adapter_gemini_unread_body_sends_empty_bytes() {
    let leaves = RecordingLeaves::new();
    let spec = InputSpec {
        url_route:
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-1.5:predictLongRunning"
                .to_owned(),
        custom_llm_provider: Some("gemini".to_owned()),
        response_text: r#"{"name":"operations/1"}"#.to_owned(),
        response_not_read: true,
        ..InputSpec::default()
    };
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::Gemini {
            url_route: spec.url_route.clone(),
            response_headers: vec!["content-type".to_owned()],
            response_body: Vec::new(),
            request_body: object_of("{}"),
            kwargs: spec.kwargs.clone(),
        }]
    );
}

#[tokio::test]
async fn adapter_vertex_receives_status_bytes_and_request_body() {
    let leaves = RecordingLeaves::new();
    let spec = InputSpec {
        url_route: "https://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/l/publishers/google/models/gemini:predict".to_owned(),
        status: StatusCode::CREATED,
        response_text: r#"{"predictions":[]}"#.to_owned(),
        request_body: map_of(r#"{"instances":[]}"#),
        result: "predicted".to_owned(),
        cache_hit: true,
        ..InputSpec::default()
    };
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::Vertex {
            status: 201,
            response_headers: vec!["content-type".to_owned()],
            response_body: spec.response_text.as_bytes().to_vec(),
            request_body: Some(map_of(r#"{"instances":[]}"#)),
            result: "predicted".to_owned(),
            cache_hit: true,
            kwargs: spec.kwargs.clone(),
        }]
    );
}

#[tokio::test]
async fn adapter_anthropic_receives_status_text_object_body_and_headers() {
    let leaves = RecordingLeaves::new();
    let spec = InputSpec {
        url_route: "https://api.anthropic.com/v1/messages".to_owned(),
        status: StatusCode::TOO_MANY_REQUESTS,
        response_text: r#"{"type":"message","id":"msg-1"}"#.to_owned(),
        response_body: body_object(r#"{"type":"message","id":"msg-1"}"#),
        request_body: map_of(r#"{"model":"claude-x"}"#),
        ..InputSpec::default()
    };
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::Anthropic {
            status_code: 429,
            response_headers: vec!["content-type".to_owned()],
            response_text: spec.response_text.clone(),
            response_body: object_of(r#"{"type":"message","id":"msg-1"}"#),
            request_body: object_of(r#"{"model":"claude-x"}"#),
            start_time: "2024-01-01T00:00:00+00:00".to_owned(),
            kwargs: spec.kwargs.clone(),
        }]
    );
}

#[tokio::test]
async fn adapter_anthropic_list_body_becomes_an_empty_object() {
    let leaves = RecordingLeaves::new();
    let spec = InputSpec {
        url_route: "https://api.anthropic.com/v1/messages".to_owned(),
        response_text: r#"[{"type":"content_block_delta"}]"#.to_owned(),
        response_body: body_list(r#"[{"type":"content_block_delta"}]"#),
        ..InputSpec::default()
    };
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::Anthropic {
            status_code: 200,
            response_headers: vec!["content-type".to_owned()],
            response_text: spec.response_text.clone(),
            response_body: object_of("{}"),
            request_body: object_of("{}"),
            start_time: "2024-01-01T00:00:00+00:00".to_owned(),
            kwargs: spec.kwargs.clone(),
        }]
    );
}

#[tokio::test]
async fn adapter_anthropic_unread_body_records_empty_text() {
    let leaves = RecordingLeaves::new();
    let spec = InputSpec {
        url_route: "https://api.anthropic.com/v1/messages".to_owned(),
        response_text: r#"{"type":"message"}"#.to_owned(),
        response_not_read: true,
        response_body: body_object(r#"{"type":"message"}"#),
        ..InputSpec::default()
    };
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::Anthropic {
            status_code: 200,
            response_headers: vec!["content-type".to_owned()],
            response_text: String::new(),
            response_body: object_of(r#"{"type":"message"}"#),
            request_body: object_of("{}"),
            start_time: "2024-01-01T00:00:00+00:00".to_owned(),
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
    let spec = InputSpec {
        url_route: "https://api.openai.com/v1/chat/completions".to_owned(),
        response_text: r#"{"id":"chat-1"}"#.to_owned(),
        response_body: body_object(r#"{"id":"chat-1"}"#),
        request_body: map_of(r#"{"model":"gpt-4"}"#),
        ..InputSpec::default()
    };
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::Chat {
            branch: ProviderBranch::OpenAi,
            status: 200,
            body: spec.response_text.as_bytes().to_vec(),
            response_body: object_of(r#"{"id":"chat-1"}"#),
            url_route: spec.url_route.clone(),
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
    assert_eq!(
        payload.kwargs,
        kwargs_of(&[
            ("response_cost", Json::Null),
            ("standard_logging_object", Json::Null),
        ])
    );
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
    let spec = InputSpec {
        url_route: "https://api.cursor.com/v0/agents".to_owned(),
        response_text: r#"{"id":"agent-1"}"#.to_owned(),
        response_body: body_object(r#"{"id":"agent-1"}"#),
        request_body: map_of(r#"{"prompt":"hi"}"#),
        result: "created".to_owned(),
        ..InputSpec::default()
    };
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::Cursor {
            method: "POST".to_owned(),
            response_body: decision_of(r#"{"id":"agent-1"}"#),
            request_body: decision_of(r#"{"prompt":"hi"}"#),
            result: "created".to_owned(),
            cache_hit: false,
            kwargs: spec.kwargs.clone(),
        }]
    );
}

#[tokio::test]
async fn adapter_cursor_list_body_becomes_an_empty_object() {
    let leaves = RecordingLeaves::new();
    let spec = InputSpec {
        url_route: "https://api.cursor.com/v0/agents".to_owned(),
        response_body: body_list(r#"[{"id":"agent-1"}]"#),
        ..InputSpec::default()
    };
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::Cursor {
            method: "POST".to_owned(),
            response_body: decision_of("{}"),
            request_body: decision_of("{}"),
            result: String::new(),
            cache_hit: false,
            kwargs: spec.kwargs.clone(),
        }]
    );
}

#[tokio::test]
async fn adapter_comprehend_medical_receives_headers_and_request_body() {
    let leaves = RecordingLeaves::new();
    let spec = InputSpec {
        url_route: "https://comprehendmedical.us-east-1.amazonaws.com/".to_owned(),
        custom_llm_provider: Some("comprehendmedical".to_owned()),
        request_body: map_of(r#"{"Text":"pain"}"#),
        result: "ok".to_owned(),
        ..InputSpec::default()
    };
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::ComprehendMedical {
            request_headers: vec!["x-amz-target".to_owned()],
            request_body: decision_of(r#"{"Text":"pain"}"#),
            result: "ok".to_owned(),
            cache_hit: false,
            kwargs: spec.kwargs.clone(),
        }]
    );
}

#[tokio::test]
async fn adapter_tinyfish_receives_the_object_body() {
    let leaves = RecordingLeaves::new();
    let spec = InputSpec {
        url_route: "https://example.invalid/run".to_owned(),
        custom_llm_provider: Some("tinyfish".to_owned()),
        response_body: body_object(r#"{"run_id":"r1"}"#),
        result: "queued".to_owned(),
        ..InputSpec::default()
    };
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
    let spec = InputSpec {
        url_route: "https://example.invalid/run".to_owned(),
        custom_llm_provider: Some("tinyfish".to_owned()),
        response_body: body_list(r#"[{"run_id":"r1"}]"#),
        ..InputSpec::default()
    };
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
    let spec = InputSpec {
        url_route: "https://eastus.api.cognitiveservices.azure.com/speech/recognition/conversation/cognitiveservices/v1".to_owned(),
        custom_llm_provider: Some("azure_speech".to_owned()),
        response_text: r#"{"Duration":10000000,"Offset":0}"#.to_owned(),
        response_body: body_object(r#"{"Duration":10000000,"Offset":0}"#),
        request_body: map_of(r#"{"audio":"ignored"}"#),
        ..InputSpec::default()
    };
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::AzureSpeech {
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
    let spec = InputSpec {
        url_route: "https://transcribe.us-east-1.amazonaws.com/".to_owned(),
        custom_llm_provider: Some("transcribe".to_owned()),
        request_body: map_of(r#"{"TranscriptionJobName":"job"}"#),
        result: "ok".to_owned(),
        ..InputSpec::default()
    };
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::Transcribe {
            request_headers: vec!["x-amz-target".to_owned()],
            request_body: map_of(r#"{"TranscriptionJobName":"job"}"#),
            result: "ok".to_owned(),
            cache_hit: false,
            response_cost: "0".to_owned(),
            kwargs: spec.kwargs.clone(),
        }]
    );
}

#[tokio::test]
async fn adapter_typesafe_receives_provider_and_empty_object_default() {
    let leaves = RecordingLeaves::new();
    let spec = InputSpec {
        url_route: "https://example.invalid/request".to_owned(),
        custom_llm_provider: Some("typesafe".to_owned()),
        response_body: body_list(r#"[{"model":"m"}]"#),
        request_body: map_of(r#"{"model":"m"}"#),
        ..InputSpec::default()
    };
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::Typesafe {
            response_body: decision_of("{}"),
            request_body: decision_of(r#"{"model":"m"}"#),
            custom_llm_provider: "typesafe".to_owned(),
            result: String::new(),
            cache_hit: false,
            kwargs: spec.kwargs.clone(),
        }]
    );
}

#[tokio::test]
async fn adapter_typesafe_provider_defaults_to_empty_when_absent() {
    let leaves = RecordingLeaves::new();
    let spec = InputSpec {
        url_route: "https://example.invalid/request".to_owned(),
        response_body: body_object(r#"{"model":"m"}"#),
        request_body: map_of(r#"{"model":"m"}"#),
        ..InputSpec::default()
    };
    let adapter = TypesafeAdapter::new(Arc::clone(&leaves));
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
            result: String::new(),
            cache_hit: false,
            kwargs: spec.kwargs.clone(),
        }]
    );
}

#[tokio::test]
async fn adapter_deepgram_receives_object_members_and_the_upstream_url() {
    let leaves = RecordingLeaves::new();
    let spec = InputSpec {
        url_route: "https://api.deepgram.com/deepgram/v1/listen".to_owned(),
        request_url: "https://api.deepgram.com/deepgram/v1/listen?model=nova-2".to_owned(),
        response_body: body_list(r#"[{"type":"Results"},{"type":"Metadata"}]"#),
        kwargs: kwargs_of(&[("user", Json::Text("u".to_owned()))]),
        ..InputSpec::default()
    };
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
    let spec = InputSpec {
        url_route: "https://api.deepgram.com/deepgram/v1/listen".to_owned(),
        request_url: "https://api.deepgram.com/deepgram/v1/listen".to_owned(),
        response_body: body_object(r#"{"type":"Results"}"#),
        ..InputSpec::default()
    };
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
    let spec = InputSpec {
        url_route: "https://queue.fal.run/fal-ai/flux".to_owned(),
        custom_llm_provider: Some("fal_ai".to_owned()),
        response_body: body_object(r#"{"request_id":"r1"}"#),
        request_body: map_of(r#"{"prompt":"cat"}"#),
        ..InputSpec::default()
    };
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::Fal {
            response_body: decision_of(r#"{"request_id":"r1"}"#),
            request_body: object_of(r#"{"prompt":"cat"}"#),
            kwargs: spec.kwargs.clone(),
        }]
    );
}

#[tokio::test]
async fn adapter_fal_ai_list_body_becomes_an_empty_object() {
    let leaves = RecordingLeaves::new();
    let spec = InputSpec {
        url_route: "https://queue.fal.run/fal-ai/flux".to_owned(),
        custom_llm_provider: Some("fal_ai".to_owned()),
        response_body: body_list(r#"[{"request_id":"r1"}]"#),
        ..InputSpec::default()
    };
    dispatch(&leaves, &spec).await;
    assert_eq!(
        leaves.seen(),
        vec![Seen::Fal {
            response_body: decision_of("{}"),
            request_body: object_of("{}"),
            kwargs: spec.kwargs.clone(),
        }]
    );
}
