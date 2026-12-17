use super::bedrock_convert::{chunk_item, convert, epoch_seconds, failed, guardrail_to_hook};
use super::scan_cache::{SCAN_CACHE_TTL_SECONDS, UsageScanCache};
use super::{bedrock_assembly, bedrock_blocks, bedrock_stream};
use crate::guardrails::unified_guardrail::{
    apply_record::InvocationClock,
    recorder::{AppliedGuardrailRecorder as _, MetadataGuardrailRecorder},
};
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_bedrock::guardrail_hooks::{
    chunks::StreamChunk,
    errors::{BlockedChat, BlockedMessage, HookFailure},
    runtime::{HookRuntime, RoleSelection, ScanCall, ScanSource, UnifiedCall},
};
use betterlite_bedrock_guardrails::bedrock_transport::BedrockGuardrail;
use betterlite_cache::{backend::memory::local::LocalMemoryOps, dual_cache::DualCache};
use betterlite_config::sections::{
    guardrail_identity::item::GuardrailValue, guardrail_params::records::GuardrailEventHooks,
};
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::routes::catalog::RouteCatalog;
use betterlite_guardrails::anthropic_sse::is_raw_sse_stream::is_raw_sse_stream;
use betterlite_guardrails::bedrock_apply::{ApiInvocation, make_bedrock_api_request};
use betterlite_guardrails::bedrock_checks::request::{ChecksEnvironment, ChecksScan};
use betterlite_guardrails::bedrock_incremental_guardrail::batch::{
    BatchInvocation, apply_guardrail as apply_batch,
};
use betterlite_guardrails::bedrock_masking::{
    Masking, apply_to_response, extract_masked_texts, update_messages as mask_messages,
};
use betterlite_guardrails::bedrock_message_selection::{
    prepare_for_role, reconcile, wire::Message as WireMessage, wire::ModelResponse,
};
use betterlite_guardrails::bedrock_records::{Response, Source};
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::{
    GuardrailBase,
    contract::GuardrailContract,
    failure::GuardrailFailure,
    inputs::{GuardrailApiInputs, GuardrailLogTarget},
};
use betterlite_guardrails::guardrail_message_scope::{Object, StreamItem};
use betterlite_guardrails::guardrail_records::messages::messages_for_call_type as guardrail_messages;
use betterlite_guardrails::guardrail_selection::gate::GuardrailSelection as _;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::ModelCatalog;
use secrecy::SecretString;
type Values = Vec<GuardrailValue>;
type ScanResult = Result<GuardrailValue, HookFailure>;
type StreamResult = Result<Vec<StreamChunk>, HookFailure>;
use std::collections::BTreeSet;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
#[derive(Clone)]
pub(super) struct ProductionHookRuntime {
    pub(super) guardrail: BedrockGuardrail,
    pub(super) base: GuardrailBase,
    pub(super) client: ProxiedClient,
    pub(super) aws: AwsCredentialChain,
    pub(super) catalog: Arc<ModelCatalog>,
    pub(super) tool_cache: Arc<DualLocalCache>,
    pub(super) usage_cache: Arc<DualCache<LocalMemoryOps>>,
    pub(super) routes: Arc<RouteCatalog>,
    pub(super) clock: Arc<dyn InvocationClock>,
    pub(super) runtime_endpoint: Option<String>,
    pub(super) region_name: Option<String>,
    pub(super) region: Option<String>,
    pub(super) bearer_token: Option<SecretString>,
    pub(super) now: fn() -> SystemTime,
}
impl ProductionHookRuntime {
    fn invocation<'run>(
        &'run self,
        request_data: &'run mut Object,
        log_target: Option<&'run mut GuardrailLogTarget>,
    ) -> ApiInvocation<'run> {
        ApiInvocation {
            guardrail: &self.guardrail,
            base: &self.base,
            request_data,
            log_target,
            environment: ChecksEnvironment {
                runtime_endpoint: self.runtime_endpoint.as_deref(),
                region_name: self.region_name.as_deref(),
                region: self.region.as_deref(),
                bearer_token: self.bearer_token.as_ref(),
            },
            catalog: self.catalog.as_ref(),
            now: self.now,
        }
    }
}
pub(super) async fn apply_batch_guardrail(
    runtime: &ProductionHookRuntime,
    inputs: GuardrailApiInputs,
    data: &mut Object,
    input_type: GuardrailInputType,
    log: Option<&mut GuardrailLogTarget>,
) -> Result<GuardrailApiInputs, GuardrailFailure> {
    let cache = UsageScanCache {
        cache: Arc::clone(&runtime.usage_cache),
    };
    let mut invocation = BatchInvocation {
        api: runtime.invocation(data, log),
        cache: &cache,
        cache_ttl_seconds: SCAN_CACHE_TTL_SECONDS,
        tool_results_only: false,
    };
    Box::pin(apply_batch(
        &mut invocation,
        inputs,
        input_type,
        &runtime.aws,
        &runtime.client,
    ))
    .await
}
async fn scan_call(runtime: &ProductionHookRuntime, call: ScanCall<'_>) -> ScanResult {
    let ScanCall {
        source,
        messages,
        response,
        request_data,
        event,
    } = call;
    let wire_messages = messages
        .map(|items| {
            convert::<Vec<WireMessage>, _>(items)
                .ok_or_else(|| failed("the Bedrock scan messages could not be encoded"))
        })
        .transpose()?;
    let wire_response = response
        .map(|items| {
            convert::<ModelResponse, _>(items)
                .ok_or_else(|| failed("the Bedrock scan response could not be decoded"))
        })
        .transpose()?;
    let scan = ChecksScan {
        source: match source {
            ScanSource::Input => Source::Input,
            ScanSource::Output => Source::Output,
        },
        messages: wire_messages.as_deref(),
        response: wire_response.as_ref(),
        logging_event_type: Some(event),
    };
    let mut invocation = runtime.invocation(request_data, None);
    let scanned = Box::pin(make_bedrock_api_request(
        &mut invocation,
        scan,
        &runtime.aws,
        &runtime.client,
    ))
    .await
    .map_err(guardrail_to_hook)?;
    convert(&scanned).ok_or_else(|| failed("the Bedrock guardrail response could not be encoded"))
}
impl GuardrailContract for ProductionHookRuntime {
    async fn apply_guardrail(
        &self,
        inputs: GuardrailApiInputs,
        request_data: &mut Object,
        input_type: GuardrailInputType,
        logging_obj: Option<&mut GuardrailLogTarget>,
    ) -> Result<GuardrailApiInputs, GuardrailFailure> {
        Box::pin(apply_batch_guardrail(
            self,
            inputs,
            request_data,
            input_type,
            logging_obj,
        ))
        .await
    }
    fn get_supported_event_hooks(&self) -> Option<Vec<GuardrailEventHooks>> {
        Some(self.guardrail.supported_event_hooks.clone())
    }
}
impl HookRuntime for ProductionHookRuntime {
    fn should_run(&self, data: &Object, event: GuardrailEventHooks) -> bool {
        let selected = self
            .base
            .should_run_guardrail(data, event, &BTreeSet::new());
        selected.unwrap_or_else(|error| {
            tracing::warn!("Bedrock Guardrail: the guardrail selection failed: {error}");
            false
        })
    }
    fn messages_for_call_type(&self, call_type: &str, data: &Object) -> Option<Values> {
        let found = guardrail_messages(call_type, Some(data), &self.tool_cache);
        found.unwrap_or_else(|error| {
            tracing::warn!("Bedrock Guardrail: no messages for call type {call_type}: {error}");
            None
        })
    }
    fn prepare_for_role(&self, messages: &[GuardrailValue]) -> RoleSelection {
        let Some(wire) = convert::<Vec<WireMessage>, _>(messages) else {
            return RoleSelection {
                payload: Some(messages.to_vec()),
                original: None,
                target_indices: None,
            };
        };
        let sel = prepare_for_role(
            Some(wire.as_slice()),
            self.guardrail.latest_role_message_only,
        );
        let payload = sel.payload_messages.as_deref().and_then(convert);
        let original = sel.original_messages.as_deref().and_then(convert);
        RoleSelection {
            payload,
            original,
            target_indices: sel.target_indices,
        }
    }
    fn merge_messages(
        &self,
        original: &[GuardrailValue],
        updated: &[GuardrailValue],
        indices: Option<&[usize]>,
    ) -> Vec<GuardrailValue> {
        let base_wire = convert::<Vec<WireMessage>, _>(original);
        let next_wire = convert::<Vec<WireMessage>, _>(updated);
        let (Some(base_wire), Some(next_wire)) = (base_wire, next_wire) else {
            return updated.to_vec();
        };
        let merged = reconcile::messages(Some(base_wire.as_slice()), &next_wire, indices);
        convert(&merged).unwrap_or_else(|| updated.to_vec())
    }
    fn update_messages(&self, messages: &[GuardrailValue], scan: &GuardrailValue) -> Values {
        let wire = convert::<Vec<WireMessage>, _>(messages);
        let scan_response = convert::<Response, _>(scan);
        let (Some(wire), Some(scan_response)) = (wire, scan_response) else {
            return messages.to_vec();
        };
        let masking = Masking {
            request: self.guardrail.mask_request_content,
            response: self.guardrail.mask_response_content,
        };
        let updated = mask_messages(&wire, &scan_response, &masking);
        convert(&updated).unwrap_or_else(|| messages.to_vec())
    }
    fn mask_response(&self, response: &mut GuardrailValue, scan: &GuardrailValue) {
        let Some(scan_response) = convert::<Response, _>(scan) else {
            return;
        };
        let texts = extract_masked_texts(Some(&scan_response));
        if texts.is_empty() {
            return;
        }
        let Some(mut model) = convert::<ModelResponse, _>(response) else {
            return;
        };
        apply_to_response(&mut model, &texts);
        if let Some(updated) = convert(&model) {
            *response = updated;
        }
    }
    fn record_applied(&self, data: &mut Object) {
        MetadataGuardrailRecorder.record(data, self.base.settings.guardrail_name.as_deref());
    }
    fn scan(&self, call: ScanCall<'_>) -> impl Future<Output = ScanResult> + Send {
        Box::pin(scan_call(self, call))
    }
    fn is_raw_sse_stream(&self, chunks: &[StreamChunk]) -> bool {
        let items: Vec<StreamItem> = chunks.iter().cloned().map(chunk_item).collect();
        is_raw_sse_stream(&items)
    }
    fn assemble(
        &self,
        chunks: &[StreamChunk],
        raw_sse: bool,
    ) -> impl Future<Output = Option<GuardrailValue>> + Send {
        Box::pin(bedrock_assembly::assemble(
            chunks,
            raw_sse,
            epoch_seconds(self.clock.now()),
        ))
    }
    fn model_response_text(&self, response: &GuardrailValue) -> String {
        bedrock_assembly::model_response_text_of(response)
    }
    fn reassemble_sse(&self, response: &GuardrailValue) -> Result<Vec<Vec<u8>>, HookFailure> {
        bedrock_assembly::reassemble_sse(response)
    }
    fn error_frames(&self, message: &str) -> Vec<StreamChunk> {
        bedrock_assembly::error_frames(message)
    }
    fn block_sse_chunks(&self, block: &BlockedMessage) -> Result<Vec<Vec<u8>>, HookFailure> {
        bedrock_blocks::block_sse_chunks(block)
    }
    fn block_chat_chunks(&self, block: &BlockedChat) -> Result<Vec<StreamChunk>, HookFailure> {
        bedrock_blocks::block_chat_chunks(block, self.clock.as_ref())
    }
    fn delegate(&self, call: UnifiedCall<'_>) -> impl Future<Output = StreamResult> + Send {
        Box::pin(bedrock_stream::delegate(self, call))
    }
    fn elapsed(&self, since: Instant) -> Duration {
        since.elapsed()
    }
}
