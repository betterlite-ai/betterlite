use std::convert::Infallible;
use std::future::{Future, pending, ready};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_anthropic::native_compaction::anthropic::ModelInfoLookup;
use betterlite_anthropic::native_compaction::protocol::{CompactionProtocol, Mapping};
use betterlite_config::sections::router_compaction::ContextCompactionConfig;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_logging::logging_privacy::PrivacyContext;
use betterlite_models::decisions::Json;

use crate::compaction_executor::{
    CompactionExecutor, CompactionExecutorError, is_native_compaction_call,
};
use crate::compaction_history::contracts::{ModelLimits, Surface};
use crate::compaction_history::error::ErrorKind;
use crate::compaction_history::prefix::CachedPrefix;
use crate::compaction_state::{SharedCompactionState, initialize_compaction_state};
use crate::router_compaction::RouterCompaction;
use crate::router_compaction::error::RouterCompactionError;
use crate::router_compaction::port::{
    CompactionCall, CompactionPort, CompactorDeployment, Summarizing, SummaryDispatch, Target,
};
use crate::router_compaction::summary::Summary;
use crate::router_predicates::JsonMap;

#[derive(Debug, thiserror::Error)]
#[error("the fake router failed")]
pub(super) struct FakeError;

pub(super) fn json_map(raw: &str) -> JsonMap {
    serde_json::from_str(raw).unwrap()
}

// the probe's token count: the characters of every text content in the conversation
pub(super) fn text_count(payload: &JsonMap) -> i64 {
    let items = match payload.get("messages").or_else(|| payload.get("input")) {
        Some(Json::List(items)) => items.as_slice(),
        Some(Json::Text(text)) => return i64::try_from(text.chars().count()).unwrap(),
        Some(_) | None => &[],
    };
    let total: usize = items
        .iter()
        .filter_map(|item| match item {
            Json::Object(fields) => match fields.get("content") {
                Some(Json::Text(content)) => Some(content.chars().count()),
                Some(_) | None => None,
            },
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => None,
        })
        .sum();
    i64::try_from(total).unwrap()
}

// a conversation of system "sys", an older user turn, a 100-character answer and the latest user turn
pub(super) fn chat_payload(older: usize, latest: usize) -> JsonMap {
    json_map(&format!(
        r#"{{"model":"parent-model","messages":[{{"role":"system","content":"sys"}},{{"role":"user","content":"{}"}},{{"role":"assistant","content":"{}"}},{{"role":"user","content":"{}"}}]}}"#,
        "a".repeat(older),
        "b".repeat(100),
        "l".repeat(latest)
    ))
}

pub(super) fn chat_reply(summary: &str) -> Mapping {
    json_map(&format!(
        r#"{{"choices":[{{"message":{{"role":"assistant","content":null,"provider_specific_fields":{{"compaction_blocks":[{{"type":"compaction","signature":"sig","content":"{summary}"}}]}}}}}}]}}"#
    ))
}

pub(super) fn messages_reply(summary: &str) -> Mapping {
    json_map(&format!(
        r#"{{"stop_reason":"compaction","content":[{{"type":"compaction","signature":"sig","content":"{summary}"}}]}}"#
    ))
}

pub(super) struct NativeModels(pub(super) Vec<String>);

impl ModelInfoLookup for NativeModels {
    type Error = Infallible;

    fn supports_anthropic_compaction(
        &self,
        model: &str,
        _custom_llm_provider: &str,
    ) -> impl Future<Output = Result<Option<bool>, Infallible>> + Send {
        ready(Ok(Some(self.0.iter().any(|native| native == model))))
    }
}

pub(super) struct FakePort {
    pub(super) groups: Vec<(String, Vec<CompactorDeployment>)>,
    pub(super) native: NativeModels,
    pub(super) received: Mutex<Vec<String>>,
}

#[async_trait]
impl CompactionPort for FakePort {
    type Error = FakeError;
    type Lookup = NativeModels;

