use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::realtime_contracts::config::{BaseRealtimeConfig, Environment};
use betterlite_core::api::realtime_contracts::error::HeaderMap;
use betterlite_core::api::realtime_contracts::events::{
    AudioTranscriptionUsage, RealtimeResponseTransformInput, RealtimeResponseTypedDict,
};
use betterlite_core::api::realtime_contracts::transport::RealtimeMessage;
use betterlite_core::api::transcription_protocol::events::UuidEventIds;
use betterlite_core::meta_muse_realtime::MUSE_MODEL;
use betterlite_core::meta_muse_realtime::MuseProtocolError;
use betterlite_core::meta_muse_realtime::events::event_json;
use betterlite_core::meta_muse_realtime::request::{
    MetaRealtimeConfig, Monotonic, Sleep, is_setup_message as muse_setup_message,
};
use betterlite_core::meta_muse_realtime::session::{
    get_complete_url as muse_realtime_url, normalize_model,
};
use betterlite_models::decisions::Json as ContractJson;
use tokio::sync::Mutex;
use tokio::time::sleep as tokio_sleep;

use super::chirp::ChirpSession;
use super::error::MetaArmError;
use super::json::contract_value;

// B6414's MetaRealtimeConfig keeps the handshake, pacing and unbilled usage on the instance, and BaseRealtimeConfig takes &self
pub struct MetaArm {
    meta: Mutex<MetaRealtimeConfig<UuidEventIds>>,
}

impl MetaArm {
    #[must_use]
    pub fn production(limits: ApiLimits) -> Self {
        // one origin per session keeps the pacing clock monotonic without a global start
        let origin = Instant::now();
        let monotonic: Monotonic = Arc::new(move || origin.elapsed().as_secs_f64());
        let sleep: Sleep = Arc::new(|delay: f64| {
            let duration = Duration::try_from_secs_f64(delay).unwrap_or_default();
            Box::pin(tokio_sleep(duration))
        });
        Self::over(monotonic, sleep, limits)
    }

    #[must_use]
    pub fn over(monotonic: Monotonic, sleep: Sleep, limits: ApiLimits) -> Self {
        let config = MetaRealtimeConfig::new(monotonic, sleep, limits, UuidEventIds);
        Self {
            meta: Mutex::new(config),
        }
    }
}

#[async_trait]
impl BaseRealtimeConfig for MetaArm {
    type Error = MetaArmError;
    type Backend = ChirpSession;

    fn validate_environment(
        &self,
        environment: &Environment<'_>,
    ) -> Result<HeaderMap, MetaArmError> {
        // LiteLLM raises a rejected model from get_complete_url, which the frozen contract cannot carry, so it is refused here before the dial
        if normalize_model(environment.model) != MUSE_MODEL {
            return Err(MetaArmError::Protocol(MuseProtocolError::ModelRejected {
                model: environment.model.to_owned(),
            }));
        }
        // get_secret_str("META_API_KEY") is resolved into the call's api_key before this point
        let headers = {
            let mut meta = self.meta.try_lock().map_err(|_source| MetaArmError::Busy)?;
            meta.validate_environment(
                environment.headers.clone(),
                environment.model,
                environment.api_key,
                None,
            )?
        };
        Ok(headers)
    }

    // the frozen contract returns a URL, so a rejection it cannot carry becomes an empty one
    fn get_complete_url(
        &self,
        api_base: Option<&str>,
        model: &str,
        _api_key: Option<&str>,
    ) -> String {
        match muse_realtime_url(api_base, model) {
            Ok(url) => url,
            Err(error) => {
                tracing::debug!(%error, "Meta realtime: the backend URL could not be built");
                String::new()
            }
        }
    }

    fn transform_realtime_request(
        &self,
        message: &str,
        model: &str,
        session_configuration_request: Option<&str>,
    ) -> Result<Vec<RealtimeMessage>, MetaArmError> {
        let frames = {
            let mut meta = self.meta.try_lock().map_err(|_source| MetaArmError::Busy)?;
            meta.transform_realtime_request(message, model, session_configuration_request)?
        };
        Ok(frames)
    }

    async fn pace_backend_send(&self, message: &[u8]) {
        let mut meta = self.meta.lock().await;
        // transform_realtime_request already refuses audio before the handshake, so only a failed send can reach this
        if let Err(error) = meta.pace_backend_send(message).await {
            tracing::debug!(%error, "Meta realtime: the audio pacing was refused");
        }
    }

    fn is_setup_message(&self, message: &ContractJson) -> bool {
        muse_setup_message(message)
    }

    fn session_created_event(
        &self,
        _model: &str,
        logging_session_id: &str,
        _session_configuration_request: Option<&str>,
    ) -> Option<ContractJson> {
        let event = {
            let Ok(mut meta) = self.meta.try_lock() else {
                return None;
            };
            meta.transform_session_created_event(logging_session_id)
        };
        match event_json(&event) {
            Ok(json) => Some(json),
            Err(error) => {
                tracing::debug!(%error, "Meta realtime: the session.created event could not be encoded");
                None
            }
        }
    }

    fn session_close_usage(&self, model: &str) -> Option<AudioTranscriptionUsage> {
        let usage = {
            let Ok(mut meta) = self.meta.try_lock() else {
                return None;
            };
            meta.unbilled_usage_on_session_close(model)?
        };
        match contract_value(&usage) {
            Ok(encoded) => Some(encoded),
            Err(error) => {
                tracing::debug!(%error, "Meta realtime: the unbilled usage could not be encoded");
                None
            }
        }
    }

    fn transform_realtime_response(
        &self,
        message: &RealtimeMessage,
        model: &str,
        input: &RealtimeResponseTransformInput,
    ) -> Result<RealtimeResponseTypedDict, MetaArmError> {
        let answer = self
            .meta
            .try_lock()
            .map_err(|_source| MetaArmError::Busy)?
            .transform_realtime_response(message, model, input)?;
        Ok(answer)
    }
}
