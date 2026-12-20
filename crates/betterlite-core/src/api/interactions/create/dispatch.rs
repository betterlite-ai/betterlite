use super::bridge::{self, BridgeCall};
use super::error::{InteractionCreateError, OperationFailure, failure};
use super::native::{self, NativeAsyncDeps, NativeSyncDeps, endpoint_params};
use super::params::litellm_metadata;
use super::prepare::{PrepareOptions, Prepared};
use super::request::{
    AsyncInteractionCreateDeps, CreateProviderError, InteractionConfigLookup,
    InteractionCreateDeps, InteractionCreateRequest, InteractionEndpoint,
};
use super::{AsyncFailure, CreateAnswer, SyncAnswer, SyncFailure};
use crate::api::agents::item::error::ProviderFailure;
use crate::api::api_boundaries::ApiLimits;
use crate::api::interactions::utils::selection::InteractionsProvider;
use crate::api::responses_handler::async_iterator::InteractionsAsyncIterator;
use crate::api::responses_handler::dispatch::InteractionsAnswer;
use crate::api::responses_handler::operation::{AsyncResponsesOperation, ResponsesOperation};
use betterlite_anthropic::stream_state::state::IdSource;
use betterlite_context::call_context::CallState;
use betterlite_http::interactions::create::CreateOutcome;
use betterlite_http::interactions::streaming::AsyncStreamingConfig;
use betterlite_interactions::types::response::InteractionsApiResponse;
use betterlite_logging::logging_interactions::reservation::ReservationRelease;
use jiff::tz::TimeZone;
use std::fmt::Display;
use std::marker::PhantomData;
use std::sync::Arc;

pub(super) struct DispatchOps<'request, 'data, 'prepared, Lookup, Operation, Release, FetchError> {
    pub(super) request: &'request InteractionCreateRequest<'data>,
    pub(super) prepared: &'prepared Prepared,
    pub(super) marker: PhantomData<fn() -> (Lookup, Operation, Release, FetchError)>,
}
impl<Lookup, Operation, Release, FetchError>
    DispatchOps<'_, '_, '_, Lookup, Operation, Release, FetchError>
{
    fn bridge_call<'call>(
        &'call self,
        endpoint: &'call InteractionEndpoint,
        ids: &'call dyn IdSource,
        zone: &'call TimeZone,
        limits: ApiLimits,
    ) -> BridgeCall<'call> {
        BridgeCall {
            model: self.prepared.routed.model.as_deref().unwrap_or_default(),
            input_json: self.prepared.input_json.as_ref(),
            optional_params: &self.prepared.optional_params,
            extras: endpoint_params(&self.prepared.extras, endpoint),
            api_key: endpoint.api_key.as_ref(),
            provider: &self.prepared.routed.provider,
            stream: self.request.stream,
            metadata: litellm_metadata(&self.prepared.extras),
            ids,
            zone,
            limits,
        }
    }
}
impl<Lookup, Operation> DispatchOps<'_, '_, '_, Lookup, Operation, (), ()>
where
    Lookup: InteractionConfigLookup,
    CreateProviderError<Lookup>: ProviderFailure,
    Operation: ResponsesOperation,
    Operation::Error: OperationFailure,
{
    pub(super) fn native(
        &self,
        deps: InteractionCreateDeps<'_, '_>,
        kind: InteractionsProvider,
        config: Arc<Lookup::Config>,
    ) -> Result<SyncAnswer<Lookup, Operation>, SyncFailure<Lookup, Operation>> {
        let redactor = deps.redactor;
        let native = NativeSyncDeps {
            clients: deps.clients,
            http: deps.http,
            logging: deps.logging,
            endpoint: deps.endpoint,
            now: deps.now,
        };
        let outcome = native::call_sync::<Lookup::Config, Operation::Error>(
            config.as_ref(),
            native,
            self.request,
            self.prepared,
            kind,
        )
        .map_err(|error| failure(error, self.prepared.failure.clone(), redactor))?;
        match outcome {
            CreateOutcome::Response(response) => Ok(CreateAnswer::Complete(Box::new(response))),
            CreateOutcome::Stream(stream) => Ok(CreateAnswer::Native(stream)),
        }
    }
    pub(super) fn bridge(
        &self,
        deps: InteractionCreateDeps<'_, '_>,
        operation: &Operation,
        context: <Operation as ResponsesOperation>::Context,
    ) -> Result<SyncAnswer<Lookup, Operation>, SyncFailure<Lookup, Operation>> {
        let redactor = deps.redactor;
        let call = self.bridge_call(deps.endpoint, deps.ids, deps.zone, deps.limits);
        match bridge::call_sync(operation, context, &call) {
            Ok(InteractionsAnswer::Complete(response)) => Ok(CreateAnswer::Complete(response)),
            Ok(InteractionsAnswer::Stream(iterator)) => Ok(CreateAnswer::Bridge(*iterator)),
            Err(error) => Err(failure(
                InteractionCreateError::Bridge(Box::new(error)),
                self.prepared.failure.clone(),
                redactor,
            )),
        }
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
impl<Lookup, Operation, Release, FetchError>
    DispatchOps<'_, '_, '_, Lookup, Operation, Release, FetchError>
where
    Lookup: InteractionConfigLookup,
    CreateProviderError<Lookup>: ProviderFailure,
    Operation: AsyncResponsesOperation,
    Operation::Error: OperationFailure,
    Release: ReservationRelease + Clone + 'static,
    FetchError: Display + Send + 'static,
{
    pub(super) async fn native_async(
        &self,
        deps: &mut AsyncInteractionCreateDeps<'_, '_, Release, FetchError>,
        kind: InteractionsProvider,
        config: &Lookup::Config,
    ) -> Result<
        CreateOutcome<
            InteractionsApiResponse,
            <Lookup::Config as AsyncStreamingConfig>::AsyncStream,
        >,
        AsyncFailure<Lookup, Operation>,
    > {
        let redactor = deps.redactor;
        let native = NativeAsyncDeps {
            clients: &mut *deps.clients,
            http: &mut *deps.http,
            logging: deps.logging,
            endpoint: deps.endpoint,
            now: deps.now,
        };
        native::call_async::<Lookup::Config, Operation::Error>(
            config,
            native,
            self.request,
            self.prepared,
            kind,
        )
        .await
        .map_err(|error| failure(error, self.prepared.failure.clone(), redactor))
    }
    pub(super) async fn bridge_async(
        &self,
        deps: &mut AsyncInteractionCreateDeps<'_, '_, Release, FetchError>,
        operation: &Operation,
        context: Operation::Context,
    ) -> Result<
        InteractionsAnswer<InteractionsAsyncIterator<Operation::Error>>,
        AsyncFailure<Lookup, Operation>,
    > {
        let redactor = deps.redactor;
        let call = self.bridge_call(deps.endpoint, deps.ids, deps.zone, deps.limits);
        match bridge::call_async(operation, context, &call).await {
            Ok(answer) => Ok(answer),
            Err(error) => Err(failure(
                InteractionCreateError::Bridge(Box::new(error)),
                self.prepared.failure.clone(),
                redactor,
            )),
        }
    }
}
