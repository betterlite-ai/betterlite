pub(crate) struct NoopDispatch;

#[async_trait]
impl StreamSuccessDispatch for NoopDispatch {
    async fn dispatch_success(&self, _call: StreamSuccessCall<'_>) {}
}

const LOGGING_INIT: &str = r#"{"model":"fixture-model","call_type":"pass_through_endpoint","start_time":"2024-01-01T00:00:00+00:00","litellm_call_id":"call-1","function_id":"function-1","stream":false}"#;

pub(crate) fn logging_state() -> LoggingState {
    let init: LoggingInit = serde_json::from_str(LOGGING_INIT).expect("a valid logging init");
    let redactor = Redactor::new(16).expect("a valid redactor");
    let mut context = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut context,
        settings: CorrelationSettings::default(),
    };
    LoggingState::new(
        init,
        setup,
        &redactor,
        || "generated-trace".to_owned(),
        || Duration::ZERO,
    )
    .expect("a valid logging state")
}

pub(crate) fn logging_object() -> StreamLoggingObject {
    StreamLoggingObject {
        slot: Mutex::new(Some(StreamLoggingState {
            logging: logging_state(),
            correlation: CorrelationContext::default(),
        })),
        dispatch: Arc::new(NoopDispatch),
    }
}

pub(crate) fn timestamp(text: &str) -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339(text).expect("a valid timestamp")
}

pub(crate) fn object_of(source: &str) -> JsonObject {
    serde_json::from_str(source).expect("a valid JSON object")
}

pub(crate) fn map_of(source: &str) -> JsonMap {
    serde_json::from_str(source).expect("a valid JSON object")
}

pub(crate) fn decision_of(source: &str) -> Json {
    serde_json::from_str(source).expect("valid JSON")
}

pub(crate) fn kwargs_of(entries: &[(&str, Json)]) -> PassThroughLoggingKwargs {
    let mut map = IndexMap::new();
    for (key, value) in entries {
        map.insert((*key).to_owned(), value.clone());
    }
    PassThroughLoggingKwargs { entries: map }
}

pub(crate) fn body_object(source: &str) -> Option<PassThroughResponseBody> {
    Some(PassThroughResponseBody::Object(map_of(source)))
}

pub(crate) fn body_list(source: &str) -> Option<PassThroughResponseBody> {
    let items: Vec<JsonMap> = serde_json::from_str(source).expect("valid JSON objects");
    Some(PassThroughResponseBody::List(items))
}

pub(crate) fn header_names(headers: &HeaderMap) -> Vec<String> {
    headers
        .keys()
        .map(|name| name.as_str().to_owned())
        .collect()
}

fn upstream_body(spec: &InputSpec) -> UpstreamBodyText {
    if spec.response_not_read {
        return UpstreamBodyText::NotRead;
    }
    UpstreamBodyText::Read(spec.response_text.clone())
}

// The pieces ProviderLogInput borrows, kept together so a test can build one input per call.
pub(crate) struct Inputs {
    logging_obj: StreamLoggingObject,
    call_log: LoggingState,
    response_headers: HeaderMap,
    request_headers: HeaderMap,
    request_url: Url,
}

impl Inputs {
    pub(crate) fn new(spec: &InputSpec) -> Self {
        let mut response_headers = HeaderMap::new();
        response_headers.insert("content-type", HeaderValue::from_static("application/json"));
        let mut request_headers = HeaderMap::new();
        request_headers.insert(
            "x-amz-target",
            HeaderValue::from_static("AWSTranscribe.StartTranscriptionJob"),
        );
        Self {
            logging_obj: logging_object(),
            call_log: logging_state(),
            response_headers,
            request_headers,
            request_url: Url::parse(&spec.request_url).expect("a valid request URL"),
        }
    }

    pub(crate) fn input<'input>(
        &'input mut self,
        spec: &'input InputSpec,
    ) -> ProviderLogInput<'input> {
        ProviderLogInput {
            logging_obj: &self.logging_obj,
            response: UpstreamResponseView {
                status_code: spec.status,
                response_headers: &self.response_headers,
                body: upstream_body(spec),
            },
            request_method: &spec.method,
            request_url: &self.request_url,
            request_headers: &self.request_headers,
            call_log: &mut self.call_log,
            response_body: spec.response_body.clone(),
            request_body: &spec.request_body,
            url_route: &spec.url_route,
            result: &spec.result,
            start_time: spec.start_time,
            end_time: spec.end_time,
            cache_hit: spec.cache_hit,
            custom_llm_provider: spec.custom_llm_provider.as_deref(),
            kwargs: spec.kwargs.clone(),
        }
    }
}

