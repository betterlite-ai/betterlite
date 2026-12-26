use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, ready};
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::guardrails::streaming_rewrite::shapes::{RequestData, StreamItem};
use betterlite_core::guardrails::streaming_rewrite::traits::{
    ApplySurface, HookSurface, PostCallSurface, UserApiKey,
};
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_base::settings::{GuardrailSettings, GuardrailSwitches};
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_deployment::markers::PreCallToken;
use betterlite_guardrails::guardrail_message_scope::scoped_indices::GuardrailSkipFlags;
use betterlite_guardrails::guardrail_translation::{
    BaseTranslation, GuardrailToApply, TranslationCall,
};
use betterlite_policy::pipeline::{PipelineAction, PipelineStep};

use betterlite_policy::pipeline::{PipelineExecutionResult, PipelineMode};

use crate::guardrails::pipeline_executor::data::RECORDS_KEY;
use crate::guardrails::pipeline_executor::error::PipelineExecError;
use crate::guardrails::pipeline_executor::executor::translation::NoEndpointTranslation;
use crate::guardrails::pipeline_executor::executor::{ExecuteSteps, PipelineExecutor};
use crate::guardrails::pipeline_executor::hooks::{
    HookFuture, OwnGuardrailHooks, OwnPostCall, OwnPreCall, PipelineGuardrail,
    PipelineUnifiedHooks, RegisteredEntry, RegisteredGuardrails, StepGuardrail,
};
use crate::guardrails::pipeline_executor::step::StepSetup;
use crate::guardrails::unified_guardrail::hooks::{
    CallResponse, GuardrailToRun, HookRequest, InputCall,
};

// every fake translation works on the same contract, so one bound names it
pub(crate) trait FakeContract: GuardrailContract + Send + Sync {}

impl<T> FakeContract for T where T: GuardrailContract + Send + Sync {}

pub(crate) fn text(value: &str) -> GuardrailValue {
    GuardrailValue::Text(value.to_owned())
}

pub(crate) fn object(entries: Vec<(&str, GuardrailValue)>) -> GuardrailValue {
    GuardrailValue::Object(
        entries
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect(),
    )
}

pub(crate) fn step(guardrail: &str) -> PipelineStep {
    PipelineStep {
        guardrail: guardrail.to_owned(),
        on_fail: PipelineAction::Block,
        on_pass: PipelineAction::Allow,
        on_error: None,
        pass_data: false,
        modify_response_message: None,
    }
}

pub(crate) fn record_applied(data: &mut RequestData, guardrail_name: &str) {
    push_name(data, "applied", guardrail_name);
}

pub(crate) fn append_record(data: &mut RequestData, guardrail_name: &str) {
    let entry = data
        .entry("metadata".to_owned())
        .or_insert_with(|| GuardrailValue::Object(BTreeMap::new()));
    let GuardrailValue::Object(bucket) = entry else {
        return;
    };
    push_name(bucket, RECORDS_KEY, guardrail_name);
}

