#![cfg(test)]

use std::collections::BTreeMap;
use std::io;
use std::str;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::assistant_keepalive;
use betterlite_config::sections::error_body_call_id;
use betterlite_config::sections::logging_privacy;
use betterlite_config::sections::passthrough_request_policies::Settings as RequestSettings;
use betterlite_config::types::ProxyTrust;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use bytes::Bytes;
use http::Method;
use http::header::{HeaderMap, HeaderName, HeaderValue};
use indexmap::IndexMap;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt::{MakeWriter, fmt};

use super::super::super::request_prep::logging::PassThroughLoggingObject;
use super::super::super::request_prep::prepare::{PassThroughDeps, RequestPrep};
use super::super::super::request_prep::send::UpstreamSender;
use super::super::super::request_prep::types::{
    FailureCause, FailureContext, IncomingBody, IncomingRequest, PassThroughArgs,
};
use super::super::errors::HandlerFailure;
use super::super::{HandlerDeps, HandlerSettings, PassThroughHandler, ReplyBody};
use super::collaborators::*;
use crate::config_overlay_port::runtime_overrides::url_policy::LiveProviderHosts;
use betterlite_server_passthrough::pass_through_logging::success_completion::testing::{
    SilentEarlyExits, completion,
};

pub(super) const HOOK_MESSAGE: &str = "the hook failed";

pub(super) fn handler_failure(context: FailureContext, cause: FailureCause) -> HandlerFailure {
    HandlerFailure {
        cause: Box::new(cause),
        context: Box::new(context),
        guardrail_data: None,
        traceback: String::new(),
        custom_llm_provider: None,
    }
}

pub(super) fn args(target: &str) -> PassThroughArgs {
    PassThroughArgs {
        target: target.to_owned(),
        custom_headers: HeaderMap::new(),
        custom_body: None,
        forward_headers: None,
        merge_query_params: None,
        query_params: None,
        default_query_params: None,
        stream: None,
        cost_per_request: None,
        custom_llm_provider: None,
        guardrails_config: None,
        timeout: None,
    }
}

pub(super) fn request(body: &str) -> IncomingRequest {
    IncomingRequest {
        method: Method::POST,
        headers: HeaderMap::new(),
        query_params: IndexMap::new(),
        body: IncomingBody {
            bytes: Bytes::copy_from_slice(body.as_bytes()),
            form: None,
        },
        signed_raw_body: None,
    }
}

pub(super) fn json(source: &str) -> Json {
    serde_json::from_str(source).expect("valid JSON")
}

pub(super) fn object_json(map: &JsonMap) -> Json {
    let value = serde_json::to_value(map).expect("a serializable object");
    serde_json::from_value(value).expect("a JSON decision value")
}

pub(super) fn header_map(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
        map.insert(
            HeaderName::from_bytes(name.as_bytes()).expect("a valid name"),
            HeaderValue::from_str(value).expect("a valid value"),
        );
    }
    map
}

pub(super) fn auth() -> UserAPIKeyAuth {
    auth_from(r#"{"api_key":"sk-test","user_id":"user-1"}"#)
}

pub(super) fn auth_from(source: &str) -> UserAPIKeyAuth {
    let fields: BTreeMap<String, JsonData> = serde_json::from_str(source).expect("valid auth");
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("constructible auth")
}

pub(super) fn settings() -> HandlerSettings {
    HandlerSettings::default()
}

pub(super) fn settings_with_ping(seconds: f64) -> HandlerSettings {
    HandlerSettings {
        keepalive: assistant_keepalive::Settings {
            sse_keepalive_ping_interval_seconds: Some(assistant_keepalive::PingSetting::Seconds(
                seconds,
            )),
        },
        error_body_call_id: error_body_call_id::Settings::default(),
        logging_privacy: logging_privacy::Settings::default(),
    }
}

pub(super) fn settings_with_error_call_id() -> HandlerSettings {
    HandlerSettings {
        keepalive: assistant_keepalive::Settings::default(),
        error_body_call_id: error_body_call_id::Settings {
            include_call_id_in_error_body: true,
        },
        logging_privacy: logging_privacy::Settings::default(),
    }
}

pub(super) fn endpoint(base: &str, path: &str) -> String {
    format!("{base}{path}")
}

pub(super) fn custom_map(pairs: &[(&str, &str)]) -> IndexMap<String, String> {
    let mut map = IndexMap::new();
    for (name, value) in pairs {
        map.insert((*name).to_owned(), (*value).to_owned());
    }
    map
}

pub(super) const fn is_stream(body: &ReplyBody) -> bool {
    matches!(body, ReplyBody::Stream(_))
}

pub(super) const fn is_bytes(body: &ReplyBody) -> bool {
    matches!(body, ReplyBody::Bytes(_))
}

pub(super) fn client() -> ProxiedClient {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).expect("a policy");
    ProxiedClient::outbound(&Arc::new(policy)).expect("a client")
}

