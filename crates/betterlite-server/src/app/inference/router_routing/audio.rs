use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_completion::types::{AsyncAnswer, AttemptScope};
use betterlite_sdk::router_single_calls::{AsyncCall, RouterSingleCalls};

use super::failure::{audio_failure, class_failure};
use super::{RouterRouting, RouterTarget, SPECIFIC_DEPLOYMENT, routed};
use crate::api::audio_routes::calls::text_field;
use crate::app::inference::router_calls::audio_executors::{SPEECH, TRANSCRIPTION};
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesOutcome, MessagesRouting};
use crate::proxy_router::handle::RouterHandle;
use crate::router_views::RouterViews;

pub(crate) fn audio_routing(
    route_type: &'static str,
    handle: Arc<RouterHandle>,
    single: Arc<RouterSingleCalls>,
    caller: Option<Arc<UserAPIKeyAuth>>,
    replan: bool,
) -> Option<Arc<dyn MessagesRouting>> {
    if !replan {
        handle.get()?;
    }
    Some(Arc::new(RouterRouting {
        route_type,
        views: RouterViews { handle },
        target: RouterTarget::Audio(Audio { single, caller }),
        completion: None,
        agents: None,
        single: None,
    }))
}

pub(super) struct Audio {
    pub(super) single: Arc<RouterSingleCalls>,
    pub(super) caller: Option<Arc<UserAPIKeyAuth>>,
}

impl Audio {
    pub(super) async fn call(
        &self,
        route: &str,
        mut data: RequestMap,
        scope: &AttemptScope,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let missing = |field: &str| class_failure(&plain_error(&format!("missing audio {field}")));
        let model = text_field(&data, "model")
            .ok_or_else(|| missing("model"))?
            .to_owned();
        if data.shift_remove(SPECIFIC_DEPLOYMENT) == Some(Json::Bool(true)) {
            data.insert(SPECIFIC_DEPLOYMENT.to_owned(), Json::Text(model.clone()));
        }
        let input = text_field(&data, "input").map(str::to_owned);
        let voice = text_field(&data, "voice").map(str::to_owned);
        let call = match route {
            SPEECH => AsyncCall::Speech {
                input: input.as_deref().ok_or_else(|| missing("input"))?,
                voice: voice.as_deref(),
            },
            TRANSCRIPTION => {
                AsyncCall::Transcription(data.shift_remove("file").ok_or_else(|| missing("file"))?)
            }
            _ => return Err(missing("route type")),
        };
        let attempt = AttemptScope {
            logging: scope.logging.clone(),
            caller: self.caller.clone(),
        };
        let answer = self
            .single
            .async_call(&model, call, data, &attempt)
            .await
            .map_err(audio_failure)?;
        let AsyncAnswer::Response(body) = answer else {
            return Err(class_failure(&plain_error("audio router streamed")));
        };
        routed(GenericOutcome::Json(*body))
    }
}
