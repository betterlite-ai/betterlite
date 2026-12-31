mod tests;

use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::sync::Mutex;

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::vector_store_http_write::config::WriteParams;
use betterlite_core::api::vector_store_http_write::service::{ClientSource, WriteTransport};
use betterlite_core::api::vector_store_read::{
    self as read, VectorStoreListRequest, VectorStoreReadDeps, VectorStoreReadRequest,
    VectorStoreReads,
};
use betterlite_core::api::vector_store_write::service::Operation as Write;
use betterlite_core::api::vector_store_write::{
    self as write, VectorStoreWriteDeps, VectorStoreWriteRequest, VectorStoreWrites,
};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object;
use secrecy::SecretString;
use serde::Deserialize;
use serde_path_to_error::Segment;
use thiserror::Error;

use super::Operation;
use super::provider::Provider;
use super::reply::Failure;
use crate::api::vector_search_routes::registry::Stores;

pub(super) enum Target {
    List,
    Retrieve,
    Write(Write),
}

impl From<Operation<'_>> for Target {
    fn from(operation: Operation<'_>) -> Self {
        match operation {
            Operation::List => Self::List,
            Operation::Retrieve(_) => Self::Retrieve,
            Operation::Update(_) => Self::Write(Write::Update),
            Operation::Delete(_) => Self::Write(Write::Delete),
        }
    }
}

#[derive(Deserialize)]
struct Arguments {
    vector_store_id: Option<String>,
    after: Option<String>,
    before: Option<String>,
    limit: Option<i64>,
    order: Option<String>,
    custom_llm_provider: Option<String>,
    api_base: Option<String>,
    api_key: Option<SecretString>,
    ssl_verify: Option<bool>,
    extra_headers: Option<BTreeMap<String, String>>,
    extra_body: Option<JsonObject>,
    timeout: Option<f64>,
    request_timeout: Option<f64>,
    #[serde(flatten)]
    kwargs: JsonObject,
}

#[derive(Debug, Error)]
pub(super) enum BindingError {
    // The registry keeps CredentialFieldError private. Preserve it and its source chain.
    #[error("{0}")]
    Credential(#[source] Box<dyn StdError + Send + Sync>),
    #[error("invalid vector store field: {field}")]
    Field {
        field: String,
        #[source]
        source: serde_path_to_error::Error<serde_json::Error>,
    },
}

impl Arguments {
    fn bind(stores: &Stores, mut fields: Object) -> Result<Self, BindingError> {
        if let Some(name) = stores
            .credentials
            .fill_missing(&mut fields)
            .map_err(|error| BindingError::Credential(Box::new(error)))?
        {
            tracing::debug!(credential = %name, "unknown vector store credential");
        }
        serde_path_to_error::deserialize(JsonValue::Object(fields)).map_err(|error| {
            let field = error
                .path()
                .iter()
                .find_map(|part| match part {
                    Segment::Map { key } => Some(key.as_str()),
                    Segment::Seq { .. } | Segment::Enum { .. } | Segment::Unknown => None,
                })
                .unwrap_or("request");
            BindingError::Field {
                field: field.to_owned(),
                source: error,
            }
        })
    }
}

enum Read<'call> {
    Retrieve(VectorStoreReadRequest<'call>),
    List(VectorStoreListRequest<'call>),
}

impl<Source: ClientSource<Client: WriteTransport>> Provider<'_, Source> {
    pub(super) async fn invoke(
        &self,
        stores: &Stores,
        fields: Object,
        target: Target,
        logging: &Mutex<LoggingState>,
    ) -> Result<Json, Failure> {
        let args = Arguments::bind(stores, fields)?;
        let params = WriteParams {
            api_key: args.api_key,
            api_base: args.api_base,
            ssl_verify: args.ssl_verify,
        };
        let transport = read::TransportRequest {
            extra_query: None,
            extra_headers: args.extra_headers.as_ref(),
            extra_body: args.extra_body.as_ref(),
            timeout: args.timeout.or(args.request_timeout),
            custom_llm_provider: args.custom_llm_provider.as_deref(),
            params: &params,
            kwargs: &args.kwargs,
        };
        let read = match target {
            Target::List => Read::List(VectorStoreListRequest {
                transport,
                after: args.after.as_deref(),
                before: args.before.as_deref(),
                limit: args.limit.map(Some),
                order: args.order.as_deref().map(Some),
            }),
            Target::Retrieve => Read::Retrieve(VectorStoreReadRequest {
                transport,
                vector_store_id: args.vector_store_id.as_deref().ok_or(Failure::MissingId)?,
            }),
            Target::Write(operation) => {
                let id = args.vector_store_id.as_deref().ok_or(Failure::MissingId)?;
                return self.write_store(operation, logging, id, transport).await;
            }
        };
        self.read_store(logging, read).await
    }

    async fn read_store(
        &self,
        logging: &Mutex<LoggingState>,
        target: Read<'_>,
    ) -> Result<Json, Failure> {
        let deps = VectorStoreReadDeps {
            configs: self,
            logging,
            redactor: &self.server.executor.redactor,
            supplied: None,
            request_timeout_seconds: self.server.config.sections.routing_timeouts.global.seconds,
        };
        let reads = VectorStoreReads {
            provider: self,
            deps,
        };
        let result = match target {
            Read::List(request) => reads.alist(&request).await,
            Read::Retrieve(request) => reads.aretrieve(&request).await,
        };
        result.map_err(Failure::from)
    }

    async fn write_store(
        &self,
        operation: Write,
        logging: &Mutex<LoggingState>,
        vector_store_id: &str,
        common: read::TransportRequest<'_>,
    ) -> Result<Json, Failure> {
        let Ok(service) = &self.server.cost_service.service else {
            return Err(Failure::Unavailable);
        };
        let cost_snapshot = service.lookup.model_cost.load();
        let resolution = service.lookup.resolution(&cost_snapshot);
        let deps = VectorStoreWriteDeps {
            logging,
            redactor: &self.server.executor.redactor,
            resolution: &resolution,
            request_timeout_seconds: self.server.config.sections.routing_timeouts.global.seconds,
        };
        let writes = VectorStoreWrites {
            service: self,
            deps,
        };
        let transport = write::TransportRequest {
            vector_store_id,
            extra_headers: common.extra_headers,
            extra_query: common.extra_query,
            extra_body: common.extra_body,
            timeout: common.timeout,
            custom_llm_provider: common.custom_llm_provider,
            params: common.params,
            kwargs: common.kwargs,
        };
        // B1066 filters the update fields in kwargs and applies extra_body after metadata cleanup.
        let request = VectorStoreWriteRequest {
            transport,
            name: None,
            metadata: None,
            expires_after: None,
        };
        let result = match operation {
            Write::Update => writes.aupdate(&request).await,
            Write::Delete => writes.adelete(&request).await,
        };
        result.map_err(Failure::from)
    }
}
