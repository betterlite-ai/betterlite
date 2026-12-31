use betterlite_core::api::vector_file_http_write::error::FileWriteError;
use betterlite_core::api::vector_file_http_write::service::{WriteDeps, prepare, send};
use betterlite_core::api::vector_file_read::service::log::ReadLog as _;
use betterlite_core::api::vector_file_write::service::{WriteCall, WriteService};
use betterlite_core::api::vector_file_write::{
    FileUpdateRequest, FileWriteRequest, VectorFileWriteDeps, VectorFileWrites,
};
use betterlite_models::decisions::Json;
use betterlite_sdk::router_call_contract::error::GenericError;

use super::arguments::{Item, Update};
use super::{Invocation, failure};

pub(super) enum Change {
    Update(Update),
    Delete(Item),
}

impl Change {
    pub(super) async fn apply(&self, call: &Invocation<'_>) -> Result<Json, GenericError> {
        let sdk = VectorFileWrites {
            service: call,
            deps: VectorFileWriteDeps {
                logging: call.log.state,
                redactor: call.log.redactor,
                registry: Some(call.registry),
                request_timeout_seconds: call.calls.timeout,
            },
        };
        let (Self::Update(Update {
            file_id, kwargs, ..
        })
        | Self::Delete(Item { file_id, kwargs })) = self;
        let write = FileWriteRequest {
            vector_store_id: &call.args.vector_store_id,
            file_id,
            extra_headers: call.args.extra_headers.as_ref(),
            timeout: call.args.timeout,
            custom_llm_provider: call.args.custom_llm_provider.as_deref(),
            kwargs,
        };
        let result = match self {
            Self::Update(update) => {
                let request = FileUpdateRequest {
                    write,
                    attributes: Some(&update.attributes),
                    extra_body: update.extra_body.as_ref(),
                };
                sdk.aupdate(&request).await
            }
            Self::Delete(_) => sdk.adelete(&write).await,
        };
        result.map_err(|error| failure::write(error, call.log.redactor))
    }
}

impl WriteService for Invocation<'_> {
    async fn write(&self, call: &WriteCall<'_>) -> Result<Json, FileWriteError> {
        let deps = WriteDeps {
            config: &self.calls.configs.write_config(),
            source: self.source,
            supplied: None,
        };
        let mut log = self.log;
        let prepared =
            log.with_log(|context| prepare(&deps, call.mode, &call.transport(), context))?;
        send(prepared).await
    }
}
