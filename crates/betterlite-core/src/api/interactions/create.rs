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
use self::dispatch::{DispatchOps, async_prepare_options};
use self::error::InteractionCreateFailure;
use self::error::operation::OperationFailure;
use self::polling::PollSchedule;
use self::prepare::{PrepareOptions, Prepared, PreparedConfig, prepare};
use self::request::{
    AsyncInteractionCreateDeps, CreateProviderError, InteractionCallContext,
    InteractionConfigLookup, InteractionCreateDeps, InteractionCreateRequest,
};
use crate::api::agents::item::error::ProviderFailure;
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
use std::marker::PhantomData;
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
pub type SyncFailure<Lookup, Operation> = Box<
    InteractionCreateFailure<CreateProviderError<Lookup>, <Operation as ResponsesOperation>::Error>,
>;
pub type AsyncFailure<Lookup, Operation> = Box<
    InteractionCreateFailure<
        CreateProviderError<Lookup>,
        <Operation as AsyncResponsesOperation>::Error,
    >,
>;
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
    let ops: DispatchOps<'_, '_, '_, Lookup, Operation, (), ()> = DispatchOps {
        request,
        prepared: &prepared,
        marker: PhantomData,
    };
    match selected {
        Some((kind, config)) => ops.native(deps, kind, config.as_ref()),
        None => ops.bridge(&deps, operation, context),
    }
}
enum AsyncOutcome<NativeStream, BridgeError>
where
    BridgeError: StdError + Send + Sync + 'static,
{
    Native(Box<CreateOutcome<InteractionsApiResponse, NativeStream>>),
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
        AsyncOutcome::Native(native) => match *native {
            CreateOutcome::Response(response) => {
                CreateAnswer::Complete(complete_response(deps, prepared, Box::new(response)))
            }
            CreateOutcome::Stream(stream) => CreateAnswer::Native(stream),
        },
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
    let options = async_prepare_options(&deps, context.call_state(), true);
    let PreparedConfig { prepared, selected } =
        prepare::<Lookup, Operation::Error>(request, lookup, options)?;
    let ops: DispatchOps<'_, '_, '_, Lookup, Operation, Release, FetchError> = DispatchOps {
        request,
        prepared: &prepared,
        marker: PhantomData,
    };
    let outcome = match selected {
        Some((kind, config)) => AsyncOutcome::Native(Box::new(
            ops.native_async(&mut deps, kind, config.as_ref()).await?,
        )),
        None => AsyncOutcome::Bridge(ops.bridge_async(&deps, operation, context).await?),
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
