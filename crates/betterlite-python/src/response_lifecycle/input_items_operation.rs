use betterlite_core::api::responses_lifecycle_call::service::LifecycleLog;

use super::convert;
use super::error::Failure;
use super::operations::{CALL_TYPE, provider_of, read_failure};
use super::session::LifecycleCore;

// list_input_items and alist_input_items: the provider's own page, with no id rewrite touching it.
#[cfg_attr(test, mutants::skip)]
pub(super) async fn read_input_items_operation(
    core: &LifecycleCore,
    text: &str,
    asynchronous: bool,
) -> Result<String, Failure> {
    let call = convert::read_input_items(text)?;
    let provider = provider_of(&call.identity);
    let service = core.read_service()?;
    let mut logging = core.logging(None, CALL_TYPE)?;
    let env = core.pre_post();
    let log = LifecycleLog {
        state: &mut logging,
        env,
    };
    let outcome = if asynchronous {
        service.alist_input_items(call, log).await
    } else {
        service.list_input_items(&call, log).await
    };
    let page = outcome.map_err(|failure| read_failure(failure, &provider))?;
    serde_json::to_string(&page).map_err(|source| Failure::Encode { source })
}
