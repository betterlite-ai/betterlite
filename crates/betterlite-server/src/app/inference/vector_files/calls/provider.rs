use std::sync::{Mutex, PoisonError};

use betterlite_config::tls::TlsPolicy;
use betterlite_core::api::vector_file_read::service::log::ReadLog;
use betterlite_core::api::vector_store_http_write::error::ClientError;
use betterlite_core::api::vector_store_http_write::service::ClientSource;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::tls::TlsError;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::env::TracingSink;
use betterlite_logging::logging_state::LoggingState;
use betterlite_redact::secret::Redactor;
use betterlite_vertex::genai::session::logging_env;

use crate::state::ServerState;

pub(super) struct Clients {
    default: ProxiedClient,
    verified: ProxiedClient,
    unverified: ProxiedClient,
}

impl Clients {
    pub(super) fn new(state: &ServerState) -> Result<Self, TlsError> {
        let base = &state.shared.client;
        let env = &state.shared.environment;
        let default = TlsPolicy::resolve(&state.config, env, None)?;
        let client = |verify| -> Result<ProxiedClient, TlsError> {
            let tls = TlsPolicy::resolve(&state.config, env, Some(verify))?;
            if tls == default {
                return Ok(base.clone());
            }
            let mut selected = ProxiedClient::outbound_with_tls(&base.policy, &tls)?;
            selected.tracker = base.tracker.clone();
            selected.network_mock = base.network_mock;
            selected.limits = base.limits;
            Ok(selected)
        };
        Ok(Self {
            default: base.clone(),
            verified: client(true)?,
            unverified: client(false)?,
        })
    }
}

impl ClientSource for Clients {
    type Client = ProxiedClient;

    fn client(&self, ssl_verify: Option<bool>) -> Result<Self::Client, ClientError> {
        Ok(match ssl_verify {
            None => self.default.clone(),
            Some(true) => self.verified.clone(),
            Some(false) => self.unverified.clone(),
        })
    }
}

#[derive(Clone, Copy)]
pub(super) struct SharedLog<'call> {
    pub(super) state: &'call Mutex<LoggingState>,
    pub(super) redactor: &'call Redactor,
}

impl ReadLog for SharedLog<'_> {
    fn with_log<Output, Record>(&mut self, record: Record) -> Output
    where
        Record: FnOnce(&mut LogContext<'_, '_>) -> Output,
    {
        let env = logging_env(self.redactor, &TracingSink);
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        record(&mut LogContext {
            state: &mut state,
            env: &env,
        })
    }
}
