use std::sync::{Arc, Mutex, PoisonError};

use betterlite_core::api::image_edit_call::logging::{ImageEditLogger, PreCallRecord};
use betterlite_logging::logging_pre_post::error::PrePostError;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::updates::{self, CallUpdate};
use betterlite_models::decisions::Json;
use betterlite_openai::api::image_contracts::records::ImageParams;
use betterlite_provider::api::rerank_operations::logging::logging_state;
use indexmap::IndexMap;

use super::{ImageCalls, ImageEditCall, ImageRouteFailure, RecordingClient, error};

// Logging.update_from_kwargs on the call's logging object, with the kwargs image_edit received
pub(super) struct RouteEditLogger {
    state: Arc<Mutex<LoggingState>>,
    kwargs: ImageParams,
    routed: ImageParams,
}

impl ImageEditLogger for RouteEditLogger {
    fn update_from_kwargs(&mut self, mut record: PreCallRecord) -> Result<(), PrePostError> {
        record.litellm_params.extend(self.routed.clone());
        let mut held = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let update = CallUpdate {
            model: Some(record.model),
            user: record.user,
            optional_params: record.optional_params,
            additional_params: IndexMap::from([(
                String::from("custom_llm_provider"),
                Json::Text(record.custom_llm_provider),
            )]),
        };
        updates::update_from_kwargs(
            &mut held,
            &self.kwargs,
            Some(&record.litellm_params),
            update,
        )
        .map_err(|source| PrePostError::CallbackFailed {
            message: source.to_string(),
        })
    }
}

pub(super) fn logger(
    calls: &ImageCalls,
    client: &RecordingClient,
    model: &str,
    call: &ImageEditCall,
) -> Result<RouteEditLogger, ImageRouteFailure> {
    let redactor = &calls.executor.redactor;
    let state = if let Some(handle) = &client.logging {
        Arc::clone(&handle.state)
    } else {
        let own = logging_state(redactor, "aimage_edit", model, "", &call.kwargs)
            .map_err(|source| error::provider_failure(500, source.to_string()))?;
        Arc::new(Mutex::new(own))
    };
    Ok(RouteEditLogger {
        state,
        kwargs: call.kwargs.clone(),
        routed: client.logged_kwargs.clone(),
    })
}
