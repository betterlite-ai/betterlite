use super::Native;
use crate::routing::router_core::strategy_state::loggers::{
    LEAST_BUSY_NAME, least_busy::LeastBusyLogger,
};
use betterlite_logging::logging_pre_post::error::PrePostError;
use betterlite_logging::logging_pre_post::hooks::{
    ApiCallLogger as _, InputEventSink, PreCallEvent,
};
use betterlite_logging::otel::logger_runtime::types::CallbackHooks;
use betterlite_logging::registry::catalog::{CatalogInputs, supabase::build_callback};
use betterlite_logging::registry::{
    live::registered_loggers, phases::CallbackPhase, sink::CallbackEvent,
};
use betterlite_models::decisions::Json;
use std::sync::{Arc, PoisonError};
use tokio_util::sync::CancellationToken;

impl InputEventSink for Native<'_> {
    fn log_input_event(&self, event: &PreCallEvent<'_>) -> Result<(), PrePostError> {
        let server = &self.attempt.server;
        let phase = CallbackPhase::Input;
        let read = server.shared.callbacks.read();
        let registry = read.unwrap_or_else(PoisonError::into_inner);
        registry.deliver(&CallbackEvent { phase });
        let active = registered_loggers(&registry, phase);
        drop(registry);
        let hooks = if let Ok(Some(runtime)) = &server.callback_loggers.runtime {
            let entries = runtime.loggers.lock();
            entries.unwrap_or_else(PoisonError::into_inner).clone()
        } else {
            Vec::new()
        };
        for logger in active {
            let result = match logger.callback_name() {
                "supabase" => supabase(self, event),
                LEAST_BUSY_NAME => LeastBusyLogger::of_server(server)
                    .map_or(Ok(()), |hook| hook.log_pre_api_call(event)),
                _ => {
                    let found = hooks.iter().find(|row| Arc::ptr_eq(&row.callback, &logger));
                    let Some(hook) = found.and_then(|row| row.hooks.as_ref()) else {
                        continue;
                    };
                    match hook {
                        CallbackHooks::Generic(api) => api.log_pre_api_call(event),
                        CallbackHooks::Langfuse(api) => api.log_pre_api_call(event),
                        CallbackHooks::LangfuseContent(api) => api.log_pre_api_call(event),
                    }
                }
            };
            if let Err(error) = result {
                tracing::warn!(%error, "Responses websocket input callback failed");
            }
        }
        Ok(())
    }
}

fn supabase(native: &Native<'_>, event: &PreCallEvent<'_>) -> Result<(), PrePostError> {
    let server = &native.attempt.server;
    let shared = &server.shared;
    // The catalog erases the input trait when it publishes the terminal logger.
    let callback = native.supabase.get_or_init(|| {
        let settings = &server.config.sections.callback_settings;
        build_callback(&CatalogInputs {
            config: Arc::new(server.config.clone()),
            http: shared.http.clone(),
            env: Arc::new(shared.environment.clone()),
            callback_settings: settings.callback_settings.clone(),
            tracker: shared.http.tracker.clone(),
            shutdown: CancellationToken::new(),
            aws: Arc::new(shared.aws_credentials.clone()),
        })
        .inspect_err(|error| tracing::warn!(%error, "Supabase input logger unavailable"))
        .ok()
    });
    if let Some(sink) = callback
        && let Json::Object(fields) = event.details
    {
        let messages = fields.get("input").unwrap_or(event.messages);
        sink.log_input_event(&PreCallEvent { messages, ..*event })?;
    }
    Ok(())
}