fn push_name(data: &mut RequestData, key: &str, guardrail_name: &str) {
    let entry = data
        .entry(key.to_owned())
        .or_insert_with(|| GuardrailValue::Array(Vec::new()));
    if let GuardrailValue::Array(names) = entry {
        names.push(text(guardrail_name));
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum FakeFlag {
    Unified,
    ScanRaw,
    RecordsOwn,
    CoversFull,
    SkipSystem,
}

pub(crate) struct FakeGuardrail {
    pub(crate) name: String,
    pub(crate) base: Arc<GuardrailBase>,
    pub(crate) flags: BTreeSet<FakeFlag>,
    pub(crate) seen: Mutex<Vec<GuardrailApiInputs>>,
}

impl FakeGuardrail {
    pub(crate) fn new(name: &str, unified: bool) -> Self {
        let settings = GuardrailSettings {
            guardrail_name: Some(name.to_owned()),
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
        };
        let mut flags = BTreeSet::new();
        if unified {
            flags.insert(FakeFlag::Unified);
        }
        Self {
            name: name.to_owned(),
            base: Arc::new(GuardrailBase::new(settings, true).unwrap()),
            flags,
            seen: Mutex::new(Vec::new()),
        }
    }

    fn has(&self, flag: FakeFlag) -> bool {
        self.flags.contains(&flag)
    }
}

impl PipelineGuardrail for FakeGuardrail {
    fn guardrail_name(&self) -> Option<&str> {
        Some(&self.name)
    }

    fn guardrail_base(&self) -> &Arc<GuardrailBase> {
        &self.base
    }

    fn hook_surface(&self) -> HookSurface {
        HookSurface {
            apply: ApplySurface {
                own_apply_guardrail: self.has(FakeFlag::Unified),
                use_native_lifecycle_hooks: false,
            },
            post_call: PostCallSurface {
                own_success_hook: !self.has(FakeFlag::Unified),
                own_streaming_iterator_hook: false,
            },
        }
    }

    fn records_own_information(&self) -> bool {
        self.has(FakeFlag::RecordsOwn)
    }

    fn messages_cover_full_request(&self) -> bool {
        self.has(FakeFlag::CoversFull)
    }

    fn scan_raw_request(&self) -> bool {
        self.has(FakeFlag::ScanRaw)
    }

    fn skip_flags(&self) -> GuardrailSkipFlags {
        GuardrailSkipFlags {
            skip_system_message: self.has(FakeFlag::SkipSystem).then_some(true),
            skip_tool_message: None,
            scan_only_tool_results: None,
        }
    }

    fn apply_guardrail(
        &self,
        inputs: GuardrailApiInputs,
        _request_data: &mut RequestData,
        _input_type: GuardrailInputType,
        _logging_obj: Option<&mut GuardrailLogTarget>,
    ) -> HookFuture<'_, Result<GuardrailApiInputs, GuardrailFailure>> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(inputs.clone());
        Box::pin(ready(Ok(inputs)))
    }
}

pub(crate) struct RecordedPre {
    pub(crate) name: String,
    pub(crate) call_type: String,
    pub(crate) data: RequestData,
}

pub(crate) struct RecordedPost {
    pub(crate) name: String,
    pub(crate) response: Option<GuardrailValue>,
    pub(crate) data: RequestData,
}

pub(crate) enum PreScript {
    Unchanged,
    ReturnData,
    ReturnNonObjectMetadata(GuardrailValue),
    AppendRecord,
    Failure(Box<GuardrailFailure>),
}

pub(crate) enum PostScript {
    Nothing,
    Replace(GuardrailValue),
    MutateResponse(GuardrailValue),
    AppendRecord,
    Failure(Box<GuardrailFailure>),
}

pub(crate) struct FakeOwnHooks {
    pub(crate) pre_calls: Mutex<Vec<RecordedPre>>,
    pub(crate) post_calls: Mutex<Vec<RecordedPost>>,
    pub(crate) pre_script: PreScript,
    pub(crate) post_script: PostScript,
}

impl FakeOwnHooks {
    pub(crate) fn with_pre(pre_script: PreScript, post_script: PostScript) -> Self {
        Self {
            pre_calls: Mutex::new(Vec::new()),
            post_calls: Mutex::new(Vec::new()),
            pre_script,
            post_script,
        }
    }
}

impl Default for FakeOwnHooks {
    fn default() -> Self {
        Self::with_pre(PreScript::Unchanged, PostScript::Nothing)
    }
}

impl OwnGuardrailHooks for FakeOwnHooks {
    fn pre_call<'hook>(
        &'hook self,
        mut call: OwnPreCall<'hook>,
    ) -> HookFuture<'hook, Result<PreCallOutcome, GuardrailFailure>> {
        Box::pin(ready(answer_pre(self, &mut call)))
    }

    fn post_call_success<'hook>(
        &'hook self,
        mut call: OwnPostCall<'hook>,
    ) -> HookFuture<'hook, Result<Option<GuardrailValue>, GuardrailFailure>> {
        Box::pin(ready(answer_post(self, &mut call)))
    }
}

