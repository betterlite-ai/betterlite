use std::sync::Arc;
use std::time::SystemTime;

use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_guardrails::unified_dispatch::registry::TranslationRegistry;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::collected_assembly::silent::silent_hooks;
use uuid::Uuid;

use super::assembler::CollectedAssembler;
use super::error::TranslationsError;
use super::post_call::RegistryPostCall;
use super::stamps::ClockStamps;
use crate::guardrails::bedrock_passthrough::text_paths::SkipFlags;
use crate::guardrails::unified_guardrail::entries::{RegistryConfig, build_registry};
use crate::guardrails::unified_guardrail::translation::UnifiedTranslation;
use crate::proxy_logging::state::ProxyLogging;
use crate::state::ServerState;

pub type ProductionRegistry =
    TranslationRegistry<UnifiedTranslation<ClockStamps, CollectedAssembler, RegistryPostCall>>;

// Built once at startup; the Responses translation reads each caller's tool-call view from the guardrail it is handed
pub fn translation_registry(
    state: &ServerState,
) -> Result<Arc<ProductionRegistry>, TranslationsError> {
    let counter = CollectedCounter::bundled().ok_or(TranslationsError::NoCounter)?;
    let assembler = CollectedAssembler {
        counter: Arc::new(counter),
        hooks: Arc::new(silent_hooks()?),
        now: SystemTime::now,
    };
    let config = RegistryConfig {
        stamps: ClockStamps {
            now: SystemTime::now,
            next_id: Uuid::new_v4,
        },
        assembler,
        limits: ApiLimits::default(),
        hook: RegistryPostCall(Arc::downgrade(&state.shared.proxy_logging)),
        bedrock_skip: SkipFlags::default(),
        guardrail_name: None,
        // LiteLLM's mapping builds each translation with no arguments, so no endpoint's guardrail config reaches it here
        passthrough_guardrails_config: None,
    };
    Ok(Arc::new(build_registry(&config)))
}

// clippy's multiple_inherent_impl keeps these off ProxyLogging, whose one impl block is getters.rs
pub fn install_translations(
    logging: &ProxyLogging,
    registry: Arc<ProductionRegistry>,
) -> Result<(), TranslationsError> {
    logging
        .core
        .translations
        .set(registry)
        .map_err(|_refused| TranslationsError::AlreadyInstalled)
}

#[must_use]
// ast-grep-ignore: no-one-line-functions - B10332, B10341 and B10343 read the installed registry through this getter
pub fn translations(logging: &ProxyLogging) -> Option<Arc<ProductionRegistry>> {
    logging.core.translations.get().map(Arc::clone)
}
