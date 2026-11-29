use std::sync::Arc;

use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Headers;
use tokio::sync::Mutex;

use super::super::PassthroughCallArgs;
use super::super::config::PassthroughCallConfig;
use super::super::logging;
use super::super::success::PassthroughLog;
use super::{Failure, RelayContext};

// The config the provider hooks and the success log run with
impl RelayContext<'_> {
    pub(crate) fn config(&self) -> PassthroughCallConfig {
        PassthroughCallConfig {
            tag: self.tag,
            environment: Arc::clone(&self.environment),
            ports: self.ports.clone(),
            request_data: Arc::clone(&self.request_data),
        }
    }
}

// llm_passthrough_route's pre_call, once the streaming flag and the final headers are known
pub(super) async fn pre_call(
    log: &Arc<Mutex<PassthroughLog>>,
    streaming: bool,
    args: &PassthroughCallArgs,
    url: &str,
    headers: &Headers,
) -> Result<(), Failure> {
    let mut guard = log.lock().await;
    guard.state.stream = Some(streaming);
    let input = logging::request_data(args).unwrap_or(Json::Null);
    logging::record_pre_call(&mut guard.state, &input, url, headers)?;
    drop(guard);
    Ok(())
}
