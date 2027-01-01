use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::batch_create_route::text_of;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_completion::types::{AsyncAnswer, AttemptScope};
use betterlite_sdk::router_single_calls::{AsyncCall, RouterSingleCalls};

use super::{RouterRouting, RouterTarget, SPECIFIC_DEPLOYMENT};
use crate::api::image_routes::provider::{GENERATE, RAW_PROMPT};
use crate::app::inference::router_calls::RouterCalls;
use crate::messages_call::outcome::MessagesRouting;
use crate::proxy_router::handle::RouterHandle;
use crate::router_views::RouterViews;

pub(crate) fn image_routing(
    route_type: &'static str,
    router: &Arc<RouterHandle>,
    calls: &RouterCalls,
    caller: &UserAPIKeyAuth,
) -> Option<Arc<dyn MessagesRouting>> {
    router.get()?;
    let caller = Arc::new(caller.clone());
    let target = if route_type == GENERATE {
        let single = Arc::clone(&calls.single);
        RouterTarget::Generation { single, caller }
    } else {
        let generic = Arc::clone(&calls.generic);
        RouterTarget::Edit { generic, caller }
    };
    Some(Arc::new(RouterRouting {
        route_type,
        views: RouterViews {
            handle: Arc::clone(router),
        },
        target,
        completion: None,
        agents: None,
    }))
}

pub(super) async fn generation(
    single: &RouterSingleCalls,
    mut request: RequestMap,
    scope: &AttemptScope,
) -> Result<GenericOutcome, GenericError> {
    let model = text_of(&request, "model").unwrap_or_default();
    if matches!(request.get(SPECIFIC_DEPLOYMENT), Some(Json::Bool(true))) {
        request.insert(SPECIFIC_DEPLOYMENT.to_owned(), Json::Text(model.clone()));
    }
    // RouterSingleCalls binds a string. Keep an explicit null for the SDK body that overrides it.
    let prompt = text_of(&request, "prompt").unwrap_or_default();
    if let Some(value) = request.shift_remove("prompt")
        && !matches!(value, Json::Text(_))
    {
        request.insert(RAW_PROMPT.to_owned(), value);
    }
    let call = AsyncCall::ImageGeneration(&prompt);
    match single.async_call(&model, call, request, scope).await? {
        AsyncAnswer::Response(body) => Ok(GenericOutcome::Json(*body)),
        AsyncAnswer::Stream(_) => Err(GenericError::from(plain_error(
            "image generation returned a stream",
        ))),
    }
}
