use std::sync::{Arc, PoisonError};
use std::time::Duration;

use betterlite_config::sections::callback_settings::generic_api::GenericApiEntry;
use betterlite_logging::generic_api_logger::generic_logger::{
    GenericApiLogger, LoggerDeps, uuid_id,
};
use betterlite_logging::generic_api_logger::generic_settings::{GenericApiArgs, resolve};
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;
use tokio::time::timeout;
use tokio_util::sync::{CancellationToken, DropGuard};

use super::{CallbackLoggers, spawn_tracked};

// Handled ends the lookup with its answer; NotGeneric lets the named arms try the name
pub(super) enum GenericLookup {
    Handled(Option<Arc<GenericApiLogger>>),
    NotGeneric,
}

// the seven callback_settings values LiteLLM compares before it reuses the cached logger
#[derive(PartialEq)]
struct GenericInputs {
    endpoint: Option<String>,
    headers: Option<IndexMap<String, String>>,
    event_types: Option<Vec<String>>,
    log_format: Option<String>,
    max_retries: i64,
    retry_delay: f64,
    timeout: Option<Duration>,
}

// a cached logger, the settings it was built from (none for a compatible name) and the guard that stops its timer
pub(super) struct GenericSlot {
    inputs: Option<GenericInputs>,
    logger: Arc<GenericApiLogger>,
    _timer: DropGuard,
}

impl From<&GenericApiEntry> for GenericInputs {
    fn from(entry: &GenericApiEntry) -> Self {
        Self {
            endpoint: entry
                .endpoint
                .as_ref()
                .map(|endpoint| endpoint.expose_secret().to_owned()),
            headers: entry.headers.as_ref().map(|headers| {
                headers
                    .iter()
                    .map(|(header, value)| (header.clone(), value.expose_secret().to_owned()))
                    .collect()
            }),
            event_types: entry.event_types.clone(),
            log_format: entry.log_format.clone(),
            max_retries: entry.max_retries,
            retry_delay: entry.retry_delay,
            timeout: entry.timeout,
        }
    }
}

impl From<&GenericInputs> for GenericApiArgs {
    fn from(inputs: &GenericInputs) -> Self {
        Self {
            callback_name: None,
            endpoint: inputs.endpoint.clone(),
            event_types: inputs.event_types.clone(),
            headers: inputs.headers.clone(),
            log_format: inputs.log_format.clone(),
            max_retries: Some(inputs.max_retries),
            retry_delay: Some(inputs.retry_delay),
            timeout: inputs.timeout,
        }
    }
}

pub(super) fn configured(
    catalog: &CallbackLoggers,
    name: &str,
    entry: &GenericApiEntry,
) -> GenericLookup {
    if entry.endpoint.is_none() || entry.headers.is_none() {
        tracing::warn!("generic_api callback '{name}' is missing endpoint or headers, skipping.");
        return GenericLookup::NotGeneric;
    }
    let inputs = GenericInputs::from(entry);
    let mut slots = catalog
        .generic
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(slot) = slots.get(name)
        && slot.inputs.as_ref() == Some(&inputs)
    {
        return GenericLookup::Handled(Some(Arc::clone(&slot.logger)));
    }
    let Some((logger, timer)) = build(catalog, name, GenericApiArgs::from(&inputs)) else {
        return GenericLookup::Handled(None);
    };
    let slot = GenericSlot {
        inputs: Some(inputs),
        logger: Arc::clone(&logger),
        _timer: timer,
    };
    // the replaced slot drops here, so its timer flushes once more and stops
    slots.insert(name.to_owned(), slot);
    GenericLookup::Handled(Some(logger))
}

// a generic_api_compatible_callbacks.json name, or the bare generic_api arm when callback_name is none
pub(super) fn named(
    catalog: &CallbackLoggers,
    name: &str,
    callback_name: Option<&str>,
) -> Option<Arc<GenericApiLogger>> {
    let mut slots = catalog
        .generic
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(slot) = slots.get(name) {
        return Some(Arc::clone(&slot.logger));
    }
    let args = GenericApiArgs {
        callback_name: callback_name.map(str::to_owned),
        endpoint: None,
        event_types: None,
        headers: None,
        log_format: None,
        max_retries: None,
        retry_delay: None,
        timeout: None,
    };
    let (logger, timer) = build(catalog, name, args)?;
    let slot = GenericSlot {
        inputs: None,
        logger: Arc::clone(&logger),
        _timer: timer,
    };
    slots.insert(name.to_owned(), slot);
    Some(logger)
}

fn build(
    catalog: &CallbackLoggers,
    name: &str,
    args: GenericApiArgs,
) -> Option<(Arc<GenericApiLogger>, DropGuard)> {
    // no config section reads litellm.generic_logger_headers, so no global header joins the merge
    let global_headers = IndexMap::new();
    let settings = match resolve(args, catalog.ports.environment.as_ref(), &global_headers) {
        Ok(settings) => settings,
        Err(error) => {
            tracing::error!("generic_api callback '{name}' could not be built: {error}");
            return None;
        }
    };
    let deps = LoggerDeps {
        transport: Arc::clone(&catalog.ports.generic_api),
        sleeper: Arc::clone(&catalog.ports.sleeper),
        ids: uuid_id,
    };
    // no config section reads litellm.generic_api_use_v1, so the standard payload is the one sent
    let logger = Arc::new(GenericApiLogger::new(
        settings,
        deps,
        false,
        catalog.batch.batch_size,
    ));
    Some((Arc::clone(&logger), flush_timer(catalog, logger)))
}

// CustomBatchLogger.periodic_flush, until the logger is replaced or the server shuts down
fn flush_timer(catalog: &CallbackLoggers, logger: Arc<GenericApiLogger>) -> DropGuard {
    let stop = CancellationToken::new();
    let stopped = stop.clone();
    let shutdown = Arc::clone(&catalog.ports.shutdown);
    let interval = catalog.batch.flush_interval;
    spawn_tracked(&catalog.ports.tasks, async move {
        loop {
            let replaced = timeout(interval, stopped.cancelled()).await.is_ok();
            tracing::debug!("CustomLogger periodic flush after {interval:?}");
            logger.send_batch().await;
            if replaced || shutdown.is_shutting_down() {
                return;
            }
        }
    });
    stop.drop_guard()
}
