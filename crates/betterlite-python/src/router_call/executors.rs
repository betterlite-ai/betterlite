use std::sync::Arc;

use betterlite_http::proxy::ProxiedClient;
use betterlite_router_ports::call_ports::MessagesDispatcher;
use betterlite_sdk::router_call_contract::GenericCallExecutor;

use crate::messages::error::SessionError;
use crate::messages::session::MessagesCore;

pub(super) struct Executors {
    pub(super) messages: Arc<dyn MessagesDispatcher>,
    pub(super) additional: Vec<(String, Arc<dyn GenericCallExecutor>)>,
}

pub(super) fn generic_executors(
    // B6460's video executors will share the router client.
    _client: &ProxiedClient,
) -> Result<Executors, SessionError> {
    let messages = MessagesCore::build("{}")?;
    // RouterGeneric::new registers anthropic_messages from the dispatcher and rejects duplicate names.
    Ok(Executors {
        messages: Arc::new(messages),
        additional: Vec::new(),
    })
}