pub(crate) struct InputSpec {
    pub url_route: String,
    pub request_url: String,
    pub method: String,
    pub status: StatusCode,
    pub response_text: String,
    pub response_not_read: bool,
    pub response_body: Option<PassThroughResponseBody>,
    pub request_body: JsonMap,
    pub result: String,
    pub start_time: DateTime<FixedOffset>,
    pub end_time: DateTime<FixedOffset>,
    pub cache_hit: bool,
    pub custom_llm_provider: Option<String>,
    pub kwargs: PassThroughLoggingKwargs,
}

impl Default for InputSpec {
    fn default() -> Self {
        Self {
            url_route: String::new(),
            request_url: "https://example.invalid/".to_owned(),
            method: "POST".to_owned(),
            status: StatusCode::OK,
            response_text: String::new(),
            response_not_read: false,
            response_body: None,
            request_body: JsonMap::new(),
            result: String::new(),
            start_time: timestamp("2024-01-01T00:00:00+00:00"),
            end_time: timestamp("2024-01-01T00:01:00+00:00"),
            cache_hit: false,
            custom_llm_provider: None,
            kwargs: PassThroughLoggingKwargs::default(),
        }
    }
}

// What one stubbed leaf received, projected into owned values the test can compare.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Seen {
    Gemini {
        url_route: String,
        response_headers: Vec<String>,
        response_body: Vec<u8>,
        request_body: JsonObject,
        kwargs: PassThroughLoggingKwargs,
    },
    Vertex {
        status: u16,
        response_headers: Vec<String>,
        response_body: Vec<u8>,
        request_body: Option<JsonMap>,
        result: String,
        cache_hit: bool,
        kwargs: PassThroughLoggingKwargs,
    },
    Anthropic {
        status_code: u16,
        response_headers: Vec<String>,
        response_text: String,
        response_body: JsonObject,
        request_body: JsonObject,
        start_time: String,
        kwargs: PassThroughLoggingKwargs,
    },
    Chat {
        branch: ProviderBranch,
        status: u16,
        body: Vec<u8>,
        response_body: JsonObject,
        url_route: String,
        request_body: JsonObject,
        kwargs: Box<ResponseLoggingKwargs>,
    },
    Cursor {
        method: String,
        response_body: Json,
        request_body: Json,
        result: String,
        cache_hit: bool,
        kwargs: PassThroughLoggingKwargs,
    },
    ComprehendMedical {
        request_headers: Vec<String>,
        request_body: Json,
        result: String,
        cache_hit: bool,
        kwargs: PassThroughLoggingKwargs,
    },
    Tinyfish {
        response_body: Option<Json>,
        result: String,
        kwargs: PassThroughLoggingKwargs,
    },
    AzureSpeech {
        response_body: Vec<u8>,
        request_body: Option<Vec<u8>>,
        result: String,
        kwargs: PassThroughLoggingKwargs,
    },
    Transcribe {
        request_headers: Vec<String>,
        request_body: JsonMap,
        result: String,
        cache_hit: bool,
        response_cost: String,
        kwargs: PassThroughLoggingKwargs,
    },
    Typesafe {
        response_body: Json,
        request_body: Json,
        custom_llm_provider: String,
        result: String,
        cache_hit: bool,
        kwargs: PassThroughLoggingKwargs,
    },
    Deepgram {
        upstream_url: String,
        messages: Vec<Json>,
        kwargs: PassThroughLoggingKwargs,
    },
    Fal {
        response_body: Json,
        request_body: JsonObject,
        kwargs: PassThroughLoggingKwargs,
    },
}

pub(crate) struct RecordingLeaves {
    seen: Mutex<Vec<Seen>>,
    result: Option<PassThroughResponse>,
    kwargs: PassThroughLoggingKwargs,
    chat_kwargs: ResponseLoggingKwargs,
}

impl RecordingLeaves {
    pub(crate) fn new() -> Arc<Self> {
        Self::build(
            None,
            PassThroughLoggingKwargs::default(),
            ResponseLoggingKwargs::default(),
        )
    }

    pub(crate) fn with_outcome(
        result: Option<PassThroughResponse>,
        kwargs: PassThroughLoggingKwargs,
    ) -> Arc<Self> {
        Self::build(result, kwargs, ResponseLoggingKwargs::default())
    }

    pub(crate) fn with_chat_kwargs(chat_kwargs: ResponseLoggingKwargs) -> Arc<Self> {
        Self::build(None, PassThroughLoggingKwargs::default(), chat_kwargs)
    }

    fn build(
        result: Option<PassThroughResponse>,
        kwargs: PassThroughLoggingKwargs,
        chat_kwargs: ResponseLoggingKwargs,
    ) -> Arc<Self> {
        Arc::new(Self {
            seen: Mutex::new(Vec::new()),
            result,
            kwargs,
            chat_kwargs,
        })
    }

    pub(crate) fn seen(&self) -> Vec<Seen> {
        self.seen.lock().expect("the recording lock").clone()
    }

