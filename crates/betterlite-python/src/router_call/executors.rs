mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::env_integer::timeout::RequestTimeout;
use betterlite_config::sections::{Section as _, resource_sdk_settings::Raw};
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::CatalogTables;
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use betterlite_router_ports::call_ports::MessagesDispatcher;
use betterlite_sdk::router_call_contract::GenericCallExecutor;
use betterlite_sdk::router_call_contract::GenericRequest;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_call_types::ports::{Answer, Executor};
use betterlite_sdk::router_container::stack::{SessionClock, SessionIds};
use betterlite_sdk::router_video::client::{VideoClient, pool::Pool};
use betterlite_sdk::router_video::executor::{VideoEntries, video_executors};

use crate::completion::error::SessionError as CompletionError;
use crate::completion::setup::runtime_config;
use crate::messages::error::SessionError;
use crate::messages::session::MessagesCore;

pub(super) struct Executors {
    pub(super) messages: Arc<dyn MessagesDispatcher>,
    pub(super) additional: Vec<(String, Arc<dyn GenericCallExecutor>)>,
}

pub(super) fn generic_executors(client: &ProxiedClient) -> Result<Executors, SessionError> {
    let messages = MessagesCore::build("{}")?;
    let mut additional = video_executors(video_entries(client, &messages)?);
    for (_, executor) in &mut additional {
        *executor = Arc::new(PythonVideo(Arc::clone(executor)));
    }
    Ok(Executors {
        messages: Arc::new(messages),
        additional,
    })
}

fn video_entries(
    client: &ProxiedClient,
    messages: &MessagesCore,
) -> Result<VideoEntries, SessionError> {
    let host = &messages.host;
    let environment = &host.environment;
    let pool = Pool::new(&runtime_config(), environment, client, false)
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
        if let Some(Json::Object(headers)) = request.args.get("extra_headers") {
            let invalid = |expected| {
                GenericError::from(FailureCause::Argument {
                    key: "extra_headers".to_owned(),
                    expected,
                })
            };
            if headers.len() > 256 {
                return Err(invalid("at most 256 header fields"));
            }
            let mut left = TransportLimits::DEFAULT.header_bytes;
            for (name, value) in headers {
                let Json::Text(text) = value else {
                    return Err(invalid("a map of strings"));
                };
                left = left
                    .checked_sub(name.len())
                    .and_then(|bytes| bytes.checked_sub(text.len()))
                    .ok_or_else(|| invalid("header names and values totaling at most 64 KiB"))?;
            }
        }
        self.0.call(request).await
    }
}
