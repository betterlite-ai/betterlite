use std::sync::{Mutex, PoisonError};

use betterlite_azure::realtime::connect::{
    RealtimeConnectSettings as AzureSettings, prepare_connection as azure_connection,
};
use betterlite_config::tls::Verification;
use betterlite_core::api::realtime_backend_transport::dial::RealtimeSsl as CoreRealtimeSsl;
use betterlite_core::api::realtime_contracts::error::HeaderMap;
use betterlite_core::api::realtime_session_state::logging::{RealtimeLogging, SessionInput};
use betterlite_logging::logging_pre_post::error::PrePostError;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Headers;
use betterlite_openai::realtime::connect::{
    RealtimeConnectSettings, prepare_connection as openai_connection,
};
use betterlite_openai::realtime::logging::{RealtimeLogRecord, RealtimeLogger};
use betterlite_openai::realtime::normalizer::RealtimeEventNormalizer;
use betterlite_openai::realtime::ssl::RealtimeSsl as PlanRealtimeSsl;
use betterlite_openai::xai_realtime::connect::prepare_connection as xai_connection;
use betterlite_openai::xai_realtime::normalizer::{XaiRealtimeNormalizer, should_drop};
use betterlite_openai::xai_realtime::session::patch_outgoing_session;
use betterlite_redact::secret::Redactor;
use indexmap::IndexMap;

use super::error::RealtimeSessionError;

// Which handler's failure path the session takes after a plan, a dial, the relay or the close fails
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FailureShape {
    OpenAi,
    Azure,
}

// The direct session's connection plan: the URL, headers and SSL the dialer gets, and the state the relay runs with
pub(super) struct SessionPlan {
    pub(super) url: String,
    pub(super) headers: Headers,
    pub(super) ssl: CoreRealtimeSsl,
    pub(super) max_message_size_bytes: usize,
    pub(super) force_transcription_model: Option<String>,
    pub(super) event_normalizer: Option<Box<dyn RealtimeEventNormalizer>>,
    pub(super) backend_uses_beta_protocol: Option<bool>,
    pub(super) shape: FailureShape,
}

impl SessionPlan {
    // websockets.connect's additional_headers, in the shape the dialer reads
    pub(super) fn dial_headers(&self) -> HeaderMap {
        self.headers
            .iter()
            .map(|(name, value)| (name.clone(), Json::Text(value.clone())))
            .collect()
    }
}

// LiteLLM's None, True and shared context become the dialer's Disabled, Insecure and Shared(verification)
pub(super) fn core_ssl(ssl: PlanRealtimeSsl, verification: &Verification) -> CoreRealtimeSsl {
    match ssl {
        PlanRealtimeSsl::None => CoreRealtimeSsl::Disabled,
        PlanRealtimeSsl::Insecure => CoreRealtimeSsl::Insecure,
        PlanRealtimeSsl::Shared => CoreRealtimeSsl::Shared(verification.clone()),
    }
}

// The three direct handlers' connection sources: OpenAI and xAI share settings and logger, Azure has its own
pub(super) enum ConnectionSource<'source, 'settings> {
    OpenAi {
        settings: &'source RealtimeConnectSettings<'settings>,
        logger: &'source mut dyn RealtimeLogger,
    },
    Xai {
        settings: &'source RealtimeConnectSettings<'settings>,
        logger: &'source mut dyn RealtimeLogger,
    },
    Azure(&'source AzureSettings<'settings>),
}

pub(super) fn connection_plan(
    source: ConnectionSource<'_, '_>,
) -> Result<SessionPlan, RealtimeSessionError> {
    match source {
        ConnectionSource::OpenAi { settings, logger } => openai_plan(settings, logger),
        ConnectionSource::Xai { settings, logger } => xai_plan(settings, logger),
        ConnectionSource::Azure(settings) => azure_plan(settings),
    }
}