fn answer_pre(
    hooks: &FakeOwnHooks,
    call: &mut OwnPreCall<'_>,
) -> Result<PreCallOutcome, GuardrailFailure> {
    hooks
        .pre_calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(RecordedPre {
            name: call.guardrail_name.to_owned(),
            call_type: call.call_type.to_owned(),
            data: call.data.clone(),
        });
    match &hooks.pre_script {
        PreScript::Unchanged => Ok(PreCallOutcome::Unchanged),
        PreScript::ReturnData => {
            let mut returned = call.data.clone();
            returned.insert("hook_data".to_owned(), GuardrailValue::Boolean(true));
            Ok(PreCallOutcome::Data(returned))
        }
        // the marker lands in litellm_metadata so mark_pre_call_hook_ran leaves the metadata as it is
        PreScript::ReturnNonObjectMetadata(metadata) => {
            let mut returned = call.data.clone();
            returned.insert("metadata".to_owned(), metadata.clone());
            returned.insert(
                "litellm_metadata".to_owned(),
                GuardrailValue::Object(BTreeMap::new()),
            );
            Ok(PreCallOutcome::Data(returned))
        }
        PreScript::AppendRecord => {
            append_record(call.data, "from_hook");
            Ok(PreCallOutcome::Unchanged)
        }
        PreScript::Failure(failure) => Err(*failure.clone()),
    }
}

fn answer_post(
    hooks: &FakeOwnHooks,
    call: &mut OwnPostCall<'_>,
) -> Result<Option<GuardrailValue>, GuardrailFailure> {
    hooks
        .post_calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(RecordedPost {
            name: call.guardrail_name.to_owned(),
            response: call.response.clone(),
            data: call.data.clone(),
        });
    match &hooks.post_script {
        PostScript::Nothing => Ok(None),
        PostScript::Replace(value) => Ok(Some(value.clone())),
        PostScript::MutateResponse(value) => {
            *call.response = Some(value.clone());
            Ok(None)
        }
        PostScript::AppendRecord => {
            append_record(call.data, "from_hook");
            Ok(None)
        }
        PostScript::Failure(failure) => Err(*failure.clone()),
    }
}

pub(crate) struct RecordedUnifiedPre {
    pub(crate) guardrail: Option<String>,
    pub(crate) skip_flags: Option<GuardrailSkipFlags>,
    pub(crate) call_type: HookCallType,
    pub(crate) logging: bool,
    pub(crate) data: RequestData,
}

pub(crate) struct RecordedUnifiedPost {
    pub(crate) guardrail: Option<String>,
    pub(crate) body: GuardrailValue,
    pub(crate) logging: bool,
    pub(crate) logging_call_type: Option<CallType>,
    pub(crate) data: RequestData,
}

pub(crate) struct FakeUnifiedHooks {
    pub(crate) pre_calls: Mutex<Vec<RecordedUnifiedPre>>,
    pub(crate) post_calls: Mutex<Vec<RecordedUnifiedPost>>,
    pub(crate) pre_failure: Option<GuardrailFailure>,
    pub(crate) post_failure: Option<GuardrailFailure>,
    pub(crate) post_answer: Option<GuardrailValue>,
}

impl FakeUnifiedHooks {
    pub(crate) fn with_answers(
        pre_failure: Option<GuardrailFailure>,
        post_failure: Option<GuardrailFailure>,
        post_answer: Option<GuardrailValue>,
    ) -> Self {
        Self {
            pre_calls: Mutex::new(Vec::new()),
            post_calls: Mutex::new(Vec::new()),
            pre_failure,
            post_failure,
            post_answer,
        }
    }
}

impl Default for FakeUnifiedHooks {
    fn default() -> Self {
        Self::with_answers(None, None, None)
    }
}

