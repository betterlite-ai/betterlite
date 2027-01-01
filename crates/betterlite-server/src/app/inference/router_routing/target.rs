use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::GenericRequest;
use betterlite_sdk::router_call_types::RouterCallTypes;
use betterlite_sdk::router_completion::{RouterSettings, types::AttemptScope};
use betterlite_sdk::router_generic::RouterGeneric;
use betterlite_sdk::router_single_calls::RouterSingleCalls;

use super::audio::Audio;
use super::failure::{class_failure, generic_failure};
use super::{A2A_PREFIX, RouterRouting, images, responses, routed};
use crate::app::inference::router_calls::RouterCalls;
use crate::keepalive_interval::DeploymentLookup;
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesOutcome, MessagesRouting};
use crate::proxy_router::handle::RouterHandle;
use crate::router_views::RouterViews;

pub(super) enum RouterTarget {
    Audio(Audio),
    Generic(Arc<RouterGeneric>),
    Generation(Arc<RouterSingleCalls>, Arc<RouterSettings>),
    Table {
        call_type: &'static str,
        call_types: Arc<RouterCallTypes>,
        caller: Option<Arc<UserAPIKeyAuth>>,
    },
}

impl DeploymentLookup for RouterRouting {
    fn deployments_for(&self, model_name: &str) -> Vec<JsonValue> {
        self.views
            .current()
            .map_or_else(Vec::new, |view| view.deployments_for(model_name))
    }
}

impl RouterRouting {
    // the table routing of a route type, with the authenticated caller handed to the executor when there is one
    pub(crate) fn table(
        route_type: &'static str,
        call_type: &'static str,
        router: Arc<RouterHandle>,
        calls: &RouterCalls,
        caller: Option<Arc<UserAPIKeyAuth>>,
    ) -> Arc<dyn MessagesRouting> {
        let target = RouterTarget::Table {
            call_type,
            call_types: Arc::clone(&calls.call_types),
            caller,
        };
        Arc::new(Self {
            route_type,
            views: RouterViews { handle: router },
            target,
            completion: None,
            agents: None,
            single: None,
        })
    }

    pub(super) async fn agent_call(
        &self,
        data: JsonMap,
    ) -> Option<Result<MessagesOutcome, MessagesCallError>> {
        let model = data.get("model").and_then(JsonValue::as_str)?;
        if !model.starts_with(A2A_PREFIX) {
            return None;
        }
        // An empty router yields a retryable model miss before any registry lookup.
        if self.single.is_some() {
            self.views.handle.get()?;
        }
        let Some(agents) = &self.agents else {
            return Some(Err(class_failure(&plain_error(&format!(
                "A2A agent routing has no agent registry on this route, so the model {model} has no agent to answer it"
            )))));
        };
        Box::pin(agents.route(self.route_type, data)).await
    }

    pub(super) async fn dispatch(
        &self,
        request: RequestMap,
        scope: &AttemptScope,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let outcome = match &self.target {
            RouterTarget::Audio(audio) => return audio.call(self.route_type, request, scope).await,
            RouterTarget::Generic(generic) => {
                generic
                    .dispatch_generic_call_type(self.route_type, request, scope)
                    .await
            }
            RouterTarget::Generation(single, settings) => {
                images::generation(single, settings, request, scope).await
            }
            RouterTarget::Table {
                call_type,
                call_types,
                caller,
            } => {
                let attempt = responses::scope(call_type).unwrap_or_else(|| scope.clone());
                let call = GenericRequest {
                    call_type: (*call_type).to_owned(),
                    args: request,
                    logging: attempt.logging,
                    caller: attempt.caller.or_else(|| caller.clone()),
                };
                Box::pin(call_types.call_with(call)).await
            }
        };
        routed(outcome.map_err(generic_failure)?)
    }
}
