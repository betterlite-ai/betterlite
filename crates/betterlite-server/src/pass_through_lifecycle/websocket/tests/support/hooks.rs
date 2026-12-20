#[derive(Clone, Debug)]
pub(super) struct HookView {
    pub(super) body: JsonMap,
    pub(super) call_type: &'static str,
    pub(super) endpoint_type: EndpointType,
    pub(super) user_id: Option<String>,
    pub(super) logging_model: Option<String>,
    pub(super) logging_stream: Option<bool>,
    pub(super) details: IndexMap<String, Json>,
}

#[derive(Clone, Debug)]
pub(super) struct SuccessCall {
    pub(super) data: JsonMap,
    pub(super) response: Json,
}

#[derive(Clone, Debug)]
pub(super) struct FailureCall {
    pub(super) cause: FailureCause,
    pub(super) payload: JsonMap,
    pub(super) trace: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum HookFailure {
    PreCall,
    Success,
    Failure,
}

pub(super) struct RecordingHooks {
    events: Arc<Mutex<Vec<String>>>,
    view: Mutex<Option<HookView>>,
    success: Mutex<Option<SuccessCall>>,
    failure: Mutex<Option<FailureCall>>,
    failures: Mutex<BTreeSet<HookFailure>>,
}

impl RecordingHooks {
    fn new(events: Arc<Mutex<Vec<String>>>) -> Arc<Self> {
        Arc::new(Self {
            events,
            view: Mutex::new(None),
            success: Mutex::new(None),
            failure: Mutex::new(None),
            failures: Mutex::new(BTreeSet::new()),
        })
    }

    pub(super) fn fail_pre_call(&self) {
        self.fail(HookFailure::PreCall);
    }

    pub(super) fn fail_success(&self) {
        self.fail(HookFailure::Success);
    }

    pub(super) fn fail_failure(&self) {
        self.fail(HookFailure::Failure);
    }

    fn fail(&self, kind: HookFailure) {
        self.failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(kind);
    }

    fn failing(&self, kind: HookFailure) -> bool {
        self.failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&kind)
    }

    pub(super) fn view(&self) -> HookView {
        self.view
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .expect("the pre-call hook ran")
    }

    pub(super) fn success(&self) -> SuccessCall {
        self.success
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .expect("the success hook ran")
    }

    pub(super) fn failure(&self) -> FailureCall {
        self.failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .expect("the failure hook ran")
    }

    pub(super) fn failure_seen(&self) -> bool {
        self.failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    fn note(&self, event: &str) {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event.to_owned());
    }

    fn hook_error() -> PassThroughError {
        PassThroughError::Hook {
            source: HookError {
                message: HOOK_MESSAGE.to_owned(),
            },
        }
    }
}

impl ProxyHooks for RecordingHooks {
    fn pre_call_hook(&self, input: PreCallInput<'_>) -> Result<JsonMap, PassThroughError> {
        self.note("pre");
        let logging = input.logging_obj.object.read(&mut |state| {
            (
                state.model.clone(),
                state.stream,
                state.model_call_details.clone(),
            )
        });
        let (model, stream, details) = logging.unwrap_or_default();
        *self.view.lock().unwrap_or_else(PoisonError::into_inner) = Some(HookView {
            body: input.body.clone(),
            call_type: input.call_type,
            endpoint_type: input.endpoint_type,
            user_id: user_id_from_auth(input.auth),
            logging_model: Some(model),
            logging_stream: stream,
            details,
        });
        if self.failing(HookFailure::PreCall) {
            return Err(Self::hook_error());
        }
        Ok(input.body.clone())
    }

    fn post_call_headers_hook(
        &self,
        _data: &JsonMap,
        _auth: &UserAPIKeyAuth,
        _response: &ResponseView,
        _request_headers: &HeaderMap,
    ) -> Result<Option<IndexMap<String, String>>, PassThroughError> {
        Ok(None)
    }

    fn post_call_success_hook(
        &self,
        data: JsonMap,
        _auth: &UserAPIKeyAuth,
        response: Json,
    ) -> Result<Json, PassThroughError> {
        self.note("success");
        *self.success.lock().unwrap_or_else(PoisonError::into_inner) =
            Some(SuccessCall { data, response });
        if self.failing(HookFailure::Success) {
            return Err(Self::hook_error());
        }
        Ok(Json::Object(IndexMap::new()))
    }

    fn post_call_failure_hook(
        &self,
        _auth: &UserAPIKeyAuth,
        original_exception: &FailureCause,
        request_data: JsonMap,
        traceback: Option<String>,
    ) -> Result<(), PassThroughError> {
        self.note("failure");
        *self.failure.lock().unwrap_or_else(PoisonError::into_inner) = Some(FailureCall {
            cause: original_exception.clone(),
            payload: request_data,
            trace: traceback,
        });
        if self.failing(HookFailure::Failure) {
            return Err(Self::hook_error());
        }
        Ok(())
    }
}

fn user_id_from_auth(auth: &UserAPIKeyAuth) -> Option<String> {
    let encoded = serde_json::to_value(auth).ok()?;
    encoded
        .get("user_id")
        .and_then(|value| value.as_str())
        .map(str::to_owned)
}
