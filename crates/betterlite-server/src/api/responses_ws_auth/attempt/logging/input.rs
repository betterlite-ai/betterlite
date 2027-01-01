use super::Native;
use crate::routing::router_core::strategy_state::loggers::{
    LEAST_BUSY_NAME, least_busy::LeastBusyLogger,
};
use betterlite_logging::http_analytics_loggers::delivery::PooledDelivery;
use betterlite_logging::logging_pre_post::error::PrePostError;
use betterlite_logging::logging_pre_post::hooks::{ApiCallLogger, InputEventSink, PreCallEvent};
use betterlite_logging::otel::logger_runtime::types::CallbackHooks;
use betterlite_logging::registry::catalog::{CatalogInputs, supabase::build_callback};
use betterlite_logging::registry::{
    live::registered_loggers, phases::CallbackPhase, sink::CallbackEvent,
};
use betterlite_logging::supabase::supabase_logging::callback::SupabaseCallback;
use betterlite_models::decisions::Json;
use std::sync::{Arc, PoisonError};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

pub(super) struct Writes(Arc<SupabaseCallback<PooledDelivery>>);

impl Drop for Writes {
    fn drop(&mut self) {
        self.0.tasks.close();
    }
}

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
                    input_logger(hook).log_pre_api_call(event)
                }
            };
            if let Err(error) = result {
                tracing::warn!(%error, "Responses websocket input callback failed");
            }
        }
        Ok(())
    }
}

fn input_logger(hooks: &CallbackHooks) -> &dyn ApiCallLogger {
    match hooks {
        CallbackHooks::Generic(api) => api.as_ref(),
        CallbackHooks::Langfuse(api) => api.as_ref(),
        CallbackHooks::LangfuseContent(api) => api.as_ref(),
    }
}

fn supabase(native: &Native<'_>, event: &PreCallEvent<'_>) -> Result<(), PrePostError> {
    let server = &native.attempt.server;
    let shared = &server.shared;
    // The catalog erases the input trait when it publishes the terminal logger.
    let callback = native.supabase.get_or_init(|| {
        let settings = &server.config.sections.callback_settings;
        let sink = build_callback(&CatalogInputs {
            config: Arc::new(server.config.clone()),
            http: shared.http.clone(),
            env: Arc::new(shared.environment.clone()),
            callback_settings: settings.callback_settings.clone(),
            tracker: TaskTracker::new(),
            shutdown: CancellationToken::new(),
            aws: Arc::new(shared.aws_credentials.clone()),
        })
        .inspect_err(|error| tracing::warn!(%error, "Supabase input logger unavailable"))
        .ok()?;
        let writes = sink.tasks.clone();
        let _drain = shared
            .http
            .tracker
            .spawn(async move { writes.wait().await });
        Some(Writes(sink))
    });
    if let Some(Writes(sink)) = callback
        && let Json::Object(fields) = event.details
    {
        // StreamLoggingObject::edit serializes admissions, and each write stays tracked through the HTTP response.
        if sink.tasks.len() >= 4 {
            tracing::warn!("Supabase input writes at capacity for this Responses websocket");
            return Ok(());
        }
        let messages = fields.get("input").unwrap_or(event.messages);
        sink.log_input_event(&PreCallEvent { messages, ..*event })?;
    }
    Ok(())
}
