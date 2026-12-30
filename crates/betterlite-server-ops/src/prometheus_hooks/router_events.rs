mod tests;

use std::time::Instant;

use async_trait::async_trait;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_error::normalize::class::Class;
use betterlite_logging::prometheus::failure::exception::LabelException;
// ast-grep-ignore: no-long-names
use betterlite_logging::prometheus_deployment::counters::increment_deployment_cooled_down;
use betterlite_logging::prometheus_deployment::fallbacks::{self, log_fallback_event};
use betterlite_logging::prometheus_deployment::requests::{
    CooledDownLabels, DeploymentLabels, FallbackRequest,
};
use betterlite_logging::prometheus_deployment::state::set_deployment_complete_outage;
use betterlite_models::call_helpers::metadata::MetadataSlots;
use betterlite_models::decisions::Json;
use betterlite_router::cooldown_policy::event::{
    CooldownEvent, CooldownObservationError, CooldownObserver,
};
use betterlite_router::fallback_observations::observer::{
    FallbackEvent, FallbackObservationError, FallbackObserver,
};
use betterlite_sdk::call_wrapper::error::{class_name, class_status};

use super::hooks::PrometheusHooks;
use super::json::{as_object, as_text};
use super::labels::text_tags;
use super::provider::requested_catalog;

// router_cooldown_event_callback: the complete outage state first, then one cooled-down count
impl CooldownObserver for PrometheusHooks {
    fn deployment_cooled_down(
        &self,
        event: &CooldownEvent<'_>,
    ) -> Result<(), CooldownObservationError> {
        let metrics = self.metrics();
        let labels = DeploymentLabels {
            litellm_model_name: event.model_name,
            model_id: Some(event.model_id),
            api_base: Some(event.api_base),
            api_provider: event.provider,
        };
        set_deployment_complete_outage(&metrics, labels).map_err(|error| {
            CooldownObservationError::Observer {
                message: error.to_string(),
            }
        })?;
        let cooled = CooledDownLabels {
            litellm_model_name: event.model_name,
            model_id: event.model_id,
            api_base: event.api_base,
            api_provider: event.provider,
            exception_status: event.exception_status,
        };
        // ast-grep-ignore: no-long-names
        increment_deployment_cooled_down(&metrics, cooled);
        Ok(())
    }
}

#[async_trait]
impl FallbackObserver for PrometheusHooks {
    async fn log_success_fallback_event(
        &self,
        event: FallbackEvent<'_>,
    ) -> Result<(), FallbackObservationError> {
        record_fallback(self, event, fallbacks::FallbackEvent::Success)
    }

    async fn log_failure_fallback_event(
        &self,
        event: FallbackEvent<'_>,
    ) -> Result<(), FallbackObservationError> {
        record_fallback(self, event, fallbacks::FallbackEvent::Failure)
    }
}

// the kwargs LiteLLM reads: model, tags (or []) and the metadata bucket get_metadata_variable_name_from_kwargs picks
fn record_fallback(
    hooks: &PrometheusHooks,
    event: FallbackEvent<'_>,
    outcome: fallbacks::FallbackEvent,
) -> Result<(), FallbackObservationError> {
    let tags = match event.request.get("tags") {
        Some(Json::List(items)) => text_tags(items),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_))
        | None => Vec::new(),
    };
    let metadata = MetadataSlots {
        metadata: event.request.get("metadata").and_then(as_object).cloned(),
        litellm_metadata: event
            .request
            .get("litellm_metadata")
            .and_then(as_object)
            .cloned(),
    };
    let exception = class_exception(event.exception);
    let catalog = hooks.catalog();
    let request = FallbackRequest {
        original_model_group: event.original_model_group,
        model: event.request.get("model").and_then(as_text),
        tags: &tags,
        metadata: &metadata,
        exception: &exception,
        catalog: requested_catalog(catalog.as_ref()),
        now: Instant::now(),
    };
    log_fallback_event(&hooks.metrics(), &request, outcome).map_err(|error| {
        FallbackObservationError::Observer {
            message: error.to_string(),
        }
    })
}

// the original_exception the fallback hands every logger: its class, status_code and llm_provider
fn class_exception(class: &ErrorClass) -> LabelException {
    let metadata = class.metadata();
    LabelException {
        class_name: class_name(class).to_owned(),
        class: Class::from(class),
        message: Some(class_message(class)),
        status_code: class_status(class).map(|status| status.to_string()),
        code: metadata.openai_code,
        llm_provider: metadata.provider,
        category: None,
        rate_limit_type: None,
        legacy_class_name: None,
    }
}
