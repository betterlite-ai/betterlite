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
    checked_limits::<Lookup, Call>(request, &options)?;
    let mut stripped_kwargs = request.kwargs.clone();
    let _flag = stripped_kwargs.shift_remove(ASYNC_FLAG);
    let converted = control_params(&stripped_kwargs);
    let extras = filter_extras(&converted);
    let encoded = encoded_request::<Lookup, Call>(request, &converted, &extras, options.redactor)?;
    let mut context = stage_context(request, &encoded, &converted, extras.clone());
    validate_request::<Lookup, Call>(request, &stripped_kwargs, &context, options.redactor)?;
    let routed = stage_route::<Lookup, Call>(request, &stripped_kwargs, &options, &mut context)?;
    let selected = selected_config::<Lookup>(lookup, &routed, options.call_state);
    overlay_kwargs(&mut context.completion_kwargs, &converted);
    let optional_params = extract_optional::<Lookup, Call>(&context, options.redactor)?;
    let native_input = request.input.map(|input| input.native_input());
    Ok(PreparedConfig {
        prepared: Prepared {
            extras,
            input_json: encoded.input,
            native_input,
            routed,
            optional_params,
            failure: context,
            call_state: options.call_state,
        },
        selected,
    })
}
fn checked_limits<Lookup, Call>(
    request: &InteractionCreateRequest<'_>,
    options: &PrepareOptions<'_, '_>,
) -> Result<(), PrepareFailure<Lookup, Call>>
where
    Lookup: InteractionConfigLookup,
    CreateProviderError<Lookup>: ProviderFailure,
    Call: OperationFailure,
{
    check_limits(request, options.limits).map_err(|source| {
        let error = match source {
            RequestCheckError::Limit(cause) => InteractionCreateError::Limit(cause),
            RequestCheckError::Encode(cause) => InteractionCreateError::Input(cause),
        };
        failure(error, early_context(request), options.redactor)
    })
}
fn encoded_request<Lookup, Call>(
    request: &InteractionCreateRequest<'_>,
    converted: &Params,
    extras: &Params,
    redactor: &Redactor,
) -> Result<EncodedRequest, PrepareFailure<Lookup, Call>>
where
    Lookup: InteractionConfigLookup,
    CreateProviderError<Lookup>: ProviderFailure,
    Call: OperationFailure,
{
    encode_request(request).map_err(|source| {
        let context = stage_context(
            request,
            &EncodedRequest::default(),
            converted,
            extras.clone(),
        );
        failure(InteractionCreateError::Input(source), context, redactor)
    })
}
fn validate_request<Lookup, Call>(
    request: &InteractionCreateRequest<'_>,
    stripped_kwargs: &IndexMap<String, Json>,
    context: &FailureContext,
    redactor: &Redactor,
) -> Result<(), PrepareFailure<Lookup, Call>>
where
    Lookup: InteractionConfigLookup,
    CreateProviderError<Lookup>: ProviderFailure,
    Call: OperationFailure,
{
    if let Some(field) = duplicate_field(request, stripped_kwargs) {
        return Err(failure(
            InteractionCreateError::DuplicateArgument { field },
            context.clone(),
            redactor,
        ));
    }
    validate_kwargs(stripped_kwargs).map_err(|fault| {
        let error = match fault {
            KwargsFault::Affinity(cause) => InteractionCreateError::Affinity(cause),
            KwargsFault::Client(cause) => InteractionCreateError::Client(Box::new(cause)),
        };
        failure(error, context.clone(), redactor)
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
fn stage_route<Lookup, Call>(
    request: &InteractionCreateRequest<'_>,
    stripped_kwargs: &IndexMap<String, Json>,
    options: &PrepareOptions<'_, '_>,
    context: &mut FailureContext,
) -> Result<Routed, PrepareFailure<Lookup, Call>>
where
    Lookup: InteractionConfigLookup,
    CreateProviderError<Lookup>: ProviderFailure,
    Call: OperationFailure,
{
    let requested =
        requested_or_fail::<Lookup, Call>(request, stripped_kwargs, context, options.redactor)?;
    let provider = if options.pre_resolve {
        pre_resolve_provider(
            request,
            requested.as_deref(),
            options.endpoint,
            options.resolution,
        )
        .map_err(|source| {
            route_failure::<Lookup, Call>(context, requested.as_deref(), source, options.redactor)
        })?
    } else {
        requested
    };
    let routed = route(
        request,
        provider.as_deref(),
        options.endpoint,
        options.resolution,
    )
    .map_err(|source| {
        route_failure::<Lookup, Call>(context, provider.as_deref(), source, options.redactor)
    })?;
    context.model.clone_from(&routed.model);
    routed.provider.clone_into(&mut context.provider);
    Ok(routed)
}
fn requested_or_fail<Lookup, Call>(
    request: &InteractionCreateRequest<'_>,
    stripped_kwargs: &IndexMap<String, Json>,
    context: &FailureContext,
    redactor: &Redactor,
) -> Result<Option<String>, PrepareFailure<Lookup, Call>>
where
    Lookup: InteractionConfigLookup,
    CreateProviderError<Lookup>: ProviderFailure,
    Call: OperationFailure,
{
    requested_provider(request.custom_llm_provider, stripped_kwargs).map_err(|error| {
        failure(
            InteractionCreateError::Client(Box::new(error)),
            context.clone(),
            redactor,
        )
    })
}
fn route_failure<Lookup, Call>(
    context: &FailureContext,
    provider: Option<&str>,
    source: ResolutionError,
    redactor: &Redactor,
) -> PrepareFailure<Lookup, Call>
where
    Lookup: InteractionConfigLookup,
    CreateProviderError<Lookup>: ProviderFailure,
    Call: OperationFailure,
{
    let mut stage = context.clone();
    stage.provider = provider.unwrap_or_default().to_owned();
    failure(InteractionCreateError::Resolution(source), stage, redactor)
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
fn extract_optional<Lookup, Call>(
    context: &FailureContext,
    redactor: &Redactor,
) -> Result<Params, PrepareFailure<Lookup, Call>>
where
    Lookup: InteractionConfigLookup,
    CreateProviderError<Lookup>: ProviderFailure,
    Call: OperationFailure,
{
    let extracted = requested_optional_params(&context.completion_kwargs);
    extracted.map_err(|source| {
        failure(
            InteractionCreateError::OptionalParams(source),
            context.clone(),
            redactor,
        )
    })
}
