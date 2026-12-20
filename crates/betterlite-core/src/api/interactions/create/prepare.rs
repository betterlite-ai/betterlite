use super::error::{
    FailureContext, InteractionCreateError, InteractionCreateFailure, OperationFailure, failure,
};
use super::limits::{RequestCheckError, check_limits};
use super::params::{
    ASYNC_FLAG, EncodedRequest, completion_kwargs, encode_request, filter_extras, overlay_kwargs,
};
use super::request::{
    CreateProviderError, InteractionConfigLookup, InteractionCreateRequest, InteractionEndpoint,
};
use super::route::{Routed, pre_resolve_provider, requested_provider, route};
use super::validate::{KwargsFault, duplicate_field, validate_kwargs};
use crate::api::agents::item::error::ProviderFailure;
use crate::api::api_boundaries::ApiLimits;
use crate::api::image_edit_call::forms::control_params;
use crate::api::interactions::utils::optional_params::requested_optional_params;
use crate::api::interactions::utils::selection::{
    InteractionsProvider, select_interactions_provider,
};
use betterlite_context::call_context::CallState;
use betterlite_http::interactions::base::Params;
use betterlite_interactions::types::interaction::InteractionInput;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::{ResolutionContext, ResolutionError};
use betterlite_redact::secret::Redactor;
use indexmap::IndexMap;
use std::marker::PhantomData;
use std::sync::Arc;
type PrepareFailure<Lookup, Call> = InteractionCreateFailure<CreateProviderError<Lookup>, Call>;
pub(crate) struct Prepared {
    pub(crate) extras: Params,
    pub(crate) input_json: Option<JsonValue>,
    pub(crate) native_input: Option<InteractionInput>,
    pub(crate) routed: Routed,
    pub(crate) optional_params: Params,
    pub(crate) failure: FailureContext,
    pub(crate) call_state: Option<CallState>,
}
pub(crate) struct PreparedConfig<Config> {
    pub(crate) prepared: Prepared,
    pub(crate) selected: Option<(InteractionsProvider, Arc<Config>)>,
}
pub(crate) struct PrepareOptions<'options, 'resolution> {
    pub(crate) resolution: &'options ResolutionContext<'resolution>,
    pub(crate) redactor: &'options Redactor,
    pub(crate) endpoint: &'options InteractionEndpoint,
    pub(crate) limits: ApiLimits,
    pub(crate) call_state: Option<CallState>,
    pub(crate) pre_resolve: bool,
}
struct Preparer<'request, 'data, 'options, 'resolution, Lookup, Call>(
    &'request InteractionCreateRequest<'data>,
    PrepareOptions<'options, 'resolution>,
    PhantomData<fn() -> (Lookup, Call)>,
);
impl<'request, 'data, 'options, 'resolution, Lookup, Call>
    Preparer<'request, 'data, 'options, 'resolution, Lookup, Call>
