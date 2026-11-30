use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::mem;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::shapes::{RequestData, StreamItem};
use betterlite_core::guardrails::streaming_rewrite::traits::UserApiKey;
use betterlite_guardrails::guardrail_base::failure::ModifyResponseFailure;
use betterlite_guardrails::guardrail_selection::error::GuardrailSelectionError;
use betterlite_guardrails::unified_dispatch::emit::StreamHttpError;
use betterlite_policy::pipeline::PipelineExecutionResult;
use betterlite_policy::response_retrieval::PolicyPipelines;
use futures_util::stream::BoxStream;

use crate::guardrail_message_scope::exception::GuardrailCallback;
use crate::guardrails::pipeline_executor::error::PipelineExecError;
use crate::guardrails::pipeline_executor::executor::ExecuteSteps;
use crate::guardrails::pipeline_executor::step::PipelineTranslation;
use crate::guardrails::proxy_stream_wrapper::error::StreamWrapError;
use crate::guardrails::unified_guardrail::recorder::{
    AppliedGuardrailRecorder as _, MetadataGuardrailRecorder,
};
use crate::guardrails::unified_stream::StreamOutput;
use crate::guardrails::unified_stream_hook::error::StreamHookError;

pub use crate::guardrails::callback_caps::caps::IteratorKind;

pub type ItemStream<'stream> = BoxStream<'stream, Result<StreamItem, StreamWrapError>>;

// What a streaming hook yields: a pass-through item, or the frames of a block message
pub type HookStream<'stream> =
    BoxStream<'stream, Result<StreamOutput, StreamHookError<StreamWrapError>>>;

// The per-callback facts the kind choice reads; only a guardrail has them
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuardrailFacts {
    pub uses_apply_guardrail_interface: bool,
    pub use_native_lifecycle_hooks: bool,
    pub mask_response_content: bool,
}

#[derive(Clone)]
pub struct IteratorEntry {
    pub callback: Arc<dyn StreamingCallback>,
    pub kind: IteratorKind,
}

// LiteLLM's litellm.callbacks entries that carry a streaming iterator hook
pub trait CallbackSet: Send + Sync {
    fn iterator_overrides(&self) -> Vec<IteratorEntry>;
}

pub trait StreamingCallback: Send + Sync {
    fn guardrail_name(&self) -> Option<&str>;

    fn should_run_post_call(
        &self,
        request_data: &RequestData,
    ) -> Result<bool, GuardrailSelectionError>;

    fn facts(&self) -> Option<GuardrailFacts>;

    // LiteLLM's enrich_http_exception_with_guardrail_context reads these two fields off the callback
    fn error_context(&self) -> GuardrailCallback;

    fn own_iterator_hook<'stream>(
        &'stream self,
        source: ItemStream<'stream>,
        user_api_key_dict: &'stream UserApiKey,
        request_data: &'stream mut RequestData,
    ) -> HookStream<'stream>;

    fn unified_hook<'stream>(
        &'stream self,
        source: ItemStream<'stream>,
        user_api_key_dict: &'stream UserApiKey,
        request_data: &'stream mut RequestData,
        buffer_until_moderated_default: bool,
    ) -> HookStream<'stream>;
}

// What _handle_pipeline_result raises, in the shapes the gate reports instead of raising
pub enum PipelineStop {
    ModifyResponse(Box<ModifyResponseFailure>),
    Http(StreamHttpError),
    Error(StreamWrapError),
}

pub trait PipelineSource: Send + Sync {
    fn streamable_post_call_pipelines(
        &self,
        request_data: &RequestData,
        user_api_key_dict: &UserApiKey,
    ) -> PolicyPipelines;

    fn gated_names(&self, pipelines: &PolicyPipelines) -> BTreeSet<String>;

    fn merge_model_level_guardrails(&self, request_data: &mut RequestData);

    fn handle_pipeline_result(
        &self,
        result: PipelineExecutionResult,
        request_data: &mut RequestData,
        policy_name: &str,
        original_response: &[StreamItem],
    ) -> Option<PipelineStop>;
}

pub trait PipelineRunner<T>: Send + Sync
where
    T: PipelineTranslation,
{
    fn execute_steps<'call>(
        &'call self,
        request: ExecuteSteps<'call, T>,
    ) -> impl Future<Output = Result<PipelineExecutionResult, PipelineExecError>> + Send + 'call;
}

// The request data every stage reads and writes, since nested streams cannot lend one map mutably
#[derive(Clone)]
pub struct SharedRequestData(pub Arc<Mutex<RequestData>>);

impl SharedRequestData {
    #[must_use]
    pub fn snapshot(&self) -> RequestData {
        let data = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        data.clone()
    }

    // LiteLLM's add_guardrail_to_applied_guardrails_header, reached from the raising guardrail
    pub fn record_applied_guardrail(&self, name: &str) {
        let mut data = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        MetadataGuardrailRecorder.record(&mut data, Some(name));
    }

    // What a stage changed relative to the copy it started from, laid over what the inner stages wrote
    pub fn merge(&self, base: &RequestData, current: &RequestData) {
        let mut shared = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        merge_fields(&mut shared, base, current);
    }
}

// One stage's copy of the request data, merged back whether the stage ends or the stream is dropped
pub struct StageRequestData<'stage> {
    shared: &'stage SharedRequestData,
    base: RequestData,
    pub current: RequestData,
}

impl<'stage> StageRequestData<'stage> {
    #[must_use]
    pub fn new(shared: &'stage SharedRequestData) -> Self {
        let base = shared.snapshot();
        let current = base.clone();
        Self {
            shared,
            base,
            current,
        }
    }

    pub fn settle(&mut self) {
        let base = mem::take(&mut self.base);
        let current = mem::take(&mut self.current);
        self.shared.merge(&base, &current);
    }
}

impl Drop for StageRequestData<'_> {
    fn drop(&mut self) {
        self.settle();
    }
}

fn merge_fields(
    target: &mut BTreeMap<String, GuardrailValue>,
    base: &BTreeMap<String, GuardrailValue>,
    current: &BTreeMap<String, GuardrailValue>,
) {
    for (key, current_value) in current {
        if base.get(key) == Some(current_value) {
            continue;
        }
        if let (Some(GuardrailValue::Object(base_fields)), GuardrailValue::Object(current_fields)) =
            (base.get(key), current_value)
        {
            if let Some(GuardrailValue::Object(target_fields)) = target.get_mut(key) {
                merge_fields(target_fields, base_fields, current_fields);
            } else {
                target.insert(key.clone(), current_value.clone());
            }
        } else if let (
            Some(GuardrailValue::Array(base_items)),
            GuardrailValue::Array(current_items),
        ) = (base.get(key), current_value)
        {
            union_items(target, key, base_items, current_items);
        } else {
            target.insert(key.clone(), current_value.clone());
        }
    }
    for key in base.keys() {
        if !current.contains_key(key) {
            target.remove(key);
        }
    }
}

// Two guardrails appending to one list keep every entry, so a shared map never loses one
fn union_items(
    target: &mut BTreeMap<String, GuardrailValue>,
    key: &str,
    base_items: &[GuardrailValue],
    current_items: &[GuardrailValue],
) {
    if let Some(GuardrailValue::Array(target_items)) = target.get_mut(key) {
        for item in current_items {
            if !base_items.contains(item) && !target_items.contains(item) {
                target_items.push(item.clone());
            }
        }
    } else {
        target.insert(
            key.to_owned(),
            GuardrailValue::Array(current_items.to_vec()),
        );
    }
}
