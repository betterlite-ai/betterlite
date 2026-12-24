use std::net::SocketAddr;
use std::str::from_utf8;
use std::sync::Mutex;
use std::time::Duration;

use betterlite_config::tls::Verification;
use betterlite_interactions::types::interaction::InteractionInput;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::identity::provider_id::ProviderId;
use secrecy::{ExposeSecret as _, SecretString};

use crate::interactions::base::access::{AccessFuture, InteractionAccess, ProviderAccess};
use crate::interactions::base::clients::HttpClients;
use crate::interactions::base::tests::support as base;
use crate::interactions::base::{
    ClientError, ErrorClasses, Logging, Params, RequestFailure, RequestHeaders, ResponseHeaders,
    UpstreamResponse,
};
use crate::interactions::create::asynchronous::async_create_interaction;
use crate::interactions::create::synchronous::create_interaction;
use crate::interactions::create::{
    CompleteUrlRequest, CreateInteractionConfig, CreateInteractionError, CreateInteractionRequest,
    CreateOutcome, TransformRequest,
};
use crate::interactions::get::EnvironmentRequest;
use crate::interactions::streaming::SyncStreamingConfig;
use crate::proxy::StreamResponse;

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum FixtureError {
    #[error("refused with status {0}")]
    Refused(u16),
    #[error("the body is not text")]
    Body,
    #[error("the stream is refused")]
    Stream,
    #[error("access refused")]
    Access,
}

pub(crate) type Failure = CreateInteractionError<FixtureError>;

pub(crate) type SyncResult = Result<CreateOutcome<String, String>, Failure>;

pub(crate) type AsyncResult = Result<CreateOutcome<String, StreamResponse>, Failure>;

pub(crate) fn provider_error<Output>(result: Result<Output, Failure>) -> FixtureError {
    match result {
        Err(Failure::Provider(error)) => error,
        Err(other) => panic!("expected a provider error, got {other:?}"),
        Ok(_outcome) => panic!("expected a provider error, got a success"),
    }
}

pub(crate) fn transport_error<Output>(result: Result<Output, Failure>) -> RequestFailure {
    match result {
        Err(Failure::Transport(error)) => error,
        Err(other) => panic!("expected a transport error, got {other:?}"),
        Ok(_outcome) => panic!("expected a transport error, got a success"),
    }
}

