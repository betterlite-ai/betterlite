use betterlite_core::operation::image_generation::ImageRouteFailure;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::{Answer, ImageHooks};
use crate::api::image_routes::error::provider_failure;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_routing::failure::class_failure;
use crate::app::inference::success_logging::FullReply;

// _dispatch_success_logging over the edit's own answer, hidden params included, before the post-call hook can change the body
pub(super) async fn post_success(
    hooks: &dyn ImageHooks,
    answer: &Answer<'_>,
    reply: Json,
    hidden: &JsonMap,
) -> Result<Json, ImageRouteFailure> {
    let (Some(exit), Some(state)) = (&answer.exit, &answer.logging) else {
        return hooks
            .post_success(&answer.data, reply, answer.logging.as_ref())
            .await;
    };
    let mut typed = reply.clone();
    if let Json::Object(fields) = &mut typed {
        let params = converted(hidden.clone())
            .map_err(|class| provider_failure(500, class_failure(&class).to_string()))?;
        fields.insert(String::from("_hidden_params"), params);
    }
    let full = FullReply {
        result: SuccessResult::Typed(typed),
        answered_at: answer.answered_at,
    };
    let post_call = hooks.post_success(&answer.data, reply, Some(state));
    exit.log_around_hook(state, full, post_call).await
}