impl PipelineUnifiedHooks for FakeUnifiedHooks {
    fn run_pre_call<'scope, 'call>(
        &'scope self,
        mut call: InputCall<'call, StepGuardrail<'call>>,
    ) -> HookFuture<'call, Result<(), GuardrailFailure>>
    where
        'scope: 'call,
    {
        Box::pin(ready(reply_unified_pre(self, &mut call)))
    }

    fn run_post_call_success<'scope, 'call>(
        &'scope self,
        guardrail: Option<&'call GuardrailToRun<StepGuardrail<'call>>>,
        request: HookRequest<'call>,
        response: CallResponse,
    ) -> HookFuture<'call, Result<Option<GuardrailValue>, GuardrailFailure>>
    where
        'scope: 'call,
    {
        Box::pin(ready(reply_unified_post(
            self, guardrail, &request, &response,
        )))
    }
}

fn reply_unified_pre(
    hooks: &FakeUnifiedHooks,
    call: &mut InputCall<'_, StepGuardrail<'_>>,
) -> Result<(), GuardrailFailure> {
    hooks
        .pre_calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(RecordedUnifiedPre {
            guardrail: call
                .guardrail
                .map(|to_run| to_run.guardrail.name.to_owned()),
            skip_flags: call.guardrail.map(|to_run| to_run.skip_flags),
            call_type: call.call_type,
            logging: call.request.logging_obj.is_some(),
            data: call.request.data.clone(),
        });
    if let Some(failure) = &hooks.pre_failure {
        return Err(failure.clone());
    }
    call.request
        .data
        .insert("unified_pre".to_owned(), GuardrailValue::Boolean(true));
    Ok(())
}

fn reply_unified_post(
    hooks: &FakeUnifiedHooks,
    guardrail: Option<&GuardrailToRun<StepGuardrail<'_>>>,
    request: &HookRequest<'_>,
    response: &CallResponse,
) -> Result<Option<GuardrailValue>, GuardrailFailure> {
    hooks
        .post_calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(RecordedUnifiedPost {
            guardrail: guardrail.map(|to_run| to_run.guardrail.name.to_owned()),
            body: response.body.clone(),
            logging: request.logging_obj.is_some(),
            logging_call_type: request.logging_call_type,
            data: request.data.clone(),
        });
    if let Some(failure) = &hooks.post_failure {
        return Err(failure.clone());
    }
    Ok(hooks.post_answer.clone())
}

pub(crate) struct StreamScan {
    pub(crate) frames: usize,
    pub(crate) request_data: Option<RequestData>,
    pub(crate) logging: bool,
}

#[derive(Default)]
pub(crate) struct FakeTranslation {
    pub(crate) scans: Mutex<Vec<StreamScan>>,
}

impl BaseTranslation for FakeTranslation {
    type LogTarget = GuardrailLogTarget;
    type Failure = GuardrailFailure;

    fn process_input_messages<G>(
        &self,
        _data: &mut RequestData,
        _guardrail: &GuardrailToApply<G>,
        _logging_obj: Option<&mut GuardrailLogTarget>,
    ) -> impl Future<Output = Result<(), Self::Failure>> + Send
    where
        G: FakeContract,
    {
        ready(Ok(()))
    }

    fn process_output_response<G>(
        &self,
        response: GuardrailValue,
        _guardrail: &GuardrailToApply<G>,
        _call: TranslationCall<'_, GuardrailLogTarget>,
    ) -> impl Future<Output = Result<GuardrailValue, Self::Failure>> + Send
    where
        G: FakeContract,
    {
        ready(Ok(response))
    }

    fn process_streaming_response<G>(
        &self,
        responses_so_far: &mut Vec<StreamItem>,
        _guardrail: &GuardrailToApply<G>,
        call: TranslationCall<'_, GuardrailLogTarget>,
    ) -> impl Future<Output = Result<(), Self::Failure>> + Send
    where
        G: FakeContract,
    {
        let scan = StreamScan {
            frames: responses_so_far.len(),
            request_data: call.request_data.as_deref().cloned(),
            logging: call.logging_obj.is_some(),
        };
        match self.scans.lock() {
            Ok(mut scans) => scans.push(scan),
            Err(poisoned) => poisoned.into_inner().push(scan),
        }
        ready(Ok(()))
    }
}

