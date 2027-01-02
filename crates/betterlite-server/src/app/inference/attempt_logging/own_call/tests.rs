#![cfg(test)]

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::{LoggerEvent, SuccessCall};
use betterlite_logging::registry::Registration;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rust_decimal::Decimal;

use crate::app::inference::success_logging::tests::recording::record_successes;
use crate::cache_settings_update::manager::{CacheParams, CacheReinit as _};
use crate::state::ServerState;

// what a success or failure event on a call's own state carries
pub(crate) struct OwnEvent {
    pub(crate) call_id: Option<String>,
    pub(crate) call_type: String,
    pub(crate) model_id: Option<String>,
    pub(crate) key_hash: Option<String>,
    pub(crate) cost: Decimal,
    pub(crate) response: Option<Json>,
    pub(crate) origin: Option<Json>,
    // the logged input as the payload writes it, so a redacted one reads as text
    pub(crate) messages: String,
    pub(crate) cache_hit: Option<bool>,
    pub(crate) model_name: Option<String>,
    // litellm_overhead_time_ms, the call's window less its provider time or cache read
    pub(crate) overhead: Option<Decimal>,
    pub(crate) response_time: Decimal,
    pub(crate) provider: Option<String>,
    pub(crate) api_base: String,
    // the payload's model, rebuilt from the state's model and provider
    pub(crate) model: String,
    // model_call_details.litellm_params.custom_llm_provider, the kwargs a CustomLogger reads
    pub(crate) params_provider: Option<String>,
}

impl From<&LoggerEvent> for OwnEvent {
    fn from(event: &LoggerEvent) -> Self {
        let payload = &event.payload;
        let hidden = &payload.hidden_params;
        Self {
            call_id: payload.litellm_call_id.clone(),
            call_type: payload.call_type.clone(),
            model_id: payload.model_id.clone(),
            key_hash: payload.metadata.user_api_key_hash.clone(),
            cost: payload.response_cost,
            response: payload.response.clone(),
            origin: event.litellm_metadata.get("internal_call_origin").cloned(),
            messages: serde_json::to_string(&payload.messages).unwrap(),
            cache_hit: payload.cache_hit,
            model_name: hidden.litellm_model_name.clone(),
            overhead: hidden
                .litellm_overhead_time_ms
                .as_ref()
                .map(|value| value.0),
            response_time: payload.response_time,
            provider: payload.custom_llm_provider.clone(),
            api_base: payload.api_base.clone(),
            model: payload.model.clone(),
            params_provider: None,
        }
    }
}

// the messages function_setup logs for a call whose input is one text
pub(crate) fn said(text: &str) -> String {
    format!(r#"[{{"role":"user","content":"{text}"}}]"#)
}

// the local response cache, and a router rebuilt over it when the call is routed
pub(crate) fn cache_locally(state: &ServerState, routed: bool) {
    let params: CacheParams = serde_json::from_str(r#"{"type":"local"}"#).unwrap();
    state.shared.cache_reinit.init_cache(&params).unwrap();
    if routed {
        let construction = RouterConstruction::default();
        let handle = &state.shared.router;
        assert!(
            handle
                .install_from_config(&state.config, true, construction)
                .unwrap()
        );
    }
}

// the miss's cache write lands before the repeated call reads the cache
pub(crate) async fn cache_written(state: &ServerState) {
    let writes = &state.shared.cache_writes.tasks;
    writes.close();
    writes.wait().await;
    writes.reopen();
}

// the one cache hit and the one miss a repeated call logs
pub(crate) fn hit_and_miss(events: &[OwnEvent]) -> (&OwnEvent, &OwnEvent) {
    let (hits, misses): (Vec<&OwnEvent>, Vec<&OwnEvent>) = events
        .iter()
        .partition(|event| event.cache_hit == Some(true));
    let ([hit], [miss]) = (hits.as_slice(), misses.as_slice()) else {
        panic!(
            "expected one hit and one miss, got {} and {}",
            hits.len(),
            misses.len()
        );
    };
    (*hit, *miss)
}

#[derive(Default)]
pub(crate) struct OwnLog {
    successes: Mutex<Vec<OwnEvent>>,
    failures: Mutex<Vec<OwnEvent>>,
}

impl OwnLog {
    pub(crate) fn successes(&self) -> MutexGuard<'_, Vec<OwnEvent>> {
        self.successes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn failures(&self) -> MutexGuard<'_, Vec<OwnEvent>> {
        self.failures.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl CallbackLogger for OwnLog {
    fn callback_name(&self) -> &'static str {
        "own_log"
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.successes().push(OwnEvent::from(&*event));
        Ok(())
    }

    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.failures().push(OwnEvent::from(&*event));
        Ok(())
    }

    fn reads_call_details(&self) -> bool {
        true
    }

    async fn async_log_success_call(
        &self,
        event: Arc<LoggerEvent>,
        call: Arc<SuccessCall>,
    ) -> Result<(), LoggerError> {
        let mut own = OwnEvent::from(&*event);
        if let Some(Json::Object(params)) = call.call_details.get("litellm_params")
            && let Some(Json::Text(provider)) = params.get("custom_llm_provider")
        {
            own.params_provider = Some(provider.clone());
        }
        self.successes().push(own);
        Ok(())
    }
}

// the recorder in the wiring's success handler and the server's failure callbacks, before any call builds its exits
pub(crate) fn record_own(state: &Arc<ServerState>) -> Arc<OwnLog> {
    let recorder = Arc::new(OwnLog::default());
    record_successes(state, &recorder);
    let registered = state.shared.callbacks.write().unwrap().register(
        CallbackIdentity {
            class_name: "OwnLog".to_owned(),
            attributes: IndexMap::new(),
        },
        CallbackSink::Logger(Arc::<OwnLog>::clone(&recorder)),
        CallbackList::Failure,
    );
    assert_eq!(registered, Registration::Registered);
    recorder
}
