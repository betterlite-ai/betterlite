use std::sync::Arc;

use betterlite_config::sections::callback_settings::names::CallbackName;
use betterlite_config::tls::Verification;
use betterlite_http::user_url::validate::{SystemResolver, UrlValidator};

use super::otel::maybe;
use super::otel::shared::SharedOtel;
use super::{ArmBuild, CatalogError, CatalogInputs, listed_in_settings};
use crate::callback_logger::CallbackLogger;
use crate::finops::pointfive::logger::client::{PointFiveService, UploadClientSource as _};
use crate::finops::pointfive::logger::{CALLBACK_NAME, PointFiveDeps, PointFiveLogger};
use crate::finops::pointfive::upload::PointFiveUploadClient;
use crate::finops::pointfive::upload::transport::PointFiveHttp;
use crate::otel::logger_runtime::LoggerRuntime;

mod tests;

// what the startup step resolved, handed to the arm by with_pointfive
pub struct PointFiveStartup {
    client: Option<PointFiveUploadClient>,
}

// The startup step: a listed pointfive resolves its key before the logger exists, as its __init__ does
pub async fn connect_pointfive(inputs: &CatalogInputs) -> Result<PointFiveStartup, CatalogError> {
    if !listed_in_settings(inputs, CALLBACK_NAME) {
        return Ok(PointFiveStartup { client: None });
    }
    let params = inputs
        .config
        .sections
        .pointfive_params
        .params
        .as_deref()
        .cloned()
        .unwrap_or_default();
    let client = upload_source(inputs)
        .upload_client(&params)
        .await
        .map_err(|error| CatalogError::Init {
            message: error.to_string(),
        })?;
    Ok(PointFiveStartup {
        client: Some(client),
    })
}

pub fn build(
    inputs: &CatalogInputs,
    _runtime: Option<&LoggerRuntime>,
    _shared: &SharedOtel,
    _in_memory: &mut Vec<Arc<dyn CallbackLogger>>,
    startup: Option<&PointFiveStartup>,
) -> Result<Arc<dyn CallbackLogger>, CatalogError> {
    let Some(startup) = startup else {
        return Err(CatalogError::Unavailable {
            name: CALLBACK_NAME.to_owned(),
        });
    };
    let params = inputs
        .config
        .sections
        .pointfive_params
        .params
        .as_deref()
        .cloned()
        .unwrap_or_default();
    let logger = PointFiveLogger::new(
        params,
        PointFiveDeps {
            source: Arc::new(upload_source(inputs)),
            given_upload_client: startup.client.clone(),
            global_message_redaction: inputs
                .config
                .sections
                .logging_privacy
                .turn_off_message_logging,
            start_periodic_flush: true,
            tasks: inputs.tracker.clone(),
            shutdown: inputs.shutdown.clone(),
        },
    );
    Ok(logger)
}

// with_pointfive hands the startup client to the arm through the catalog's own build closure
#[must_use]
pub(super) fn wrap(dispatch: ArmBuild, startup: PointFiveStartup) -> ArmBuild {
    Arc::new(
        move |name: CallbackName,
              inputs: &CatalogInputs,
              runtime: Option<&LoggerRuntime>,
              shared: &SharedOtel,
              in_memory: &mut Vec<Arc<dyn CallbackLogger>>|
              -> Result<Arc<dyn CallbackLogger>, CatalogError> {
            if name == CallbackName::Pointfive {
                let logger = build(inputs, runtime, shared, in_memory, Some(&startup))?;
                maybe::push_once(in_memory, &logger);
                return Ok(logger);
            }
            dispatch(name, inputs, runtime, shared, in_memory)
        },
    )
}

fn upload_source(inputs: &CatalogInputs) -> PointFiveService {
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
        Arc::clone(&inputs.env),
    )
}
