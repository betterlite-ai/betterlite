use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::sync::Mutex;

use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::vector_store_http_write::config::WriteParams;
use betterlite_core::api::vector_store_http_write::service::{ClientSource, WriteTransport};
use betterlite_core::api::vector_store_read::{
    self as read, VectorStoreListRequest, VectorStoreReadDeps, VectorStoreReadRequest,
    VectorStoreReads,
};
use betterlite_core::api::vector_store_write::{
    self as write, VectorStoreWriteDeps, VectorStoreWriteRequest, VectorStoreWrites,
};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde_path_to_error::Segment;

use super::Call;
use super::executor::Action;
use super::projection::FailureReply;
use super::provider::Provider;
use super::reply::Failure;
use crate::api::vector_search_routes::registry::Stores;
use crate::api::vector_search_routes::router_port::dispatch::{check_mock, take_user_config};
use crate::credentials::registry::CredentialRegistry;
use crate::messages_call::merge_overrides;
use crate::pre_call::step_port::PreCallOutput;

mod credentials;
mod tests;

#[derive(Deserialize)]
pub(super) struct Arguments {
    litellm_credential_name: Option<String>,
    vector_store_id: Option<String>,
    after: Option<String>,
    before: Option<String>,
    limit: Option<i64>,
    order: Option<String>,
    custom_llm_provider: Option<String>,
    api_base: Option<String>,
    api_key: Option<SecretString>,
    ssl_verify: Option<bool>,
    extra_headers: Option<BTreeMap<String, SecretString>>,
    extra_body: Option<JsonObject>,
    timeout: Option<f64>,
    request_timeout: Option<f64>,
    #[serde(flatten)]
    kwargs: JsonObject,
}

// the fields the call sends, and an update's user_config when route_request hands it to its own router
pub(super) fn prepare(
    call: &Call<'_>,
    action: Action,
    prepared: &PreCallOutput,
) -> Result<(Object, Option<JsonValue>), Box<Response>> {
    let reply = FailureReply {
        state: call.state,
        key: call.key,
        id: &prepared.logging.litellm_call_id,
    };
    check_mock(&reply, call.request, &prepared.data)?;
    let mut fields = prepared.data.clone();
    let user_config = if matches!(action, Action::Update) {
        take_user_config(&mut fields)
    } else {
        let direct = fields
            .keys()
            .any(|name| matches!(name.as_str(), "api_key" | "api_base" | "user_config"));
        if !direct {
            merge_overrides(&mut fields);
        }
        None
    };
    Ok((fields, user_config))
}

impl Arguments {
    // Bind only SDK inputs. Credential values must never spill into the logged kwargs.
    fn fill_credentials(
        &mut self,
        registry: &CredentialRegistry,
        action: Action,
    ) -> Result<(), Failure> {
        let Some(name) = self.litellm_credential_name.as_deref() else {
            return Ok(());
        };
        if matches!(action, Action::Update) {
            return Ok(());
        }
        let Some(mut item) = registry.find_credential(name) else {
            tracing::warn!(
                "litellm_credential_name={name} matched none of the {} loaded credentials; the request runs without it",
                registry.credential_list().len()
            );
            return Ok(());
        };
        credentials::fill_defaults(self, &mut item.credential_values, action)
    }

    // the direct branch and the router's executor bind here; the outer error is the registry's own credential error, answered by each caller
    pub(super) fn bind(
        stores: &Stores,
        action: Action,
        mut arguments: JsonValue,
    ) -> Result<Result<Self, Failure>, impl StdError + Send + Sync + use<>> {
        // Update accepts a caller body and retains its configured credential field restrictions.
        if matches!(action, Action::Update)
            && let JsonValue::Object(fields) = &mut arguments
        {
            match stores.credentials.fill_missing(fields) {
                Ok(Some(name)) => {
                    tracing::debug!(credential = %name, "unknown vector store credential");
                }
                Ok(None) => {}
                Err(error) => return Err(error),
            }
        }
        let parsed = serde_path_to_error::deserialize(arguments).map_err(|error| {
            let field = error
                .path()
                .iter()
                .find_map(|part| match part {
                    Segment::Map { key } => Some(key.as_str()),
                    Segment::Seq { .. } | Segment::Enum { .. } | Segment::Unknown => None,
                })
                .unwrap_or("request");
            Failure::InvalidField {
                field: field.to_owned(),
                source: error.into_inner(),
            }
        });
        Ok(parsed)
    }

    fn transport_headers(headers: BTreeMap<String, SecretString>) -> BTreeMap<String, String> {
        headers
            .into_iter()
            .map(|(name, value)| (name, value.expose_secret().to_owned()))
            .collect()
    }

    // the parameters the SDK call sends, read after the named credential filled what the call left out
    fn write_params(
        &mut self,
        registry: &CredentialRegistry,
        operation: Action,
    ) -> Result<WriteParams, Failure> {
        self.fill_credentials(registry, operation)?;
        Ok(WriteParams {
            api_key: self.api_key.take(),
            api_base: self.api_base.take(),
            ssl_verify: self.ssl_verify,
        })
    }

    pub(super) async fn invoke<Source>(
        mut self,
        provider: &Provider<'_, Source>,
        operation: Action,
        logging: &Mutex<LoggingState>,
    ) -> Result<Json, Failure>
    where
        Source: ClientSource<Client: WriteTransport>,
    {
        let params = self.write_params(&provider.server.shared.credentials, operation)?;
        let headers = self.extra_headers.map(Self::transport_headers);
        let transport = read::TransportRequest {
            extra_query: None,
            extra_headers: headers.as_ref(),
            extra_body: self.extra_body.as_ref(),
            timeout: self.timeout.or(self.request_timeout),
            custom_llm_provider: self.custom_llm_provider.as_deref(),
            params: &params,
            kwargs: &self.kwargs,
        };
        let id = self
            .vector_store_id
            .as_deref()
            .ok_or(Failure::Expected("vector_store_id", "a string"));
        let target = match operation {
            Action::List => Read::List(VectorStoreListRequest {
                transport,
                after: self.after.as_deref(),
                before: self.before.as_deref(),
                limit: self.limit.map(Some),
                order: self.order.as_deref().map(Some),
            }),
            Action::Retrieve => Read::Retrieve(VectorStoreReadRequest {
                transport,
                vector_store_id: id?,
            }),
            Action::Update | Action::Delete => {
                return provider
                    .write_store(operation, logging, id?, transport)
                    .await;
            }
        };
        provider.read_store(logging, target).await
    }
}

enum Read<'call> {
    Retrieve(VectorStoreReadRequest<'call>),
    List(VectorStoreListRequest<'call>),
}

impl<Source: ClientSource<Client: WriteTransport>> Provider<'_, Source> {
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
        action: Action,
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
        let result = if matches!(action, Action::Update) {
            writes.aupdate(&request).await
        } else {
            writes.adelete(&request).await
        };
        result.map_err(Failure::from)
    }
}
