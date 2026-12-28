mod tests;

use std::sync::Arc;

use betterlite_config::env_integer::timeout::RequestTimeout;
use betterlite_config::sections::Section as _;
use betterlite_config::sections::resource_sdk_settings::Raw;
use betterlite_config::tls::TlsPolicy;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::resolution::CatalogTables;
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use betterlite_router_ports::call_ports::MessagesDispatcher;
use betterlite_sdk::router_call_contract::GenericCallExecutor;
use betterlite_sdk::router_video::client::VideoClient;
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
    let entries = video_entries(client, &messages)?;
    // RouterGeneric::new registers anthropic_messages from the dispatcher and rejects duplicate names.
    Ok(Executors {
        messages: Arc::new(messages),
        additional: video_executors(entries),
    })
}

fn video_entries(
    client: &ProxiedClient,
    messages: &MessagesCore,
) -> Result<VideoEntries, SessionError> {
    let host = &messages.host;
    let environment = &host.environment;
    let tls = TlsPolicy::resolve(&runtime_config(), environment, None)
        .map_err(|source| CompletionError::Tls { source })?;
    let snapshot = CatalogSnapshot::from(Arc::clone(&host.catalog));
    let mut catalog = CatalogTables::new(Arc::new(CatalogStore::from(Arc::new(snapshot))));
    catalog.environment.clone_from(environment);
    let sdk = VideoClient {
        client: client.clone(),
        catalog,
        tls,
        settings: Raw::default().convert(environment)?,
        redactor: Arc::new(host.redactor.clone()),
        timeout_seconds: RequestTimeout::resolve_configured(None, environment)?.seconds,
        drop_params: false,
    };
    Ok(sdk.entries())
}