    fn record(&self, entry: Seen) {
        self.seen.lock().expect("the recording lock").push(entry);
    }

    fn outcome(&self) -> ProviderLogOutcome {
        ProviderLogOutcome {
            result: self.result.clone(),
            kwargs: self.kwargs.clone(),
        }
    }

    fn chat_outcome(&self) -> PassthroughOutcome {
        PassthroughOutcome {
            result: self.result.clone(),
            kwargs: self.chat_kwargs.clone(),
        }
    }
}

#[async_trait]
impl Leaves for RecordingLeaves {
    fn gemini(
        &self,
        input: GeminiPassthroughInput<'_>,
    ) -> Result<ProviderLogOutcome, ProviderLogError> {
        self.record(Seen::Gemini {
            url_route: input.url_route.to_owned(),
            response_headers: header_names(input.response_headers),
            response_body: input.response_body.to_vec(),
            request_body: input.request_body.clone(),
            kwargs: input.kwargs,
        });
        Ok(self.outcome())
    }

    fn vertex(
        &self,
        input: VertexPassthroughInput<'_>,
    ) -> Result<ProviderLogOutcome, ProviderLogError> {
        self.record(Seen::Vertex {
            status: input.status.as_u16(),
            response_headers: header_names(input.response_headers),
            response_body: input.response_body.to_vec(),
            request_body: input.request_body.cloned(),
            result: input.result.to_owned(),
            cache_hit: input.cache_hit,
            kwargs: input.kwargs,
        });
        Ok(self.outcome())
    }

    fn anthropic(
        &self,
        input: AnthropicPassthroughInput<'_>,
        _call_log: &mut LoggingState,
    ) -> Result<ProviderLogOutcome, ProviderLogError> {
        self.record(Seen::Anthropic {
            status_code: input.status_code,
            response_headers: header_names(input.response_headers),
            response_text: input.response_text.to_owned(),
            response_body: input.response_body.clone(),
            request_body: input.request_body.clone(),
            start_time: input.start_time.to_rfc3339(),
            kwargs: input.kwargs,
        });
        Ok(self.outcome())
    }

    fn cohere(
        &self,
        input: PassthroughChatInput<'_>,
    ) -> Result<PassthroughOutcome, ProviderLogError> {
        self.record(chat_seen(ProviderBranch::Cohere, &input));
        Ok(self.chat_outcome())
    }

    fn openai(
        &self,
        input: PassthroughChatInput<'_>,
    ) -> Result<PassthroughOutcome, ProviderLogError> {
        self.record(chat_seen(ProviderBranch::OpenAi, &input));
        Ok(self.chat_outcome())
    }

    fn cursor(
        &self,
        input: CursorPassthroughInput<'_>,
    ) -> Result<ProviderLogOutcome, ProviderLogError> {
        self.record(Seen::Cursor {
            method: input.method.to_owned(),
            response_body: input.response_body.clone(),
            request_body: input.request_body.clone(),
            result: input.result.to_owned(),
            cache_hit: input.cache_hit,
            kwargs: input.kwargs,
        });
        Ok(self.outcome())
    }

    fn comprehend_medical(
        &self,
        input: ComprehendMedicalInput<'_>,
    ) -> Result<ProviderLogOutcome, ProviderLogError> {
        self.record(Seen::ComprehendMedical {
            request_headers: header_names(input.request_headers),
            request_body: input.request_body.clone(),
            result: input.result.to_owned(),
            cache_hit: input.cache_hit,
            kwargs: input.kwargs,
        });
        Ok(self.outcome())
    }

    fn tinyfish(&self, input: BlockingRun<'_>) -> Result<ProviderLogOutcome, ProviderLogError> {
        self.record(Seen::Tinyfish {
            response_body: input.response_body.cloned(),
            result: input.result.to_owned(),
            kwargs: input.kwargs.clone(),
        });
        Ok(self.outcome())
    }

    fn azure_speech(
        &self,
        arguments: super::adapters::leaves::AzureSpeechArguments<'_>,
    ) -> Result<ProviderLogOutcome, ProviderLogError> {
        self.record(Seen::AzureSpeech {
            response_body: arguments.response_body.to_vec(),
            request_body: arguments.request_body.map(<[u8]>::to_vec),
            result: arguments.result.to_owned(),
            kwargs: arguments.kwargs.clone(),
        });
        Ok(self.outcome())
    }

    fn transcribe(
        &self,
        arguments: super::adapters::leaves::TranscribeArguments<'_>,
    ) -> Result<ProviderLogOutcome, ProviderLogError> {
        self.record(Seen::Transcribe {
            request_headers: header_names(arguments.request_headers),
            request_body: arguments.request_body.clone(),
            result: arguments.result.to_owned(),
            cache_hit: arguments.cache_hit,
            response_cost: arguments.response_cost.to_string(),
            kwargs: arguments.kwargs,
        });
        Ok(self.outcome())
    }

