mod bridge;
mod dispatch;
pub mod error;
mod limits;
mod native;
mod params;
mod polling;
mod prepare;
pub mod request;
mod route;
mod tests;
mod validate;
use self::dispatch::{
    async_prepare_options, dispatch_bridge_async, dispatch_native_async, dispatch_sync,
};
use self::error::{InteractionCreateFailure, OperationFailure};
use self::polling::PollSchedule;
use self::prepare::{PrepareOptions, Prepared, PreparedConfig, prepare};
use self::request::{
    AsyncInteractionCreateDeps, CreateProviderError, InteractionCallContext,
    InteractionConfigLookup, InteractionCreateDeps, InteractionCreateRequest,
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
use std::error::Error as StdError;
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
    Operation::Context: InteractionCallContext,
    Operation::Error: OperationFailure,
{
    let call_state = context.call_state();
    let options = PrepareOptions {
        resolution: deps.resolution,
        redactor: deps.redactor,
        endpoint: deps.endpoint,
        limits: deps.limits,
        call_state,
        pre_resolve: false,
    };
    let PreparedConfig { prepared, selected } =
        prepare::<Lookup, Operation::Error>(request, lookup, options)?;
    let route = match selected {
        Some((kind, config)) => DispatchRoute::Native { kind, config },
        None => DispatchRoute::Bridge { operation, context },
    };
    dispatch_sync(deps, route, request, &prepared)
}
enum AsyncOutcome<NativeStream, BridgeError>
where
    BridgeError: StdError + Send + Sync + 'static,
{
    Native(CreateOutcome<InteractionsApiResponse, NativeStream>),
    Bridge(InteractionsAnswer<InteractionsAsyncIterator<BridgeError>>),
}
fn finish_async<NativeStream, CallError, Release, FetchError>(
    deps: &mut AsyncInteractionCreateDeps<'_, '_, Release, FetchError>,
    prepared: &Prepared,
    outcome: AsyncOutcome<NativeStream, CallError>,
) -> CreateAnswer<NativeStream, InteractionsAsyncIterator<CallError>>
where
    CallError: StdError + Send + Sync + 'static,
    Release: ReservationRelease + Clone + 'static,
    FetchError: Display + Send + 'static,
{
    match outcome {
        AsyncOutcome::Native(CreateOutcome::Response(response)) => {
            CreateAnswer::Complete(complete_response(deps, prepared, Box::new(response)))
        }
        AsyncOutcome::Native(CreateOutcome::Stream(stream)) => CreateAnswer::Native(stream),
        AsyncOutcome::Bridge(InteractionsAnswer::Complete(response)) => {
            CreateAnswer::Complete(complete_response(deps, prepared, response))
        }
        AsyncOutcome::Bridge(InteractionsAnswer::Stream(iterator)) => {
            CreateAnswer::Bridge(*iterator)
        }
    }
}
pub async fn acreate<Lookup, Operation, Release, FetchError>(
    mut deps: AsyncInteractionCreateDeps<'_, '_, Release, FetchError>,
    lookup: &Lookup,
    operation: &Operation,
    context: Operation::Context,
    request: &InteractionCreateRequest<'_>,
) -> Result<AsyncAnswer<Lookup, Operation>, AsyncFailure<Lookup, Operation>>
where
    Lookup: InteractionConfigLookup,
    CreateProviderError<Lookup>: ProviderFailure,
    Operation: AsyncResponsesOperation,
    Operation::Context: InteractionCallContext,
    Operation::Error: OperationFailure,
    Release: ReservationRelease + Clone + 'static,
    FetchError: Display + Send + 'static,
{
    let call_state = context.call_state();
    let options = async_prepare_options(&deps, call_state, true);
    let PreparedConfig { prepared, selected } =
        prepare::<Lookup, Operation::Error>(request, lookup, options)?;
    let outcome = match selected {
        Some((kind, config)) => AsyncOutcome::Native(
            dispatch_native_async::<Lookup, Operation, Release, FetchError>(
                &mut deps,
                kind,
                config.as_ref(),
                request,
                &prepared,
            )
            .await?,
        ),
        None => AsyncOutcome::Bridge(
            dispatch_bridge_async::<Lookup, Operation, Release, FetchError>(
                &mut deps, operation, context, request, &prepared,
            )
            .await?,
        ),
    };
    Ok(finish_async(&mut deps, &prepared, outcome))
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
        endpoint: deps.endpoint,
    };
    let _scheduled = polling::schedule(&mut deps.polling, schedule, response.as_ref());
    response
}