    fn lookup(&self) -> &NativeModels {
        &self.native
    }

    fn deployments(&self, model_name: &str, received_model_name: &str) -> Vec<CompactorDeployment> {
        self.received
            .lock()
            .unwrap()
            .push(received_model_name.to_owned());
        self.groups
            .iter()
            .filter(|(name, _)| name == model_name)
            .flat_map(|(_, deployments)| deployments.iter().cloned())
            .collect()
    }

    async fn count(&self, payload: &JsonMap) -> Result<i64, FakeError> {
        Ok(text_count(payload))
    }
}

pub(super) fn compactor(model: &str, window: i64) -> CompactorDeployment {
    CompactorDeployment {
        litellm_params: json_map(&format!(
            r#"{{"model":"{model}","custom_llm_provider":"anthropic"}}"#
        )),
        limits: ModelLimits {
            max_input_tokens: Some(window),
            max_output_tokens: Some(8192),
        },
    }
}

#[derive(Debug, PartialEq)]
pub(super) struct Seen {
    pub(super) protocol: CompactionProtocol,
    pub(super) payload: Mapping,
    pub(super) parent_model: Option<String>,
    pub(super) logging_disabled: bool,
    pub(super) child: bool,
}

pub(super) enum Reply {
    Summary(Mapping),
    Pending,
    Fail,
    // a failure the dispatch classifies as ContextWindowExceededError
    Exceeded,
}

pub(super) struct FakeDispatch {
    pub(super) reply: Reply,
    pub(super) seen: Mutex<Vec<Seen>>,
    pub(super) dropped: Arc<AtomicBool>,
}

struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[async_trait]
impl SummaryDispatch for FakeDispatch {
    type Error = FakeError;

    async fn dispatch(
        &self,
        protocol: CompactionProtocol,
        payload: &Mapping,
        privacy: PrivacyContext,
    ) -> Result<Mapping, FakeError> {
        self.seen.lock().unwrap().push(Seen {
            protocol,
            payload: payload.clone(),
            parent_model: None,
            logging_disabled: privacy.message_logging_disabled,
            child: is_native_compaction_call(),
        });
        let flag = DropFlag(Arc::clone(&self.dropped));
        let answer = match &self.reply {
            Reply::Summary(reply) => Ok(reply.clone()),
            Reply::Pending => pending().await,
            Reply::Fail | Reply::Exceeded => Err(FakeError),
        };
        drop(flag);
        answer
    }

    fn exceeds_window(&self, _error: &FakeError) -> bool {
        matches!(self.reply, Reply::Exceeded)
    }
}

pub(super) struct FakeExecutor {
    pub(super) reply: Reply,
    pub(super) seen: Mutex<Vec<Seen>>,
}

#[async_trait]
impl CompactionExecutor for FakeExecutor {
    async fn execute(
        &self,
        protocol: CompactionProtocol,
        payload: &Mapping,
        parent_model: Option<&str>,
        logging_disabled: bool,
    ) -> Result<Mapping, CompactionExecutorError> {
        self.seen.lock().unwrap().push(Seen {
            protocol,
            payload: payload.clone(),
            parent_model: parent_model.map(str::to_owned),
            logging_disabled,
            child: is_native_compaction_call(),
        });
        match &self.reply {
            Reply::Summary(reply) => Ok(reply.clone()),
            Reply::Pending => pending().await,
            Reply::Fail | Reply::Exceeded => Err(CompactionExecutorError(Box::new(
                io::Error::other("Native compaction child request failed (HTTP 500)"),
            ))),
        }
    }
}

pub(super) fn executor(reply: Reply) -> FakeExecutor {
    FakeExecutor {
        reply,
        seen: Mutex::new(Vec::new()),
    }
}

pub(super) fn config() -> ContextCompactionConfig {
    ContextCompactionConfig {
        model: None,
        trigger_ratio: 0.75_f64,
        max_tokens: 512,
        timeout_seconds: 30.0_f64,
    }
}

