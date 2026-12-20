use super::bridge::{self, BridgeCall};
use super::error::{InteractionCreateError, OperationFailure, failure};
use super::native::{self, NativeAsyncDeps, NativeSyncDeps};
use super::prepare::{PrepareOptions, Prepared};
use super::request::{
    AsyncInteractionCreateDeps, CreateProviderError, InteractionConfigLookup,
    InteractionCreateDeps, InteractionCreateRequest,
};
use super::{AsyncFailure, AsyncOutcome, CreateAnswer, DispatchRoute, SyncAnswer, SyncFailure};
use crate::api::agents::item::error::ProviderFailure;
use crate::api::interactions::utils::selection::InteractionsProvider;
use crate::api::responses_handler::dispatch::InteractionsAnswer;
use crate::api::responses_handler::operation::{AsyncResponsesOperation, ResponsesOperation};
use betterlite_context::call_context::CallState;
use betterlite_http::interactions::create::CreateOutcome;
use betterlite_http::interactions::streaming::AsyncStreamingConfig;
use betterlite_logging::logging_interactions::reservation::ReservationRelease;
use std::fmt::Display;
use std::sync::Arc;

pub(super) fn dispatch_sync<Lookup, Operation>(
    deps: InteractionCreateDeps<'_, '_>,
    route: DispatchRoute<'_, Lookup::Config, Operation, <Operation as ResponsesOperation>::Context>,
    request: &InteractionCreateRequest<'_>,
    prepared: &Prepared,
) -> Result<SyncAnswer<Lookup, Operation>, SyncFailure<Lookup, Operation>>
where
    Lookup: InteractionConfigLookup,
    CreateProviderError<Lookup>: ProviderFailure,
    Operation: ResponsesOperation,
    Operation::Error: OperationFailure,
{
    match route {
        DispatchRoute::Native { kind, config } => {
            dispatch_sync_native::<Lookup, Operation>(deps, kind, config, request, prepared)
        }
        DispatchRoute::Bridge { operation, context } => {
            dispatch_sync_bridge(deps, operation, context, request, prepared)
        }
    }
}

fn dispatch_sync_native<Lookup, Operation>(
    deps: InteractionCreateDeps<'_, '_>,
    kind: InteractionsProvider,
    config: Arc<Lookup::Config>,
    request: &InteractionCreateRequest<'_>,
    prepared: &Prepared,
) -> Result<SyncAnswer<Lookup, Operation>, SyncFailure<Lookup, Operation>>
where
    Lookup: InteractionConfigLookup,
    CreateProviderError<Lookup>: ProviderFailure,
    Operation: ResponsesOperation,
    Operation::Error: OperationFailure,
{
    let redactor = deps.redactor;
    let native = NativeSyncDeps {
        clients: deps.clients,
        http: deps.http,
        logging: deps.logging,
        endpoint: deps.endpoint,
    };
    let outcome = native::call_sync::<Lookup::Config, Operation::Error>(
        config.as_ref(),
        native,
        request,
        prepared,
        kind,
    )
    .map_err(|error| failure(error, prepared.failure.clone(), redactor))?;
    match outcome {
        CreateOutcome::Response(response) => Ok(CreateAnswer::Complete(Box::new(response))),
        CreateOutcome::Stream(stream) => Ok(CreateAnswer::Native(stream)),
    }
}

fn dispatch_sync_bridge<Lookup, Operation>(
    deps: InteractionCreateDeps<'_, '_>,
    operation: &Operation,
    context: <Operation as ResponsesOperation>::Context,
    request: &InteractionCreateRequest<'_>,
    prepared: &Prepared,
) -> Result<SyncAnswer<Lookup, Operation>, SyncFailure<Lookup, Operation>>
where
    Lookup: InteractionConfigLookup,
    CreateProviderError<Lookup>: ProviderFailure,
    Operation: ResponsesOperation,
    Operation::Error: OperationFailure,
{
    let redactor = deps.redactor;
    let call = BridgeCall::new(prepared, request, deps.ids, deps.zone, deps.limits);
    let answer = bridge::call_sync(operation, context, &call).map_err(|error| {
        failure(
            InteractionCreateError::Bridge(Box::new(error)),
            prepared.failure.clone(),
            redactor,
        )
    })?;
    match answer {
        InteractionsAnswer::Complete(response) => Ok(CreateAnswer::Complete(response)),
        InteractionsAnswer::Stream(iterator) => Ok(CreateAnswer::Bridge(*iterator)),
    }
}

pub(super) const fn async_prepare_options<'deps, 'resolution, Release, FetchError>(
    deps: &AsyncInteractionCreateDeps<'deps, 'resolution, Release, FetchError>,
    call_state: Option<CallState>,
    pre_resolve: bool,
) -> PrepareOptions<'deps, 'resolution> {
    PrepareOptions {
        resolution: deps.resolution,
        redactor: deps.redactor,
        endpoint: deps.endpoint,
        limits: deps.limits,
        call_state,
        pre_resolve,
    }
}

pub(super) async fn dispatch_native_async<Lookup, Operation, Release, FetchError>(
    deps: &mut AsyncInteractionCreateDeps<'_, '_, Release, FetchError>,
    kind: InteractionsProvider,
    config: &Lookup::Config,
    request: &InteractionCreateRequest<'_>,
    prepared: &Prepared,
) -> Result<
    AsyncOutcome<<Lookup::Config as AsyncStreamingConfig>::AsyncStream, Operation::Error>,
    AsyncFailure<Lookup, Operation>,
>
where
    Lookup: InteractionConfigLookup,
    CreateProviderError<Lookup>: ProviderFailure,
    Operation: AsyncResponsesOperation,
    Operation::Error: OperationFailure,
    Release: ReservationRelease + Clone + 'static,
    FetchError: Display + Send + 'static,
{
    let redactor = deps.redactor;
    let native = NativeAsyncDeps {
        clients: &mut *deps.clients,
        http: &mut *deps.http,
        logging: deps.logging,
        endpoint: deps.endpoint,
    };
    let outcome = native::call_async::<Lookup::Config, Operation::Error>(
        config, native, request, prepared, kind,
    )
    .await
    .map_err(|error| failure(error, prepared.failure.clone(), redactor))?;
    Ok(AsyncOutcome::Native(outcome))
}

pub(super) async fn dispatch_bridge_async<Lookup, Operation, Release, FetchError>(
    deps: &mut AsyncInteractionCreateDeps<'_, '_, Release, FetchError>,
    operation: &Operation,
    context: Operation::Context,
    request: &InteractionCreateRequest<'_>,
    prepared: &Prepared,
) -> Result<
    AsyncOutcome<<Lookup::Config as AsyncStreamingConfig>::AsyncStream, Operation::Error>,
    AsyncFailure<Lookup, Operation>,
>
where
    Lookup: InteractionConfigLookup,
    CreateProviderError<Lookup>: ProviderFailure,
    Operation: AsyncResponsesOperation,
    Operation::Error: OperationFailure,
    Release: ReservationRelease + Clone + 'static,
    FetchError: Display + Send + 'static,
{
    let redactor = deps.redactor;
    let call = BridgeCall::new(prepared, request, deps.ids, deps.zone, deps.limits);
    let result = bridge::call_async(operation, context, &call)
        .await
        .map_err(|error| {
            failure(
                InteractionCreateError::Bridge(Box::new(error)),
                prepared.failure.clone(),
                redactor,
            )
        })?;
    Ok(AsyncOutcome::Bridge(result))
}
