use std::sync::{Mutex, PoisonError};

use betterlite_config::tls::TlsPolicy;
use betterlite_core::api::vector_file_create::service::{FileCall, FileService};
use betterlite_core::api::vector_file_http_create_list::error::FileTransportError;
use betterlite_core::api::vector_file_http_create_list::service::{self as files, FileDeps};
use betterlite_core::api::vector_file_http_write::error::FileWriteError;
use betterlite_core::api::vector_file_http_write::service::{self as writes, WriteDeps};
use betterlite_core::api::vector_file_read::service::log::ReadLog;
use betterlite_core::api::vector_file_write::service::{WriteCall, WriteService};
use betterlite_core::api::vector_store_http_write::error::{BaseLlmException, ClientError};
use betterlite_core::api::vector_store_http_write::service::ClientSource;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::tls::TlsError;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::env::TracingSink;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_redact::secret::Redactor;
use betterlite_vertex::genai::session::logging_env;
use tokio::sync::OnceCell;

use super::VectorFileCalls;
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

pub(super) struct Provider<'call> {
    pub(super) calls: &'call VectorFileCalls,
    pub(super) source: &'call Clients,
    // The create/list SDK projects an exception without its headers. Keep the original per attempt.
    pub(super) failure: OnceCell<BaseLlmException>,
}

impl Provider<'_> {
    fn prepare<Output, Build>(&self, state: &Mutex<LoggingState>, build: Build) -> Output
    where
        Build: FnOnce(&mut LogContext<'_, '_>) -> Output,
    {
        SharedLog {
            state,
            redactor: &self.calls.redactor,
        }
        .with_log(build)
    }
}

impl FileService for Provider<'_> {
    async fn file(&self, call: &FileCall<'_>) -> Result<Json, FileTransportError> {
        let deps = FileDeps {
            config: &self.calls.configs.files_config(),
            source: self.source,
            supplied: None,
        };
        let request = self.prepare(call.logging, |log| {
            files::prepare(&deps, call.mode, &call.transport(), log)
        });
        let result = match request {
            Ok(prepared) => files::send(prepared).await,
            Err(error) => Err(error),
        };
        if let Err(FileTransportError::Provider(original)) = &result {
            drop(self.failure.set(original.clone()));
        }
        result
    }
}

impl WriteService for Provider<'_> {
    async fn write(&self, call: &WriteCall<'_>) -> Result<Json, FileWriteError> {
        let deps = WriteDeps {
            config: &self.calls.configs.write_config(),
            source: self.source,
            supplied: None,
        };
        let prepared = self.prepare(call.logging, |log| {
            writes::prepare(&deps, call.mode, &call.transport(), log)
        })?;
        writes::send(prepared).await
    }
}
