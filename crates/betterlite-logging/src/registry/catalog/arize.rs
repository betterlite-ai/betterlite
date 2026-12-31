use std::sync::Arc;

use super::otel::shared::SharedOtel;
use super::otel::{legacy, maybe};
use super::{CatalogError, CatalogInputs, CatalogSources};
use crate::callback_logger::CallbackLogger;
use crate::otel::callbacks::arize_callback::{arize_lifecycle, otel_config};
use crate::otel::legacy_lifecycle::logger::LegacyOtelLogger;
use crate::otel::logger_runtime::LoggerRuntime;

pub const CALLBACK_NAME: &str = "arize";

// litellm_logging's arize arm: V2 first, then B3862's ArizeLogger over the registration config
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
    let config = otel_config(&shared.env);
    let mut prepared = legacy::prepare(context.inputs, shared, config, Some(CALLBACK_NAME))?;
    let options = prepared.options()?;
    let lifecycle = arize_lifecycle(prepared.otel, options);
    Ok(Arc::new(LegacyOtelLogger::new(
        Arc::new(lifecycle),
        context.privacy,
    )))
}

mod tests;
