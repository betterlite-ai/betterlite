use betterlite_core::api::vector_file_create::service::{FileCall, FileService};
use betterlite_core::api::vector_file_create::status::StatusCheckedFilesConfig;
use betterlite_core::api::vector_file_create::{
    CreateFileRequest, FileResult, ListFileRequest, TransportRequest, VectorFileCreateDeps,
    VectorFileCreates as Creates,
};
use betterlite_core::api::vector_file_http_create_list::config::OpenAiFilesConfig;
use betterlite_core::api::vector_file_http_create_list::error::FileTransportError;
use betterlite_core::api::vector_file_http_create_list::service::{FileDeps, prepare, send};
use betterlite_core::api::vector_file_read::service::log::ReadLog as _;
use betterlite_core::api::vector_store_http_write::error::BaseLlmException;
use betterlite_models::decisions::Json;
use betterlite_sdk::router_call_contract::error::GenericError;
use tokio::sync::OnceCell;

use super::arguments::{Arguments, Collection};
use super::provider::{SharedLog, Source};
use super::{Invocation, failure};

struct Service<'call> {
    http: FileDeps<'call, StatusCheckedFilesConfig<OpenAiFilesConfig<'call>>, Source<'call>>,
    log: SharedLog<'call>,
    // The create/list SDK drops the response headers when projecting a failure.
    failure: OnceCell<BaseLlmException>,
}

impl Collection {
    fn transport<'call>(&'call self, args: &'call Arguments) -> TransportRequest<'call> {
        let (kwargs, extra_query, extra_body) = match self {
            Self::Create(input) => (
                &input.kwargs,
                input.extra_query.as_ref(),
                input.extra_body.as_ref(),
            ),
            Self::List(input) => (&input.kwargs, input.extra_query.as_ref(), None),
        };
        TransportRequest {
            vector_store_id: &args.vector_store_id,
            extra_headers: args.extra_headers.as_ref(),
            extra_query,
            extra_body,
            timeout: args.timeout,
            custom_llm_provider: args.custom_llm_provider.as_deref(),
            kwargs: &kwargs.0,
        }
    }

    pub(super) async fn run(&self, call: &Invocation<'_>) -> Result<Json, GenericError> {
        let config = StatusCheckedFilesConfig {
            inner: call.configs.files_config(),
        };
        let service = Service {
            http: FileDeps {
                config: &config,
                source: call.source,
                supplied: None,
            },
            log: call.log,
            failure: OnceCell::new(),
        };
        let sdk = Creates {
            service: &service,
            deps: VectorFileCreateDeps {
                logging: call.log.state,
                registry: Some(call),
                redactor: call.log.redactor,
                request_timeout_seconds: call.timeout,
            },
        };
        self.invoke(&sdk, call.args)
            .await
            .map_err(|error| failure::create(*error, service.failure.get(), call.log.redactor))
    }

    async fn invoke(&self, sdk: &Creates<'_, Service<'_>>, args: &Arguments) -> FileResult {
        let transport = self.transport(args);
        match self {
            Self::Create(input) => {
                let request = CreateFileRequest {
                    transport,
                    file_id: &input.file_id,
                    attributes: input.attributes.as_ref(),
                    chunking_strategy: input.chunking_strategy.as_ref(),
                };
                sdk.acreate(&request).await
            }
            Self::List(input) => {
                let request = ListFileRequest {
                    transport,
                    after: input.after.as_deref(),
                    before: input.before.as_deref(),
                    filter: input.filter.as_deref(),
                    limit: input.limit,
                    order: input.order.as_deref(),
                };
                sdk.alist(&request).await
            }
        }
    }
}

impl FileService for Service<'_> {
    async fn file(&self, call: &FileCall<'_>) -> Result<Json, FileTransportError> {
        let mut log = self.log;
        let request =
            log.with_log(|context| prepare(&self.http, call.mode, &call.transport(), context));
        let result = match request {
            Ok(prepared) => send(prepared).await,
            Err(error) => Err(error),
        };
        if let Err(FileTransportError::Provider(original)) = &result {
            drop(self.failure.set(original.clone()));
        }
        result
    }
}
