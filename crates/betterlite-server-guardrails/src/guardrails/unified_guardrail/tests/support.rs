#![cfg(test)]

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::{Future, ready};
use std::io;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_config::sections::local_ttl_cache::Settings;
use betterlite_context::local_ttl_cache::dual::{Diagnostics, DualLocalCache};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::routes::catalog::{CATALOG, RouteCatalog};
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_base::settings::{GuardrailSettings, GuardrailSwitches};
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_message_scope::StreamItem;
use betterlite_guardrails::guardrail_message_scope::scoped_indices::{
    GlobalSkipFlags, GuardrailSkipFlags,
};
use betterlite_guardrails::guardrail_records::error::GuardrailSpanError;
use betterlite_guardrails::guardrail_records::record::{
    GuardrailInvocationRecord, GuardrailSpanSink,
};
use betterlite_guardrails::guardrail_translation::{BaseTranslation, TranslationCall};
use betterlite_guardrails::unified_dispatch::registry::TranslationRegistry;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use tracing::Level;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt;
use tracing_subscriber::fmt::MakeWriter;

use crate::guardrails::bedrock_passthrough::event_stream::hook::PostCallSuccessHook;
use crate::guardrails::bedrock_passthrough::text_paths::SkipFlags;
use crate::guardrails::chat_guardrail_translation::rewrites::error::RewriteError;
use crate::guardrails::chat_guardrail_translation::rewrites::rebuild_ended_stream::ChunkAssembler;
use crate::guardrails::chat_guardrail_translation::rewrites::response::ChatResponse;
use crate::guardrails::responses_translation::block_events::BlockStamp;
use crate::guardrails::unified_chat::GuardrailToApply;
use crate::guardrails::unified_chat::stamps::StampSource;
use crate::guardrails::unified_guardrail::apply_record::InvocationClock;
use crate::guardrails::unified_guardrail::entries::{RegistryConfig, build_registry};
use crate::guardrails::unified_guardrail::hooks::{
    GuardrailSkipDefaults, GuardrailToRun, UnifiedGuardrailHooks,
};
use crate::guardrails::unified_guardrail::recorder::AppliedGuardrailRecorder;
use crate::guardrails::unified_guardrail::translation::UnifiedTranslation;

pub(crate) const NAME: &str = "word-filter";

pub(crate) type Registry = TranslationRegistry<UnifiedTranslation<FixedStamp, NoAssembler, NoHook>>;

pub(crate) type Hooks = UnifiedGuardrailHooks<FixedStamp, NoAssembler, NoHook, NameLog>;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SeenCall {
    pub(crate) inputs: GuardrailApiInputs,
    pub(crate) input_type: GuardrailInputType,
}

// masks every text it is sent, or fails with the failure it holds
pub(crate) struct FakeGuardrail {
    pub(crate) failure: Option<GuardrailFailure>,
    pub(crate) calls: Mutex<Vec<SeenCall>>,
}

