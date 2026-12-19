use std::sync::{Arc, PoisonError};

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

// a cached logger, the args it was built from (none for a compatible name) and the guard that stops its timer
pub(super) struct GenericSlot {
    args: Option<GenericApiArgs>,
    logger: Arc<GenericApiLogger>,
    _timer: DropGuard,
}

// both types live in other crates, so the conversion is a function here
fn entry_args(entry: &GenericApiEntry) -> GenericApiArgs {
    GenericApiArgs {
        callback_name: None,
        endpoint: entry
            .endpoint
            .as_ref()
            .map(|endpoint| endpoint.expose_secret().to_owned()),
        event_types: entry.event_types.clone(),
        headers: entry.headers.as_ref().map(|headers| {
            headers
                .iter()
                .map(|(header, value)| (header.clone(), value.expose_secret().to_owned()))
                .collect()
        }),
        log_format: entry.log_format.clone(),
        max_retries: Some(entry.max_retries),
        retry_delay: Some(entry.retry_delay),
        timeout: entry.timeout,
    }
}

// the seven values LiteLLM compares before it reuses the cached logger
fn same_values(cached: &GenericApiArgs, wanted: &GenericApiArgs) -> bool {
    let cached_values = (
        (&cached.endpoint, &cached.headers, &cached.event_types),
        (&cached.log_format, cached.max_retries, cached.timeout),
    );
    let wanted_values = (
        (&wanted.endpoint, &wanted.headers, &wanted.event_types),
        (&wanted.log_format, wanted.max_retries, wanted.timeout),
    );
    cached_values == wanted_values
        && cached.retry_delay.map(f64::to_bits) == wanted.retry_delay.map(f64::to_bits)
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
    let args = entry_args(entry);
    let mut slots = catalog
        .generic
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(slot) = slots.get(name)
        && slot
            .args
            .as_ref()
            .is_some_and(|cached| same_values(cached, &args))
    {
        return GenericLookup::Handled(Some(Arc::clone(&slot.logger)));
    }
    let Some((logger, timer)) = build(catalog, name, args.clone()) else {
        return GenericLookup::Handled(None);
    };
    let slot = GenericSlot {
        args: Some(args),
        logger: Arc::clone(&logger),
        _timer: timer,
    };
    // the replaced slot drops here, so its timer flushes once more and stops
    slots.insert(name.to_owned(), slot);
    drop(slots);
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
        args: None,
        logger: Arc::clone(&logger),
        _timer: timer,
    };
    slots.insert(name.to_owned(), slot);
    drop(slots);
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
