use std::sync::Mutex;

use betterlite_core::api::vector_store_http_write::service::{ClientSource, WriteTransport};
use betterlite_core::api::vector_store_write::service::Operation;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;

use super::provider::Provider;
use super::reply::Failure;
use super::sdk::Target;
use crate::api::vector_search_routes::registry::Stores;
use crate::api::vector_search_routes::router_port::router_error;
use crate::app::inference::google_sdk_call::converted;
use crate::state::ServerState;

pub(in crate::api) async fn update_executor<Source>(
    server: &ServerState,
    stores: &Stores,
    args: &RequestMap,
    source: Source,
    logging: LoggingState,
) -> Result<Json, GenericError>
where
    Source: ClientSource<Client: WriteTransport>,
{
    let fields = converted(args)?;
    let provider = Provider { server, source };
    let target = Target::Write(Operation::Update);
    let log = Mutex::new(logging);
    let call = provider.invoke(stores, fields, target, &log);
    Box::pin(call).await.map_err(|error| match &error {
        Failure::Invalid(_) | Failure::MissingId => {
            let details = ResponseDetails::for_provider(error.to_string(), None, "");
            GenericError::from(ErrorClass::BadRequest(Box::new(details)))
        }
        Failure::Unavailable => GenericError::from(plain_error(&error.to_string())),
        Failure::Read(failure) => router_error(failure.class.clone(), error.headers()),
        Failure::Write(failure) => router_error(failure.class.clone(), error.headers()),
    })
}
