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

pub(crate) fn body_object(source: &str) -> PassThroughResponseBody {
    PassThroughResponseBody::Object(map_of(source))
}

pub(crate) fn body_list(source: &str) -> PassThroughResponseBody {
    let items: Vec<JsonMap> = serde_json::from_str(source).expect("valid JSON objects");
    PassThroughResponseBody::List(items)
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

impl InputSpec {
    // The fixture's shared defaults; each test names only the fields its case changes.
    pub(crate) fn base() -> Self {
        Self::default()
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
        start_time: String,
        end_time: String,
        kwargs: PassThroughLoggingKwargs,
    },
    Vertex {
        status: u16,
        url_route: String,
        response_headers: Vec<String>,
        response_body: Vec<u8>,
        request_body: Option<JsonMap>,
        result: String,
        start_time: String,
        end_time: String,
        cache_hit: bool,
        kwargs: PassThroughLoggingKwargs,
    },
    Anthropic {
        status_code: u16,
        response_headers: Vec<String>,
        response_text: String,
        response_body: JsonObject,
        url_route: String,
        start_time: String,
        end_time: String,
        request_body: JsonObject,
        kwargs: PassThroughLoggingKwargs,
    },
    Chat {
        branch: ProviderBranch,
        status: u16,
        body: Vec<u8>,
        response_body: JsonObject,
        url_route: String,
        start_time: String,
        end_time: String,
        request_body: JsonObject,
        kwargs: Box<ResponseLoggingKwargs>,
    },
    Cursor {
        method: String,
        url_route: String,
        response_body: Json,
        request_body: Json,
        result: String,
        start_time: String,
        end_time: String,
        cache_hit: bool,
        kwargs: PassThroughLoggingKwargs,
    },
    ComprehendMedical {
        request_headers: Vec<String>,
        request_body: Json,
        url_route: String,
        result: String,
        start_time: String,
        end_time: String,
        cache_hit: bool,
        kwargs: PassThroughLoggingKwargs,
    },
    Tinyfish {
        response_body: Option<Json>,
        result: String,
        kwargs: PassThroughLoggingKwargs,
    },
    AzureSpeech {
        url_route: String,
        response_body: Vec<u8>,
        request_body: Option<Vec<u8>>,
        result: String,
        kwargs: PassThroughLoggingKwargs,
    },
    Transcribe {
        request_headers: Vec<String>,
        request_body: JsonMap,
        url_route: String,
        result: String,
        start_time: String,
        end_time: String,
        cache_hit: bool,
        response_cost: String,
        kwargs: PassThroughLoggingKwargs,
    },
    Typesafe {
        response_body: Json,
        request_body: Json,
        custom_llm_provider: String,
        url_route: String,
        result: String,
        start_time: String,
        end_time: String,
        cache_hit: bool,
        kwargs: PassThroughLoggingKwargs,
    },
    Deepgram {
        upstream_url: String,
        messages: Vec<Json>,
        kwargs: PassThroughLoggingKwargs,
    },
    VertexAiLive {
        websocket_messages: Vec<Json>,
        url_route: String,
        start_time: String,
        end_time: String,
        request_body: JsonMap,
        kwargs: PassThroughLoggingKwargs,
    },
    Fal {
        url_route: String,
        response_body: Json,
        request_body: JsonObject,
        kwargs: PassThroughLoggingKwargs,
    },
}

// One Seen value per leaf, built from that leaf's input so each impl method stays a call plus an Ok.
macro_rules! seen_entry {
    (gemini, $input:ident) => {
        Seen::Gemini {
            url_route: $input.url_route.to_owned(),
            response_headers: header_names($input.response_headers),
            response_body: $input.response_body.to_vec(),
            request_body: $input.request_body.clone(),
            start_time: $input.start_time.to_rfc3339(),
            end_time: $input.end_time.to_rfc3339(),
            kwargs: $input.kwargs,
        }
    };
    (vertex, $input:ident) => {
        Seen::Vertex {
            status: $input.status.as_u16(),
            url_route: $input.url_route.to_owned(),
            response_headers: header_names($input.response_headers),
            response_body: $input.response_body.to_vec(),
            request_body: $input.request_body.cloned(),
            result: $input.result.to_owned(),
            start_time: $input.start_time.to_rfc3339(),
            end_time: $input.end_time.to_rfc3339(),
            cache_hit: $input.cache_hit,
            kwargs: $input.kwargs,
        }
    };
    (anthropic, $input:ident) => {
        Seen::Anthropic {
            status_code: $input.status_code,
            response_headers: header_names($input.response_headers),
            response_text: $input.response_text.to_owned(),
            response_body: $input.response_body.clone(),
            url_route: $input.url_route.to_owned(),
            start_time: $input.start_time.to_rfc3339(),
            end_time: $input.end_time.to_rfc3339(),
            request_body: $input.request_body.clone(),
            kwargs: $input.kwargs,
        }
    };
    (chat, $branch:ident, $input:ident) => {
        Seen::Chat {
            branch: ProviderBranch::$branch,
            status: $input.upstream.status_code,
            body: $input.upstream.body.to_vec(),
            response_body: $input.response_body.clone(),
            url_route: $input.url_route.to_owned(),
            start_time: $input.start_time.to_rfc3339(),
            end_time: $input.end_time.to_rfc3339(),
            request_body: $input.request_body.clone(),
            kwargs: Box::new($input.kwargs.clone()),
        }
    };
    (cursor, $input:ident) => {
        Seen::Cursor {
            method: $input.method.to_owned(),
            url_route: $input.url_route.to_owned(),
            response_body: $input.response_body.clone(),
            request_body: $input.request_body.clone(),
            result: $input.result.to_owned(),
            start_time: $input.start_time.to_rfc3339(),
            end_time: $input.end_time.to_rfc3339(),
            cache_hit: $input.cache_hit,
            kwargs: $input.kwargs,
        }
    };
    (comprehend_medical, $input:ident) => {
        Seen::ComprehendMedical {
            request_headers: header_names($input.request_headers),
            request_body: $input.request_body.clone(),
            url_route: $input.url_route.to_owned(),
            result: $input.result.to_owned(),
            start_time: $input.start_time.to_rfc3339(),
            end_time: $input.end_time.to_rfc3339(),
            cache_hit: $input.cache_hit,
            kwargs: $input.kwargs,
        }
    };
    (tinyfish, $input:ident) => {
        Seen::Tinyfish {
            response_body: $input.response_body.cloned(),
            result: $input.result.to_owned(),
            kwargs: $input.kwargs.clone(),
        }
    };
    (azure_speech, $input:ident) => {
        Seen::AzureSpeech {
            url_route: $input.url_route.to_owned(),
            response_body: $input.response_body.to_vec(),
            request_body: $input.request_body.map(<[u8]>::to_vec),
            result: $input.result.to_owned(),
            kwargs: $input.kwargs.clone(),
        }
    };
    (transcribe, $input:ident) => {
        Seen::Transcribe {
            request_headers: header_names($input.request_headers),
            request_body: $input.request_body.clone(),
            url_route: $input.url_route.to_owned(),
            result: $input.result.to_owned(),
            start_time: $input.start_time.to_rfc3339(),
            end_time: $input.end_time.to_rfc3339(),
            cache_hit: $input.cache_hit,
            response_cost: $input.response_cost.to_string(),
            kwargs: $input.kwargs,
        }
    };
    (typesafe, $input:ident) => {
        Seen::Typesafe {
            response_body: $input.response_body.clone(),
            request_body: $input.request_body.clone(),
            custom_llm_provider: $input.custom_llm_provider.to_owned(),
            url_route: $input.url_route.to_owned(),
            result: $input.result.to_owned(),
            start_time: $input.start_time.to_rfc3339(),
            end_time: $input.end_time.to_rfc3339(),
            cache_hit: $input.cache_hit,
            kwargs: $input.kwargs.clone(),
        }
    };
    (deepgram, $input:ident) => {
        Seen::Deepgram {
            upstream_url: $input.upstream_url.to_owned(),
            messages: $input.messages.to_vec(),
            kwargs: $input.kwargs.clone(),
        }
    };
    (fal, $input:ident) => {
        Seen::Fal {
            url_route: $input.url_route.to_owned(),
            response_body: $input.response_body.clone(),
            request_body: $input.request_body.clone(),
            kwargs: $input.kwargs.clone(),
        }
    };
    (vertex_ai_live, $input:ident) => {
        Seen::VertexAiLive {
            websocket_messages: $input.websocket_messages.to_vec(),
            url_route: $input.url_route.to_owned(),
            start_time: $input.start_time.to_rfc3339(),
            end_time: $input.end_time.to_rfc3339(),
            request_body: $input.request_body.clone(),
            kwargs: $input.kwargs.clone(),
        }
    };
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
    fn gemini(&self, input: GeminiPassthroughInput<'_>) -> LeafResult {
        self.record(seen_entry!(gemini, input));
        Ok(self.outcome())
    }

    fn vertex(&self, input: VertexPassthroughInput<'_>) -> LeafResult {
        self.record(seen_entry!(vertex, input));
        Ok(self.outcome())
    }

    fn anthropic(&self, input: AnthropicPassthroughInput<'_>, _: &mut LoggingState) -> LeafResult {
        self.record(seen_entry!(anthropic, input));
        Ok(self.outcome())
    }

    fn cohere(&self, input: PassthroughChatInput<'_>) -> ChatResult {
        self.record(seen_entry!(chat, Cohere, input));
        Ok(self.chat_outcome())
    }

    fn openai(&self, input: PassthroughChatInput<'_>) -> ChatResult {
        self.record(seen_entry!(chat, OpenAi, input));
        Ok(self.chat_outcome())
    }

    fn cursor(&self, input: CursorPassthroughInput<'_>) -> LeafResult {
        self.record(seen_entry!(cursor, input));
        Ok(self.outcome())
    }

    fn comprehend_medical(&self, input: ComprehendMedicalInput<'_>) -> LeafResult {
        self.record(seen_entry!(comprehend_medical, input));
        Ok(self.outcome())
    }

    fn tinyfish(&self, input: BlockingRun<'_>) -> LeafResult {
        self.record(seen_entry!(tinyfish, input));
        Ok(self.outcome())
    }

    fn azure_speech(&self, arguments: AzureSpeechArguments<'_>) -> LeafResult {
        self.record(seen_entry!(azure_speech, arguments));
        Ok(self.outcome())
    }

    fn transcribe(&self, arguments: TranscribeArguments<'_>) -> LeafResult {
        self.record(seen_entry!(transcribe, arguments));
        Ok(self.outcome())
    }

    fn typesafe(&self, input: &TypesafePassthroughInput<'_>) -> LeafResult {
        self.record(seen_entry!(typesafe, input));
        Ok(self.outcome())
    }

    fn vertex_ai_live(&self, input: VertexAiLiveInput<'_>) -> LeafResult {
        self.record(seen_entry!(vertex_ai_live, input));
        Ok(self.outcome())
    }

    async fn deepgram_listen(&self, arguments: DeepgramArguments<'_>) -> LeafResult {
        self.record(seen_entry!(deepgram, arguments));
        Ok(self.outcome())
    }

    fn fal_ai(&self, arguments: FalArguments<'_>) -> LeafResult {
        self.record(seen_entry!(fal, arguments));
        Ok(self.outcome())
    }
}

// Every leaf fails the same way, so a caller test can tell the error came through untouched.
pub(crate) struct FailingLeaves {
    calls: AtomicU32,
}

impl FailingLeaves {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicU32::new(0),
        })
    }

    pub(crate) fn calls(&self) -> u32 {
        self.calls.load(Ordering::Relaxed)
    }

    fn fail<T>(&self) -> Result<T, ProviderLogError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        Err(ProviderLogError::NotBuilt { branch: "fake" })
    }
}