fn openai_plan(
    settings: &RealtimeConnectSettings<'_>,
    logger: &mut dyn RealtimeLogger,
) -> Result<SessionPlan, RealtimeSessionError> {
    let plan = openai_connection(settings, logger)?;
    Ok(SessionPlan {
        url: plan.url,
        headers: plan.headers,
        ssl: core_ssl(plan.ssl, settings.ssl_verification),
        max_message_size_bytes: plan.max_message_size_bytes,
        force_transcription_model: plan.force_transcription_model,
        event_normalizer: plan.event_normalizer,
        backend_uses_beta_protocol: None,
        shape: FailureShape::OpenAi,
    })
}

fn xai_plan(
    settings: &RealtimeConnectSettings<'_>,
    logger: &mut dyn RealtimeLogger,
) -> Result<SessionPlan, RealtimeSessionError> {
    let plan = xai_connection(settings, logger)?;
    Ok(SessionPlan {
        url: plan.url,
        headers: plan.headers,
        ssl: core_ssl(plan.ssl, settings.ssl_verification),
        max_message_size_bytes: plan.max_message_size_bytes,
        force_transcription_model: plan.force_transcription_model,
        event_normalizer: Some(Box::new(XaiNormalizer(Mutex::new(plan.normalizer)))),
        backend_uses_beta_protocol: None,
        shape: FailureShape::OpenAi,
    })
}

fn azure_plan(settings: &AzureSettings<'_>) -> Result<SessionPlan, RealtimeSessionError> {
    let plan = azure_connection(settings)?;
    Ok(SessionPlan {
        url: plan.url,
        headers: plan.headers,
        ssl: core_ssl(plan.ssl, settings.ssl_verification),
        max_message_size_bytes: plan.max_message_size_bytes,
        force_transcription_model: plan.force_transcription_model,
        event_normalizer: plan.event_normalizer,
        backend_uses_beta_protocol: Some(plan.backend_uses_beta_protocol),
        shape: FailureShape::Azure,
    })
}

// xAI's per-session normalizer behind B1006's object-safe protocol; a cache overflow forwards the event unnormalized
pub(super) struct XaiNormalizer(pub(super) Mutex<XaiRealtimeNormalizer>);

impl RealtimeEventNormalizer for XaiNormalizer {
    fn should_drop(&self, event: &Json) -> bool {
        should_drop(event)
    }

    fn normalize(&self, event: Json) -> Json {
        let original = event.clone();
        let mut inner = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        match inner.normalize(event) {
            Ok(normalized) => normalized,
            Err(error) => {
                tracing::warn!("the xAI realtime event could not be normalized: {error}");
                original
            }
        }
    }

    fn patch_outgoing_session(&self, session: Json) -> Json {
        patch_outgoing_session(session)
    }
}

// LiteLLM's pre_call preview for the direct handlers: the masked api_base, headers and query params, recorded as the session's input
pub(super) struct PreviewLogger<'log> {
    pub(super) logging: &'log dyn RealtimeLogging,
    pub(super) redactor: &'log Redactor,
    pub(super) api_key: &'log str,
}

impl RealtimeLogger for PreviewLogger<'_> {
    fn pre_call(&mut self, record: RealtimeLogRecord<'_>) -> Result<(), PrePostError> {
        let mut headers: IndexMap<String, Json> = IndexMap::new();
        for (name, value) in record.headers {
            let masked = self
                .redactor
                .redact_structured_value(Some(name.as_str()), value);
            headers.insert(name.clone(), Json::Text(masked));
        }
        let mut query_params: IndexMap<String, Json> = IndexMap::new();
        for (name, value) in record.query_params {
            let shown = value.as_deref().unwrap_or_default();
            let masked = self
                .redactor
                .redact_structured_value(Some(name.as_str()), shown);
            query_params.insert(name.clone(), Json::Text(masked));
        }
        let mut preview: IndexMap<String, Json> = IndexMap::new();
        preview.insert(
            String::from("api_base"),
            Json::Text(self.redactor.redact_string(record.api_base)),
        );
        preview.insert(String::from("headers"), Json::Object(headers));
        preview.insert(
            String::from("complete_input_dict"),
            Json::Object(IndexMap::from([(
                String::from("query_params"),
                Json::Object(query_params),
            )])),
        );
        // B1006's port records the preview as the call's input; the masked values are never the caller's own frame
        self.logging
            .pre_call(&SessionInput::Record(&preview), self.api_key);
        Ok(())
    }
}
