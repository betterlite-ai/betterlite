use betterlite_core::api::responses_lifecycle_call::service::LifecycleLog;

use super::convert;
use super::error::Failure;
use super::operations::{CALL_TYPE, provider_of, read_answer, read_failure};
use super::session::LifecycleCore;

// get_responses and aget_responses: one retrieve over the sync or async entry, both answering the typed reply.
#[cfg_attr(test, mutants::skip)]
pub(super) async fn read_retrieve_operation(
    core: &LifecycleCore,
    text: &str,
    asynchronous: bool,
) -> Result<String, Failure> {
    let call = convert::read_retrieve(text)?;
    let provider = provider_of(&call.identity);
    let service = core.read_service()?;
    let mut logging = core.logging(None, CALL_TYPE)?;
    let env = core.pre_post();
    let log = LifecycleLog {
        state: &mut logging,
        env,
    };
    let outcome = if asynchronous {
        service.aget_responses(&call, log).await
    } else {
        service.get_responses(&call, log).await
    };
    let reply = outcome.map_err(|failure| read_failure(failure, &provider))?;
    read_answer(&reply, &provider)
}
