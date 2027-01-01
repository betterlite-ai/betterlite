use std::sync::Arc;

use betterlite_config::tls::Verification;
use betterlite_http::user_url::validate::{SystemResolver, UrlValidator};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;

use super::connected::block_on_init;
use super::otel::shared::SharedOtel;
use super::{CatalogError, CatalogInputs, CatalogSources};
use crate::callback_logger::CallbackLogger;
use crate::finops::pointfive::logger::client::{PointFiveService, UploadClientSource as _};
use crate::finops::pointfive::logger::{CALLBACK_NAME, PointFiveDeps, PointFiveLogger};
use crate::finops::pointfive::upload::transport::PointFiveHttp;
use crate::otel::logger_runtime::LoggerRuntime;

mod tests;

// a catalog built without with_pointfive has no reader for the key and url, so the name is unavailable
pub fn build<'inputs, Sources>(
    sources: Sources,
    _runtime: Option<&LoggerRuntime>,
    _shared: &SharedOtel,
    in_memory: &mut Vec<Arc<dyn CallbackLogger>>,
    secrets: Option<&LiveSecrets>,
) -> Result<Arc<dyn CallbackLogger>, CatalogError>
where
    CatalogSources<&'inputs CatalogInputs>: From<Sources>,
{
    let Some(live) = secrets else {
        return Err(CatalogError::Unavailable {
            name: CALLBACK_NAME.to_owned(),
        });
    };
    // the pointfive arm hands back the PointFiveLogger already in _in_memory_loggers before it builds another
    if let Some(existing) = in_memory
        .iter()
        .find(|logger| logger.callback_name() == CALLBACK_NAME)
    {
        return Ok(Arc::clone(existing));
    }
    started(
        CatalogSources::<&'inputs CatalogInputs>::from(sources),
        live,
    )
}

fn started(
    sources: CatalogSources<&CatalogInputs>,
    live: &LiveSecrets,
) -> Result<Arc<dyn CallbackLogger>, CatalogError> {
    let CatalogSources { inputs, privacy } = sources;
    let params = inputs
        .config
        .sections
        .pointfive_params
        .params
        .as_deref()
        .cloned()
        .unwrap_or_default();
    let source = Arc::new(upload_source(inputs, live.clone()));
    // __init__ refuses a logger without a key and drops the client it built, so every flush reads the key again
    block_on_init(source.upload_client(&params))?.map_err(|error| CatalogError::Init {
        message: error.to_string(),
    })?;
    let logger = PointFiveLogger::new(
        params,
        PointFiveDeps {
            source,
            given_upload_client: None,
            privacy,
            start_periodic_flush: true,
            tasks: inputs.tracker.clone(),
            shutdown: inputs.shutdown.clone(),
        },
    );
    Ok(logger)
}

fn upload_source(inputs: &CatalogInputs, secrets: LiveSecrets) -> PointFiveService {
    let policy = &inputs.config.sections.user_url_policy;
    PointFiveService::new(
        Arc::new(PointFiveHttp {
            client: inputs.http.clone(),
        }),
        Arc::new(UrlValidator::new(
            SystemResolver,
            &policy.user_url_allowed_hosts,
            &Verification::Enabled,
        )),
        secrets,
    )
}
