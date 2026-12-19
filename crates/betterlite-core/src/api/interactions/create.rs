mod bridge;
pub mod error;
mod native;
mod params;
mod polling;
mod prepare;
pub mod request;
mod route;
mod tests;
use self::bridge::BridgeCall;
use self::error::{InteractionCreateError, InteractionCreateFailure, failure};
use self::native::{NativeAsyncDeps, NativeSyncDeps};
use self::polling::PollSchedule;
use self::prepare::{Prepared, PreparedConfig, prepare};
use self::request::{
    AsyncInteractionCreateDeps, CreateProviderError, InteractionConfigLookup,
    InteractionCreateDeps, InteractionCreateRequest,
};
use crate::api::agents::item::error::ProviderFailure;
use crate::api::interactions::utils::selection::InteractionsProvider;
use crate::api::responses_handler::async_iterator::InteractionsAsyncIterator;
use crate::api::responses_handler::dispatch::InteractionsAnswer;
use crate::api::responses_handler::operation::{AsyncResponsesOperation, ResponsesOperation};
use crate::api::responses_handler::sync_iterator::InteractionsSyncIterator;
use betterlite_http::interactions::create::CreateOutcome;
use betterlite_http::interactions::streaming::{AsyncStreamingConfig, SyncStreamingConfig};
use betterlite_interactions::types::response::InteractionsApiResponse;
use betterlite_logging::logging_interactions::reservation::ReservationRelease;
use betterlite_redact::secret::Redactor;
use std::fmt::Display;
use std::sync::Arc;
pub enum CreateAnswer<NativeStream, BridgeStream> {
    Complete(Box<InteractionsApiResponse>),
    Native(NativeStream),
    Bridge(BridgeStream),
}
pub type SyncAnswer<Lookup, Operation> = CreateAnswer<
    <<Lookup as InteractionConfigLookup>::Config as SyncStreamingConfig>::SyncStream,
    InteractionsSyncIterator<<Operation as ResponsesOperation>::Error>,
>;
pub type AsyncAnswer<Lookup, Operation> = CreateAnswer<
    <<Lookup as InteractionConfigLookup>::Config as AsyncStreamingConfig>::AsyncStream,
    InteractionsAsyncIterator<<Operation as AsyncResponsesOperation>::Error>,
>;
pub type SyncFailure<Lookup, Operation> =
    InteractionCreateFailure<CreateProviderError<Lookup>, <Operation as ResponsesOperation>::Error>;
pub type AsyncFailure<Lookup, Operation> = InteractionCreateFailure<
    CreateProviderError<Lookup>,
    <Operation as AsyncResponsesOperation>::Error,
