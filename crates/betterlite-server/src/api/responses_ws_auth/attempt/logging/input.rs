use super::Native;
use crate::routing::router_core::strategy_state::loggers::{
    LEAST_BUSY_NAME, least_busy::LeastBusyLogger,
};
use betterlite_logging::logging_pre_post::error::PrePostError;
use betterlite_logging::logging_pre_post::hooks::{ApiCallLogger, InputEventSink, PreCallEvent};
use betterlite_logging::otel::logger_runtime::types::CallbackHooks;
use betterlite_logging::registry::{
    live::registered_loggers, phases::CallbackPhase, sink::CallbackEvent,
};
use betterlite_logging::supabase::supabase_logging::callback::SupabaseCallback;
use betterlite_models::decisions::Json;
use std::sync::{Arc, PoisonError};
use tokio_util::task::TaskTracker;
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
                    let hook: &dyn ApiCallLogger = match found.and_then(|row| row.hooks.as_ref()) {
                        Some(CallbackHooks::Generic(api)) => api.as_ref(),
                        Some(CallbackHooks::Langfuse(api)) => api.as_ref(),
                        Some(CallbackHooks::LangfuseContent(api)) => api.as_ref(),
                        None => continue,
                    };
                    hook.log_pre_api_call(event)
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
    let shared = &native.attempt.server.shared;
    let (Some(calls), Json::Object(fields)) = (shared.router_calls.get(), event.details) else {
        return Ok(());
    };
    let sockets = &calls.websockets;
    let Ok(permit) = Arc::clone(&sockets.supabase_slots).try_acquire_owned() else {
        tracing::warn!("Responses websocket Supabase input writes at capacity");
        return Ok(());
    };
    let Ok(callback) = &sockets.supabase else {
        tracing::warn!("Supabase input logger unavailable");
        return Ok(());
    };
    let messages = fields.get("input").unwrap_or(event.messages);
    let logger = Arc::clone(&callback.logger);
    let tasks = TaskTracker::new();
    let sink = SupabaseCallback { logger, tasks };
    sink.log_input_event(&PreCallEvent { messages, ..*event })?;
    // The callback spawns the HTTP request, which can outlive the socket.
    sink.tasks.close();
    let _drain = callback.tasks.spawn(async move {
        sink.tasks.wait().await;
        drop(permit);
    });
    Ok(())
}