impl FakeGuardrail {
    pub(crate) fn masking() -> Arc<Self> {
        Arc::new(Self {
            failure: None,
            calls: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn failing(failure: GuardrailFailure) -> Arc<Self> {
        Arc::new(Self {
            failure: Some(failure),
            calls: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn seen(&self) -> Vec<SeenCall> {
        self.calls.lock().unwrap().clone()
    }

    pub(crate) fn seen_texts(&self) -> Vec<Vec<String>> {
        self.seen()
            .into_iter()
            .map(|call| call.inputs.texts.unwrap_or_default())
            .collect()
    }
}

impl GuardrailContract for FakeGuardrail {
    fn apply_guardrail(
        &self,
        inputs: GuardrailApiInputs,
        _request_data: &mut BTreeMap<String, GuardrailValue>,
        input_type: GuardrailInputType,
        _logging_obj: Option<&mut GuardrailLogTarget>,
    ) -> impl Future<Output = Result<GuardrailApiInputs, GuardrailFailure>> + Send {
        self.calls.lock().unwrap().push(SeenCall {
            inputs: inputs.clone(),
            input_type,
        });
        let mut masked = inputs;
        masked.texts = masked
            .texts
            .map(|texts| texts.iter().map(|_text| String::from("[masked]")).collect());
        ready(self.failure.clone().map_or(Ok(masked), Err))
    }
}

#[derive(Clone)]
pub(crate) struct FixedStamp;

impl StampSource for FixedStamp {
    fn stamp(&self) -> BlockStamp {
        BlockStamp {
            response_id: String::from("resp_fixed"),
            message_id: String::from("msg_fixed"),
            created_at: 1234_i64,
        }
    }
}

#[derive(Clone)]
pub(crate) struct NoAssembler;

impl ChunkAssembler for NoAssembler {
    fn assemble(
        &self,
        _chunks: &[Object],
    ) -> impl Future<Output = Result<ChatResponse, RewriteError>> + Send {
        ready(Err(RewriteError::NoStreamChoices))
    }
}

#[derive(Clone)]
pub(crate) struct NoHook;

impl PostCallSuccessHook for NoHook {
    type Error = Infallible;

    fn post_call_success_hook(
        &self,
        _data: &BTreeMap<String, GuardrailValue>,
        _user_api_key_dict: &BTreeMap<String, GuardrailValue>,
        response: GuardrailValue,
    ) -> impl Future<Output = Result<GuardrailValue, Self::Error>> + Send {
        ready(Ok(response))
    }
}

#[derive(Default)]
pub(crate) struct SpanLog(pub(crate) Mutex<Vec<GuardrailInvocationRecord>>);

impl GuardrailSpanSink for SpanLog {
    fn emit(&self, record: &GuardrailInvocationRecord) -> Result<(), GuardrailSpanError> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(record.clone());
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct NameLog(pub(crate) Mutex<Vec<Option<String>>>);

impl AppliedGuardrailRecorder for NameLog {
    fn record(
        &self,
        _request_data: &mut BTreeMap<String, GuardrailValue>,
        guardrail_name: Option<&str>,
    ) {
        self.0
            .lock()
            .unwrap()
            .push(guardrail_name.map(str::to_owned));
    }
}

pub(crate) struct FixedClock;

impl InvocationClock for FixedClock {
    fn now(&self) -> SystemTime {
        UNIX_EPOCH
            .checked_add(Duration::from_secs(1_700_000_000))
            .unwrap()
    }
}

pub(crate) fn value(json: &str) -> GuardrailValue {
    serde_json::from_str(json).unwrap()
}

pub(crate) fn object(json: &str) -> BTreeMap<String, GuardrailValue> {
    let GuardrailValue::Object(fields) = value(json) else {
        panic!("expected a JSON object");
    };
    fields
}

pub(crate) fn no_call<'call>() -> TranslationCall<'call, GuardrailLogTarget> {
    TranslationCall {
        user_api_key_dict: None,
        request_data: None,
        logging_obj: None,
        stream_transform_sink: None,
        deliver_ended_stream_rewrites: false,
    }
}

pub(crate) fn blocked() -> GuardrailFailure {
    GuardrailFailure::Http {
        status: 400,
        detail: String::from("blocked"),
    }
}

pub(crate) fn principal() -> Principal {
    serde_json::from_str(r#"{"principal_type":"human","subject":"sub","auth_method":"api_key"}"#)
        .unwrap()
}

#[derive(Clone, Default)]
pub(crate) struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    pub(crate) fn contents(&self) -> String {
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

// The discard path only warns, so a captured log is the only proof the step released the stream.
pub(crate) fn capture_logs() -> (LogBuffer, DefaultGuard) {
    let buffer = LogBuffer::default();
    let subscriber = fmt()
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_max_level(Level::WARN)
        .with_writer(buffer.clone())
        .finish();
    (buffer, set_default(subscriber))
}

pub(crate) fn cache() -> DualLocalCache {
    let diagnostics = Diagnostics {
        redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
        emit: Arc::new(|_event| {}),
    };
    DualLocalCache::new(
        None,
        None,
        &Settings::default(),
        Arc::new(|| 0.0_f64),
        diagnostics,
    )
}

pub(crate) fn registry() -> Registry {
    registry_with_assembler(NoAssembler)
}

pub(crate) fn registry_with_assembler<A>(
    assembler: A,
) -> TranslationRegistry<UnifiedTranslation<FixedStamp, A, NoHook>>
where
    A: Clone,
{
    build_registry(&RegistryConfig {
        stamps: FixedStamp,
        assembler,
        limits: ApiLimits::default(),
        hook: NoHook,
        bedrock_skip: SkipFlags::default(),
        guardrail_name: None,
        passthrough_guardrails_config: None,
    })
}

// The enum has one type but each held adapter has its own delivery flag; the step reads it from the type, so the tests hand it this carrier.
pub(crate) struct DeliveringTranslation<'registry, S, A, H>
where
    H: PostCallSuccessHook + Sync,
{
    pub(crate) inner: &'registry UnifiedTranslation<S, A, H>,
}

impl<S, A, H> BaseTranslation for DeliveringTranslation<'_, S, A, H>
where
    S: StampSource + Send + Sync,
    A: ChunkAssembler + Send + Sync,
    H: PostCallSuccessHook + Sync,
{
    type LogTarget = GuardrailLogTarget;
    type Failure = GuardrailFailure;

    const DELIVERS_ENDED_STREAM_REWRITES: bool = true;

    fn post_call_hook_response(&self, response: GuardrailValue) -> GuardrailValue {
        self.inner.post_call_hook_response(response)
    }

    // the streaming step scans ended streams only, so this path stays an error
    fn process_input_messages<G>(
        &self,
        _data: &mut BTreeMap<String, GuardrailValue>,
        _guardrail: &GuardrailToApply<G>,
        _logging_obj: Option<&mut Self::LogTarget>,
    ) -> impl Future<Output = Result<(), Self::Failure>> + Send
    where
        G: GuardrailContract + Send + Sync,
    {
        ready(Err(GuardrailFailure::Other(
            "the streaming step does not scan input messages".to_owned(),
        )))
    }

    async fn process_output_response<G>(
        &self,
        response: GuardrailValue,
        guardrail: &GuardrailToApply<G>,
        call: TranslationCall<'_, Self::LogTarget>,
    ) -> Result<GuardrailValue, Self::Failure>
    where
        G: GuardrailContract + Send + Sync,
    {
        let guarded = self
            .inner
            .process_output_response(response, guardrail, call)
            .await?;
        Ok(guarded)
    }

    fn process_streaming_response<G>(
        &self,
        responses_so_far: &mut Vec<StreamItem>,
        guardrail: &GuardrailToApply<G>,
        call: TranslationCall<'_, Self::LogTarget>,
    ) -> impl Future<Output = Result<(), Self::Failure>> + Send
    where
        G: GuardrailContract + Send + Sync,
    {
        let inner = self.inner;
        async move {
            inner
                .process_streaming_response(responses_so_far, guardrail, call)
                .await
        }
    }
}

pub(crate) fn applied(guardrail: &Arc<FakeGuardrail>) -> GuardrailToApply<FakeGuardrail> {
    GuardrailToApply {
        guardrail: Arc::clone(guardrail),
        guardrail_name: Some(NAME.to_owned()),
        principal: principal(),
        tool_calls: Arc::new(cache()),
        skip_flags: GuardrailSkipFlags::default(),
        global_flags: GlobalSkipFlags::default(),
    }
}

pub(crate) fn settings() -> GuardrailSettings {
    let guardrail_name = Some(NAME.to_owned());
    GuardrailSettings {
        guardrail_name,
        supported_event_hooks: None,
        event_hook: None,
        default_on: false,
        mask_request_content: false,
        mask_response_content: false,
        violation_message_template: None,
        end_session_after_n_fails: None,
        on_violation: None,
        realtime_violation_message: None,
        on_sensitive_data: None,
        sensitive_data_route_to_model: None,
        sticky_session_routing: true,
        run_in_parallel: false,
        scan_raw_request: false,
        only_scan_new_messages: false,
        timeout: None,
        switches: GuardrailSwitches::default(),
    }
}

// a default-on guardrail that runs on the one event it names
pub(crate) fn hooked(event: &str) -> GuardrailSettings {
    let mut chosen = settings();
    chosen.default_on = true;
    chosen.event_hook = Some(LitellmParamsMode::One(event.to_owned()));
    chosen
}

pub(crate) fn to_run(
    guardrail: &Arc<FakeGuardrail>,
    settings: GuardrailSettings,
) -> GuardrailToRun<FakeGuardrail> {
    GuardrailToRun {
        guardrail: Arc::clone(guardrail),
        base: Arc::new(GuardrailBase {
            settings,
            mode: None,
        }),
        skip_flags: GuardrailSkipFlags::default(),
    }
}

pub(crate) fn hooks(spans: &Arc<SpanLog>, skip_defaults: GuardrailSkipDefaults) -> Hooks {
    let sink: Arc<dyn GuardrailSpanSink + Send + Sync> = Arc::<SpanLog>::clone(spans);
    UnifiedGuardrailHooks {
        registry: Arc::new(registry()),
        recorder: NameLog::default(),
        routes: Arc::new(RouteCatalog::parse(CATALOG).unwrap()),
        sink,
        clock: Arc::new(FixedClock),
        skip_defaults,
    }
}
