use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_http::proxy::ProxiedClient;
use betterlite_router_ports::call_ports::MessagesDispatcher;
use betterlite_sdk::router_call_contract::GenericCallExecutor;

use super::messages::{MessagesBuildError, RouterMessages};

pub(super) struct Executors {
    pub(super) messages: Arc<dyn MessagesDispatcher>,
    pub(super) additional: Vec<(String, Arc<dyn GenericCallExecutor>)>,
}

pub(super) fn generic_executors(
    client: ProxiedClient,
    environment: BTreeMap<String, String>,
) -> Result<Executors, MessagesBuildError> {
    let messages = RouterMessages::build(client, environment)?;
    // RouterGeneric::new registers anthropic_messages from the dispatcher and rejects duplicate names.
    Ok(Executors {
        messages: Arc::new(messages),
        additional: Vec::new(),
    })
}
