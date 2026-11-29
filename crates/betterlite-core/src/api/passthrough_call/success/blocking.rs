use std::sync::Mutex as StdMutex;

use betterlite_logging::logging_streams::flush::flush_passthrough;
use betterlite_logging::logging_success::handler::SuccessHandler;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_openai::passthrough::transformation::types::PassthroughError;

use super::{CollectedChunks, RelayLogging};
use crate::passthrough_stream::spend_collection::BoxedCollector;

// The sync executor thread's flush: tokio's blocking_lock panics inside an async runtime
pub(super) fn flush(
    logging: &RelayLogging,
    collector: BoxedCollector<SuccessResult>,
) -> Result<(), PassthroughError> {
    let mut guard = logging.log.blocking_lock();
    let Some(owned) = guard.success.clone() else {
        return Ok(());
    };
    let handler = SuccessHandler::from(owned.as_ref());
    let log = &mut *guard;
    let chunks = CollectedChunks(StdMutex::new(collector));
    let result = flush_passthrough(&handler, &mut log.state, &mut log.correlation, &chunks);
    drop(guard);
    result
}