#[async_trait]
impl Leaves for FailingLeaves {
    fn gemini(&self, _input: GeminiPassthroughInput<'_>) -> LeafResult {
        self.fail()
    }

    fn vertex(&self, _input: VertexPassthroughInput<'_>) -> LeafResult {
        self.fail()
    }

    fn anthropic(&self, _input: AnthropicPassthroughInput<'_>, _: &mut LoggingState) -> LeafResult {
        self.fail()
    }

    fn cohere(&self, _input: PassthroughChatInput<'_>) -> ChatResult {
        self.fail()
    }

    fn openai(&self, _input: PassthroughChatInput<'_>) -> ChatResult {
        self.fail()
    }

    fn cursor(&self, _input: CursorPassthroughInput<'_>) -> LeafResult {
        self.fail()
    }

    fn comprehend_medical(&self, _input: ComprehendMedicalInput<'_>) -> LeafResult {
        self.fail()
    }

    fn tinyfish(&self, _input: BlockingRun<'_>) -> LeafResult {
        self.fail()
    }

    fn azure_speech(&self, _arguments: AzureSpeechArguments<'_>) -> LeafResult {
        self.fail()
    }

    fn transcribe(&self, _arguments: TranscribeArguments<'_>) -> LeafResult {
        self.fail()
    }

    fn typesafe(&self, _input: &TypesafePassthroughInput<'_>) -> LeafResult {
        self.fail()
    }

    fn vertex_ai_live(&self, _input: VertexAiLiveInput<'_>) -> LeafResult {
        self.fail()
    }

    async fn deepgram_listen(&self, _arguments: DeepgramArguments<'_>) -> LeafResult {
        self.fail()
    }

    fn fal_ai(&self, _arguments: FalArguments<'_>) -> LeafResult {
        self.fail()
    }
}

pub(crate) fn handlers<L>(leaves: &Arc<L>) -> ProviderLogHandlers
where
    L: Leaves + 'static,
{
    // The annotation would drive Arc::clone's type, so erase L in a second step.
    let shared: Arc<L> = Arc::clone(leaves);
    let erased: Arc<dyn Leaves> = shared;
    ProviderLogHandlers::over(&erased)
}
