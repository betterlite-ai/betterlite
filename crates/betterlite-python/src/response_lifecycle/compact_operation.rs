use betterlite_core::api::responses_compact_call::{acompact_responses, compact_responses};
use betterlite_logging::logging_pre_post::context::LogContext;

use super::convert;
use super::error::Failure;
use super::operations::{CALL_TYPE, compact_answer, compact_deps, compact_failure, compact_target};
use super::session::LifecycleCore;

// compact_responses and acompact_responses: resolve the target, log, send, then encode the reply.
#[cfg_attr(test, mutants::skip)]
pub(super) async fn compact_operation(
    core: &LifecycleCore,
    text: &str,
    asynchronous: bool,
) -> Result<String, Failure> {
    let call = convert::compact_call(text)?;
    let (model, provider) = compact_target(core, &call);
    let deps = compact_deps(core);
    let mut logging = core.logging(Some(&model), CALL_TYPE)?;
    let env = core.pre_post();
    let mut log = LogContext {
        state: &mut logging,
        env: &env,
    };
    let outcome = if asynchronous {
        acompact_responses(&deps, &call, &mut log).await
    } else {
        compact_responses(&deps, &call, &mut log).await
    };
    let reply = outcome.map_err(|error| compact_failure(error, &provider, &model))?;
    compact_answer(&reply, &provider)
}
