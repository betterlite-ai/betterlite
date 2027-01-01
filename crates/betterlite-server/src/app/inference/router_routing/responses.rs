use std::sync::Arc;

use betterlite_models::decisions::HiddenParams;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::router_completion::types::AttemptScope;
use opentelemetry::Context;

use super::calls_routing;
use super::failure::class_failure;
use crate::api::responses_routes::attempt::policy;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::sdk_hooks::responses::CALL_TYPE;
use crate::app::inference::user_router::UserRouterSource;
use crate::messages_call::outcome::MessagesOutcome;
use crate::messages_call::steps::shared_steps;
use crate::messages_call::{Context as Refusal, MessagesCallError};
use crate::state::ServerState;

type Routed = Result<MessagesOutcome, MessagesCallError>;

pub(super) fn scope(call_type: &str) -> Option<AttemptScope> {
    if call_type == CALL_TYPE {
        return Context::current().get::<AttemptScope>().cloned();
    }
    None
}

// MessagesCallSteps returns UserConfig after it checks explicit credentials and validates the request.
pub(crate) async fn user_responses(server: &Arc<ServerState>, source: &JsonMap) -> Routed {
    let mock = server.config.sections.mock_testing_params;
    let mut data = shared_steps(CALL_TYPE, source, mock.allowed)?;
    let document = data
        .remove("user_config")
        .ok_or(MessagesCallError::UserConfig)?;
    let config = converted(document).map_err(|class| class_failure(&class))?;
    let users = UserRouterSource {
        state: Arc::clone(server),
    };
    let user = users
        .build_for_call(config)
        .await
        .map_err(|error| Refusal {
            status: error.status(),
            message: error.to_string(),
        })?;
    let routing = calls_routing(CALL_TYPE, user.router, &user.calls);
    routing.route_call(data, false, None).await
}

// The attempt walk reads the stream's first frame before the route answers, so a fallback's hidden params reach the headers
pub(crate) async fn opened(outcome: MessagesOutcome) -> Routed {
    let MessagesOutcome::Stream { mut source, hidden } = outcome else {
        return Ok(outcome);
    };
    let mut params: HiddenParams = converted(hidden).map_err(|class| class_failure(&class))?;
    source.items = policy::open(source.items, &mut params).await;
    let updated = converted(params).map_err(|class| class_failure(&class))?;
    Ok(MessagesOutcome::Stream {
        source,
        hidden: updated,
    })
}
