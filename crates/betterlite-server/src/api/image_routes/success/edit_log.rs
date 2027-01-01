use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::Answer;
use crate::api::image_routes::hooks::ImageHooks;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_routing::failure::class_failure;
use crate::app::inference::success_logging::FullReply;
use crate::guardrails::callback_caps::errors::ProxyHookError;

// _dispatch_success_logging over the edit's own answer, hidden params included, before the post-call hook can change the body
pub(super) async fn post_success(
    hooks: &dyn ImageHooks,
    answer: &mut Answer<'_>,
    reply: JsonValue,
    hidden: &mut JsonMap,
) -> Result<JsonValue, ProxyHookError> {
    let key = &answer.incoming.auth;
    let (Some(exit), Some(state)) = (&answer.exit, &answer.logging) else {
        let logging = answer.logging.as_ref();
        return hooks
            .post_call_hook(&mut answer.data, key, reply, hidden, logging)
            .await;
    };
    let mut typed = reply.clone();
    if let JsonValue::Object(fields) = &mut typed {
        fields.insert(
            String::from("_hidden_params"),
            JsonValue::Object(hidden.clone()),
        );
    }
    let logged: Json = converted(typed).map_err(|class| ProxyHookError::Http {
        status: 500,
        detail: class_failure(&class).to_string(),
    })?;
    let full = FullReply {
        result: SuccessResult::Typed(logged),
        answered_at: answer.answered_at,
    };
    let post_call = hooks.post_call_hook(&mut answer.data, key, reply, hidden, Some(state));
    exit.log_around_hook(state, full, post_call).await
}
