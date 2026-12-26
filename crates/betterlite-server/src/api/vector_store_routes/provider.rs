use std::sync::{Mutex, PoisonError};

use crate::state::ServerState;
use betterlite_context::resource_config_selection::vector_stores::VectorStoresConfigTag;
use betterlite_core::api::vector_store_http_create_read::config::OpenAiCreateReadConfig;
use betterlite_core::api::vector_store_http_create_read::error::CreateReadError;
use betterlite_core::api::vector_store_http_create_read::service::{
    self as reads, CreateReadCall, CreateReadDeps, CreateReadTarget, ListCall, ListQuery,
    RetrieveCall,
};
use betterlite_core::api::vector_store_http_write::config::OpenAiWriteConfig;
use betterlite_core::api::vector_store_http_write::error::{
    BaseLlmException, HeaderMap, WriteError,
};
use betterlite_core::api::vector_store_http_write::service::{
    self as writes, ClientSource, DeleteCall, UpdateCall, WriteDeps, WriteTarget, WriteTransport,
};
use betterlite_core::api::vector_store_read::service::{
    ReadCall, ReadConfig, ReadProvider, VectorStoreReadConfigs,
};
use betterlite_core::api::vector_store_search::provider::ResolvedProvider;
use betterlite_core::api::vector_store_write::error::VectorStoreWriteError;
use betterlite_core::api::vector_store_write::service::{Operation, WriteCall, WriteService};
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::credentials::LiteLlmGlobals;

pub(super) struct Provider<'server, Source> {
    pub(super) server: &'server ServerState,
    pub(super) source: Source,
}

impl<Source> Provider<'_, Source> {
    fn globals(&self) -> LiteLlmGlobals {
        let config = &self.server.config.sections.resource_sdk_settings;
        let organization = config
            .organization
            .as_ref()
            .or(config.openai_organization.as_ref());
        LiteLlmGlobals {
            organization: organization.cloned(),
            api_base: config.api_base.clone(),
            api_key: config.api_key.clone(),
            openai_key: config.openai_key.clone(),
        }
    }

    // Only the synchronous preparation touches the shared log, never the network send.
    fn prepare<Output, Build>(&self, logging: &Mutex<LoggingState>, build: Build) -> Output
    where
        Build: FnOnce(&mut LogContext<'_, '_>) -> Output,
    {
        let server = self.server;
        let env = PrePostEnv {
            now: server.virtual_key_auth.clock.now().fixed_offset(),
            redactor: &server.executor.redactor,
            log: &TracingSink,
            decision: Decision {
                content: false,
                key_info: false,
            },
            input_callbacks: &[],
            sentry: None,
            logger_fn: None,
            globals: GlobalFlags::default(),
            debug: DebugSettings::default(),
        };
        let mut state = logging.lock().unwrap_or_else(PoisonError::into_inner);
        build(&mut LogContext {
            state: &mut state,
            env: &env,
        })
    }
}

impl<Source: ClientSource> VectorStoreReadConfigs for Provider<'_, Source> {
    fn read_config<'source>(
        &'source self,
        resolved: &ResolvedProvider,
    ) -> Option<ReadConfig<'source>> {
        let sections = &self.server.config.sections;
        let resources = &sections.resource_sdk_settings;
        if !matches!(resolved.tag, VectorStoresConfigTag::OpenAI) {
            return None;
        }
        let config = OpenAiCreateReadConfig::new(
            &sections.openai_credentials,
            self.globals(),
            resources.openai_api_key.clone(),
            resources.api_base.clone(),
        );
        Some(ReadConfig(Box::new(config)))
    }
}

impl<Source: ClientSource<Client: WriteTransport>> ReadProvider for Provider<'_, Source> {
    type Client = Source::Client;
    async fn read(&self, call: &ReadCall<'_, Self::Client>) -> Result<Json, CreateReadError> {
        let deps = CreateReadDeps {
            source: &self.source,
            config: &call.config,
            supplied: None,
        };
        let target = CreateReadTarget {
            params: call.params,
            timeout: Some(call.timeout),
            extra_headers: call.extra_headers,
        };
        let extra_body = call.extra_body;
        let request = if let Some(vector_store_id) = call.vector_store_id {
            CreateReadCall::Retrieve(RetrieveCall {
                target,
                vector_store_id,
                extra_body,
            })
        } else {
            let cursors = call.query;
            let query = ListQuery {
                after: cursors.after,
                before: cursors.before,
                limit: cursors.limit,
                order: cursors.order,
            };
            CreateReadCall::List(ListCall {
                target,
                query,
                extra_body,
            })
        };
        let prepared = self.prepare(call.logging, |log| {
            reads::prepare(&deps, call.mode, &request, log)
        })?;
        reads::send(prepared).await
    }
}

impl<Source: ClientSource<Client: WriteTransport>> WriteService for Provider<'_, Source> {
    async fn write(&self, call: &WriteCall<'_>) -> Result<Json, WriteError> {
        if !matches!(call.config, VectorStoresConfigTag::OpenAI) {
            // WriteService can only return WriteError. There was no provider status.
            let unsupported = VectorStoreWriteError::Unsupported {
                operation: call.operation,
                provider: call.provider.to_string(),
            };
            return Err(WriteError::Provider(BaseLlmException {
                status_code: 500,
                headers: HeaderMap::new(),
                status_code_is_synthesized: true,
                message: unsupported.to_string(),
            }));
        }
        let sections = &self.server.config.sections;
        let resources = &sections.resource_sdk_settings;
        let config = OpenAiWriteConfig::new(
            &sections.openai_credentials,
            self.globals(),
            resources.openai_api_key.clone(),
            resources.api_base.clone(),
        );
        let deps = WriteDeps {
            source: &self.source,
            config: &config,
            supplied: None,
        };
        let request = write_request(call);
        let prepared = self.prepare(call.logging, |log| {
            writes::prepare(&deps, call.mode, &request, log)
        })?;
        writes::send(prepared).await
    }
}

const fn write_request<'call>(call: &WriteCall<'call>) -> writes::WriteCall<'call> {
    let extra_body = call.extra_body;
    let target = WriteTarget {
        params: call.params,
        timeout: Some(call.timeout),
        extra_headers: call.extra_headers,
        vector_store_id: call.vector_store_id,
    };
    match call.operation {
        Operation::Delete => writes::WriteCall::Delete(DeleteCall { extra_body, target }),
        Operation::Update => writes::WriteCall::Update(UpdateCall {
            extra_body,
            target,
            optional_params: call.optional_params,
        }),
    }
}
