use std::sync::Arc;

use betterlite_core::routes::RouteMetadataError;
use betterlite_core::routes::catalog::{CATALOG, RouteCatalog};
use thiserror::Error;

use super::clock::SystemClock;
use crate::guardrails::catalog_apply::ports::NoSpans;
use crate::guardrails::pipeline_executor::hooks::{OwnGuardrailHooks, PipelineUnifiedHooks};
use crate::guardrails::unified_guardrail::hooks::{GuardrailSkipDefaults, UnifiedGuardrailHooks};
use crate::guardrails::unified_guardrail::recorder::MetadataGuardrailRecorder;
use crate::proxy_logging::session_hooks::fields::CallerToolCallStore;
use crate::proxy_logging::translations::assembler::CollectedAssembler;
use crate::proxy_logging::translations::post_call::RegistryPostCall;
use crate::proxy_logging::translations::registry::translations;
use crate::proxy_logging::translations::stamps::ClockStamps;
use crate::state::ServerState;

#[derive(Debug, Error)]
pub enum UnifiedHooksError {
    #[error("the pinned route metadata catalog does not parse")]
    Catalog(#[from] RouteMetadataError),
    #[error("the translation registry is not installed on ProxyLogging yet")]
    Missing,
}

pub(super) type InnerHooks = UnifiedGuardrailHooks<
    ClockStamps,
    CollectedAssembler,
    RegistryPostCall,
    MetadataGuardrailRecorder,
>;

pub struct ProductionUnifiedHooks {
    pub(super) unified: Arc<InnerHooks>,
    pub(super) own_hooks: Arc<dyn OwnGuardrailHooks>,
    // each hook call reads the tool-call view of the key it authenticated with
    pub(super) tool_calls: CallerToolCallStore,
}

impl ProductionUnifiedHooks {
    #[must_use]
    pub fn pipeline_hooks(&self) -> Arc<dyn PipelineUnifiedHooks> {
        let inner = Arc::clone(&self.unified);
        let hooks: Arc<dyn PipelineUnifiedHooks> = inner;
        hooks
    }
}

// LiteLLM's UnifiedLLMGuardrails over the process's one translation registry
pub fn unified_hooks(
    state: &ServerState,
) -> Result<Arc<ProductionUnifiedHooks>, UnifiedHooksError> {
    let registry = translations(&state.shared.proxy_logging).ok_or(UnifiedHooksError::Missing)?;
    let skip = &state.config.sections.guardrail_message_skip;
    let inner: Arc<InnerHooks> = Arc::new(UnifiedGuardrailHooks {
        registry,
        recorder: MetadataGuardrailRecorder,
        routes: Arc::new(RouteCatalog::parse(CATALOG)?),
        sink: Arc::new(NoSpans),
        clock: Arc::new(SystemClock),
        skip_defaults: GuardrailSkipDefaults {
            system: skip.skip_system_message,
            tool: skip.skip_tool_message,
        },
    });
    let classes = Arc::clone(&state.shared.guardrails.classes);
    let own_hooks: Arc<dyn OwnGuardrailHooks> = classes;
    Ok(Arc::new(ProductionUnifiedHooks {
        unified: inner,
        own_hooks,
        tool_calls: CallerToolCallStore::of_server(state),
    }))
}