pub(super) struct Fixture {
    pub(super) port: FakePort,
    pub(super) dispatch: FakeDispatch,
    pub(super) prefix: CachedPrefix,
    pub(super) state: SharedCompactionState<Summary<FakeError>>,
    pub(super) target: Target,
    pub(super) privacy: PrivacyContext,
    pub(super) service: RouterCompaction,
    pub(super) surface: Option<Surface>,
}

// an armed chat call: window 400 and output 100 at trigger ratio 0.75 leave a 200-token budget
pub(super) fn fixture(settings: ContextCompactionConfig, surface: Surface) -> Fixture {
    let state = initialize_compaction_state(None, surface);
    {
        let mut held = state.lock().unwrap();
        held.config = Some(settings);
        held.candidates = vec!["compactor".to_owned()];
        held.parent_model = Some("auto-router".to_owned());
    }
    Fixture {
        port: FakePort {
            groups: vec![("compactor".to_owned(), vec![compactor("claude-x", 100_000)])],
            native: NativeModels(vec!["claude-x".to_owned()]),
            received: Mutex::new(Vec::new()),
        },
        dispatch: FakeDispatch {
            reply: Reply::Summary(chat_reply("brief")),
            seen: Mutex::new(Vec::new()),
            dropped: Arc::new(AtomicBool::new(false)),
        },
        prefix: CachedPrefix {
            cache: Arc::new(DualLocalCache::with_clock(Arc::new(|| 0.0_f64)).unwrap()),
            limits: ApiLimits::default(),
        },
        state,
        target: Target {
            limits: ModelLimits {
                max_input_tokens: Some(400),
                max_output_tokens: Some(100),
            },
            pre_call_checks: false,
        },
        privacy: PrivacyContext::default(),
        service: RouterCompaction {
            turn_off_message_logging: false,
        },
        surface: Some(surface),
    }
}

impl Fixture {
    pub(super) async fn run(
        &self,
        payload: JsonMap,
        executor: Option<&dyn CompactionExecutor>,
    ) -> Result<JsonMap, RouterCompactionError<FakeError>> {
        let summarizing = Summarizing {
            state: &self.state,
            dispatch: &self.dispatch,
            executor,
            prefix: &self.prefix,
        };
        self.run_with(payload, Some(summarizing)).await
    }

    // summarizing None is a router whose compaction state was never armed
    pub(super) async fn run_with(
        &self,
        payload: JsonMap,
        summarizing: Option<Summarizing<'_, FakeError>>,
    ) -> Result<JsonMap, RouterCompactionError<FakeError>> {
        let call = CompactionCall {
            port: &self.port,
            target: self.target,
            privacy: self.privacy,
            summarizing,
        };
        self.service
            .compact_to_fit(&call, payload, self.surface)
            .await
    }

    pub(super) fn dispatched(&self) -> Vec<Mapping> {
        let seen = self.dispatch.seen.lock().unwrap();
        seen.iter().map(|entry| entry.payload.clone()).collect()
    }
}

// the error's kind, model and reason when it is one of _reject's or _unavailable's
pub(super) fn compaction_failure(
    error: &RouterCompactionError<FakeError>,
) -> Option<(ErrorKind, String, String)> {
    match error {
        RouterCompactionError::Compaction(compaction) => Some((
            compaction.kind,
            compaction.model.clone(),
            compaction.reason.clone(),
        )),
        RouterCompactionError::Admission(_)
        | RouterCompactionError::Count(_)
        | RouterCompactionError::Summary(_)
        | RouterCompactionError::Privacy(_) => None,
    }
}

pub(super) fn failure(
    kind: ErrorKind,
    model: &str,
    reason: &str,
) -> Option<(ErrorKind, String, String)> {
    Some((kind, model.to_owned(), reason.to_owned()))
}
