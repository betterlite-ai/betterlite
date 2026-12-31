use std::sync::Arc;

use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_completion::types::AttemptScope;

use super::failure::class_failure;
use super::target::RouterTarget;
use super::{RouterRouting, routed, stream_items, streamed};
use crate::api::responses_routes::attempt::policy;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::RouterCalls;
use crate::app::inference::sdk_hooks::responses::CALL_TYPE;
use crate::app::inference::user_router::UserRouterSource;
use crate::messages_call::outcome::{MessagesOutcome, MessagesRouting};
use crate::messages_call::steps::shared_steps;
use crate::messages_call::{Context as Refusal, MessagesCallError};
use crate::proxy_router::handle::RouterHandle;
use crate::router_views::RouterViews;
use crate::state::ServerState;

type Routed = Result<MessagesOutcome, MessagesCallError>;

pub(crate) fn responses_routing(
    handle: Arc<RouterHandle>,
    calls: &RouterCalls,
    scope: AttemptScope,
) -> Arc<dyn MessagesRouting> {
    Arc::new(RouterRouting {
        route_type: CALL_TYPE,
        views: RouterViews { handle },
        target: RouterTarget::Responses {
            call_types: Arc::clone(&calls.call_types),
            scope,
        },
    })
}

// MessagesCallSteps returns UserConfig after it checks explicit credentials and validates the request.
pub(crate) async fn user_responses(
    server: &Arc<ServerState>,
    source: &JsonMap,
    scope: AttemptScope,
) -> Routed {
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
    let routing = responses_routing(user.router, &user.calls, scope);
    routing.route_call(data, false, None).await
}

// The attempt walk reads the stream's first frame before the route answers, so a fallback's hidden params reach the headers
pub(super) async fn opened(outcome: GenericOutcome) -> Routed {
    let GenericOutcome::Stream(source) = outcome else {
        return routed(outcome);
    };
    let mut params = source.hidden_params();
    let items = policy::open(stream_items(source), &mut params).await;
    streamed(items, params)
}
