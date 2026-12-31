use std::sync::Arc;

use super::otel::shared::SharedOtel;
use super::otel::{legacy, maybe, phoenix_auto};
use super::{CatalogError, CatalogInputs, CatalogSources, LoggerCatalog};
use crate::callback_logger::CallbackLogger;
use crate::otel::callbacks::phoenix_callback::{otel_config, phoenix_lifecycle};
use crate::otel::legacy_lifecycle::logger::LegacyOtelLogger;
use crate::otel::logger_runtime::LoggerRuntime;

pub const CALLBACK_NAME: &str = "arize_phoenix";

// litellm_logging's arize_phoenix arm: V2 first, then B3862's ArizePhoenixLogger over its config
pub fn build<'inputs, Sources>(
    sources: Sources,
    runtime: Option<&LoggerRuntime>,
    shared: &SharedOtel,
    in_memory: &mut Vec<Arc<dyn CallbackLogger>>,
) -> Result<Arc<dyn CallbackLogger>, CatalogError>
where
    CatalogSources<&'inputs CatalogInputs>: From<Sources>,
{
    let context = CatalogSources::<&'inputs CatalogInputs>::from(sources);
    if let Some(logger) = maybe::v2(context.inputs, runtime, CALLBACK_NAME, in_memory)? {
        return Ok(logger);
    }
    let config = otel_config(&shared.env).map_err(|source| CatalogError::Init {
        message: source.to_string(),
    })?;
    let mut prepared = legacy::prepare(context.inputs, shared, config, Some(CALLBACK_NAME))?;
    let options = prepared.options()?;
    let lifecycle = phoenix_lifecycle(prepared.otel, options, &shared.env);
    Ok(Arc::new(LegacyOtelLogger::new(
        Arc::new(lifecycle),
        context.privacy,
    )))
}

pub(super) fn auto_start(catalog: &LoggerCatalog) {
    if !phoenix_auto::configured(catalog.inputs.env.as_ref()) {
        return;
    }
    match catalog.resolve_logger(phoenix_auto::CALLBACK_NAME) {
        Ok(Some(logger)) => tracing::info!(
            logger = logger.callback_name(),
            "Auto-initialized Arize Phoenix logger alongside otel"
        ),
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(%error, "Failed to auto-initialize Arize Phoenix logger");
        }
    }
}

mod tests;
