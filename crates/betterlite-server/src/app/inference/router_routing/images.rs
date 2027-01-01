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

use super::target::RouterTarget;
use super::{RouterRouting, SPECIFIC_DEPLOYMENT};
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
    let target = if route_type == GENERATE {
        RouterTarget::ImageGeneration(Arc::clone(&calls.single))
    } else {
        RouterTarget::Generic(Arc::clone(&calls.generic))
    };
    Some(Arc::new(RouterRouting {
        route_type,
        views: RouterViews {
            handle: Arc::clone(router),
        },
        target,
        caller: Some(Arc::new(caller.clone())),
    }))
}

pub(super) async fn generation(
    single: &RouterSingleCalls,
    mut request: RequestMap,
    scope: &AttemptScope,
) -> Result<GenericOutcome, GenericError> {
    let model = text_of(&request, "model").unwrap_or_default();
    if let Some(Json::Bool(true)) = request.get(SPECIFIC_DEPLOYMENT) {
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
