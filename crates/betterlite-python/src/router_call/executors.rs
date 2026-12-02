use std::sync::Arc;

use betterlite_http::proxy::ProxiedClient;
use betterlite_sdk::router_call_contract::GenericCallExecutor;

// RouterGeneric::new registers B6021's anthropic_messages executor itself, so the router adds none today.
// B6460 adds its nine video executors here later; until then its call type names answer UnknownCallType.
pub(crate) fn generic_executors(
    _client: &ProxiedClient,
) -> Vec<(String, Arc<dyn GenericCallExecutor>)> {
    Vec::new()
}
