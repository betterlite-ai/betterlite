use super::bedrock_convert::{chunk_item, epoch_seconds, failed, item_chunk, stream_error};
use super::bedrock_runtime::ProductionHookRuntime;
use crate::guardrails::bedrock_passthrough::event_stream::hook::PostCallSuccessHook;
use crate::guardrails::bedrock_passthrough::text_paths::SkipFlags;
use crate::guardrails::chat_guardrail_translation::rewrites::error::RewriteError;
use crate::guardrails::chat_guardrail_translation::rewrites::rebuild_ended_stream::{
    ChunkAssembler, StreamChunkAssembler,
};
use crate::guardrails::chat_guardrail_translation::rewrites::response::ChatResponse;
use crate::guardrails::responses_translation::block_events::BlockStamp;
use crate::guardrails::unified_chat::stamps::StampSource;
use crate::guardrails::unified_guardrail::apply_record::InvocationClock;
use crate::guardrails::unified_guardrail::entries::{RegistryConfig, build_registry};
use crate::guardrails::unified_guardrail::translation::UnifiedTranslation;
use crate::guardrails::unified_stream::StreamOutput;
use crate::guardrails::unified_stream_hook::error::StreamHookError;
use crate::guardrails::unified_stream_hook::run::run_streaming_iterator_hook;
use crate::guardrails::unified_stream_hook::{HookGuardrail, StreamFlagSources, StreamHookParams};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_bedrock::guardrail_hooks::chunks::StreamChunk;
use betterlite_bedrock::guardrail_hooks::errors::HookFailure;
use betterlite_bedrock::guardrail_hooks::runtime::UnifiedCall;
use betterlite_bedrock_guardrails::bedrock_transport::BedrockGuardrail;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::routes::{CallType, catalog::RouteCatalog};
use betterlite_guardrails::guardrail_message_scope::scoped_indices::GlobalSkipFlags;
use betterlite_guardrails::guardrail_message_scope::scoped_indices::GuardrailSkipFlags;
use betterlite_guardrails::guardrail_message_scope::{Object, StreamItem};
use betterlite_guardrails::guardrail_translation::GuardrailToApply;
use betterlite_guardrails::unified_dispatch::flags::{
    // ast-grep-ignore: no-long-names
    STREAMING_BUFFER_RELEASE_ON_SCAN,
    // ast-grep-ignore: no-long-names
    STREAMING_BUFFER_UNTIL_MODERATED,
    STREAMING_END_OF_STREAM_ONLY,
    STREAMING_SAMPLING_RATE,
};
use betterlite_guardrails::unified_dispatch::registry::TranslationRegistry;
use betterlite_prompts::response_tool_calls::structured::RouteCallTypes;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::collected_assembly::silent::{NoCosts, silent_hooks};
use futures_util::StreamExt as _;
use futures_util::stream::iter as chunk_stream;
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::{Future, ready};
use std::sync::Arc;
use uuid::Uuid;
type RuntimeRegistry =
    TranslationRegistry<UnifiedTranslation<RuntimeAdapters, RuntimeAdapters, RuntimeAdapters>>;
