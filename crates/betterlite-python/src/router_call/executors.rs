mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::env_integer::timeout::RequestTimeout;
use betterlite_config::loader::startup::process_environment;
use betterlite_config::sections::{Section as _, resource_sdk_settings::Raw};
use betterlite_core::api::response_synthetic_events::chunks::payload_bytes;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::CatalogTables;
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use betterlite_router_ports::call_ports::MessagesDispatcher;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericRequest};
use betterlite_sdk::router_call_types::ports::{Answer, Executor};
use betterlite_sdk::router_container::stack::{SessionClock, SessionIds};
use betterlite_sdk::router_video::client::{VideoClient, pool::Pool};
use betterlite_sdk::router_video::executor::{VideoEntries, video_executors};
use betterlite_secret_managers::secret_lookup::SecretLookup;

use super::dispatcher::RouterMessages;
#[cfg(not(test))]
use super::dispatcher::globals::PackageSettings as ExecutorSettings;
// Isolated native tests dispatch mock requests without an installed Python package.
#[cfg(test)]
use super::dispatcher::tests::TestSettings as ExecutorSettings;
use crate::completion::error::SessionError as CompletionError;
use crate::completion::setup::runtime_config;
use crate::messages::error::SessionError;
use crate::messages::session::MessagesCore;

pub(super) struct Executors {
    pub(super) messages: Arc<dyn MessagesDispatcher>,
    pub(super) additional: Vec<(String, Arc<dyn GenericCallExecutor>)>,
}

pub(super) fn generic_executors(
    client: &ProxiedClient,
    paths: &[&str],
    environment: &BTreeMap<String, String>,
) -> Result<Executors, SessionError> {
    let messages = MessagesCore::build("{}", SecretLookup::environment_only())?;
    let mut additional = video_executors(video_entries(client, &messages, paths, environment)?);
    for (_, executor) in &mut additional {
        *executor = Arc::new(PythonVideo(Arc::clone(executor)));
    }
    Ok(Executors {
        messages: Arc::new(RouterMessages {
            core: messages,
            settings: Arc::new(ExecutorSettings::default()),
            environment: Box::new(process_environment),
        }),
        additional,
    })
}

fn video_entries(
    client: &ProxiedClient,
    messages: &MessagesCore,
    paths: &[&str],
    environment: &BTreeMap<String, String>,
) -> Result<VideoEntries, SessionError> {
    let host = &messages.host;
    let pool = Pool::new(&runtime_config(), environment, client, Some(paths))
        .map_err(|source| CompletionError::Tls { source })?;
    let snapshot = CatalogSnapshot::from(Arc::clone(&host.catalog));
    let mut catalog = CatalogTables::new(Arc::new(CatalogStore::from(Arc::new(snapshot))));
    catalog.environment.clone_from(environment);
    let sdk = VideoClient {
        pool,
        clock: Box::new(SessionClock::start()),
        ids: Box::new(SessionIds),
        catalog,
        settings: Raw::default().convert(environment)?,
        redactor: Arc::new(host.redactor.clone()),
        timeout_seconds: RequestTimeout::resolve_configured(None, environment)?.seconds,
        python_router: true,
        drop_params: false,
    };
    Ok(sdk.entries())
}

struct PythonVideo(Executor);

#[async_trait]
impl GenericCallExecutor for PythonVideo {
    async fn call(&self, mut request: GenericRequest) -> Answer {
        request.args.shift_remove("_file_encoding");
        let invalid = |key: &str, expected| {
            GenericError::from(FailureCause::Argument {
                key: key.to_owned(),
                expected,
            })
        };
        let limits = TransportLimits::DEFAULT;
        if payload_bytes(&request.args) > limits.body_bytes {
            return Err(invalid("args", "at most 16 MiB including encoded uploads"));
        }
        if let Some(Json::Object(query)) = request.args.get("extra_query")
            && query_bytes(query) > limits.header_bytes
        {
            return Err(invalid("extra_query", "at most 64 KiB with repeated names"));
        }
        if let Some(Json::Object(headers)) = request.args.get("extra_headers") {
            let bad_header = |expected| invalid("extra_headers", expected);
            if headers.len() > 256 {
                return Err(bad_header("at most 256 header fields"));
            }
            let mut left = limits.header_bytes;
            for (name, value) in headers {
                let Json::Text(text) = value else {
                    return Err(bad_header("a map of strings"));
                };
                left = left
                    .checked_sub(name.len())
                    .and_then(|bytes| bytes.checked_sub(text.len()))
                    .ok_or_else(|| bad_header("header names and values totaling at most 64 KiB"))?;
            }
        }
        self.0.call(request).await
    }
}

fn query_bytes(query: &RequestMap) -> usize {
    let mut size = payload_bytes(query);
    for (name, value) in query {
        if let Json::List(items) = value {
            let copies = items.len().saturating_sub(1);
            size = size.saturating_add(name.len().saturating_mul(copies));
        }
    }
    size
}