>;
enum DispatchRoute<'route, Config, Operation, Context> {
    Native {
        kind: InteractionsProvider,
        config: Arc<Config>,
    },
    Bridge {
        operation: &'route Operation,
        context: Context,
    },
}
fn dispatch_sync<Lookup, Operation>(
    deps: InteractionCreateDeps<'_, '_>,
    route: DispatchRoute<'_, Lookup::Config, Operation, <Operation as ResponsesOperation>::Context>,
    request: &InteractionCreateRequest<'_>,
    prepared: &Prepared,
) -> Result<SyncAnswer<Lookup, Operation>, SyncFailure<Lookup, Operation>>
where
    Lookup: InteractionConfigLookup,
    CreateProviderError<Lookup>: ProviderFailure,
    Operation: ResponsesOperation,
{
    match route {
        DispatchRoute::Native { kind, config } => {
            let native = NativeSyncDeps {
                clients: deps.clients,
                http: deps.http,
                logging: deps.logging,
            };
            let outcome = native::call_sync::<Lookup::Config, Operation::Error>(
                config.as_ref(),
                native,
                request,
                prepared,
                kind,
            )
            .map_err(|error| failure(error, prepared.failure.clone(), deps.redactor))?;
            match outcome {
                CreateOutcome::Response(response) => Ok(CreateAnswer::Complete(Box::new(response))),
                CreateOutcome::Stream(stream) => Ok(CreateAnswer::Native(stream)),
            }
        }
        DispatchRoute::Bridge { operation, context } => {
            let call = BridgeCall::new(prepared, request, deps.ids, deps.zone, deps.limits);
            let answer = bridge::call_sync(operation, context, &call).map_err(|error| {
                failure(
                    InteractionCreateError::Bridge(Box::new(error)),
                    prepared.failure.clone(),
                    deps.redactor,
                )
            })?;
            match answer {
                InteractionsAnswer::Complete(response) => Ok(CreateAnswer::Complete(response)),
                InteractionsAnswer::Stream(iterator) => Ok(CreateAnswer::Bridge(*iterator)),
            }
        }
    }
}
pub fn create<Lookup, Operation>(
    deps: InteractionCreateDeps<'_, '_>,
    lookup: &Lookup,
    operation: &Operation,
    context: Operation::Context,
    request: &InteractionCreateRequest<'_>,
) -> Result<SyncAnswer<Lookup, Operation>, SyncFailure<Lookup, Operation>>
where
    Lookup: InteractionConfigLookup,
    CreateProviderError<Lookup>: ProviderFailure,
    Operation: ResponsesOperation,
{
    let PreparedConfig { prepared, selected } =
        prepare::<Lookup, Operation::Error>(request, lookup, deps.resolution, deps.redactor)?;
    let route = match selected {
        Some((kind, config)) => DispatchRoute::Native { kind, config },
        None => DispatchRoute::Bridge { operation, context },
    };
    dispatch_sync(deps, route, request, &prepared)
}
enum AsyncOutcome<NativeStream, BridgeError> {
    Native(CreateOutcome<InteractionsApiResponse, NativeStream>),
    Bridge(InteractionsAnswer<InteractionsAsyncIterator<BridgeError>>),
}
async fn dispatch_async<Lookup, Operation, Release, FetchError>(
    mut deps: AsyncInteractionCreateDeps<'_, '_, Release, FetchError>,
    route: DispatchRoute<
        '_,
        Lookup::Config,
        Operation,
        <Operation as AsyncResponsesOperation>::Context,
    >,
    request: &InteractionCreateRequest<'_>,
    prepared: &Prepared,
) -> Result<AsyncAnswer<Lookup, Operation>, AsyncFailure<Lookup, Operation>>
where
    Lookup: InteractionConfigLookup,
    CreateProviderError<Lookup>: ProviderFailure,
    Operation: AsyncResponsesOperation,
    Release: ReservationRelease + Clone + 'static,
    FetchError: Display + Send + 'static,
{
    let outcome = match route {
        DispatchRoute::Native { kind, config } => {
            let native = NativeAsyncDeps {
                clients: &mut *deps.clients,
                http: &mut *deps.http,
                logging: deps.logging,
            };
            let result = native::call_async::<Lookup::Config, Operation::Error>(
                config.as_ref(),
                native,
                request,
                prepared,
                kind,
            )
            .await
            .map_err(|error| failure(error, prepared.failure.clone(), deps.redactor))?;
            AsyncOutcome::Native(result)
        }
        DispatchRoute::Bridge { operation, context } => {
            let call = BridgeCall::new(prepared, request, deps.ids, deps.zone, deps.limits);
            let result = bridge::call_async(operation, context, &call)
                .await
                .map_err(|error| {
                    failure(
                        InteractionCreateError::Bridge(Box::new(error)),
                        prepared.failure.clone(),
                        deps.redactor,
                    )
                })?;
            AsyncOutcome::Bridge(result)
        }
    };
    match outcome {
        AsyncOutcome::Native(CreateOutcome::Response(response)) => {
            let response = complete_response(&mut deps, prepared, Box::new(response));
            Ok(CreateAnswer::Complete(response))
        }
        AsyncOutcome::Native(CreateOutcome::Stream(stream)) => Ok(CreateAnswer::Native(stream)),
        AsyncOutcome::Bridge(InteractionsAnswer::Complete(response)) => {
            let response = complete_response(&mut deps, prepared, response);
            Ok(CreateAnswer::Complete(response))
        }
        AsyncOutcome::Bridge(InteractionsAnswer::Stream(iterator)) => {
            Ok(CreateAnswer::Bridge(*iterator))
        }
    }
}
pub async fn acreate<Lookup, Operation, Release, FetchError>(
    deps: AsyncInteractionCreateDeps<'_, '_, Release, FetchError>,
    lookup: &Lookup,
    operation: &Operation,
    context: Operation::Context,
    request: &InteractionCreateRequest<'_>,
) -> Result<AsyncAnswer<Lookup, Operation>, AsyncFailure<Lookup, Operation>>
where
    Lookup: InteractionConfigLookup,
    CreateProviderError<Lookup>: ProviderFailure,
    Operation: AsyncResponsesOperation,
    Release: ReservationRelease + Clone + 'static,
    FetchError: Display + Send + 'static,
{
    let PreparedConfig { prepared, selected } =
        prepare::<Lookup, Operation::Error>(request, lookup, deps.resolution, deps.redactor)?;
    let route = match selected {
        Some((kind, config)) => DispatchRoute::Native { kind, config },
        None => DispatchRoute::Bridge { operation, context },
    };
    dispatch_async(deps, route, request, &prepared).await
}
fn complete_response<Release, FetchError>(
    deps: &mut AsyncInteractionCreateDeps<'_, '_, Release, FetchError>,
    prepared: &Prepared,
    response: Box<InteractionsApiResponse>,
) -> Box<InteractionsApiResponse>
where
    Release: ReservationRelease + Clone + 'static,
    FetchError: Display + Send + 'static,
{
    let schedule = PollSchedule {
        logging: deps.logging,
        callbacks: deps.callbacks,
        release: deps.release.clone(),
        provider: &prepared.routed.provider,
        kwargs: &prepared.stripped_kwargs,
    };
    let _ = polling::schedule(&mut deps.polling, schedule, response.as_ref());
    response
}
