use crate::routing::strategy_registration;
use crate::server::{
    ServerError, application, inputs::StartupOutputs, shared_state::shared_from_startup,
};
use axum::Router;
use betterlite_config::types::Config;
use betterlite_openai::chat::execution::ChatExecutor;
use tokio_util::task::TaskTracker;

// The offline server skips lifespan hooks. The preview needs the registered strategy ports.
pub async fn gateway(
    config: &Config,
    chat: ChatExecutor,
    startup: StartupOutputs,
) -> Result<Router, ServerError> {
    let tasks = TaskTracker::new();
    let shared = shared_from_startup(config, &chat, startup, &tasks, false).await?;
    let (router, state) = Box::pin(application(config, chat, shared, &tasks)).await?;
    strategy_registration::start(&state).await?;
    Ok(router)
}
