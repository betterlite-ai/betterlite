#[test]
fn path_tinyfish_poll_is_skipped() {
    let method = Method::GET;
    let request_headers = HeaderMap::new();
    let route = CompletionRoute {
        url_route: "https://agent.tinyfish.ai/v1/automation/run/run-1",
        custom_llm_provider: Some("tinyfish"),
        request_method: &method,
        request_headers: &request_headers,
    };
    assert_eq!(select_completion_path(&route), CompletionPath::TinyfishSkip);
}

#[test]
fn path_tinyfish_run_async_is_billed_by_a_poller() {
    let method = Method::POST;
    let request_headers = HeaderMap::new();
    let route = CompletionRoute {
        url_route: "https://agent.tinyfish.ai/v1/automation/run-async",
        custom_llm_provider: Some("tinyfish"),
        request_method: &method,
        request_headers: &request_headers,
    };
    assert_eq!(
        select_completion_path(&route),
        CompletionPath::TinyfishAsyncRun
    );
}

#[test]
fn path_tinyfish_get_on_an_async_route_still_skips() {
    let method = Method::GET;
    let request_headers = HeaderMap::new();
    let route = CompletionRoute {
        url_route: "https://agent.tinyfish.ai/v1/automation/run-async",
        custom_llm_provider: Some("tinyfish"),
        request_method: &method,
        request_headers: &request_headers,
    };
    assert_eq!(select_completion_path(&route), CompletionPath::TinyfishSkip);
}

#[test]
fn path_tinyfish_run_falls_through_to_normalize() {
    let method = Method::POST;
    let request_headers = HeaderMap::new();
    let route = CompletionRoute {
        url_route: "https://agent.tinyfish.ai/v1/automation/run",
        custom_llm_provider: Some("tinyfish"),
        request_method: &method,
        request_headers: &request_headers,
    };
    assert_eq!(select_completion_path(&route), CompletionPath::Normalize);
}

#[test]
fn path_assemblyai_post_logs() {
    let method = Method::POST;
    let request_headers = HeaderMap::new();
    let route = CompletionRoute {
        url_route: "https://api.assemblyai.com/v2/transcript",
        custom_llm_provider: None,
        request_method: &method,
        request_headers: &request_headers,
    };
    assert_eq!(
        select_completion_path(&route),
        CompletionPath::AssemblyAiLog
    );
}

#[test]
fn path_assemblyai_get_is_skipped() {
    let method = Method::GET;
    let request_headers = HeaderMap::new();
    let route = CompletionRoute {
        url_route: "https://api.assemblyai.com/v2/transcript/job-1",
        custom_llm_provider: None,
        request_method: &method,
        request_headers: &request_headers,
    };
    assert_eq!(
        select_completion_path(&route),
        CompletionPath::AssemblyAiSkip
    );
}

#[test]
fn path_assemblyai_with_azure_speech_falls_through() {
    let method = Method::POST;
    let request_headers = HeaderMap::new();
    let route = CompletionRoute {
        url_route: "https://api.assemblyai.com/v2/transcript",
        custom_llm_provider: Some("azure_speech"),
        request_method: &method,
        request_headers: &request_headers,
    };
    assert_eq!(select_completion_path(&route), CompletionPath::Normalize);
}

#[test]
fn path_langfuse_is_skipped() {
    let method = Method::POST;
    let request_headers = HeaderMap::new();
    let route = CompletionRoute {
        url_route: "https://cloud.langfuse.com/langfuse/api/public/traces",
        custom_llm_provider: None,
        request_method: &method,
        request_headers: &request_headers,
    };
    assert_eq!(select_completion_path(&route), CompletionPath::LangfuseSkip);
}

#[test]
fn path_transcribe_priced_start_schedules() {
    let method = Method::POST;
    let request_headers = headers(&[("x-amz-target", "AWSTranscribe.StartTranscriptionJob")]);
    let route = CompletionRoute {
        url_route: "https://transcribe.us-east-1.amazonaws.com/",
        custom_llm_provider: Some("transcribe"),
        request_method: &method,
        request_headers: &request_headers,
    };
    assert_eq!(
        select_completion_path(&route),
        CompletionPath::TranscribeSchedule
    );
}

#[test]
fn path_transcribe_other_operation_normalizes() {
    let method = Method::POST;
    let request_headers = headers(&[("x-amz-target", "AWSTranscribe.GetTranscriptionJob")]);
    let route = CompletionRoute {
        url_route: "https://transcribe.us-east-1.amazonaws.com/",
        custom_llm_provider: Some("transcribe"),
        request_method: &method,
        request_headers: &request_headers,
    };
    assert_eq!(select_completion_path(&route), CompletionPath::Normalize);
}

#[test]
fn path_plain_route_normalizes() {
    let method = Method::POST;
    let request_headers = HeaderMap::new();
    let route = CompletionRoute {
        url_route: "https://api.example.test/v1/widgets",
        custom_llm_provider: None,
        request_method: &method,
        request_headers: &request_headers,
    };
    assert_eq!(select_completion_path(&route), CompletionPath::Normalize);
}
