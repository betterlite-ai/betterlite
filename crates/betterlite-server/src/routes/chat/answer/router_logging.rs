use std::sync::PoisonError;

use axum::http::HeaderMap;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_router::fallback_attempts::metadata::router_metadata_key;
use betterlite_router::fallback_attempts::targets::update_kwargs_before_fallbacks;
use betterlite_router::model_catalog_lookup::alias::AliasMap;

use crate::app::inference::success_logging::write_back::{metadata_snapshot, write_back_edits};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::routes::chat::call_hooks::Hooked;

impl Hooked {
    pub(crate) fn prepare_chat_log(&self) {
        let Some(model) = self.data.get("model").and_then(JsonValue::as_str) else {
            return;
        };
        // ProxyLogging receives the live router view at startup, even when alerting is disabled.
        let router = self
            .hooks
            .logging
            .slack_alerting()
            .snapshot()
            .settings
            .router
            .and_then(|views| views.current());
        let indexes = router.as_ref().map(|view| view.router.indexes_snapshot());
        let empty_aliases = AliasMap::new();
        let aliases = indexes
            .as_deref()
            .map_or(&empty_aliases, |current| &current.aliases);
        let mut state = self.logging.lock().unwrap_or_else(PoisonError::into_inner);
        let metadata_key = router_metadata_key(Some(&state.call_type));
        let trace_id = Json::Text(state.litellm_trace_id.clone());
        state
            .litellm_params
            .entry("litellm_trace_id".to_owned())
            .or_insert(trace_id);
        let params = &mut state.litellm_params;
        if let Err(error) = update_kwargs_before_fallbacks(params, model, aliases, metadata_key) {
            tracing::warn!(%error, "chat routing metadata could not be recorded for logging");
            return;
        }
        let call_params = Json::Object(params.clone());
        state
            .model_call_details
            .insert("litellm_params".to_owned(), call_params);
    }

    // Deferred logging needs the metadata edits made by the post-call hook.
    pub(crate) async fn post_call(
        &mut self,
        body: JsonValue,
        headers: &mut HeaderMap,
    ) -> Result<JsonValue, ProxyHookError> {
        let before = metadata_snapshot(&self.data);
        let answered = self.hooks.answer(&mut self.data, body, headers).await;
        write_back_edits(&self.logging, &before, &self.data);
        answered
    }
}