#[derive(Clone)]
pub(super) struct RuntimeAdapters {
    pub(super) clock: Arc<dyn InvocationClock>,
}
impl StampSource for RuntimeAdapters {
    fn stamp(&self) -> BlockStamp {
        let id = Uuid::new_v4();
        BlockStamp {
            response_id: format!("chatcmpl-{id}"),
            message_id: format!("msg_{id}"),
            created_at: epoch_seconds(self.clock.now()),
        }
    }
}
impl ChunkAssembler for RuntimeAdapters {
    async fn assemble(&self, chunks: &[Object]) -> Result<ChatResponse, RewriteError> {
        let Some(counter) = CollectedCounter::bundled() else {
            return Err(RewriteError::NotAChatResponse);
        };
        let Ok(hooks) = silent_hooks() else {
            return Err(RewriteError::NotAChatResponse);
        };
        StreamChunkAssembler {
            costs: &NoCosts,
            counter: &counter,
            hooks: &hooks,
            now: epoch_seconds(self.clock.now()),
        }
        .assemble(chunks)
        .await
    }
}
impl PostCallSuccessHook for RuntimeAdapters {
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
pub(super) struct RouteView<'catalog>(pub(super) &'catalog RouteCatalog);
impl RouteCallTypes<CallType> for RouteView<'_> {
    fn call_types_for_route(&self, route: &str) -> Option<Vec<CallType>> {
        self.0
            .call_types_for(route)
            .ok()
            .flatten()
            .map(<[CallType]>::to_vec)
    }
}
pub(super) fn request_route_of(data: &Object) -> Option<String> {
    if let Some(GuardrailValue::Text(route)) = data.get("request_route")
        && !route.is_empty()
    {
        return Some(route.clone());
    }
    for key in ["litellm_metadata", "metadata"] {
        if let Some(GuardrailValue::Object(fields)) = data.get(key)
            && let Some(GuardrailValue::Text(route)) = fields.get("user_api_key_request_route")
            && !route.is_empty()
        {
            return Some(route.clone());
        }
    }
    None
}
fn applied_guardrail(
    runtime: &ProductionHookRuntime,
) -> Result<GuardrailToApply<ProductionHookRuntime>, HookFailure> {
    let principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"bedrock-guardrail","auth_method":"api_key"}"#,
    )
    .map_err(|error| failed(&error.to_string()))?;
    Ok(GuardrailToApply {
        guardrail: Arc::new(runtime.clone()),
        guardrail_name: runtime.base.settings.guardrail_name.clone(),
        principal,
        tool_calls: Arc::clone(&runtime.tool_cache),
        skip_flags: GuardrailSkipFlags::default(),
        global_flags: GlobalSkipFlags::default(),
    })
}
pub(super) fn streaming_attributes(
    guardrail: &BedrockGuardrail,
) -> BTreeMap<String, GuardrailValue> {
    BTreeMap::from([
        (
            // ast-grep-ignore: no-long-names
            STREAMING_BUFFER_UNTIL_MODERATED.to_owned(),
            GuardrailValue::Boolean(guardrail.buffer_until_moderated),
        ),
        (
            STREAMING_SAMPLING_RATE.to_owned(),
            GuardrailValue::UnsignedInteger(guardrail.streaming_sampling_rate.0),
        ),
        (
            STREAMING_END_OF_STREAM_ONLY.to_owned(),
            GuardrailValue::Boolean(guardrail.streaming_end_of_stream_only),
        ),
        (
            // ast-grep-ignore: no-long-names
            STREAMING_BUFFER_RELEASE_ON_SCAN.to_owned(),
            GuardrailValue::Boolean(guardrail.buffer_release_on_scan),
        ),
    ])
}
fn stream_flags(runtime: &ProductionHookRuntime) -> StreamFlagSources {
    StreamFlagSources {
        attributes: streaming_attributes(&runtime.guardrail),
        guardrail_config: BTreeMap::new(),
        optional_params: runtime.guardrail.optional_params.0.clone(),
    }
}
fn stream_chunks(
    outputs: Vec<Result<StreamOutput, StreamHookError<Infallible>>>,
) -> Result<Vec<StreamChunk>, HookFailure> {
    let mut result = Vec::new();
    for output in outputs {
        match output {
            Ok(StreamOutput::Item(item)) => result.push(item_chunk(item)),
            Ok(StreamOutput::BlockChunks(frames)) => {
                result.extend(frames.into_iter().map(StreamChunk::Bytes));
            }
            Err(error) => return Err(stream_error(error)),
        }
    }
    Ok(result)
}
pub(super) async fn delegate(
    runtime: &ProductionHookRuntime,
    call: UnifiedCall<'_>,
) -> Result<Vec<StreamChunk>, HookFailure> {
    let request_data = call.request_data;
    let chunks = call.chunks;
    let buffer_until_moderated_default = call.buffer_until_moderated_default;
    let route = request_route_of(request_data);
    let mut user_api_key_dict = BTreeMap::new();
    if let Some(name) = route.as_deref() {
        user_api_key_dict.insert(
            "request_route".to_owned(),
            GuardrailValue::Text(name.to_owned()),
        );
    }
    let registry = runtime_registry(runtime);
    let applied = applied_guardrail(runtime)?;
    let hook_params = StreamHookParams {
        guardrail: Some(HookGuardrail {
            guardrail: &applied,
            base: &runtime.base,
        }),
        registry: &registry,
        routes: runtime.routes.as_ref(),
        request_data,
        user_api_key_dict: &user_api_key_dict,
        request_route: route.as_deref(),
        flags: stream_flags(runtime),
        buffer_until_moderated_default,
    };
    let source = chunk_stream(
        chunks
            .into_iter()
            .map(|chunk| Ok::<StreamItem, Infallible>(chunk_item(chunk))),
    );
    let outputs = run_streaming_iterator_hook(hook_params, source)
        .collect::<Vec<_>>()
        .await;
    stream_chunks(outputs)
}
fn runtime_registry(runtime: &ProductionHookRuntime) -> RuntimeRegistry {
    let adapters = RuntimeAdapters {
        clock: Arc::clone(&runtime.clock),
    };
    build_registry(&RegistryConfig {
        stamps: adapters.clone(),
        assembler: adapters.clone(),
        limits: ApiLimits::default(),
        hook: adapters,
        bedrock_skip: SkipFlags::default(),
        guardrail_name: runtime.base.settings.guardrail_name.clone(),
        passthrough_guardrails_config: None,
    })
}