pub(crate) struct Harness {
    pub(crate) guardrails: RegisteredGuardrails,
    pub(crate) unified: Arc<FakeUnifiedHooks>,
    pub(crate) own: Arc<FakeOwnHooks>,
    pub(crate) caller: Principal,
    pub(crate) tool_calls: Arc<DualLocalCache>,
    pub(crate) api_key: UserApiKey,
    pub(crate) token: PreCallToken,
    pub(crate) call_type: String,
}

impl Harness {
    pub(crate) fn new(
        guardrails: Vec<Arc<dyn PipelineGuardrail>>,
        own: FakeOwnHooks,
        unified: FakeUnifiedHooks,
    ) -> Self {
        Self {
            guardrails: RegisteredGuardrails(guardrails.into_iter().map(RegisteredEntry).collect()),
            unified: Arc::new(unified),
            own: Arc::new(own),
            caller: serde_json::from_str(
                r#"{"principal_type":"human","subject":"sub","auth_method":"api_key"}"#,
            )
            .unwrap(),
            tool_calls: Arc::new(DualLocalCache::with_clock(Arc::new(|| 0.0_f64)).unwrap()),
            api_key: UserApiKey::from([("user_id".to_owned(), text("u"))]),
            token: PreCallToken("tok".to_owned()),
            call_type: "completion".to_owned(),
        }
    }

    pub(crate) fn setup<'harness, T>(
        &'harness self,
        mode: &'harness str,
        raw_request_snapshot: Option<&'harness RequestData>,
        endpoint_translation: Option<&'harness T>,
    ) -> StepSetup<'harness, T> {
        StepSetup {
            mode,
            principal: &self.caller,
            tool_calls: &self.tool_calls,
            user_api_key_dict: &self.api_key,
            call_type: &self.call_type,
            raw_request_snapshot,
            endpoint_translation,
            lookup: &self.guardrails,
            unified: self.unified.as_ref(),
            own_hooks: self.own.as_ref(),
            pre_call_token: &self.token,
            record_applied,
        }
    }

    pub(crate) fn executor(&self) -> PipelineExecutor {
        let lookup = Arc::new(RegisteredGuardrails(self.guardrails.0.clone()));
        let unified_source = Arc::clone(&self.unified);
        let unified: Arc<dyn PipelineUnifiedHooks> = unified_source;
        let own_source = Arc::clone(&self.own);
        let own_hooks: Arc<dyn OwnGuardrailHooks> = own_source;
        PipelineExecutor {
            lookup,
            unified,
            own_hooks,
            pre_call_token: self.token.clone(),
            record_applied,
        }
    }
}

pub(crate) fn guardrail(name: &str, unified: bool) -> Arc<dyn PipelineGuardrail> {
    Arc::new(FakeGuardrail::new(name, unified))
}

pub(crate) fn scoped_guardrail(name: &str, unified: bool) -> Arc<dyn PipelineGuardrail> {
    let mut guardrail = FakeGuardrail::new(name, unified);
    guardrail.flags.insert(FakeFlag::SkipSystem);
    Arc::new(guardrail)
}

pub(crate) async fn execute(
    harness: &Harness,
    steps: &[PipelineStep],
    mode: PipelineMode,
    data: &mut RequestData,
    snapshot: Option<&RequestData>,
) -> Result<PipelineExecutionResult, PipelineExecError> {
    let executor = harness.executor();
    executor
        .execute_steps::<NoEndpointTranslation>(ExecuteSteps {
            steps,
            mode,
            data,
            user_api_key_dict: &harness.caller,
            tool_calls: &harness.tool_calls,
            call_type: &harness.call_type,
            policy_name: "policy",
            raw_request_snapshot: snapshot,
            streaming_chunks: None,
            endpoint_translation: None,
        })
        .await
}
