use std::sync::Mutex;

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::vector_store_http_write::service::{ClientSource, WriteTransport};
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_sdk::router_call_contract::error::GenericError;

use super::provider::Provider;
use super::reply::router_error;
use super::sdk::Arguments;
use crate::api::vector_search_routes::registry::Stores;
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

// Router.avector_store_update: a body model picks a deployment, and none calls the SDK with the same write
pub(in crate::api) fn update_executor<Build>(named: Build) -> NamedExecutor
where
    Build: Fn(&str, Endpoint) -> NamedExecutor,
{
    let name = <&str>::from(RouteType::VectorStoreUpdate);
    named(name, Endpoint::Store(Action::Update))
}

// the server the routed call writes through, and the stores whose configured credentials an update fills from
pub(in crate::api) struct StoreRuntime<'call> {
    pub(in crate::api) server: &'call ServerState,
    pub(in crate::api) stores: &'call Stores,
}

pub(in crate::api) async fn execute<Source>(
    runtime: StoreRuntime<'_>,
    source: Source,
    action: Action,
    arguments: JsonValue,
    logging: LoggingState,
) -> Result<Json, GenericError>
where
    Source: ClientSource<Client: WriteTransport>,
{
    // the router answers a credential the registry refuses as the SDK's own bad request
    let bound = Arguments::bind(runtime.stores, action, arguments).map_err(|error| {
        let details = ResponseDetails::for_provider(error.to_string(), None, "");
        GenericError::from(ErrorClass::BadRequest(Box::new(details)))
    })?;
    let args = bound.map_err(router_error)?;
    let provider = Provider {
        server: runtime.server,
        source,
    };
    let log = Mutex::new(logging);
    Box::pin(args.invoke(&provider, action, &log))
        .await
        .map_err(router_error)
}
