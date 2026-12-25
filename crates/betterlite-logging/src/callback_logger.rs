pub mod error;
pub mod event;
pub mod hook_call;
pub mod payload_reader;
pub mod prometheus_jobs;
pub mod resolver;
mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use error::LoggerError;
use event::{LoggerEvent, SuccessCall};
use hook_call::LoggingHookCall;
use payload_reader::RequestPayloadReader;
use prometheus_jobs::PrometheusJobs;

use crate::audit::payload::StandardAuditLogPayload;
use crate::cold_storage_key::ColdStorageTarget;
use crate::exporter_options::failure_counter::CallbackFailureCounter;
use crate::mcp_tool_hook::types::{McpPostCallResponse, McpToolHookCall};
use crate::spend_bodies::support::Fields;

// CustomLogger's own body is pass, so a logger overrides only the events it handles
#[async_trait]
pub trait CallbackLogger: Send + Sync {
    fn callback_name(&self) -> &str;

    fn turn_off_message_logging(&self) -> bool {
        false
    }

    fn redacts_messages_itself(&self) -> bool {
        false
    }

    // the deprecated constructor flag; false redacts the messages and the response for this logger
    fn message_logging(&self) -> bool {
        true
    }

    // only the s3_v2 logger has a path and a partition granularity a cold-storage key can follow
    fn cold_storage_target(&self) -> Option<ColdStorageTarget> {
        None
    }

    // only the Prometheus logger has increment_callback_logging_failure, so a failed call counts there
    fn failure_counter(&self) -> Option<&dyn CallbackFailureCounter> {
        None
    }

    // CustomLogger's cold storage read is only a docstring, so a logger answers nothing unless it overrides it
    async fn cold_storage_request(&self, _object_key: &str) -> Result<Option<Fields>, LoggerError> {
        Ok(None)
    }

    // only an AdditionalLoggingUtils logger serves a whole logged request by its id
    fn payload_reader(&self) -> Option<&dyn RequestPayloadReader> {
        None
    }

    // only the Prometheus logger serves the capture rate and budget refresh jobs, which look it up in the registry on every run
    fn prometheus_jobs(&self) -> Option<&dyn PrometheusJobs> {
        None
    }

    fn log_success_event(&self, _event: &LoggerEvent) -> Result<(), LoggerError> {
        Ok(())
    }

    fn log_failure_event(&self, _event: &LoggerEvent) -> Result<(), LoggerError> {
        Ok(())
    }

    fn log_stream_event(&self, _event: &LoggerEvent) -> Result<(), LoggerError> {
        Ok(())
    }

    async fn async_log_success_event(&self, _event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        Ok(())
    }

    // only a logger that reads the call details gets a SuccessCall, as LiteLLM passes kwargs only to CustomLogger
    fn reads_call_details(&self) -> bool {
        false
    }

    // the default keeps a logger that overrides only async_log_success_event working unchanged
    async fn async_log_success_call(
        &self,
        event: Arc<LoggerEvent>,
        _call: Arc<SuccessCall>,
    ) -> Result<(), LoggerError> {
        self.async_log_success_event(event).await
    }

    async fn async_log_failure_event(&self, _event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        Ok(())
    }

    async fn async_log_stream_event(&self, _event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        Ok(())
    }

    // CustomGuardrail answers true: the logging-hook loop asks its logging_only gate and skips the per-logger redaction
    fn is_custom_guardrail(&self) -> bool {
        false
    }

    // CustomGuardrail.should_run_guardrail for logging_only; the loop asks it only of a guardrail, so the shadow snapshot clears only when one runs
    fn runs_logging_hook(&self, _kwargs: &IndexMap<String, Json>) -> Result<bool, LoggerError> {
        Ok(true)
    }

    // CustomLogger.logging_hook hands kwargs and result back unchanged
    fn logging_hook(&self, _call: LoggingHookCall<'_>) -> Result<(), LoggerError> {
        Ok(())
    }

    async fn async_logging_hook(&self, _call: LoggingHookCall<'_>) -> Result<(), LoggerError> {
        Ok(())
    }

    // CustomLogger.async_post_mcp_tool_call_hook answers None, so a logger opts in by overriding it
    async fn async_post_mcp_tool_call_hook(
        &self,
        _call: McpToolHookCall<'_>,
    ) -> Result<Option<McpPostCallResponse>, LoggerError> {
        Ok(None)
    }

    // CustomLogger.async_log_audit_log_event is a pass by default; the Rust name drops one "log" because B4002's AzureSentinelLogger keeps LiteLLM's as an inherent method (clippy::same_name_method)
    async fn async_log_audit_event(
        &self,
        _audit_log: &StandardAuditLogPayload,
    ) -> Result<(), LoggerError> {
        Ok(())
    }
}