pub(crate) fn client_error<Output>(result: Result<Output, Failure>) -> ClientError {
    match result {
        Err(Failure::Client(error)) => error,
        Err(other) => panic!("expected a client error, got {other:?}"),
        Ok(_outcome) => panic!("expected a client error, got a success"),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SeenAccess {
    pub(crate) target: &'static str,
    pub(crate) token: Option<String>,
    pub(crate) project: Option<String>,
}

#[derive(Default)]
pub(crate) struct Fixture {
    pub(crate) calls: Mutex<Vec<String>>,
    pub(crate) headers: RequestHeaders,
    pub(crate) data: Params,
    pub(crate) fail_transform_status: Option<u16>,
    pub(crate) refuse_stream: bool,
    pub(crate) seen_params: Mutex<Vec<Params>>,
    pub(crate) seen_keys: Mutex<Vec<Option<String>>>,
    pub(crate) access_answer: Option<ProviderAccess>,
    pub(crate) fail_access: bool,
    pub(crate) seen_accesses: Mutex<Vec<SeenAccess>>,
}

impl Fixture {
    // the base a test names one field on, since a struct update over Default::default() is banned
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn note_access(&self, target: &'static str, access: Option<&ProviderAccess>) {
        if let Ok(mut seen) = self.seen_accesses.lock() {
            seen.push(SeenAccess {
                target,
                token: access.map(|found| found.token.expose_secret().to_owned()),
                project: access.map(|found| found.project.clone()),
            });
        }
    }

    pub(crate) fn seen_accesses(&self) -> Vec<SeenAccess> {
        self.seen_accesses
            .lock()
            .map_or_else(|_poisoned| Vec::new(), |seen| seen.clone())
    }

    fn answer_access(&self) -> Result<Option<ProviderAccess>, FixtureError> {
        if self.fail_access {
            return Err(FixtureError::Access);
        }
        Ok(self.access_answer.clone())
    }

    fn record(&self, call: String) {
        if let Ok(mut calls) = self.calls.lock() {
            calls.push(call);
        }
    }

    pub(crate) fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .map_or_else(|_poisoned| Vec::new(), |calls| calls.clone())
    }

    fn note_params(&self, params: &Params) {
        if let Ok(mut seen) = self.seen_params.lock() {
            seen.push(params.clone());
        }
    }

    fn note_key(&self, api_key: Option<&SecretString>) {
        if let Ok(mut seen) = self.seen_keys.lock() {
            seen.push(api_key.map(|key| key.expose_secret().to_owned()));
        }
    }

    pub(crate) fn seen_params(&self) -> Vec<Params> {
        self.seen_params
            .lock()
            .map_or_else(|_poisoned| Vec::new(), |seen| seen.clone())
    }

    pub(crate) fn seen_keys(&self) -> Vec<Option<String>> {
        self.seen_keys
            .lock()
            .map_or_else(|_poisoned| Vec::new(), |seen| seen.clone())
    }

    fn respond(&self, response: &UpstreamResponse) -> Result<String, FixtureError> {
        if self.fail_transform_status == Some(response.status_code) {
            return Err(FixtureError::Refused(response.status_code));
        }
        from_utf8(&response.body)
            .map(str::to_owned)
            .map_err(|_error| FixtureError::Body)
    }

    pub(crate) fn note_stream(
        &self,
        kind: &str,
        status_code: u16,
        model: Option<&str>,
        logging: &mut Logging,
    ) -> Result<(), FixtureError> {
        self.record(format!("{kind}|{status_code}|{}", model.unwrap_or("-")));
        logging
            .model_call_details
            .insert("streamed".to_owned(), JsonValue::Bool(true));
        if self.refuse_stream {
            return Err(FixtureError::Stream);
        }
        Ok(())
    }
}

impl ErrorClasses for Fixture {
    type Error = FixtureError;

    fn get_error_class(
        &self,
        message: &str,
        status_code: u16,
        headers: &ResponseHeaders,
    ) -> FixtureError {
        let retry_after = headers.get("retry-after").map_or("-", String::as_str);
        self.record(format!("error|{status_code}|{message}|{retry_after}"));
        FixtureError::Refused(status_code)
    }
}

impl SyncStreamingConfig for Fixture {
    type SyncStream = String;

    fn create_sync_stream_iterator(
        &self,
        response: UpstreamResponse,
        model: Option<&str>,
        logging: &mut Logging,
    ) -> Result<String, FixtureError> {
        let body = from_utf8(&response.body).map_err(|_error| FixtureError::Body)?;
        self.note_stream("sync_stream", response.status_code, model, logging)?;
        Ok(body.to_owned())
    }
}

impl InteractionAccess for Fixture {
    fn access<'call>(
        &'call self,
        litellm_params: &'call Params,
    ) -> AccessFuture<'call, FixtureError> {
        self.record(format!("access|{}", litellm_params.len()));
        Box::pin(async move { self.answer_access() })
    }

    fn access_blocking(
        &self,
        litellm_params: &Params,
    ) -> Result<Option<ProviderAccess>, FixtureError> {
        self.record(format!("access_blocking|{}", litellm_params.len()));
        self.answer_access()
    }
}

impl CreateInteractionConfig for Fixture {
    type Output = String;

    fn validate_environment(
        &self,
        request: &EnvironmentRequest<'_>,
    ) -> Result<RequestHeaders, FixtureError> {
        self.record(format!(
            "environment|{}|{}|{}",
            request.model,
            request.headers.len(),
            request.litellm_params.map_or(0, Params::len)
        ));
        if let Some(params) = request.litellm_params {
            self.note_params(params);
        }
        self.note_key(request.api_key);
        self.note_access("environment", request.access);
        let mut headers = self.headers.clone();
        if let Some(api_key) = request.api_key {
            headers.insert("x-goog-api-key".to_owned(), api_key.clone());
        }
        if let Some(access) = request.access {
            headers.insert(
                "authorization".to_owned(),
                SecretString::from(format!("Bearer {}", access.token.expose_secret())),
            );
        }
        Ok(headers)
    }

    fn get_complete_url(&self, request: &CompleteUrlRequest<'_>) -> Result<String, FixtureError> {
        self.record(format!(
            "url|{}|{}|{}|{}|{}",
            request.api_base,
            request.model.unwrap_or("-"),
            request.agent.unwrap_or("-"),
            request.litellm_params.len(),
            request.stream
        ));
        self.note_params(request.litellm_params);
        self.note_key(request.api_key);
        self.note_access("url", request.access);
        let url = request.access.map_or_else(
            || format!("{}/v1beta/interactions", request.api_base),
            |found| {
                format!(
                    "{}/projects/{}/interactions",
                    request.api_base, found.project
                )
            },
        );
        Ok(url)
    }