pub(super) struct Harness {
    pub(super) hooks: Arc<RecordingHooks>,
    pub(super) custom: Arc<RecordingCustomHeaders>,
    pub(super) keepalive: Arc<RecordingKeepalive>,
    pub(super) pool: Arc<RecordingPool>,
    pub(super) factory: Arc<RecordingFactory>,
    pub(super) queue: Arc<RecordingQueue>,
    pub(super) binder: Arc<RecordingBinder>,
    pub(super) route: Arc<RecordingRoute>,
    pub(super) dispatch: Arc<RecordingDispatch>,
    normalizer: Arc<RecordingNormalizer>,
}

impl Harness {
    pub(super) fn new() -> Self {
        let factory = RecordingFactory::new();
        let dispatch = factory.dispatch();
        Self {
            hooks: RecordingHooks::new(),
            custom: RecordingCustomHeaders::new(),
            keepalive: RecordingKeepalive::new(),
            pool: RecordingPool::new(),
            factory,
            queue: RecordingQueue::new(),
            binder: RecordingBinder::new(),
            route: Arc::new(RecordingRoute::default()),
            dispatch,
            normalizer: RecordingNormalizer::new(),
        }
    }

    pub(super) fn handler(&self, settings: HandlerSettings) -> PassThroughHandler {
        let built = completion(
            Arc::clone(&self.normalizer),
            Arc::new(SilentEarlyExits),
            Arc::new(SilentEarlyExits),
            Arc::new(SilentEarlyExits),
        );
        let deps = HandlerDeps {
            prep: RequestPrep::new(PassThroughDeps {
                hooks: Arc::<RecordingHooks>::clone(&self.hooks),
                client_pool: Arc::<RecordingPool>::clone(&self.pool),
                config: RequestSettings::default(),
                logs: Arc::<RecordingFactory>::clone(&self.factory),
                redactor: Arc::new(Redactor::new(16).unwrap()),
                destinations: LiveProviderHosts::default(),
            }),
            sender: UpstreamSender { client: client() },
            hooks: Arc::<RecordingHooks>::clone(&self.hooks),
            headers: Arc::<RecordingCustomHeaders>::clone(&self.custom),
            keepalive: Arc::<RecordingKeepalive>::clone(&self.keepalive),
            completion: Arc::new(built),
            worker: Arc::<RecordingQueue>::clone(&self.queue),
            binder: Arc::<RecordingBinder>::clone(&self.binder),
            streaming: lifecycle(
                Arc::clone(&self.queue),
                Arc::clone(&self.binder),
                Arc::clone(&self.route),
            ),
            settings,
        };
        PassThroughHandler { deps }
    }

    pub(super) fn logging(&self) -> Arc<PassThroughLoggingObject> {
        self.factory.logging()
    }

    pub(super) fn records(&self) -> Vec<NormalizeRecord> {
        self.normalizer.records()
    }

    pub(super) fn dispatch_count(&self) -> usize {
        self.dispatch.count()
    }

    pub(super) fn call_id(&self) -> String {
        self.logging()
            .object
            .read(&mut |state| state.litellm_call_id.clone())
            .expect("a prepared call id")
    }

    pub(super) fn details(&self) -> IndexMap<String, Json> {
        self.logging()
            .object
            .read(&mut |state| state.model_call_details.clone())
            .expect("a logging state")
    }

    pub(super) fn stream_flag(&self) -> Option<bool> {
        self.logging()
            .object
            .read(&mut |state| state.stream)
            .flatten()
    }
}

#[derive(Clone, Default)]
pub(super) struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    pub(super) fn contents(&self) -> String {
        let bytes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        str::from_utf8(&bytes)
            .expect("the captured log lines are UTF-8")
            .to_owned()
    }
}

impl io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for LogBuffer {
    type Writer = Self;

    fn make_writer(&self) -> Self {
        self.clone()
    }
}

// the handler's log lines, captured on the calling thread at the given level
pub(super) fn capture_logs(level: tracing::Level) -> (LogBuffer, DefaultGuard) {
    let buffer = LogBuffer::default();
    let subscriber = fmt()
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_max_level(level)
        .with_writer(buffer.clone())
        .finish();
    (buffer, set_default(subscriber))
}
