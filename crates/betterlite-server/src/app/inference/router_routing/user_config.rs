pub(crate) mod cache;
mod tests;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::user_router_ports::UserConfigRefusal;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_completion::types::AttemptScope;

use super::audio::Audio;
use super::completion::completion_outcome;
use super::failure::{class_failure, generic_failure, router_failure};
use super::single::user_call::user_single;
use super::{RouterRouting, RouterTarget, table_call_type};
use crate::api::image_routes::provider::GENERATE;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::RouterCalls;
use crate::app::inference::router_calls::audio_executors::handoff::Registration;
use crate::app::inference::router_calls::audio_executors::{MEDIA_KEY, SPEECH, TRANSCRIPTION};
use crate::app::inference::router_calls::text_executors::{COMPLETION, EMBEDDING};
use crate::app::inference::router_calls::upload_handoff::UploadHandoff;
use crate::app::inference::sdk_hooks::responses::CALL_TYPE as RESPONSES;
use crate::app::inference::skill_calls::executors::BLOBS_KEY;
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
        let checked = requires_destination_check(route_type, &user_config, &data);
        let config = converted(user_config).map_err(|class| class_failure(&class))?;
        let source = UserRouterSource {
            state: Arc::clone(&self.state),
        };
        let user = if checked {
            source.build_for_call(config).await
        } else {
            source.build(config).await
        }
        .map_err(refused)?;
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

// A deployment key is safe only while neither defaults nor a fallback can replace it.
fn requires_destination_check(route: &str, config: &JsonValue, data: &JsonMap) -> bool {
    if !matches!(
        route,
        "aocr" | "acreate_skill" | "alist_skills" | "aget_skill" | "adelete_skill"
    ) {
        return route == RESPONSES;
    }
    let overrides = [
        "fallbacks",
        "default_fallbacks",
        "context_window_fallbacks",
        "content_policy_fallbacks",
        "default_litellm_params",
    ];
    if data.contains_key("api_key")
        || overrides
            .into_iter()
            .any(|field| config.get(field).is_some() || data.contains_key(field))
    {
        return true;
    }
    let Some(rows) = config.get("model_list").and_then(JsonValue::as_array) else {
        return true;
    };
    rows.is_empty()
        || rows.iter().any(|row| {
            row.pointer("/litellm_params/api_key")
                .and_then(JsonValue::as_str)
                .is_none_or(|key| key.trim().is_empty())
        })
}

impl UserConfigRouter {
    // Router.acompletion on the user's router
    async fn completion(&self, user: &UserRouter, data: JsonMap, scope: &AttemptScope) -> Routed {
        let request: RequestMap = converted(data).map_err(|class| class_failure(&class))?;
        let caller = self.caller.as_deref();
        let completion = cache::cached_completion(&self.state, &user.calls.completion);
        let call = completion.acompletion(request, scope.logging.as_ref(), caller);
        let answer = Box::pin(call).await.map_err(router_failure)?;
        let tasks = &self.state.shared.http.tracker;
        completion_outcome(answer, tasks, &self.state.redactor)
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
        let _media = self.shared_media(route_type, &data, user)?;
        let request: RequestMap = converted(data).map_err(|class| class_failure(&class))?;
        routing.dispatch(request, scope).await
    }

    // Image generation and audio need the single-call executors even though they have no call table entry.
    fn target(&self, route_type: &str, calls: &RouterCalls) -> RouterTarget {
        match (table_call_type(route_type), route_type) {
            (Some(call_type), _) => RouterTarget::Table {
                call_type,
                call_types: Arc::clone(&calls.call_types),
                caller: None,
            },
            (None, GENERATE) => RouterTarget::Generation(
                Arc::clone(&calls.single),
                Arc::clone(&calls.completion.settings),
            ),
            (None, SPEECH | TRANSCRIPTION) => RouterTarget::Audio(Audio {
                single: Arc::clone(&calls.single),
                caller: self.caller.clone(),
            }),
            (None, _) => RouterTarget::Generic(Arc::clone(&calls.generic)),
        }
    }

    // The route registered these files before routing. Only its own upload key belongs on the request's router.
    fn shared_media<'user>(
        &self,
        route_type: &str,
        data: &JsonMap,
        user: &'user UserRouter,
    ) -> Result<Option<Registration<'user>>, MessagesCallError> {
        let Some(proxy) = self.state.shared.router_calls.get() else {
            return Ok(None);
        };
        let uploads = &user.calls.uploads;
        match route_type {
            "aocr" => {
                if let Some(JsonValue::Object(document)) = data.get("document")
                    && document.get("type").and_then(JsonValue::as_str) == Some("file")
                    && let Some(JsonValue::String(key)) = document.get("file")
                {
                    share_upload(&proxy.uploads.ocr, &uploads.ocr, key, data)?;
                }
            }
            "acreate_skill" => {
                if let Some(JsonValue::String(key)) = data.get(BLOBS_KEY) {
                    share_upload(&proxy.uploads.skills, &uploads.skills, key, data)?;
                }
            }
            SPEECH => return Ok(share_audio(proxy, &user.calls, data.get(MEDIA_KEY))),
            TRANSCRIPTION => return Ok(share_audio(proxy, &user.calls, data.get("file"))),
            _ => {}
        }
        Ok(None)
    }
}

fn share_audio<'user>(
    proxy: &RouterCalls,
    user: &'user RouterCalls,
    field: Option<&JsonValue>,
) -> Option<Registration<'user>> {
    let id = field?.as_str()?;
    let media = proxy.audio.handoff.get(id)?;
    Some(user.audio.handoff.share(id, media))
}

// The destination lives for just this request, including retries. Keep the route's guard and share the bytes.
fn share_upload<File>(
    source: &UploadHandoff<File>,
    destination: &UploadHandoff<File>,
    key: &str,
    data: &JsonMap,
) -> Result<(), MessagesCallError> {
    let owner = key.rsplit_once(':').map(|(call, _serial)| call);
    if owner != data.get("litellm_call_id").and_then(JsonValue::as_str) {
        return Err(class_failure(&plain_error(
            "missing upload for the requested file",
        )));
    }
    let upload = source.get(key).map_err(generic_failure)?;
    let mut files = destination
        .files
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    files.insert(key.to_owned(), upload);
    Ok(())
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