    fn transform_request(&self, request: &TransformRequest<'_>) -> Result<Params, FixtureError> {
        self.record(format!(
            "create|{}|{}|{}|{}|{}|{}",
            request.model.unwrap_or("-"),
            request.agent.unwrap_or("-"),
            request.input.is_some(),
            request.optional_params.len(),
            request.litellm_params.len(),
            request.headers.len()
        ));
        self.note_params(request.litellm_params);
        Ok(self.data.clone())
    }

    fn transform_response(
        &self,
        model: Option<&str>,
        response: &UpstreamResponse,
        _logging: &mut Logging,
    ) -> Result<String, FixtureError> {
        let request_id = response
            .headers
            .get("x-request-id")
            .map_or("-", String::as_str);
        self.record(format!("response|{}|{request_id}", response.status_code));
        self.record(format!("model|{}", model.unwrap_or("-")));
        self.respond(response)
    }
}

pub(crate) struct Call {
    pub(crate) params: Params,
    pub(crate) optional_params: Params,
    pub(crate) model: Option<String>,
    pub(crate) agent: Option<String>,
    pub(crate) input: Option<InteractionInput>,
    pub(crate) extra_body: Option<Params>,
    pub(crate) stream: bool,
    pub(crate) provider: ProviderId,
    pub(crate) extra_headers: RequestHeaders,
    pub(crate) timeout: Option<Duration>,
    pub(crate) request_timeout: Duration,
    pub(crate) api_key: Option<SecretString>,
}

impl Call {
    pub(crate) fn new(address: SocketAddr) -> Self {
        let api_base = JsonValue::Text(format!("http://{address}"));
        let params = Params::from([("api_base".to_owned(), api_base)]);
        let model = Some("gemini-2.5-flash".to_owned());
        let input = Some(InteractionInput::Text("hello".to_owned()));
        Self {
            params,
            optional_params: Params::new(),
            model,
            agent: None,
            input,
            extra_body: None,
            stream: false,
            provider: ProviderId::Gemini,
            extra_headers: RequestHeaders::new(),
            // the compiler's view of litellm.request_timeout, which defaults to 6000 seconds
            request_timeout: Duration::from_mins(100),
            timeout: None,
            api_key: None,
        }
    }

    pub(crate) fn request(&self) -> CreateInteractionRequest<'_> {
        let model = self.model.as_deref();
        let agent = self.agent.as_deref();
        let input = self.input.as_ref();
        CreateInteractionRequest {
            model,
            agent,
            input,
            optional_params: &self.optional_params,
            litellm_params: &self.params,
            api_key: self.api_key.as_ref(),
            provider: self.provider,
            stream: self.stream,
            extra_headers: self.extra_headers.clone(),
            extra_body: self.extra_body.clone(),
            timeout: self.timeout,
            request_timeout: self.request_timeout,
        }
    }
}

pub(crate) fn run(fixture: &Fixture, call: &Call) -> (SyncResult, Logging) {
    let mut clients = clients();
    let mut logging = Logging::default();
    let outcome = create_interaction(fixture, &mut clients, &mut logging, None, &call.request());
    (outcome, logging)
}

pub(crate) async fn run_async(fixture: &Fixture, call: &Call) -> (AsyncResult, Logging) {
    let mut clients = clients();
    let mut logging = Logging::default();
    let outcome =
        async_create_interaction(fixture, &mut clients, &mut logging, None, &call.request()).await;
    (outcome, logging)
}

pub(crate) fn clients() -> HttpClients {
    HttpClients::new(
        base::policy(Verification::Enabled, None),
        base::proxy_policy(&[]),
    )
}

pub(crate) fn caller_headers(entries: &[(&str, &str)]) -> RequestHeaders {
    entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), SecretString::from(*value)))
        .collect()
}

pub(crate) fn api_key_header() -> RequestHeaders {
    caller_headers(&[("x-goog-api-key", "key-1")])
}

pub(crate) fn posted(body: &str) -> JsonValue {
    serde_json::from_str(body).unwrap()
}
