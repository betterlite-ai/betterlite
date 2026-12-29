use super::apply_record::{InvocationClock, RecordedGuardrail};
use super::failures::with_original_response;
use super::other_adapters::mcp::MCP_CALL_TYPES;
use super::recorder::AppliedGuardrailRecorder;
use super::translation::UnifiedTranslation;
use crate::guardrails::bedrock_passthrough::event_stream::hook::PostCallSuccessHook;
use crate::guardrails::chat_guardrail_translation::rewrites::rebuild_ended_stream::ChunkAssembler;
use crate::guardrails::unified_chat::GuardrailToApply;
use crate::guardrails::unified_chat::stamps::StampSource;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks as Event;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::routes::CallType;
use betterlite_core::routes::catalog::RouteCatalog;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailLogTarget;
use betterlite_guardrails::guardrail_message_scope::scoped_indices::{
    GlobalSkipFlags, GuardrailSkipFlags,
};
use betterlite_guardrails::guardrail_records::record::GuardrailSpanSink;
use betterlite_guardrails::guardrail_selection::gate::GuardrailSelection as _;
use betterlite_guardrails::guardrail_translation::{
    BaseTranslation as _, TranslationCall, transform_user_key_metadata,
};
use betterlite_guardrails::unified_dispatch::registry::{
    ResponseKind, TranslationRegistry, ensure_request_metadata, infer_call_type,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
const LOGGED_CALL_TYPES: [CallType; 4] = [
    CallType::PassThroughEndpoint,
    CallType::AllmPassthroughRoute,
    CallType::Ocr,
    CallType::Aocr,
];
const PRE_CALL_EVENTS: [Event; 2] = [Event::PreCall, Event::PreMcpCall];
const DURING_CALL_EVENTS: [Event; 2] = [Event::DuringCall, Event::DuringMcpCall];
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GuardrailSkipDefaults {
    pub system: bool,
    pub tool: bool,
}
pub struct GuardrailToRun<G> {
    pub guardrail: Arc<G>,
    pub base: Arc<GuardrailBase>,
    pub skip_flags: GuardrailSkipFlags,
}
pub struct HookRequest<'call> {
    pub data: &'call mut BTreeMap<String, GuardrailValue>,
    pub user_api_key_dict: &'call BTreeMap<String, GuardrailValue>,
    pub principal: &'call Principal,
    pub tool_calls: Arc<DualLocalCache>,
    pub logging_obj: Option<&'call mut GuardrailLogTarget>,
    pub logging_call_type: Option<CallType>,
}
pub struct InputCall<'call, G> {
    pub guardrail: Option<&'call GuardrailToRun<G>>,
    pub request: HookRequest<'call>,
    pub call_type: HookCallType,
}
pub struct CallResponse {
    pub body: GuardrailValue,
    pub kind: ResponseKind,
}
type Translation<S, A, H> = UnifiedTranslation<S, A, H>;
pub struct UnifiedGuardrailHooks<S, A, H: PostCallSuccessHook + Sync, R> {
    pub registry: Arc<TranslationRegistry<Translation<S, A, H>>>,
    pub recorder: R,
    pub routes: Arc<RouteCatalog>,
    pub sink: Arc<dyn GuardrailSpanSink + Send + Sync>,
    pub clock: Arc<dyn InvocationClock>,
    pub skip_defaults: GuardrailSkipDefaults,
}
impl<S, A, H, R> UnifiedGuardrailHooks<S, A, H, R>
where
    S: StampSource + Send + Sync,
    A: ChunkAssembler + Send + Sync,
    H: PostCallSuccessHook + Sync,
    R: AppliedGuardrailRecorder,
{
    pub async fn pre_call<G>(&self, call: InputCall<'_, G>) -> Result<(), GuardrailFailure>
    where
        G: GuardrailContract + Send + Sync,
    {
        let guardrail = call.guardrail;
        let rewritten = self.rewrite_input(call, PRE_CALL_EVENTS).await?;
        if let (Some(data), Some(applied)) = (rewritten, guardrail)
            && !applied.base.settings.switches.records_own_information
        {
            let name = applied.base.settings.guardrail_name.as_deref();
            self.recorder.record(data, name);
        }
        Ok(())
    }
    pub async fn moderation<G>(&self, call: InputCall<'_, G>) -> Result<(), GuardrailFailure>
    where
        G: GuardrailContract + Send + Sync,
    {
        self.rewrite_input(call, DURING_CALL_EVENTS)
            .await
            .map(|_data| ())
    }
    async fn rewrite_input<'call, G: GuardrailContract + Send>(
        &self,
        call: InputCall<'call, G>,
        [plain_event, mcp_event]: [Event; 2],
    ) -> Result<Option<&'call mut BTreeMap<String, GuardrailValue>>, GuardrailFailure> {
        let known_call_type = match call.call_type {
            HookCallType::Known(call_type) => Some(call_type),
            HookCallType::Unlisted(_) => None,
        };
        let mcp_call = known_call_type.is_some_and(|named| MCP_CALL_TYPES.contains(&named));
        let event_type = if mcp_call { mcp_event } else { plain_event };
        let Some(applied) = call.guardrail else {
            return Ok(None);
        };
        let Some(to_apply) = self.admitted(applied, &call.request, event_type)? else {
            return Ok(None);
        };
        let Some(call_type) = known_call_type else {
            return Ok(None);
        };
        let Some(entry) = self.registry.get(call_type) else {
            return Ok(None);
        };
        let HookRequest {
            data,
            user_api_key_dict,
            logging_obj,
            ..
        } = call.request;
        ensure_request_metadata(data, transform_user_key_metadata(Some(user_api_key_dict)));
        let before_records = standard_log_count(data, None);
        let outcome = entry
            .translation
            .process_input_messages(data, &to_apply, logging_obj)
            .await;
        if !applied.base.settings.switches.records_own_information || outcome.is_err() {
            standard_log_count(data, Some(before_records));
        }
        outcome?;
        Ok(Some(data))
    }
    pub async fn post_call_success<G: GuardrailContract + Send>(
        &self,
        guardrail: Option<&GuardrailToRun<G>>,
        request: HookRequest<'_>,
        response: CallResponse,
    ) -> Result<Option<GuardrailValue>, GuardrailFailure> {
        let Some(applied) = guardrail else {
            return Ok(None);
        };
        self.post_call_for(applied, request, response, Event::PostCall)
            .await
    }
    pub async fn post_call_for<G: GuardrailContract + Send>(
        &self,
        applied: &GuardrailToRun<G>,
        request: HookRequest<'_>,
        response: CallResponse,
        event: Event,
    ) -> Result<Option<GuardrailValue>, GuardrailFailure> {
        let Some(to_apply) = self.admitted(applied, &request, event)? else {
            return Ok(None);
        };
        let Some(translation) = self.output_translation(&to_apply, &request, response.kind, event)
        else {
            return Ok(Some(response.body));
        };
        let original = response.body.clone();
        let before_records = standard_log_count(request.data, None);
        let call = TranslationCall {
            user_api_key_dict: Some(request.user_api_key_dict),
            request_data: Some(&mut *request.data),
            logging_obj: request.logging_obj,
            stream_transform_sink: None,
            deliver_ended_stream_rewrites: false,
        };
        let outcome = translation
            .process_output_response(response.body, &to_apply, call)
            .await;
        if !applied.base.settings.switches.records_own_information || outcome.is_err() {
            standard_log_count(request.data, Some(before_records));
        }
        let checked = outcome.map_err(|failure| with_original_response(failure, original))?;
        if !applied.base.settings.switches.records_own_information {
            self.recorder
                .record(request.data, to_apply.guardrail_name.as_deref());
        }
        Ok(Some(checked))
    }
    fn output_translation<G>(
        &self,
        to_apply: &GuardrailToApply<RecordedGuardrail<G>>,
        request: &HookRequest<'_>,
        kind: ResponseKind,
        event: Event,
    ) -> Option<&Translation<S, A, H>> {
        if event == Event::PostMcpCall {
            return Some(&self.registry.get(CallType::CallMcpTool)?.translation);
        }
        let route = match request.user_api_key_dict.get("request_route") {
            Some(GuardrailValue::Text(route)) => Some(route.as_str()),
            Some(_) | None => None,
        };
        let name = to_apply.guardrail_name.as_deref().unwrap_or("None");
        let route_label = route.unwrap_or("None");
        let Some(call_type) = self.resolve_call_type(route, kind, request.logging_call_type) else {
            tracing::warn!(
                "Guardrail '{name}' selected for route '{route_label}' but its call type could not be resolved; skipping post-call scanning. Add the route to API_ROUTE_TO_CALL_TYPES."
            );
            return None;
        };
        let Some(entry) = self.registry.get(call_type) else {
            let call_type_name = serde_json::to_string(&call_type).unwrap_or_default();
            tracing::warn!(
                "Guardrail '{name}' selected for route '{route_label}' but call type '{}' has no guardrail translation handler; skipping post-call scanning.",
                call_type_name.trim_matches('"')
            );
            return None;
        };
        Some(&entry.translation)
    }
    fn resolve_call_type(
        &self,
        route: Option<&str>,
        kind: ResponseKind,
        logged: Option<CallType>,
    ) -> Option<CallType> {
        route
            .and_then(|path| self.routes.call_types_for(path).ok().flatten())
            .and_then(|call_types| call_types.first().copied())
            .or_else(|| infer_call_type(kind))
            .or_else(|| logged.filter(|call_type| LOGGED_CALL_TYPES.contains(call_type)))
    }
    fn admitted<G>(
        &self,
        applied: &GuardrailToRun<G>,
        request: &HookRequest<'_>,
        event_type: Event,
    ) -> Result<Option<GuardrailToApply<RecordedGuardrail<G>>>, GuardrailFailure> {
        let should_run = applied
            .base
            .should_run_guardrail(&*request.data, event_type, &BTreeSet::new())
            .map_err(|error| GuardrailFailure::Other(error.to_string()))?;
        let guardrail_name = applied.base.settings.guardrail_name.clone();
        if !should_run {
            tracing::debug!(
                "UnifiedLLMGuardrails: scanning disabled for {}",
                guardrail_name.as_deref().unwrap_or("None")
            );
            return Ok(None);
        }
        Ok(Some(GuardrailToApply {
            guardrail: Arc::new(RecordedGuardrail {
                guardrail: Arc::clone(&applied.guardrail),
                base: Arc::clone(&applied.base),
                sink: Arc::clone(&self.sink),
                clock: Arc::clone(&self.clock),
            }),
            guardrail_name,
            principal: request.principal.clone(),
            tool_calls: Arc::clone(&request.tool_calls),
            skip_flags: applied.skip_flags,
            global_flags: GlobalSkipFlags {
                skip_system_message: self.skip_defaults.system,
                skip_tool_message: self.skip_defaults.tool,
            },
        }))
    }
}
fn standard_log_count(
    data: &mut BTreeMap<String, GuardrailValue>,
    previous_count: Option<usize>,
) -> usize {
    if let Some(GuardrailValue::Object(bucket)) =
        data.get_mut(if data.contains_key("litellm_metadata") {
            "litellm_metadata"
        } else {
            "metadata"
        })
        && let Some(value) = bucket.get_mut("standard_logging_guardrail_information")
    {
        if let GuardrailValue::Array(records) = value {
            if let Some(previous) = previous_count
                && records.len().saturating_sub(previous) > 1
            {
                records.pop();
            }
            return records.len();
        }
        return usize::from(!matches!(value, GuardrailValue::Null));
    }
    0
}
mod tests;
