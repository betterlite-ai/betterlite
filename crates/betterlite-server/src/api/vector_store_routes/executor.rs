use std::sync::Mutex;

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::vector_store_http_write::service::{ClientSource, WriteTransport};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_sdk::router_call_contract::error::GenericError;

use super::provider::Provider;
use super::reply::router_error;
use super::sdk::Arguments;
use crate::api::vector_search_routes::router_port::{Endpoint, NamedExecutor};
use crate::pre_call::route_type::RouteType;
use crate::state::ServerState;

// The path selects the access check, but the SDK always takes its id from the merged arguments.
#[derive(Clone, Copy, Debug)]
pub(in crate::api) enum Action {
    Retrieve,
    List,
    Update,
    Delete,
}

impl From<Action> for RouteType {
    fn from(action: Action) -> Self {
        match action {
            Action::Retrieve => Self::VectorStoreRetrieve,
            Action::List => Self::VectorStoreList,
            Action::Update => Self::VectorStoreUpdate,
            Action::Delete => Self::VectorStoreDelete,
        }
    }
}

pub(in crate::api) fn read_executors<Build>(named: Build) -> [NamedExecutor; 3]
where
    Build: Fn(&str, Endpoint) -> NamedExecutor,
{
    [Action::Retrieve, Action::List, Action::Delete].map(|action| {
        let name = <&str>::from(RouteType::from(action));
        named(name, Endpoint::Store(action))
    })
}

pub(in crate::api) async fn execute<Source>(
    server: &ServerState,
    source: Source,
    action: Action,
    arguments: JsonValue,
    logging: LoggingState,
) -> Result<Json, GenericError>
where
    Source: ClientSource<Client: WriteTransport>,
{
    let args = Arguments::parse(arguments).map_err(router_error)?;
    let provider = Provider { server, source };
    let log = Mutex::new(logging);
    Box::pin(args.invoke(&provider, action, &log))
        .await
        .map_err(router_error)
}
