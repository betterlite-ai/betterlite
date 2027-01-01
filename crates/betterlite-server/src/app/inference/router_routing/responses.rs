use betterlite_models::decisions::HiddenParams;
use betterlite_sdk::router_completion::types::AttemptScope;
use opentelemetry::Context;

use super::failure::class_failure;
use crate::api::responses_routes::attempt::policy;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::sdk_hooks::responses::CALL_TYPE;
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::MessagesOutcome;

type Routed = Result<MessagesOutcome, MessagesCallError>;

pub(super) fn scope(call_type: &str) -> Option<AttemptScope> {
    (call_type == CALL_TYPE)
        .then(|| Context::map_current(|context| context.get::<AttemptScope>().cloned()))
        .flatten()
}

// The attempt walk reads the stream's first frame before the route answers, so a fallback's hidden params reach the headers
pub(crate) async fn opened(outcome: MessagesOutcome) -> Routed {
    let MessagesOutcome::Stream { mut source, hidden } = outcome else {
        return Ok(outcome);
    };
    let mut params: HiddenParams = converted(hidden).map_err(|class| class_failure(&class))?;
    source.items = policy::open(source.items, &mut params).await;
    let updated = converted(params).map_err(|class| class_failure(&class))?;
    Ok(MessagesOutcome::Stream {
        source,
        hidden: updated,
    })
}
