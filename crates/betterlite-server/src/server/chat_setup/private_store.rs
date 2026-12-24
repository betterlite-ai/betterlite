use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_models::source::CatalogStore;
use betterlite_openai::chat::execution::ChatExecutor;
use rand::rngs::StdRng;

use super::{ChatSetupError, chat_executor_over};

// a private store no reload reaches, so only tests build an executor this way
pub fn chat_executor(
    config: &Config,
    environment: &BTreeMap<String, String>,
    random: StdRng,
) -> Result<ChatExecutor, ChatSetupError> {
    chat_executor_over(
        config,
        environment,
        random,
        Arc::new(CatalogStore::bundled()),
    )
}
