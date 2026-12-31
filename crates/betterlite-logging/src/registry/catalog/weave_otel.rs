use std::sync::Arc;

use secrecy::ExposeSecret as _;

use super::otel::shared::SharedOtel;
use super::otel::{legacy, maybe};
use super::{CatalogError, CatalogInputs, CatalogSources};
use crate::callback_logger::CallbackLogger;
use crate::otel::callbacks::weave::weave_lifecycle;
use crate::otel::integrations::weave_settings::WeaveOtelConfig;
use crate::otel::legacy_lifecycle::logger::LegacyOtelLogger;
use crate::otel::legacy_policy::config::{Exporter, OpenTelemetryConfig};
use crate::otel::logger_runtime::LoggerRuntime;

pub const CALLBACK_NAME: &str = "weave_otel";

// litellm_logging's weave_otel arm: V2 first, then B3863's WeaveOtelLogger over the WANDB_* variables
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
    let config = legacy_config(context.inputs, shared)?;
    let mut prepared = legacy::prepare(context.inputs, shared, config, Some(CALLBACK_NAME))?;
    let options = prepared.options()?;
    let lifecycle = weave_lifecycle(prepared.otel, options);
    Ok(Arc::new(LegacyOtelLogger::new(
        Arc::new(lifecycle),
        context.privacy,
    )))
}

// the Weave traces URL and the Authorization,project_id header pair get_weave_otel_config builds
pub(crate) fn legacy_config(
    inputs: &CatalogInputs,
    shared: &SharedOtel,
) -> Result<OpenTelemetryConfig, CatalogError> {
    let weave =
        WeaveOtelConfig::from_env(inputs.env.as_ref()).map_err(|source| CatalogError::Init {
            message: source.to_string(),
        })?;
    Ok(super::otel::vendor_config(
        Exporter::Named(weave.protocol.exporter_kind().to_owned()),
        weave.endpoint,
        Some(weave.otlp_auth_headers.expose_secret().to_owned()),
        shared,
    ))
}

mod tests;
