use std::sync::Arc;

use betterlite_http::proxy::ProxiedClient;
use betterlite_sdk::router_call_contract::GenericCallExecutor;

// ast-grep-ignore: no-one-line-functions - RouterGeneric::new registers B6021's anthropic_messages executor itself, so this list stays empty until B6460 adds its nine video executors
#[cfg_attr(test, mutants::skip)]
pub(crate) fn generic_executors(
    _client: &ProxiedClient,
) -> Vec<(String, Arc<dyn GenericCallExecutor>)> {
    Vec::new()
}
