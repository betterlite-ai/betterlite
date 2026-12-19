mod bridge;
pub mod error;
mod native;
mod params;
mod polling;
mod prepare;
pub mod request;
mod route;
#[cfg(test)]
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
#[derive(Clone, Copy)]
struct CallParts<'call> {
    prepared: &'call Prepared,
    redactor: &'call Redactor,
}
fn native_sync<Lookup, Operation>(
    config: &Lookup::Config,
    kind: InteractionsProvider,
    deps: NativeSyncDeps<'_>,
    request: &InteractionCreateRequest<'_>,
    parts: CallParts<'_>,
) -> Result<SyncAnswer<Lookup, Operation>, SyncFailure<Lookup, Operation>>
where
    Lookup: InteractionConfigLookup,
    CreateProviderError<Lookup>: ProviderFailure,
    Operation: ResponsesOperation,
{
    let outcome = native::call_sync::<Lookup::Config, Operation::Error>(
        config,
        deps,
        request,
        parts.prepared,
        kind,
    )
    .map_err(|error| failure(error, parts.prepared.failure.clone(), parts.redactor))?;
    match outcome {
        CreateOutcome::Response(response) => Ok(CreateAnswer::Complete(Box::new(response))),
        CreateOutcome::Stream(stream) => Ok(CreateAnswer::Native(stream)),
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
    match selected {
        Some((kind, config)) => {
            let native = NativeSyncDeps {
                clients: deps.clients,
                http: deps.http,
                logging: deps.logging,
            };
            let parts = CallParts {
                prepared: &prepared,
                redactor: deps.redactor,
            };
            native_sync::<Lookup, Operation>(config.as_ref(), kind, native, request, parts)
        }
        None => sync_bridge::<Lookup, Operation>(deps, operation, context, request, &prepared),
    }
}
fn sync_bridge<Lookup, Operation>(
    deps: InteractionCreateDeps<'_, '_>,
    operation: &Operation,
    context: Operation::Context,
    request: &InteractionCreateRequest<'_>,
    prepared: &Prepared,
) -> Result<SyncAnswer<Lookup, Operation>, SyncFailure<Lookup, Operation>>
where
    Lookup: InteractionConfigLookup,
    CreateProviderError<Lookup>: ProviderFailure,
    Operation: ResponsesOperation,
{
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
async fn native_async<Lookup, Operation, Release, FetchError>(
    mut deps: AsyncInteractionCreateDeps<'_, '_, Release, FetchError>,
    config: &Lookup::Config,
    kind: InteractionsProvider,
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
    let outcome = native::call_async::<Lookup::Config, Operation::Error>(
        config,
        NativeAsyncDeps {
            clients: &mut *deps.clients,
            http: &mut *deps.http,
            logging: deps.logging,
        },
        request,
        prepared,
        kind,
    )
    .await
    .map_err(|error| failure(error, prepared.failure.clone(), deps.redactor))?;
    match outcome {
        CreateOutcome::Response(response) => Ok(CreateAnswer::Complete(complete_response(
            &mut deps,
            prepared,
            Box::new(response),
        ))),
        CreateOutcome::Stream(stream) => Ok(CreateAnswer::Native(stream)),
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
    match selected {
        Some((kind, config)) => {
            native_async::<Lookup, Operation, Release, FetchError>(
                deps,
                config.as_ref(),
                kind,
                request,
                &prepared,
            )
            .await
        }
        None => {
            async_bridge::<Lookup, Operation, Release, FetchError>(
                deps, operation, context, request, &prepared,
            )
            .await
        }
    }
}
async fn async_bridge<Lookup, Operation, Release, FetchError>(
    mut deps: AsyncInteractionCreateDeps<'_, '_, Release, FetchError>,
    operation: &Operation,
    context: Operation::Context,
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
    let call = BridgeCall::new(prepared, request, deps.ids, deps.zone, deps.limits);
    let answer = bridge::call_async(operation, context, &call)
        .await
        .map_err(|error| {
            failure(
                InteractionCreateError::Bridge(Box::new(error)),
                prepared.failure.clone(),
                deps.redactor,
            )
        })?;
    match answer {
        InteractionsAnswer::Complete(response) => Ok(CreateAnswer::Complete(complete_response(
            &mut deps, prepared, response,
        ))),
        InteractionsAnswer::Stream(iterator) => Ok(CreateAnswer::Bridge(*iterator)),
    }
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
