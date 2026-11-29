#[rstest]
#[case::unknown_route("https://example.invalid/request")]
#[case::empty_route("")]
#[tokio::test]
async fn normalize_unknown_route_returns_the_input_kwargs(#[case] url_route: &str) {
    let leaves = RecordingLeaves::new();
    let dispatcher = ProviderLogDispatcher::new(handlers(&leaves));
    let mut spec = InputSpec::base();
    spec.url_route = url_route.to_owned();
    spec.kwargs = kwargs_of(&[("caller", Json::Bool(true))]);
    let mut inputs = Inputs::new(&spec);
    let payload = dispatcher
        .normalize_llm_passthrough_logging_payload(inputs.input(&spec))
        .await
        .expect("a route with no branch is not an error");
    assert!(payload.standard_logging_response_object.is_none());
    assert_eq!(payload.kwargs, spec.kwargs);
    assert!(leaves.seen().is_empty());
}

#[tokio::test]
async fn normalize_selected_handler_supplies_the_result_and_kwargs() {
    let result = PassThroughResponse::ModelResponse(decision_of(r#"{"id":"resp-1"}"#));
    let leaf_kwargs = kwargs_of(&[("model", Json::Text("claude".to_owned()))]);
    let leaves = RecordingLeaves::with_outcome(Some(result.clone()), leaf_kwargs.clone());
    let dispatcher = ProviderLogDispatcher::new(handlers(&leaves));
    let mut spec = InputSpec::base();
    spec.url_route = "https://api.anthropic.com/v1/messages".to_owned();
    spec.kwargs = kwargs_of(&[("caller", Json::Bool(true))]);
    let mut inputs = Inputs::new(&spec);
    let payload = dispatcher
        .normalize_llm_passthrough_logging_payload(inputs.input(&spec))
        .await
        .expect("the Anthropic handler logs the call");
    assert_eq!(payload.standard_logging_response_object, Some(result));
    assert_eq!(payload.kwargs, leaf_kwargs);
}

#[tokio::test]
async fn normalize_keeps_the_leaf_kwargs_when_it_returns_no_result() {
    let leaf_kwargs = kwargs_of(&[("skip", Json::Bool(true))]);
    let leaves = RecordingLeaves::with_outcome(None, leaf_kwargs.clone());
    let dispatcher = ProviderLogDispatcher::new(handlers(&leaves));
    let mut spec = InputSpec::base();
    spec.url_route = "https://api.anthropic.com/v1/messages".to_owned();
    spec.kwargs = kwargs_of(&[("caller", Json::Bool(true))]);
    let mut inputs = Inputs::new(&spec);
    let payload = dispatcher
        .normalize_llm_passthrough_logging_payload(inputs.input(&spec))
        .await
        .expect("the Anthropic handler logs the call");
    assert!(payload.standard_logging_response_object.is_none());
    assert_eq!(payload.kwargs, leaf_kwargs);
}

#[tokio::test]
async fn normalize_calls_only_the_selected_branch() {
    let leaves = RecordingLeaves::new();
    let dispatcher = ProviderLogDispatcher::new(handlers(&leaves));
    let mut spec = InputSpec::base();
    spec.url_route =
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-1.5:generateContent"
            .to_owned();
    spec.custom_llm_provider = Some("gemini".to_owned());
    let mut inputs = Inputs::new(&spec);
    dispatcher
        .normalize_llm_passthrough_logging_payload(inputs.input(&spec))
        .await
        .expect("the Gemini handler logs the call");
    let seen = leaves.seen();
    assert_eq!(seen.len(), 1);
    assert!(matches!(seen.first(), Some(Seen::Gemini { .. })));
}

#[tokio::test]
async fn normalize_propagates_the_handler_error() {
    let failing = FailingLeaves::new();
    let dispatcher = ProviderLogDispatcher::new(handlers(&failing));
    let mut spec = InputSpec::base();
    spec.url_route = "https://api.anthropic.com/v1/messages".to_owned();
    let mut inputs = Inputs::new(&spec);
    let outcome = dispatcher
        .normalize_llm_passthrough_logging_payload(inputs.input(&spec))
        .await;
    match outcome {
        Ok(_payload) => panic!("a failing handler must fail the dispatch"),
        Err(error) => assert!(matches!(
            error,
            ProviderLogError::NotBuilt { branch: "fake" }
        )),
    }
    assert_eq!(failing.calls(), 1);
}

#[tokio::test]
async fn normalize_vertex_ai_live_reports_the_branch_not_built() {
    let leaves = RecordingLeaves::new();
    let dispatcher = ProviderLogDispatcher::new(handlers(&leaves));
    let mut spec = InputSpec::base();
    spec.url_route = "https://proxy.example/vertex_ai/live".to_owned();
    let mut inputs = Inputs::new(&spec);
    let outcome = dispatcher
        .normalize_llm_passthrough_logging_payload(inputs.input(&spec))
        .await;
    match outcome {
        Ok(_payload) => panic!("the Vertex Live handler is not built"),
        Err(error) => assert!(matches!(
            error,
            ProviderLogError::NotBuilt {
                branch: "vertex_ai_live"
            }
        )),
    }
    assert!(leaves.seen().is_empty());
}
