use super::error::{FailureContext, InteractionCreateError, InteractionCreateFailure, failure};
use super::params::{ASYNC_FLAG, completion_kwargs, input_json, kwargs_pairs, overlay_kwargs};
use super::request::{CreateProviderError, InteractionConfigLookup, InteractionCreateRequest};
use super::route::{RouteError, Routed, requested_provider, route};
use crate::api::agents::item::error::ProviderFailure;
use crate::api::interactions::utils::optional_params::requested_optional_params;
use crate::api::interactions::utils::selection::{
    InteractionsProvider, select_interactions_provider,
};
use betterlite_http::interactions::base::Params;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::ResolutionContext;
use betterlite_redact::secret::Redactor;
use indexmap::IndexMap;
use std::error::Error as StdError;
use std::sync::Arc;
type PrepareFailure<Lookup, Call> = InteractionCreateFailure<CreateProviderError<Lookup>, Call>;
pub(crate) struct Prepared {
    pub(crate) stripped_kwargs: IndexMap<String, Json>,
    pub(crate) input_json: Option<JsonValue>,
    pub(crate) routed: Routed,
    pub(crate) optional_params: Params,
    pub(crate) failure: FailureContext,
}
pub(crate) struct PreparedConfig<Config> {
    pub(crate) prepared: Prepared,
    pub(crate) selected: Option<(InteractionsProvider, Arc<Config>)>,
}
pub(crate) fn prepare<Lookup, Call>(
    request: &InteractionCreateRequest<'_>,
    lookup: &Lookup,
    resolution: &ResolutionContext<'_>,
    redactor: &Redactor,
) -> Result<PreparedConfig<Lookup::Config>, PrepareFailure<Lookup, Call>>
where
    Lookup: InteractionConfigLookup,
    CreateProviderError<Lookup>: ProviderFailure,
    Call: StdError + Send + Sync + 'static,
{
    let mut stripped_kwargs = request.kwargs.clone();
    let _flag = stripped_kwargs.shift_remove(ASYNC_FLAG);
    let extra_kwargs: Params = kwargs_pairs(&stripped_kwargs).collect();
    let input = input_json(request.input);
    let mut context = stage_context(
        request,
        &stripped_kwargs,
        input.as_ref().ok().and_then(Option::as_ref),
        extra_kwargs,
    );
    let converted = input.map_err(|source| {
        failure(
            InteractionCreateError::Input(source),
            context.clone(),
            redactor,
        )
    })?;
    let routed = stage_route::<Lookup, Call>(
        request,
        &stripped_kwargs,
        resolution,
        &mut context,
        redactor,
    )?;
    let selected = selected_config(lookup, &routed);
    overlay_kwargs(&mut context.completion_kwargs, &stripped_kwargs);
    let optional_params = extract_optional::<Lookup, Call>(&context, redactor)?;
    Ok(PreparedConfig {
        prepared: Prepared {
            stripped_kwargs,
            input_json: converted,
            routed,
            optional_params,
            failure: context,
        },
        selected,
    })
}
fn stage_route<Lookup, Call>(
    request: &InteractionCreateRequest<'_>,
    stripped_kwargs: &IndexMap<String, Json>,
    resolution: &ResolutionContext<'_>,
    context: &mut FailureContext,
    redactor: &Redactor,
) -> Result<Routed, PrepareFailure<Lookup, Call>>
where
    Lookup: InteractionConfigLookup,
    CreateProviderError<Lookup>: ProviderFailure,
    Call: StdError + Send + Sync + 'static,
{
    let requested =
        requested_provider(request.custom_llm_provider, stripped_kwargs).map_err(|error| {
            failure(
                InteractionCreateError::Client(Box::new(error)),
                context.clone(),
                redactor,
            )
        })?;
    let routed =
        route(request, stripped_kwargs, requested.as_deref(), resolution).map_err(|source| {
            let mut stage = context.clone();
            stage.provider = requested.clone().unwrap_or_default();
            let fault = match source {
                RouteError::Resolution(cause) => InteractionCreateError::Resolution(cause),
                RouteError::Client(cause) => InteractionCreateError::Client(Box::new(cause)),
            };
            failure(fault, stage, redactor)
        })?;
    context.model.clone_from(&routed.model);
    routed.provider.clone_into(&mut context.provider);
    Ok(routed)
}
fn stage_context(
    request: &InteractionCreateRequest<'_>,
    stripped_kwargs: &IndexMap<String, Json>,
    input: Option<&JsonValue>,
    extra_kwargs: Params,
) -> FailureContext {
    FailureContext {
        model: request.model.map(str::to_owned),
        provider: request.custom_llm_provider.unwrap_or_default().to_owned(),
        completion_kwargs: completion_kwargs(request, stripped_kwargs, input),
        extra_kwargs,
    }
}
fn selected_config<Lookup>(
    lookup: &Lookup,
    routed: &Routed,
) -> Option<(InteractionsProvider, Arc<Lookup::Config>)>
where
    Lookup: InteractionConfigLookup,
{
    select_interactions_provider(Some(routed.provider.as_str())).and_then(|kind| {
        lookup
            .config(kind, routed.model.as_deref())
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
    Call: StdError + Send + Sync + 'static,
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