    fn typesafe(
        &self,
        input: &TypesafePassthroughInput<'_>,
    ) -> Result<ProviderLogOutcome, ProviderLogError> {
        self.record(Seen::Typesafe {
            response_body: input.response_body.clone(),
            request_body: input.request_body.clone(),
            custom_llm_provider: input.custom_llm_provider.to_owned(),
            result: input.result.to_owned(),
            cache_hit: input.cache_hit,
            kwargs: input.kwargs.clone(),
        });
        Ok(self.outcome())
    }

    async fn deepgram_listen(
        &self,
        arguments: super::adapters::leaves::DeepgramArguments<'_>,
    ) -> Result<ProviderLogOutcome, ProviderLogError> {
        self.record(Seen::Deepgram {
            upstream_url: arguments.upstream_url.to_owned(),
            messages: arguments.messages.to_vec(),
            kwargs: arguments.kwargs.clone(),
        });
        Ok(self.outcome())
    }

    fn fal_ai(
        &self,
        arguments: super::adapters::leaves::FalArguments<'_>,
    ) -> Result<ProviderLogOutcome, ProviderLogError> {
        self.record(Seen::Fal {
            response_body: arguments.response_body.clone(),
            request_body: arguments.request_body.clone(),
            kwargs: arguments.kwargs.clone(),
        });
        Ok(self.outcome())
    }
}

fn chat_seen(branch: ProviderBranch, input: &PassthroughChatInput<'_>) -> Seen {
    Seen::Chat {
        branch,
        status: input.upstream.status_code,
        body: input.upstream.body.to_vec(),
        response_body: input.response_body.clone(),
        url_route: input.url_route.to_owned(),
        request_body: input.request_body.clone(),
        kwargs: Box::new(input.kwargs.clone()),
    }
}

pub(crate) struct FailingHandler {
    calls: Mutex<u32>,
}

impl FailingHandler {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(0),
        })
    }

    pub(crate) fn calls(&self) -> u32 {
        *self.calls.lock().expect("the call lock")
    }
}

#[async_trait]
impl ProviderLogHandler for FailingHandler {
    async fn handle(
        &self,
        _input: ProviderLogInput<'_>,
    ) -> Result<ProviderLogOutcome, ProviderLogError> {
        *self.calls.lock().expect("the call lock") += 1;
        Err(ProviderLogError::NotBuilt { branch: "fake" })
    }
}

pub(crate) fn handlers(leaves: &Arc<RecordingLeaves>) -> ProviderLogHandlers {
    ProviderLogHandlers {
        gemini: Arc::new(GeminiAdapter::new(Arc::clone(leaves))),
        vertex: Arc::new(VertexAdapter::new(Arc::clone(leaves))),
        anthropic: Arc::new(AnthropicAdapter::new(Arc::clone(leaves))),
        cohere: Arc::new(CohereAdapter::new(Arc::clone(leaves))),
        openai: Arc::new(OpenAiAdapter::new(Arc::clone(leaves))),
        cursor: Arc::new(CursorAdapter::new(Arc::clone(leaves))),
        comprehend_medical: Arc::new(ComprehendMedicalAdapter::new(Arc::clone(leaves))),
        tinyfish: Arc::new(TinyfishAdapter::new(Arc::clone(leaves))),
        azure_speech: Arc::new(AzureSpeechAdapter::new(Arc::clone(leaves))),
        transcribe: Arc::new(TranscribeAdapter::new(Arc::clone(leaves))),
        typesafe: Arc::new(TypesafeAdapter::new(Arc::clone(leaves))),
        vertex_ai_live: Arc::new(VertexAiLiveAdapter),
        deepgram_listen: Arc::new(DeepgramAdapter::new(Arc::clone(leaves))),
        fal_ai: Arc::new(FalAiAdapter::new(Arc::clone(leaves))),
    }
}

pub(crate) fn failing_handlers(failing: &Arc<FailingHandler>) -> ProviderLogHandlers {
    ProviderLogHandlers {
        gemini: Arc::clone(failing),
        vertex: Arc::clone(failing),
        anthropic: Arc::clone(failing),
        cohere: Arc::clone(failing),
        openai: Arc::clone(failing),
        cursor: Arc::clone(failing),
        comprehend_medical: Arc::clone(failing),
        tinyfish: Arc::clone(failing),
        azure_speech: Arc::clone(failing),
        transcribe: Arc::clone(failing),
        typesafe: Arc::clone(failing),
        vertex_ai_live: Arc::clone(failing),
        deepgram_listen: Arc::clone(failing),
        fal_ai: Arc::clone(failing),
    }
}