where
    Lookup: InteractionConfigLookup,
    CreateProviderError<Lookup>: ProviderFailure,
    Call: OperationFailure,
{
    fn checked_limits(&self) -> Result<(), PrepareFailure<Lookup, Call>> {
        check_limits(self.0, self.1.limits).map_err(|source| {
            let error = match source {
                RequestCheckError::Limit(cause) => InteractionCreateError::Limit(cause),
                RequestCheckError::Encode(cause) => InteractionCreateError::Input(cause),
            };
            failure(error, early_context(self.0), self.1.redactor)
        })
    }
    fn encoded_request(
        &self,
        converted: &Params,
        extras: &Params,
    ) -> Result<EncodedRequest, PrepareFailure<Lookup, Call>> {
        encode_request(self.0).map_err(|source| {
            let context = stage_context(
                self.0,
                &EncodedRequest::default(),
                converted,
                extras.clone(),
            );
            failure(
                InteractionCreateError::Input(source),
                context,
                self.1.redactor,
            )
        })
    }
    fn validate_request(
        &self,
        stripped_kwargs: &IndexMap<String, Json>,
        context: &FailureContext,
    ) -> Result<(), PrepareFailure<Lookup, Call>> {
        if let Some(field) = duplicate_field(self.0, stripped_kwargs) {
            return Err(failure(
                InteractionCreateError::DuplicateArgument { field },
                context.clone(),
                self.1.redactor,
            ));
        }
        validate_kwargs(stripped_kwargs).map_err(|fault| {
            let error = match fault {
                KwargsFault::Affinity(cause) => InteractionCreateError::Affinity(cause),
                KwargsFault::Client(cause) => InteractionCreateError::Client(Box::new(cause)),
            };
            failure(error, context.clone(), self.1.redactor)
        })
    }
    fn stage_route(
        &self,
        stripped_kwargs: &IndexMap<String, Json>,
        context: &mut FailureContext,
    ) -> Result<Routed, PrepareFailure<Lookup, Call>> {
        let requested = self.requested_or_fail(context, stripped_kwargs)?;
        let provider = if self.1.pre_resolve {
            pre_resolve_provider(
                self.0,
                requested.as_deref(),
                self.1.endpoint,
                self.1.resolution,
            )
            .map_err(|source| self.route_failure(context, requested.as_deref(), source))?
        } else {
            requested
        };
        let routed = route(
            self.0,
            provider.as_deref(),
            self.1.endpoint,
            self.1.resolution,
        )
        .map_err(|source| self.route_failure(context, provider.as_deref(), source))?;
        context.model.clone_from(&routed.model);
        routed.provider.clone_into(&mut context.provider);
        Ok(routed)
    }
    fn requested_or_fail(
        &self,
        stage: &FailureContext,
        kwargs: &IndexMap<String, Json>,
    ) -> Result<Option<String>, PrepareFailure<Lookup, Call>> {
        let requested = requested_provider(self.0.custom_llm_provider, kwargs);
        requested.map_err(|error| {
            failure(
                InteractionCreateError::Client(Box::new(error)),
                stage.clone(),
                self.1.redactor,
            )
        })
    }
    fn route_failure(
        &self,
        context: &FailureContext,
        provider: Option<&str>,
        source: ResolutionError,
    ) -> PrepareFailure<Lookup, Call> {
        let mut stage = context.clone();
        stage.provider = provider.unwrap_or_default().to_owned();
        failure(
            InteractionCreateError::Resolution(source),
            stage,
            self.1.redactor,
        )
    }
    fn extract_optional(
        &self,
        context: &FailureContext,
    ) -> Result<Params, PrepareFailure<Lookup, Call>> {
        match requested_optional_params(&context.completion_kwargs) {
            Ok(optional) => Ok(optional),
            Err(source) => Err(failure(
                InteractionCreateError::OptionalParams(source),
                context.clone(),
                self.1.redactor,
            )),
        }
    }
}
pub(crate) fn prepare<Lookup, Call>(
    request: &InteractionCreateRequest<'_>,
    lookup: &Lookup,
    options: PrepareOptions<'_, '_>,
) -> Result<PreparedConfig<Lookup::Config>, PrepareFailure<Lookup, Call>>
where
    Lookup: InteractionConfigLookup,
    CreateProviderError<Lookup>: ProviderFailure,
    Call: OperationFailure,
{
    let stage = Preparer(request, options, PhantomData);
    stage.checked_limits()?;
    let mut stripped_kwargs = request.kwargs.clone();
    let _flag = stripped_kwargs.shift_remove(ASYNC_FLAG);
    let converted = control_params(&stripped_kwargs);
    let extras = filter_extras(&converted);
    let encoded = stage.encoded_request(&converted, &extras)?;
    let mut context = stage_context(request, &encoded, &converted, extras.clone());
    stage.validate_request(&stripped_kwargs, &context)?;
    let routed = stage.stage_route(&stripped_kwargs, &mut context)?;
    let selected = selected_config::<Lookup>(lookup, &routed, stage.1.call_state);
    overlay_kwargs(&mut context.completion_kwargs, &converted);
    let optional_params = stage.extract_optional(&context)?;
    let native_input = request.input.map(|input| input.native_input());
    Ok(PreparedConfig {
        prepared: Prepared {
            extras,
            input_json: encoded.input,
            native_input,
            routed,
            optional_params,
            failure: context,
            call_state: stage.1.call_state,
        },
        selected,
    })
}
fn early_context(request: &InteractionCreateRequest<'_>) -> FailureContext {
    FailureContext {
        model: request.model.map(str::to_owned),
        provider: request.custom_llm_provider.unwrap_or_default().to_owned(),
        completion_kwargs: Params::new(),
        extra_kwargs: Params::new(),
    }
}
fn stage_context(
    request: &InteractionCreateRequest<'_>,
    encoded: &EncodedRequest,
    converted: &Params,
    extras: Params,
) -> FailureContext {
    FailureContext {
        model: request.model.map(str::to_owned),
        provider: request.custom_llm_provider.unwrap_or_default().to_owned(),
        completion_kwargs: completion_kwargs(request, encoded, converted),
        extra_kwargs: extras,
    }
}
fn selected_config<Lookup>(
    lookup: &Lookup,
    routed: &Routed,
    call_state: Option<CallState>,
) -> Option<(InteractionsProvider, Arc<Lookup::Config>)>
where
    Lookup: InteractionConfigLookup,
{
    select_interactions_provider(Some(routed.provider.as_str())).and_then(|kind| {
        lookup
            .config_for_call(kind, routed.model.as_deref(), call_state)
            .map(|config| (kind, config))
    })
}
