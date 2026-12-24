#[derive(Clone, Debug)]
pub(super) struct RecordedSpec {
    pub(super) model: String,
    pub(super) message: String,
    pub(super) stream: bool,
    pub(super) call_type: &'static str,
    pub(super) start_time: DateTime<FixedOffset>,
    pub(super) call_id: String,
    pub(super) function_id: String,
    pub(super) team_callbacks: TeamCallbackWiring,
}

pub(super) struct RecordingFactory {
    events: Arc<Mutex<Vec<String>>>,
    specs: Mutex<Vec<RecordedSpec>>,
    objects: Mutex<Vec<Arc<PassThroughLoggingObject>>>,
    fail: Mutex<bool>,
}

impl RecordingFactory {
    fn new(events: Arc<Mutex<Vec<String>>>) -> Arc<Self> {
        Arc::new(Self {
            events,
            specs: Mutex::new(Vec::new()),
            objects: Mutex::new(Vec::new()),
            fail: Mutex::new(false),
        })
    }

    pub(super) fn fail(&self) {
        *self.fail.lock().unwrap_or_else(PoisonError::into_inner) = true;
    }

    pub(super) fn specs(&self) -> Vec<RecordedSpec> {
        self.specs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn spec(&self) -> RecordedSpec {
        let mut specs = self.specs();
        assert_eq!(specs.len(), 1, "one logging object per relay");
        specs.remove(0)
    }

    pub(super) fn logging(&self) -> Arc<PassThroughLoggingObject> {
        let objects = self.objects.lock().unwrap_or_else(PoisonError::into_inner);
        objects
            .first()
            .cloned()
            .expect("the factory created one logging object")
    }
}

impl LoggingObjectFactory for RecordingFactory {
    fn create(
        &self,
        spec: &LoggingObjectSpec<'_>,
    ) -> Result<Arc<PassThroughLoggingObject>, PassThroughError> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push("logging".to_owned());
        if *self.fail.lock().unwrap_or_else(PoisonError::into_inner) {
            return Err(PassThroughError::Logging {
                source: LoggingFailure::State {
                    source: LoggingStateError::FieldType { field: "test" },
                },
            });
        }
        self.specs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(RecordedSpec {
                model: spec.model.to_owned(),
                message: spec.message.to_owned(),
                stream: spec.stream,
                call_type: spec.call_type,
                start_time: spec.start_time,
                call_id: spec.call_id.to_owned(),
                function_id: spec.function_id.to_owned(),
                team_callbacks: spec.team_callbacks.clone(),
            });
        let object = Arc::new(PassThroughLoggingObject {
            object: Arc::new(stream_logging_object(spec)),
            passthrough_guardrails_config: Mutex::new(None),
        });
        self.objects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Arc::clone(&object));
        Ok(object)
    }
}

fn logging_init(spec: &LoggingObjectSpec<'_>) -> LoggingInit {
    LoggingInit {
        model: spec.model.to_owned(),
        call_type: spec.call_type.to_owned(),
        start_time: spec.start_time,
        litellm_call_id: spec.call_id.to_owned(),
        function_id: spec.function_id.to_owned(),
        messages: None,
        stream: Some(spec.stream),
        litellm_trace_id: None,
        kwargs: IndexMap::new(),
        litellm_params: IndexMap::new(),
        callback_dynamic_params: IndexMap::new(),
        trusted_callback_vars: Vec::new(),
        standard_built_in_tools_params: IndexMap::new(),
        dynamic_callbacks: DynamicCallbacks::default(),
        applied_guardrails: None,
        request_logging: RequestLoggingFlags::default(),
        callback_policy: CallbackPolicy::default(),
    }
}

fn stream_logging_object(spec: &LoggingObjectSpec<'_>) -> StreamLoggingObject {
    let init = logging_init(spec);
    let mut correlation = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut correlation,
        settings: CorrelationSettings::default(),
    };
    let redactor = Redactor::new(16).unwrap();
    let logging = LoggingState::new(
        init,
        setup,
        &redactor,
        || "generated-trace".to_owned(),
        || Duration::ZERO,
    )
    .unwrap();
    StreamLoggingObject {
        slot: Mutex::new(Some(StreamLoggingState {
            logging,
            correlation: CorrelationContext::default(),
        })),
        dispatch: Arc::new(NoopDispatch),
    }
}

struct NoopDispatch;

#[async_trait]
impl StreamSuccessDispatch for NoopDispatch {
    async fn dispatch_success(&self, _call: StreamSuccessCall<'_>) {}
}

pub(super) struct RecordingQueue {
    events: Arc<Mutex<Vec<String>>>,
    jobs: Mutex<Vec<StreamLoggingJob>>,
    rejection: Mutex<Option<Rejection>>,
}

impl RecordingQueue {
    fn new(events: Arc<Mutex<Vec<String>>>) -> Arc<Self> {
        Arc::new(Self {
            events,
            jobs: Mutex::new(Vec::new()),
            rejection: Mutex::new(None),
        })
    }

    pub(super) fn reject(&self, reason: Rejection) {
        *self
            .rejection
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(reason);
    }

    pub(super) fn job_count(&self) -> usize {
        self.jobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    pub(super) fn kinds(&self) -> Vec<StreamJobKind> {
        self.jobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|job| job.kind)
            .collect()
    }

    pub(super) async fn run(&self) -> usize {
        let jobs = take(&mut *self.jobs.lock().unwrap_or_else(PoisonError::into_inner));
        let count = jobs.len();
        for job in jobs {
            job.work.await;
        }
        count
    }
}

impl StreamLoggingQueue for RecordingQueue {
    fn submit(&self, job: StreamLoggingJob) -> Admission {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push("submit".to_owned());
        let rejection = *self
            .rejection
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(reason) = rejection {
            return Admission::Rejected(reason);
        }
        self.jobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(job);
        Admission::Accepted
    }
}

pub(super) struct RecordingBinder {
    events: Arc<Mutex<Vec<String>>>,
    params: Mutex<Vec<IndexMap<String, Json>>>,
}

impl RecordingBinder {
    fn new(events: Arc<Mutex<Vec<String>>>) -> Arc<Self> {
        Arc::new(Self {
            events,
            params: Mutex::new(Vec::new()),
        })
    }

    pub(super) fn binds(&self) -> Vec<IndexMap<String, Json>> {
        self.params
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl ReservationBinder for RecordingBinder {
    fn bind(&self, litellm_params: &mut IndexMap<String, Json>) {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push("bind".to_owned());
        self.params
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(litellm_params.clone());
    }
}
