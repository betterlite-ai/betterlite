use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::MessagesCallError;
use super::outcome::MessagesOutcome;

// _route_user_config_request: a Router built from the request's user_config runs getattr(router, route_type)(**data)
#[async_trait]
pub trait UserConfigRouting: Send + Sync {
    // logging is the route's pre-call state, the same handle the proxy router's call gets
    async fn route(
        &self,
        route_type: &'static str,
        user_config: JsonValue,
        data: JsonMap,
        logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError>;
}
