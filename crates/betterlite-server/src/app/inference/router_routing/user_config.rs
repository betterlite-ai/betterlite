mod cache;
mod tests;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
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
use super::{RouterRouting, RouterTarget, table_call_type};
use crate::api::image_routes::provider::GENERATE;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::audio_executors::handoff::Registration;
use crate::app::inference::router_calls::audio_executors::{MEDIA_KEY, SPEECH, TRANSCRIPTION};
use crate::app::inference::router_calls::text_executors::{COMPLETION, EMBEDDING};
use crate::app::inference::router_calls::{RouterCalls, router_calls};
use crate::app::inference::user_router::{UserRouter, UserRouterSource};
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::messages_call::user_config::UserConfigRouting;
use crate::messages_call::{CallFailure, MessagesCallError};
use crate::router_views::RouterViews;
use crate::state::ServerState;

const ACOMPLETION: &str = "acompletion";

type Routed = Result<MessagesOutcome, MessagesCallError>;

pub(crate) struct UserConfigRouter {
    pub(crate) state: Arc<ServerState>,
    pub(crate) caller: Option<Arc<UserAPIKeyAuth>>,
    // the route's own call for the functions a Router method runs with no deployment, the managed-agent ones
    pub(crate) direct: Option<Arc<dyn MessagesDispatch>>,
}

// The router lives only for the call: it and its services drop once the answer is built, and a stream owns what it reads
#[must_use]
pub fn user_config_router(
    state: &Arc<ServerState>,
    caller: Option<Arc<UserAPIKeyAuth>>,
) -> Arc<dyn UserConfigRouting> {
    Arc::new(UserConfigRouter {
        state: Arc::clone(state),
        caller,
        direct: None,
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
        if let Some(direct) = &self.direct {
            return direct.dispatch(data, logging).await;
        }
        let scope = AttemptScope {
            logging: logging.map(|state| LoggingHandle {
                state,
                correlation: Arc::default(),
                deferred: Arc::default(),
            }),
            caller: self.caller.clone(),
        };
        match route_type {
            ACOMPLETION => self.completion(&user, data, &scope).await,
            COMPLETION | EMBEDDING => {
                user_single(&self.state, &user, route_type, data, scope).await
            }
            _ => self.targeted(route_type, &user, data, &scope).await,
        }
    }
}

impl UserConfigRouter {
    // Router.acompletion on the user's router
    async fn completion(&self, user: &UserRouter, data: JsonMap, scope: &AttemptScope) -> Routed {
        let request: RequestMap = converted(data).map_err(|class| class_failure(&class))?;
        let mut attempt = cache::cache_attempt(&self.state, user, &request, scope).await;
        if let Some(replayed) = cache::hit(attempt.as_deref_mut()).await {
            return replayed;
        }
        let caller = self.caller.as_deref();
        let call = user
            .calls
            .completion
            .acompletion(request, scope.logging.as_ref(), caller);
        let answer = Box::pin(call).await.map_err(router_failure)?;
        let tasks = &self.state.shared.http.tracker;
        let outcome = completion_outcome(answer, tasks, &self.state.redactor)?;
        cache::store(attempt.as_deref(), &outcome);
        Ok(outcome)
    }

    // every other call on the user router's own calls, under this request's caller and logging
    async fn targeted(
        &self,
        route_type: &'static str,
        user: &UserRouter,
        data: JsonMap,
        scope: &AttemptScope,
    ) -> Routed {
        let routing = RouterRouting {
            route_type,
            views: RouterViews {
                handle: Arc::clone(&user.router),
            },
            target: self.target(route_type, &user.calls),
            completion: None,
            agents: None,
            single: None,
        };
        let _media = self.shared_media(route_type, &data, user);
        let request: RequestMap = converted(data).map_err(|class| class_failure(&class))?;
        routing.dispatch(request, scope).await
    }

    // the Router method each route type calls, on the user router's own calls
    fn target(&self, route_type: &str, calls: &RouterCalls) -> RouterTarget {
        let single = Arc::clone(&calls.single);
        match route_type {
            GENERATE => RouterTarget::Generation(single, Arc::clone(&calls.completion.settings)),
            SPEECH | TRANSCRIPTION => {
                let caller = self.caller.clone();
                RouterTarget::Audio(Audio { single, caller })
            }
            _ => table_call_type(route_type).map_or_else(
                || RouterTarget::Generic(Arc::clone(&calls.generic)),
                |call_type| RouterTarget::Table {
                    call_type,
                    call_types: Arc::clone(&calls.call_types),
                },
            ),
        }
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
