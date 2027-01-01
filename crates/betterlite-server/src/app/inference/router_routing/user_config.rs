mod tests;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::user_router_ports::UserConfigRefusal;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_completion::types::AttemptScope;

use super::audio::Audio;
use super::completion::completion_outcome;
use super::failure::{class_failure, router_failure};
use super::single::user_single;
use super::{RouterRouting, RouterTarget, calls_routing};
use crate::api::image_routes::provider::GENERATE;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::audio_executors::handoff::Registration;
use crate::app::inference::router_calls::audio_executors::{MEDIA_KEY, SPEECH, TRANSCRIPTION};
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_calls::text_executors::{COMPLETION, EMBEDDING};
use crate::app::inference::user_router::{UserRouter, UserRouterSource};
use crate::messages_call::outcome::{MessagesOutcome, MessagesRouting};
use crate::messages_call::user_config::UserConfigRouting;
use crate::messages_call::{CallFailure, MessagesCallError};
use crate::router_views::RouterViews;
use crate::state::ServerState;

const ACOMPLETION: &str = "acompletion";

type Routed = Result<MessagesOutcome, MessagesCallError>;

struct UserConfigRouter {
    state: Arc<ServerState>,
}

// The router lives only for the call: it and its services drop once the answer is built, and a stream owns what it reads
#[must_use]
pub fn user_config_router(state: &Arc<ServerState>) -> Arc<dyn UserConfigRouting> {
    Arc::new(UserConfigRouter {
        state: Arc::clone(state),
    })
}

#[async_trait]
impl UserConfigRouting for UserConfigRouter {
    async fn route(
        &self,
        route_type: &'static str,
        user_config: JsonValue,
        data: JsonMap,
        logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Routed {
        let config = converted(user_config).map_err(|class| class_failure(&class))?;
        let source = UserRouterSource {
            state: Arc::clone(&self.state),
        };
        let user = source.build(config).await.map_err(refused)?;
        if !matches!(route_type, ACOMPLETION | COMPLETION | EMBEDDING) {
            let routing = user_routing(route_type, &user);
            let _media = self.shared_media(route_type, &data, &user);
            return routing.route_call(data, false, logging).await;
        }
        // the key reaches the user's router only inside data, as LiteLLM's **data carries it, so no caller scopes the attempt
        let scope = AttemptScope {
            logging: logging.map(|state| LoggingHandle {
                state,
                correlation: Arc::default(),
                deferred: Arc::default(),
            }),
            caller: None,
        };
        if route_type == ACOMPLETION {
            return self.completion(&user, data, &scope).await;
        }
        user_single(&self.state, &user, route_type, data, scope).await
    }
}

impl UserConfigRouter {
    // Router.acompletion on the user's router
    async fn completion(&self, user: &UserRouter, data: JsonMap, scope: &AttemptScope) -> Routed {
        let request: RequestMap = converted(data).map_err(|class| class_failure(&class))?;
        let call = user
            .calls
            .completion
            .acompletion(request, scope.logging.as_ref(), None);
        let answer = Box::pin(call).await.map_err(router_failure)?;
        let tasks = &self.state.shared.http.tracker;
        completion_outcome(answer, tasks, &self.state.redactor)
    }

    // The audio route registered its media on the proxy router's handoff, and the user router's executor reads its own
    fn shared_media<'user>(
        &self,
        route_type: &str,
        data: &JsonMap,
        user: &'user UserRouter,
    ) -> Option<Registration<'user>> {
        let field = match route_type {
            SPEECH => MEDIA_KEY,
            TRANSCRIPTION => "file",
            _ => return None,
        };
        let id = data.get(field).and_then(JsonValue::as_str)?;
        let media = router_calls(&self.state).ok()?.audio.handoff.get(id)?;
        Some(user.calls.audio.handoff.share(id, media))
    }
}

// The route type's router call over the user's router, as the proxy routes pick it over theirs
fn user_routing(route_type: &'static str, user: &UserRouter) -> Arc<dyn MessagesRouting> {
    let calls = &user.calls;
    let target = match route_type {
        GENERATE => RouterTarget::Generation(
            Arc::clone(&calls.single),
            Arc::clone(&calls.completion.settings),
        ),
        SPEECH | TRANSCRIPTION => RouterTarget::Audio(Audio {
            single: Arc::clone(&calls.single),
            caller: None,
        }),
        _ => return calls_routing(route_type, Arc::clone(&user.router), calls),
    };
    Arc::new(RouterRouting {
        route_type,
        views: RouterViews {
            handle: Arc::clone(&user.router),
        },
        target,
        completion: None,
        agents: None,
        single: None,
    })
}

// the builder's refusal in the shape the call steps answer any other call failure with
fn refused(refusal: UserConfigRefusal) -> MessagesCallError {
    let status = refusal.status();
    let message = refusal.to_string();
    let param = match refusal {
        UserConfigRefusal::Invalid { param, .. } => param,
        UserConfigRefusal::Build(_) => None,
    };
    MessagesCallError::Call(Box::new(CallFailure {
        status: Some(status),
        message,
        error_type: None,
        param,
        headers: BTreeMap::new(),
        timeout: None,
        cooldown: None,
        provider_headers: None,
    }))
}
