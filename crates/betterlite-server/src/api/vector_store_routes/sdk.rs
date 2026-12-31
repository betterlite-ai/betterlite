use std::collections::BTreeMap;
use std::error::Error;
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
use secrecy::SecretString;
use serde::Deserialize;

use super::Call;
use super::executor::Action;
use super::provider::Provider;
use super::reply::Failure;
use crate::api::vector_file_routes::failure::detail_response;
use crate::api::vector_search_routes::registry::Stores;
use crate::messages_call::merge_overrides;
use crate::messages_call::steps::mock_params_disallowed;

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

pub(super) fn prepare(call: &Call<'_>, prepared: &Object) -> Result<Object, Box<Response>> {
    let settings = &call.state.server.config.sections;
    let allowed = settings.mock_testing_params.allowed;
    if let Err(error) = mock_params_disallowed(prepared, allowed) {
        return Err(Box::new(detail_response(400, &error.to_string())));
    }
    let mut fields = prepared.clone();
    let direct = fields
        .keys()
        .any(|name| matches!(name.as_str(), "api_key" | "api_base" | "user_config"));
    if !direct {
        merge_overrides(&mut fields);
    }
    Ok(fields)
}

// Named credentials supply defaults only after the router has merged the deployment.
pub(in crate::api) fn bind(
    stores: &Stores,
    mut arguments: JsonValue,
) -> Result<JsonValue, impl Error> {
    let filled = arguments
        .as_object_mut()
        .map(|fields| stores.credentials.fill_missing(fields))
        .transpose();
    filled.map(|unknown| {
        if let Some(name) = unknown.flatten() {
            tracing::debug!(credential = %name, "unknown vector store credential");
        }
        arguments
    })
}

pub(super) async fn invoke<Source>(
    provider: &Provider<'_, Source>,
    action: Action,
    arguments: JsonValue,
    logging: &Mutex<LoggingState>,
) -> Result<Json, Failure>
where
    Source: ClientSource<Client: WriteTransport>,
{
    let args: Arguments = serde_path_to_error::deserialize(arguments)?;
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
    let target = match action {
        Action::List => Read::List(VectorStoreListRequest {
            transport,
            after: args.after.as_deref(),
            before: args.before.as_deref(),
            limit: args.limit.map(Some),
            order: args.order.as_deref().map(Some),
        }),
        Action::Retrieve => Read::Retrieve(VectorStoreReadRequest {
            transport,
            vector_store_id: args.vector_store_id.as_deref().ok_or(Failure::MissingId)?,
        }),
        Action::Update | Action::Delete => {
            let id = args.vector_store_id.as_deref().ok_or(Failure::MissingId)?;
            return provider.write_store(action, logging, id, transport).await;
        }
    };
    provider.read_store(logging, target).await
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
